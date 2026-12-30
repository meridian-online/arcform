//! The live Protocol+Run contract.
//!
//! `arc run` builds a self-describing asset graph while it executes; historically
//! that graph was discarded when the run returned. This module turns it into a
//! durable artifact: a JSON **contract** describing the run (its protocol, engine,
//! parameters, assets, and steps) plus a per-step **status stream** written live as
//! the run progresses. Together they are the seam a viewer, a dashboard, or a later
//! phase reads — the run stops being a black box that only leaves behind a DuckDB
//! file.
//!
//! What is emitted, per run, under `<dir>/build/.arcform/runs/`:
//!   - `<run_id>.json`  — the full contract (written once, at run end).
//!   - `<run_id>.jsonl` — one line per step as it finishes, then a terminal
//!     `run_complete` line, one a run, written after any run-log upload. Append-only; a tailing reader takes the last complete
//!     line per step.
//!
//! The `contract_version` tag (`"b5/1"` for a Protocol with no block and no wait,
//! `"b6/1"` for one holding a block or a wait) versions the JSON shape. A field the run
//! could not know (a skipped step's timing, a file's bytes it never measured) is
//! present and `null`, so the shape is stable. A field added later defaults on read,
//! so a record written before it still reads; such an addition keeps the tag, which
//! readers match exactly or by family.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::asset::AssetGraph;
use crate::asset_kind::{AssetKind, default_kind_for_declared_name};
use crate::ingress_meta::FetchMeta;
use crate::manifest::{Manifest, Param, Step};

/// The JSON contract shape version for a Protocol with no block and no wait.
/// `b5/1` added each check step's `check` section and the run's `checks` counts; a `b4/1`
/// record reads with neither.
pub const CONTRACT_VERSION: &str = "b5/1";

/// The JSON contract shape version for a Protocol that holds a block or a wait.
/// Kept apart from `b5/1` because released readers treat step kinds and skip reasons as
/// closed lists.
pub const BLOCK_CONTRACT_VERSION: &str = "b6/1";

/// The commit this `arc` was built from, as `run.engine.arc_git` records it: the full commit
/// and whether the source compiled differed from it, or `None` when the build could not tell.
/// `build.rs` always sets the variable, the commit with `-dirty` appended when the source
/// differed, and empty when the commit is unknown.
pub(crate) fn build_commit() -> Option<GitInfo> {
    parse_build_commit(env!("ARCFORM_BUILD_COMMIT"))
}

/// `ARCFORM_BUILD_COMMIT` as `build.rs` writes it: empty, a commit, or a commit and `-dirty`.
fn parse_build_commit(raw: &str) -> Option<GitInfo> {
    if raw.is_empty() {
        return None;
    }
    let (commit, dirty) = match raw.strip_suffix("-dirty") {
        Some(commit) => (commit, true),
        None => (raw, false),
    };
    Some(GitInfo {
        commit: commit.to_string(),
        dirty,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Contract shape
// ─────────────────────────────────────────────────────────────────────────────

/// The full per-run contract, serialized to `<run_id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contract {
    /// Opaque schema-shape version tag.
    pub contract_version: String,
    /// The run: protocol, engine, params, timing, outcome.
    pub run: RunInfo,
    /// One entry per real produced/read asset (CTE internals excluded).
    pub assets: Vec<AssetEntry>,
    /// One entry per declared step.
    pub steps: Vec<StepEntry>,
    /// One entry per path the manifest's `outputs:` declares, in manifest order, with each
    /// file's size and SHA-256 as the run left it. Empty when the manifest declares none or
    /// the run failed. Added under `b4/1`, and a record written before it reads with the
    /// list empty. The runner image uploads exactly the files listed here.
    #[serde(default)]
    pub outputs: Vec<OutputEntry>,
}

impl Contract {
    /// The failed step entry that actually ran: prefer a failed non-block step, falling
    /// back to a failed block only when no non-block step failed (for example when its
    /// condition failed or two blocks both said yes).
    pub(crate) fn failed_step(&self) -> Option<&StepEntry> {
        self.steps
            .iter()
            .find(|s| s.status.state == "failed" && s.kind != StepKind::Block)
            .or_else(|| self.steps.iter().find(|s| s.status.state == "failed"))
    }
}

/// A declared output: a file, or a directory with every file under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputEntry {
    /// The path as `outputs:` declares it, without a trailing `/`.
    pub path: String,
    /// `"file"` or `"directory"`.
    pub kind: String,
    /// The output's files: for a file, itself; for a directory, every file under it,
    /// sorted by the bytes of their paths. Empty when `not_made` is true.
    pub files: Vec<OutputFile>,
    /// True when every step making this output was skipped by a condition (directly or
    /// upstream), so the output was not made in this run and is left out of uploads.
    /// Omitted when false so a `b5/1` record is unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_made: bool,
}

/// One file of a declared output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFile {
    /// Relative to the Protocol's folder, with `/` separators.
    pub path: String,
    pub bytes: u64,
    /// SHA-256 of the file's bytes, as lower-case hex.
    pub sha256: String,
}

/// Run-level metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    pub run_id: String,
    /// The attempt within the run. Equal to `run_id` in this phase (no re-attempts yet).
    pub attempt_id: String,
    pub protocol: ProtocolInfo,
    pub engine: EngineInfo,
    pub params: Vec<ParamEntry>,
    /// The target the run was pointed at with `--target`; absent for a run on none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// `"success"`, `"error"`, or `"partial"`.
    pub outcome: String,
    /// Why the run failed; absent when `outcome` is `"success"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// How the run's checks fared. Added under `b5/1`; a record written before it reads
    /// with every count zero.
    #[serde(default)]
    pub checks: ChecksSummary,
    /// Whether the `notify:` webhook was delivered, when the run sent one. Written to the
    /// record on disk after the webhook, so the published copy, uploaded before it, never
    /// carries it. Added under `b5/1`; absent when no webhook was due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<NotifyDelivery>,
}

/// How the end-of-run webhook went. Never names the URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyDelivery {
    /// True when the receiver answered 2xx.
    pub delivered: bool,
    /// The requests sent: 0 when none could be (no URL set, a secret arc cannot use).
    pub attempts: u32,
    /// The last answer's HTTP status; absent when no answer came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Why it was not delivered; absent when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

/// How many of a run's checks passed, warned, failed, and were skipped by a condition
/// (`not_run`). A check that failed to run counts as failed whatever its severity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksSummary {
    pub passed: u32,
    pub warned: u32,
    pub failed: u32,
    /// Checks skipped because a block's condition said no (directly or upstream).
    /// Omitted when zero so a `b5/1` record is unchanged.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub not_run: u32,
}

impl ChecksSummary {
    /// Count `checks`, one section per check step that ran or failed to.
    fn count<'a>(checks: impl Iterator<Item = &'a CheckSection>) -> Self {
        let mut summary = ChecksSummary::default();
        for check in checks {
            if check.success {
                summary.passed += 1;
            } else if check.error.is_none() && check.severity == "warn" {
                summary.warned += 1;
            } else {
                summary.failed += 1;
            }
        }
        summary
    }
}

/// What a check step found, in the names OpenLineage's data-quality assertions use
/// (`name`, `success`, `severity`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckSection {
    pub name: String,
    pub risk: String,
    /// `"error"` or `"warn"`.
    pub severity: String,
    /// True when the check's query returned no rows.
    pub success: bool,
    pub rows_returned: u64,
    /// The first rows the query returned, at most 20, each cell as text (`null` for SQL
    /// `NULL`) cut to 200 characters.
    pub sample: Vec<Vec<Option<String>>>,
    /// The query's column names, in order.
    pub sample_columns: Vec<String>,
    /// Why the check's query did not run; absent when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Key of the `for_each` item that produced this check (for child runs inside a list);
    /// absent outside list blocks and removed from published records when `check_samples` is
    /// false so item keys never leave the machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
}

/// Summary of a child Protocol run executed by a `run_protocol` step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildRunInfo {
    pub protocol: String,
    pub protocol_name: String,
    pub revision: Option<String>,
    pub source_hash: String,
    pub run_id: String,
    pub log_path: String,
    pub outcome: String,
    pub checks: ChecksSummary,
    #[serde(default)]
    pub flagged_checks: Vec<CheckSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
}

/// Every check recorded on `contract`: each top-level `step.check`, plus each flagged check
/// from an executed `step.child_run.flagged_checks` prefixed with `<step.name>/<check.name>`.
pub(crate) fn all_checks(contract: &Contract) -> Vec<CheckSection> {
    let mut out = Vec::new();
    for step in &contract.steps {
        if let Some(check) = &step.check {
            out.push(check.clone());
        }
        if let Some(child_run) = &step.child_run {
            for check in &child_run.flagged_checks {
                let mut prefixed = check.clone();
                prefixed.name = format!("{}/{}", step.name, check.name);
                out.push(prefixed);
            }
        }
    }
    out
}

/// Extract every flagged (`!success`) check from `contract`, recursing into nested
/// `step.child_run.flagged_checks` and prefixing nested names with `<step>/<name>`.
pub(crate) fn extract_flagged_checks(contract: &Contract) -> Vec<CheckSection> {
    all_checks(contract)
        .into_iter()
        .filter(|check| !check.success)
        .collect()
}

/// What a step measured: a `measure:` step's columns, named `<step>.<column>` in query
/// order, then `table:<t>.row_count` and `table:<t>.bytes` for each table the step
/// produced, in name order. A SQL `NULL` is JSON `null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasureSection {
    pub values: IndexMap<String, Option<f64>>,
}

/// Which protocol ran, and the exact manifest bytes it ran from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolInfo {
    pub name: String,
    /// SHA-256 of the `arcform.yaml` bytes — pins the exact manifest this run used.
    pub manifest_sha256: Option<String>,
    pub dir: String,
    /// Each other file beside `arcform.yaml` whose name may be a copy a synced drive set
    /// aside, which the run did not read; empty when there is none. Added under `b4/1`, and
    /// a record written before it reads with the list empty.
    #[serde(default)]
    pub possible_copies: Vec<PossibleCopy>,
    /// The git commit the Protocol's directory is checked out at, and whether it had
    /// uncommitted changes, when the directory is inside a git checkout; absent otherwise.
    /// Unlike `manifest_sha256` it covers the SQL files and scripts beside `arcform.yaml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitInfo>,
    /// The registry address the Protocol was published under and the version that ran, as
    /// `<namespace>/<name>@<version>`: what `arc run --protocol-ref` was given, or the entry
    /// and version `arc registry run` resolved. Absent for a run given no address, and in a
    /// record written before this field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// Check a `--protocol-ref` value: `<namespace>/<name>@<commit>`, each name starting with a
/// letter or digit and holding only letters, digits, `.`, `_` and `-`, and the commit in full.
/// It is the shape the runner image takes as `PROTOCOL_REF`, so a record never carries a
/// branch, a URL or a path in place of a published version.
///
/// `crate::subflow::parse_protocol_ref` reads what a manifest may name, which is a local path
/// or a moving revision too, and holds names to a narrower set of characters. This takes
/// every name the image does, so a run the image accepted is never refused here.
pub(crate) fn published_protocol_ref(text: &str) -> std::result::Result<String, String> {
    let name_ok = |s: &str| {
        s.len() <= 100
            && s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !s.contains("..")
    };
    let ok = text.split_once('@').is_some_and(|(address, commit)| {
        commit.len() == 40
            && commit.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
            && address
                .split_once('/')
                .is_some_and(|(namespace, name)| name_ok(namespace) && name_ok(name))
    });
    if ok {
        Ok(text.to_string())
    } else {
        Err("expected <namespace>/<name>@<commit>, the commit in full (40 hex digits)".to_string())
    }
}

/// The checkout a Protocol ran from, or the one `arc` was built from: the full commit id and
/// whether its working tree differed from that commit. For a Protocol, changes under `build/`,
/// where a run writes its own output, do not count; for `arc`, only the paths compiled into it
/// count (`BUILT_FROM` in `build.rs`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitInfo {
    pub commit: String,
    pub dirty: bool,
}

/// A file beside the Protocol's file whose name says it may be a copy a synced drive set
/// aside when two people saved the Protocol: one whose name starts with `arcform` and ends
/// with `.yaml`. arc reads no such file; the run names it and runs `arcform.yaml` as it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PossibleCopy {
    /// The file's name, as it sits in the Protocol's directory.
    pub file: String,
    /// The warning the run printed for it on standard error.
    pub warning: String,
}

/// The engine versions that executed the run.
///
/// `duckdb_cli`, `platform` and `extensions` are what the DuckDB the SQL steps ran on reports
/// when the run ends, and are `null` for a Protocol with no SQL step or hook, which asks it
/// nothing. They were added under `b4/1` rather than a new tag, and a record written before
/// them reads with each absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineInfo {
    /// `arc` binary version.
    pub arc: String,
    /// The commit the `arc` binary was built from and whether its source differed from it,
    /// in the shape `run.protocol.git` takes; absent when the build could not tell (see
    /// `build_commit` in `build.rs`), and in a record written before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arc_git: Option<GitInfo>,
    /// The version of the DuckDB library `arc` is linked with (`SELECT version()`), if
    /// reachable. The SQL steps run on the DuckDB CLI, which `duckdb_cli` names.
    pub duckdb: Option<String>,
    /// The version the DuckDB CLI the SQL steps ran on reports (`SELECT version()`), which
    /// differs from `duckdb` when `ARC_DUCKDB_BIN` or the search path gives the steps
    /// another DuckDB.
    pub duckdb_cli: Option<String>,
    /// The platform that DuckDB reports (`PRAGMA platform`): `linux_amd64`.
    pub platform: Option<String>,
    /// Each extension the Protocol's SQL installs by name, from DuckDB's own repository or
    /// `FROM community`, in the order the run first found it; then each other extension DuckDB
    /// reported loaded in the process of a SQL step or hook that passed, one it loaded on its own
    /// included, in the order the run first found it, except one built into DuckDB, whose
    /// `install_path` reads `(BUILT-IN)`.
    pub extensions: Option<Vec<ExtensionEntry>>,
    /// Each `INSTALL <name>` or `INSTALL <name> FROM core` statement arc skipped before running
    /// a SQL step or hook because the DuckDB running it reported that extension compiled in
    /// (`STATICALLY_LINKED`), in the order the run executed them. Omitted when nothing was
    /// skipped; a record written before this field reads with the list empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_installs: Vec<SkippedInstall>,
    /// Each SQL step or SQL hook that ran and gave no answer when asked which extensions its
    /// process loaded, in the order it ran. Omitted when every SQL step and hook that ran
    /// answered; a record written before this field reads with the list empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions_unreported: Vec<UnreportedExtensions>,
    /// Each connection the Protocol declares, and the one its `engine:` implies, by its
    /// non-secret settings only: never a credential or the variable holding one. Omitted
    /// for a Protocol with none; a record written before this field reads with it empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<crate::connection::ConnectionDescriptor>,
}

/// A SQL step or SQL hook whose DuckDB process ran and gave no answer when asked which
/// extensions it loaded (for instance because it failed, turned external access or the local
/// filesystem off, left `.safe_mode` on, or arc could not ask it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreportedExtensions {
    /// Where the SQL sits: `step '<name>'` or `hook <slot> '<name>'`.
    pub place: String,
    /// The step's name, or `null` for a lifecycle hook.
    pub step: Option<String>,
    /// The SQL file as the manifest names it.
    pub file: String,
}

/// An `INSTALL` statement arc skipped before running a SQL step or hook because the DuckDB
/// running it reported that extension compiled in (`STATICALLY_LINKED`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedInstall {
    /// Where the statement sits: `step '<name>'` or `hook <slot> '<name>'`.
    pub place: String,
    /// The step's name, or `null` for a lifecycle hook.
    pub step: Option<String>,
    /// The SQL file as the manifest names it.
    pub file: String,
    /// The lower-cased extension name the statement named.
    pub extension: String,
    /// The skipped statement's bytes from the file, as written.
    pub statement: String,
    /// The 1-based line in `file` where the statement starts.
    pub line: usize,
    /// `[start, end)` byte offsets of the statement in `file`.
    pub byte_range: [usize; 2],
}

/// An extension a run's SQL installs, as the DuckDB the steps ran on reports it when the run
/// ends; or one a SQL step's or hook's process loaded, as that process reported it. Each value
/// is `null` where DuckDB gives none or arc could not ask it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionEntry {
    pub name: String,
    /// The repository DuckDB reports it was installed from (`installed_from`): `core`,
    /// `community`.
    pub repository: Option<String>,
    /// The version DuckDB reports for it (`extension_version`).
    pub version: Option<String>,
    /// The SHA-256 of the file DuckDB names as its `install_path`; `null` when DuckDB names
    /// none or arc cannot read the file it names.
    pub sha256: Option<String>,
}

/// A resolved parameter and where its value came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamEntry {
    pub key: String,
    pub value: String,
    /// `"cli"`, `"target"` (the selected target's `params:`), `"env"` (dotenv), or
    /// `"default"`.
    pub source: String,
}

/// A data asset — a table (or source, or file) produced and/or consumed by steps.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetEntry {
    /// Dotted id, e.g. `"table:customers"` / `"file:build/out.parquet"`.
    pub id: String,
    /// `"table"`, `"source"` (read but never produced here), `"file"`, or
    /// `"directory"` (a produced tree — a `COPY … PARTITION_BY` target, or a
    /// pattern-only `archive_extract` destination).
    pub kind: String,
    pub name: String,
    /// Filesystem path for a `file`/`directory` asset (relative to the protocol
    /// dir); `null` for relational (`table`/`source`) assets, whose `name` is the
    /// relation.
    pub path: Option<String>,
    /// Measured byte size: on-disk length for `file` assets, the storage blocks a table
    /// occupies times the block size for relational assets. `null` when the artifact can't be measured (missing/unqueryable).
    pub bytes: Option<u64>,
    /// Live measure: row count for table/source assets, if queryable.
    pub row_count: Option<i64>,
    /// Content hash (sha256 hex — one representation across kinds): the `.arcmeta` fetch
    /// sidecar's sha256 for a fetched file, else the file's bytes hashed; for a relational
    /// asset, a deterministic hash of its rows. `null` when unmeasurable.
    pub content_hash: Option<String>,
    /// The step whose produced-set contains this asset, or `null` for external reads.
    pub produced_by: Option<String>,
    /// Steps whose read-set contains this asset.
    pub consumed_by: Vec<String>,
    /// When this asset was last made, set when every step that makes it was skipped in this
    /// run with `condition_no` or `upstream_skipped` and an earlier run had made it.
    /// Omitted when `None` so a `b5/1` record is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_earlier_run: Option<String>,
}

/// The step arm: how the step does its work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Sql,
    Op,
    Command,
    Check,
    Measure,
    Block,
    Wait,
}

/// What a block's own entry records: its condition, its list, its item counts and outcomes,
/// and any failed checks that triggered a retry.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<ConditionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<ListInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<ItemCounts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ItemEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tries: Vec<TryEntry>,
}

/// A block's `only_if` query and what it answered (`None` if the condition did not yield a
/// yes or no, or was not reached). `sql_text` uses the field name the published log already
/// hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditionInfo {
    pub sql_text: String,
    pub answer: Option<bool>,
}

/// A block's `for_each` list summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListInfo {
    pub source: String,
    pub key: String,
    pub items: usize,
}

/// Counts of item outcomes across a `for_each` block.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemCounts {
    pub done: usize,
    pub not_found: usize,
    pub failed: usize,
    pub not_run: usize,
}

/// One item's outcome inside a `for_each` block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemEntry {
    pub key: String,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub values: serde_json::Map<String, serde_json::Value>,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ItemStep>,
}

/// One step's execution within one item of a `for_each` block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemStep {
    pub step: String,
    pub state: String,
    pub attempts: u32,
    pub start_sec: Option<f64>,
    pub duration_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_run: Option<ChildRunInfo>,
}

/// One failed check that caused a block (or an item in a list) to try again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TryEntry {
    pub number: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    pub check: CheckSection,
}

/// A declared step and how it fared.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepEntry {
    pub name: String,
    pub kind: StepKind,
    /// For `op:` steps: the operator reference resolved from the catalog. `null` otherwise.
    pub op_ref: Option<OpRef>,
    /// For `op:` steps: the resolved `with:` config (secret-looking values redacted). `null` otherwise.
    pub resolved_with: Option<serde_json::Value>,
    /// For `sql:` steps: the model path, text, hash, and per-statement lineage. `null` otherwise.
    pub sql: Option<SqlInfo>,
    pub status: StatusInfo,
    /// Actual attempt count (1 on first-try success, more if retried; 0 if skipped/not reached).
    pub attempts: u32,
    /// Seconds from the run's start to this step's start, on the clock `duration_sec`
    /// uses, so `start_sec + duration_sec` is where the step ended. Time spent in
    /// `on_init` comes before the first step's start. `null` when the step was skipped
    /// or never reached, and in a record written before arc kept it.
    #[serde(default)]
    pub start_sec: Option<f64>,
    /// Wall-clock duration of the step (all attempts + backoff). `null` when the step was
    /// skipped or never reached.
    pub duration_sec: Option<f64>,
    /// Effective retry policy (step override or manifest default), if any.
    pub retry: Option<RetryInfo>,
    pub timeout_sec: Option<f64>,
    pub io: IoInfo,
    /// Ingress freshness sidecar (`.arcmeta`) for a fetched artifact, if present.
    pub ingress_meta: Option<FetchMeta>,
    /// What an `op:` step reported about THIS run's execution of it — for
    /// `ducklake_publish`, the snapshot it created or found already holding the bytes.
    /// `null` for a step that was skipped, failed or never reached, and for every step
    /// kind that reports nothing, so a value here is always this run's own account.
    /// Added under `b4/1` rather than a new tag: it is one nullable field, and every
    /// reader of the contract ignores fields it does not know.
    pub report: Option<serde_json::Value>,
    pub narrative: Narrative,
    /// For a `check:` step that ran: what it found. Added under `b5/1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckSection>,
    /// What the step measured, when it measured anything: a `measure:` step's values, and
    /// each table a step produced. Added under `b5/1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure: Option<MeasureSection>,
    /// The local asset packs the step ran with. Added under `b5/1`; absent when it used
    /// none, so a reader that does not know the field reads the record as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packs: Vec<PackUsage>,
    /// Summary of the child Protocol execution for a `run_protocol` step. Added under `b5/1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_run: Option<ChildRunInfo>,
    /// The connection the step's query ran on, by its name in `run.engine.connections`:
    /// its own `connection:`, or the one a top-level `engine:` implies. Absent for a step
    /// that ran on the Protocol's own database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// The block that holds this step, when it sits inside one. Omitted outside a block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    /// On a block's own entry: its condition, list, counts, items and tries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_info: Option<BlockInfo>,
    /// Advisory notes recorded while running this step (for instance when a BigQuery
    /// view or external table named in DuckDB SQL was read whole through `bigquery_query`
    /// so its filters were not applied in BigQuery). Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// A resolved `op:` reference.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpRef {
    pub name: String,
    /// The `@<semver-req>` constraint the manifest pinned, if any.
    pub constraint: Option<String>,
    /// The catalog operator's version that satisfied the constraint.
    pub version_resolved: String,
}

/// SQL step detail: the model file, its text + hash, and per-statement lineage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlInfo {
    pub model_path: String,
    pub sql_text: String,
    pub sql_hash: String,
    pub statements: Vec<StatementInfo>,
}

/// Lineage of a single SQL statement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatementInfo {
    pub produces: Vec<String>,
    pub reads: Vec<String>,
    /// `[start, end)` byte offsets into the step's `sql_text` — the exact source slice for
    /// this statement, so a viewer can render statements individually. `null` if the
    /// statement could not be placed: DuckDB's tokens place it when DuckDB read the step, and the
    /// lexical split does when sqlparser-rs did and the two count the statements alike.
    pub byte_range: Option<[usize; 2]>,
    /// Which reader read the statement: `duckdb`, `sqlparser` (reading a statement DuckDB's
    /// reading could not take, or a step no DuckDB 2 answered for), or `nothing`. Absent in a contract written before arc recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_by: Option<String>,
}

/// A step's terminal status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusInfo {
    /// `"success"`, `"failed"`, or `"skipped"`.
    pub state: String,
    /// For a skipped step, the typed reason it was fresh; `null` for steps that executed.
    pub skip_reason: Option<crate::state::SkipReason>,
    /// For a failed step, the error message; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The effective retry policy for a step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryInfo {
    pub max_attempts: u32,
    pub backoff_sec: f64,
}

/// Captured stdout/stderr paths — deferred (`null`) in this phase.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IoInfo {
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
}

/// Human-facing framing for a step. `label` and `doc` are not yet written (always
/// `null`); `stage`, `stage_authored`, `group` and `tags` come from the step.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Narrative {
    pub label: Option<String>,
    /// The step's analytical stage: the `stage:` it carries (one of the five stages
    /// lower-cased, any other as written), else its operator's default stage, else
    /// `null`.
    pub stage: Option<String>,
    pub doc: Option<String>,
    /// Whether `stage` is the step's own `stage:` rather than its operator's default.
    /// Added under `b5/1`; absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stage_authored: bool,
    /// The step's `group:`. Added under `b5/1`; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The step's `tags:`, each once, in the order first given. Added under `b5/1`;
    /// absent when it has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl Narrative {
    /// The framing a step's `stage:`, `group:` and `tags:` give it.
    pub(crate) fn of_step(step: &Step) -> Self {
        let (stage, stage_authored) = step.resolved_stage();
        Narrative {
            label: None,
            stage,
            doc: None,
            stage_authored,
            group: step.group.clone(),
            tags: step.tags.clone(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Live status stream (`<run_id>.jsonl`)
// ─────────────────────────────────────────────────────────────────────────────

/// Append-only per-step status stream. One JSON object per line: a `{step,state,ts}`
/// line as each step finishes, then a terminal `{event:"run_complete",outcome,ts}`
/// line. Best-effort — if the file can't be opened, writes are silently no-ops so a
/// stream-write failure never fails the run.
pub struct RunStream {
    file: Option<std::fs::File>,
    /// The run's target, named on the `run_complete` line when there is one.
    target: Option<String>,
    scrubber: Option<crate::secrets::SecretScrubber>,
}

impl RunStream {
    /// Open (create/append) `<runs_dir>/<run_id>.jsonl`.
    pub fn create(runs_dir: &Path, run_id: &str) -> Self {
        let path = runs_dir.join(format!("{run_id}.jsonl"));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok();
        RunStream {
            file,
            target: None,
            scrubber: None,
        }
    }

    /// Name `target` on the stream's `run_complete` line.
    pub fn with_target(mut self, target: Option<String>) -> Self {
        self.target = target;
        self
    }

    /// Attach a [`crate::secrets::SecretScrubber`] so every written JSONL line is scrubbed.
    pub(crate) fn with_scrubber(mut self, scrubber: crate::secrets::SecretScrubber) -> Self {
        self.scrubber = Some(scrubber);
        self
    }

    /// Update the [`crate::secrets::SecretScrubber`] applied to subsequent JSONL lines.
    pub(crate) fn set_scrubber(&mut self, scrubber: crate::secrets::SecretScrubber) {
        self.scrubber = Some(scrubber);
    }

    /// Record that `step` finished in `state` (`"success"`/`"failed"`/`"skipped"`).
    pub fn step(&mut self, step: &str, state: &str) {
        self.write_line(serde_json::json!({
            "step": step,
            "state": state,
            "ts": now_iso(),
        }));
    }

    /// Record that one item of a `for_each` block finished. Carries no `step`, `state` or
    /// `outcome` key, so an older reader ignores the line rather than mistaking it for a
    /// step or the run finishing.
    pub fn item(&mut self, block: &str, item: &str, result: &str, done: usize, of: usize) {
        self.write_line(serde_json::json!({
            "event": "item",
            "block": block,
            "item": item,
            "result": result,
            "done": done,
            "of": of,
            "ts": now_iso(),
        }));
    }

    /// Record the terminal run outcome.
    pub fn complete(&mut self, outcome: &str) {
        let mut line = serde_json::json!({
            "event": "run_complete",
            "outcome": outcome,
            "ts": now_iso(),
        });
        if let Some(target) = &self.target {
            line["target"] = serde_json::json!(target);
        }
        self.write_line(line);
    }

    fn write_line(&mut self, mut value: serde_json::Value) {
        if let Some(ref scrubber) = self.scrubber {
            scrubber.scrub_json_values(&mut value);
        }
        if let Some(file) = self.file.as_mut() {
            let _ = writeln!(file, "{value}");
            let _ = file.flush();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Building + writing the contract
// ─────────────────────────────────────────────────────────────────────────────

/// The directory a run's contract + stream are written to: `<dir>/build/.arcform/runs`.
pub fn runs_dir(dir: &Path) -> PathBuf {
    dir.join("build").join(".arcform").join("runs")
}

/// The contract with the greatest run id. Ids begin with a sortable UTC timestamp,
/// so this is the newest run, wherever the files were copied or restored from.
pub(crate) fn newest_contract(runs: &Path) -> Option<PathBuf> {
    std::fs::read_dir(runs)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "json"))
        .max()
}

/// The newest contract under `runs` whose run target satisfies `predicate`, or `None` when no
/// matching run exists. A record newer than the match that cannot be read is refused, as the
/// newest record is without a target: it may be the matching newest run.
fn newest_contract_matching(
    runs: &Path,
    predicate: impl Fn(Option<&str>) -> bool,
) -> crate::error::Result<Option<PathBuf>> {
    #[derive(Deserialize)]
    struct Head {
        run: HeadRun,
    }
    #[derive(Deserialize)]
    struct HeadRun {
        #[serde(default)]
        target: Option<String>,
    }
    let Ok(entries) = std::fs::read_dir(runs) else {
        return Ok(None);
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "json"))
        .collect();
    paths.sort_unstable_by(|a, b| b.cmp(a));
    for path in paths {
        let json = std::fs::read_to_string(&path).map_err(|e| crate::error::Error::FileRead {
            path: path.clone(),
            source: e,
        })?;
        let head: Head = serde_json::from_str(&json).map_err(|e| {
            crate::record::refused(format!(
                "the run contract {} is unreadable: {e}",
                path.display()
            ))
        })?;
        if predicate(head.run.target.as_deref()) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn read_contract_file(path: &Path) -> crate::error::Result<Contract> {
    let json = std::fs::read_to_string(path).map_err(|e| crate::error::Error::FileRead {
        path: path.to_path_buf(),
        source: e,
    })?;
    serde_json::from_str(&json).map_err(|e| {
        crate::record::refused(format!(
            "the run contract {} is unreadable: {e}",
            path.display()
        ))
    })
}

/// The contract of the run `run_id` names, or of the newest run, in the Protocol
/// folder `dir`. With `target`, only a run on that target: the newest such run, and a
/// `run_id` whose run was on another target, or on none, is refused. Without one, a run on
/// any target. Refused too when the run has no contract, when the Protocol has not run (on
/// `target`, when given), or when the contract cannot be read.
pub(crate) fn load_contract(
    dir: &Path,
    run_id: Option<&str>,
    target: Option<&str>,
) -> crate::error::Result<Contract> {
    let refuse = crate::record::refused;
    let runs = runs_dir(dir);
    let path = match (run_id, target) {
        (Some(id), _) => {
            let named = Path::new(id).components().count() == 1
                && !id.contains(['/', '\\'])
                && id != "."
                && id != "..";
            let path = runs.join(format!("{id}.json"));
            if !named || !path.is_file() {
                return Err(refuse(format!(
                    "there is no run {id} in {}; leave the run out for the newest",
                    runs.display()
                )));
            }
            path
        }
        (None, None) => newest_contract(&runs).ok_or_else(|| {
            refuse(format!(
                "{} has not run yet: run the Protocol first (arc run, or protocol_run)",
                dir.display()
            ))
        })?,
        (None, Some(name)) => {
            newest_contract_matching(&runs, |t| t == Some(name))?.ok_or_else(|| {
                refuse(format!(
                    "{} has not run on target {name} yet: run it there first (arc run --target \
                     {name}, or protocol_run with ARC_TARGET={name})",
                    dir.display()
                ))
            })?
        }
    };
    let contract = read_contract_file(&path)?;
    if let Some(name) = target
        && contract.run.target.as_deref() != Some(name)
    {
        let ran_on = match &contract.run.target {
            Some(other) => format!("on target {other}"),
            None => "on no target".to_string(),
        };
        return Err(refuse(format!(
            "run {} ran {ran_on}, not on target {name}; leave the run out for the newest run \
             on {name}",
            contract.run.run_id
        )));
    }
    Ok(contract)
}

/// The newest contract in `dir` matching `target` strictly: when `target` is `Some(name)`,
/// the newest run on `name`; when `target` is `None`, the newest run on no target
/// (`run.target.is_none()`), never a targeted run.
pub(crate) fn load_contract_exact_target(
    dir: &Path,
    target: Option<&str>,
) -> crate::error::Result<Contract> {
    match target {
        Some(name) => load_contract(dir, None, Some(name)),
        None => {
            let runs = runs_dir(dir);
            let path = newest_contract_matching(&runs, |t| t.is_none())?.ok_or_else(|| {
                crate::record::refused(format!(
                    "{} has not run without a target yet: run the Protocol first (arc run, or \
                     protocol_run)",
                    dir.display()
                ))
            })?;
            read_contract_file(&path)
        }
    }
}

/// One local asset pack a step ran with (`steps[i].packs`): the revision and digest it
/// loaded, and whether it was pinned or followed the rolling install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackUsage {
    pub pack_id: String,
    pub revision: String,
    pub pack_sha256: String,
    /// `"pinned"` or `"rolling"`.
    pub policy: String,
}

/// How a single step fared, captured by the run loop for the contract.
#[derive(Debug, Clone)]
pub struct StepOutcome {
    /// Terminal state: `"success"`, `"failed"`, or `"skipped"`.
    pub state: String,
    /// Attempts made (1 on first-try success, more if retried; 0 if skipped/not reached).
    pub attempts: u32,
    /// For a skipped step, why it was fresh; `None` for steps that executed.
    pub skip_reason: Option<crate::state::SkipReason>,
    /// For a failed step, the error message; `None` otherwise.
    pub error: Option<String>,
    /// Seconds from the run's start to the step's start; `None` when skipped or never
    /// reached.
    pub start_sec: Option<f64>,
    /// Wall-clock duration of the step; `None` when skipped or never reached.
    pub duration_sec: Option<f64>,
    /// The operator's own report of a successful execution (see
    /// [`crate::engine::StepOutput::report`]); `None` otherwise.
    pub report: Option<serde_json::Value>,
    /// What a check step found, or why its query did not run; `None` for any other step
    /// and for a check that was not reached.
    pub check: Option<CheckSection>,
    /// What the step measured; `None` when it measured nothing.
    pub measure: Option<MeasureSection>,
    /// The local asset packs the step ran with; empty when it used none or did not run.
    pub packs: Vec<PackUsage>,
    /// Child Protocol run summary captured from a `run_protocol` step, if any.
    pub child_run: Option<ChildRunInfo>,
    /// On a block's own entry: its condition, list, counts, items and tries.
    pub block_info: Option<BlockInfo>,
    /// Advisory notes recorded while running this step; empty when none apply.
    pub notes: Vec<String>,
}

/// What a run records of the DuckDB its SQL steps ran on: [`EngineInfo`]'s `duckdb_cli`,
/// `platform`, `extensions`, `skipped_installs` and `extensions_unreported`.
#[derive(Debug, Clone, PartialEq)]
pub struct StepsEngine {
    pub duckdb_cli: Option<String>,
    pub platform: Option<String>,
    pub extensions: Vec<ExtensionEntry>,
    pub skipped_installs: Vec<SkippedInstall>,
    pub extensions_unreported: Vec<UnreportedExtensions>,
}

/// What the run records of the DuckDB its SQL steps ran on, from `report`, its answer when
/// asked about `names`: an entry for each name, in order, whatever the answer holds of it;
/// then an entry for each extension in `loaded` that is not one of `names` and whose file
/// DuckDB does not report as [`BUILT_IN`](crate::engine::BUILT_IN), with what the process that
/// loaded it reported. Each entry has the SHA-256 of the file DuckDB names, hashed now.
/// `skipped_installs` carries each `INSTALL` statement skipped for a statically linked extension.
pub fn steps_engine(
    report: crate::engine::EngineReport,
    names: &[String],
    loaded: &crate::engine::LoadedExtensions,
    skipped_installs: &[SkippedInstall],
) -> StepsEngine {
    let built_in = Path::new(crate::engine::BUILT_IN);
    let installed = names.iter().map(|name| {
        let mut reported = report.extensions.get(name).cloned().unwrap_or_default();
        // Custom-repository extensions (such as Query.Farm's) are not listed by
        // `duckdb_extensions()` in the post-run query without LOAD, so take `extension_version`
        // from the step process that loaded the extension when the post-run query has none.
        if reported.version.is_none()
            && let Some((_, from_loaded)) = loaded.iter().find(|(n, _)| n == name)
        {
            reported.version = from_loaded.version.clone();
        }
        (name, reported)
    });
    let loaded_only = loaded
        .iter()
        .filter(|(name, reported)| {
            !names.contains(name) && reported.path.as_deref() != Some(built_in)
        })
        .map(|(name, reported)| (name, reported.clone()));
    let extensions = installed
        .chain(loaded_only)
        .map(|(name, reported)| ExtensionEntry {
            name: name.clone(),
            repository: reported.repository,
            version: reported.version,
            sha256: reported
                .path
                .and_then(|path| crate::fetch_cache::hash_file(&path).ok()),
        })
        .collect();
    StepsEngine {
        duckdb_cli: report.version,
        platform: report.platform,
        extensions,
        skipped_installs: skipped_installs.to_vec(),
        extensions_unreported: loaded.unreported().to_vec(),
    }
}

/// Inputs to [`build_contract`] — grouped to keep the call site readable.
pub struct ContractInputs<'a> {
    pub manifest: &'a Manifest,
    pub dir: &'a Path,
    pub db_path: &'a Path,
    pub graph: &'a AssetGraph,
    pub run_id: &'a str,
    pub started_at: &'a str,
    pub finished_at: &'a str,
    pub outcome: &'a str,
    /// Why the run failed; `None` when `outcome` is `"success"`.
    pub error: Option<String>,
    pub params: Vec<ParamEntry>,
    /// Per-step terminal outcome, keyed by step name.
    pub step_outcomes: &'a HashMap<String, StepOutcome>,
    /// What the DuckDB the SQL steps ran on reported; `None` for a Protocol with no SQL step
    /// or hook.
    pub steps_engine: Option<StepsEngine>,
    /// Each connection's non-secret settings, for `run.engine.connections`.
    pub connections: Vec<crate::connection::ConnectionDescriptor>,
    /// The files beside the Protocol's file the run named as possible copies and did not read.
    pub possible_copies: Vec<PossibleCopy>,
    /// The checkout the Protocol ran from, read by [`git_info`] before the run began, so what
    /// the run itself writes cannot make the tree look dirty.
    pub git: Option<GitInfo>,
    /// The registry address and version the caller says it ran, from `RunOverrides`.
    pub reference: Option<String>,
    /// The declared outputs as the run left them, from [`record_outputs`]; empty for a run
    /// that failed.
    pub outputs: Vec<OutputEntry>,
}

/// Assemble the full contract from the run's manifest, asset graph, and outcomes.
///
/// Opens a single DuckDB connection to the run's database (best-effort) to read the
/// engine version and measure per-table row counts.
pub fn build_contract(inp: ContractInputs) -> Contract {
    // One connection for both the engine version and every row-count measure.
    let conn = crate::scratch_duckdb::open(inp.db_path).ok();
    let duckdb_version = conn.as_ref().and_then(|c| {
        c.query_row("SELECT version()", [], |r| r.get::<_, String>(0))
            .ok()
    });

    let assets = build_assets(
        inp.manifest,
        inp.dir,
        inp.graph,
        inp.step_outcomes,
        conn.as_ref(),
    );
    let in_order = inp.manifest.in_run_order();
    let has_block_or_wait = in_order.iter().any(|s| s.is_block() || s.wait.is_some());
    let contract_version = if has_block_or_wait {
        BLOCK_CONTRACT_VERSION
    } else {
        CONTRACT_VERSION
    };
    let steps = in_order
        .iter()
        .map(|s| build_step(s, inp.dir, inp.graph, inp.manifest, inp.step_outcomes))
        .collect();

    Contract {
        contract_version: contract_version.to_string(),
        run: RunInfo {
            run_id: inp.run_id.to_string(),
            attempt_id: inp.run_id.to_string(),
            protocol: ProtocolInfo {
                name: inp.manifest.name.clone(),
                manifest_sha256: manifest_sha256(inp.dir),
                dir: inp.dir.display().to_string(),
                possible_copies: inp.possible_copies,
                git: inp.git,
                reference: inp.reference,
            },
            engine: {
                let (duckdb_cli, platform, extensions, skipped_installs, extensions_unreported) =
                    match inp.steps_engine {
                        Some(e) => (
                            e.duckdb_cli,
                            e.platform,
                            Some(e.extensions),
                            e.skipped_installs,
                            e.extensions_unreported,
                        ),
                        None => (None, None, None, Vec::new(), Vec::new()),
                    };
                EngineInfo {
                    arc: env!("CARGO_PKG_VERSION").to_string(),
                    arc_git: build_commit(),
                    duckdb: duckdb_version,
                    duckdb_cli,
                    platform,
                    extensions,
                    skipped_installs,
                    extensions_unreported,
                    connections: inp.connections,
                }
            },
            params: inp.params,
            target: inp.manifest.selected_target.clone(),
            started_at: Some(inp.started_at.to_string()),
            finished_at: Some(inp.finished_at.to_string()),
            outcome: inp.outcome.to_string(),
            error: inp.error,
            checks: {
                let mut checks = ChecksSummary::count(
                    inp.step_outcomes.values().filter_map(|o| o.check.as_ref()),
                );
                for step in inp.manifest.leaves() {
                    if step.is_check()
                        && inp.step_outcomes.get(&step.name).is_some_and(|o| {
                            o.check.is_none() && is_condition_skipped(inp.step_outcomes, &step.name)
                        })
                    {
                        checks.not_run += 1;
                    }
                }
                for child_run in inp
                    .step_outcomes
                    .values()
                    .filter_map(|o| o.child_run.as_ref())
                {
                    checks.passed += child_run.checks.passed;
                    checks.warned += child_run.checks.warned;
                    checks.failed += child_run.checks.failed;
                    checks.not_run += child_run.checks.not_run;
                }
                checks
            },
            notify: None,
        },
        assets,
        steps,
        outputs: inp.outputs,
    }
}

/// Each declared output's files, without reading their bytes: for each path in `outputs`,
/// its kind and its files' paths relative to `dir`, sorted by the bytes of their paths,
/// leaving out any declared output whose producers were all skipped by a condition (named
/// in `skipped` by lower-cased normalised path). Fails naming the first output that is
/// missing, and anything that is neither a regular file nor a directory (a symlink, at the
/// top, inside a directory or as a folder on the declared path, among them), since nothing
/// but a regular file inside the Protocol is uploaded.
pub(crate) fn list_outputs_with_skipped(
    dir: &Path,
    outputs: &[String],
    skipped: &SkippedOutputs,
) -> crate::error::Result<Vec<(String, String, Vec<String>)>> {
    let mut listed = Vec::new();
    for declared in outputs {
        let key = crate::manifest::normalize_declared_path(declared).to_lowercase();
        if skipped.whole.contains_key(&key) {
            continue;
        }
        let path = declared.trim_end_matches('/').to_string();
        // A folder on the way that is a symlink could lead out of the Protocol.
        let mut parent = dir.to_path_buf();
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            parent.push(part);
            if std::fs::symlink_metadata(&parent).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(crate::error::Error::OutputMissing {
                    path: path.clone(),
                    why: format!(
                        "the folder {} on its path is a symlink, which is not followed",
                        parent.strip_prefix(dir).unwrap_or(&parent).display()
                    ),
                });
            }
        }
        let full = dir.join(&path);
        let meta =
            std::fs::symlink_metadata(&full).map_err(|e| crate::error::Error::OutputMissing {
                path: path.clone(),
                why: if e.kind() == std::io::ErrorKind::NotFound {
                    "the run did not leave it".to_string()
                } else {
                    format!("it could not be read: {e}")
                },
            })?;
        if meta.is_file() {
            listed.push((path.clone(), "file".to_string(), vec![path]));
        } else if meta.is_dir() {
            let mut files = Vec::new();
            walk_output_dir(&full, &path, &mut files)?;
            if let Some(omitted) = skipped.omitted_inner.get(&key) {
                files.retain(|rel| {
                    !file_covered_by_skipped_inner(rel, &omitted.skipped)
                        || file_covered_by_skipped_inner(rel, &omitted.active)
                });
            }
            files.sort_by(|a: &String, b: &String| a.as_bytes().cmp(b.as_bytes()));
            listed.push((path, "directory".to_string(), files));
        } else {
            return Err(not_a_file(&path));
        }
    }
    Ok(listed)
}

fn not_a_file(path: &str) -> crate::error::Error {
    crate::error::Error::OutputMissing {
        path: path.to_string(),
        why: "it is not a regular file or a directory (a symlink is not followed)".to_string(),
    }
}

fn walk_output_dir(full: &Path, rel: &str, files: &mut Vec<String>) -> crate::error::Result<()> {
    let entries = std::fs::read_dir(full).map_err(|e| crate::error::Error::OutputMissing {
        path: rel.to_string(),
        why: format!("its folder could not be listed: {e}"),
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| crate::error::Error::OutputMissing {
            path: rel.to_string(),
            why: format!("its folder could not be listed: {e}"),
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(crate::error::Error::OutputMissing {
                path: format!("{rel}/{}", name.to_string_lossy()),
                why: "its name is not UTF-8".to_string(),
            });
        };
        let child_rel = format!("{rel}/{name}");
        let kind = entry
            .file_type()
            .map_err(|e| crate::error::Error::OutputMissing {
                path: child_rel.clone(),
                why: e.to_string(),
            })?;
        if kind.is_file() {
            files.push(child_rel);
        } else if kind.is_dir() {
            walk_output_dir(&entry.path(), &child_rel, files)?;
        } else {
            return Err(not_a_file(&child_rel));
        }
    }
    Ok(())
}

/// Each declared output with its files' sizes and SHA-256, read as the run left them,
/// recording any declared output in `skipped` (whose producers were all skipped by a
/// condition) with `not_made: true` and `files: []`, without reading or requiring the path
/// on disk. Fails as [`list_outputs_with_skipped`] does, and when a listed file cannot be
/// read.
pub(crate) fn record_outputs_with_skipped(
    dir: &Path,
    outputs: &[String],
    skipped: &SkippedOutputs,
) -> crate::error::Result<Vec<OutputEntry>> {
    let mut made_by_path: BTreeMap<String, (String, Vec<String>)> =
        list_outputs_with_skipped(dir, outputs, skipped)?
            .into_iter()
            .map(|(path, kind, rels)| (path, (kind, rels)))
            .collect();
    let mut recorded = Vec::with_capacity(outputs.len());
    for declared in outputs {
        let path = declared.trim_end_matches('/').to_string();
        let key = crate::manifest::normalize_declared_path(declared).to_lowercase();
        if let Some(kind) = skipped.whole.get(&key) {
            recorded.push(OutputEntry {
                path,
                kind: kind.clone(),
                files: Vec::new(),
                not_made: true,
            });
            continue;
        }
        let Some((kind, rels)) = made_by_path.remove(&path) else {
            continue;
        };
        let files = rels
            .into_iter()
            .map(|rel| {
                let full = dir.join(&rel);
                let unreadable = |e: std::io::Error| crate::error::Error::OutputMissing {
                    path: rel.clone(),
                    why: format!("it could not be read: {e}"),
                };
                let bytes = std::fs::symlink_metadata(&full).map_err(unreadable)?.len();
                let sha256 = crate::fetch_cache::hash_file(&full).map_err(unreadable)?;
                Ok(OutputFile {
                    path: rel.clone(),
                    bytes,
                    sha256,
                })
            })
            .collect::<crate::error::Result<Vec<_>>>()?;
        recorded.push(OutputEntry {
            path,
            kind,
            files,
            not_made: false,
        });
    }
    Ok(recorded)
}

/// Inner-asset omission rules for a declared directory output that is NOT wholly `not_made`.
#[derive(Debug, Default)]
pub(crate) struct OmittedInner {
    /// Inner assets inside the directory whose own creators were all condition-skipped.
    pub(crate) skipped: Vec<(String, AssetKind)>,
    /// Assets (a directory at or above the declared output, or inner files, directories, and
    /// patterns) created by steps that were NOT condition-skipped; any file covered by one of
    /// these is kept even when `skipped` also covers it.
    pub(crate) active: Vec<(String, AssetKind)>,
}

/// Declared `outputs:` skipped by a condition in this run.
#[derive(Debug, Default)]
pub(crate) struct SkippedOutputs {
    /// Whole declared outputs recorded with `not_made: true` and `files: []`, mapped from
    /// lower-cased normalised path to kind (`"file"` or `"directory"`).
    pub(crate) whole: BTreeMap<String, String>,
    /// For declared directory outputs that are NOT wholly `not_made`, inner assets to omit
    /// alongside active creator assets that must still be kept.
    pub(crate) omitted_inner: BTreeMap<String, OmittedInner>,
}

/// Compute which declared `outputs:` are wholly `not_made` and which inner files inside
/// populated directory outputs belong only to condition-skipped steps.
///
/// When skipped steps only create files or subpaths inside a declared directory output (never
/// the whole directory or a containing directory), disk is checked: the folder is marked
/// `not_made` only if it is absent or holds only files (and `.arcmeta` sidecars) accounted
/// for by those skipped steps. Otherwise the folder is hashed with any leftover files from
/// condition-skipped inner creators left out.
pub(crate) fn skipped_outputs_for_run(
    dir: &Path,
    manifest: &Manifest,
    graph: &AssetGraph,
    outcomes: &HashMap<String, StepOutcome>,
) -> SkippedOutputs {
    let mut skipped = SkippedOutputs::default();
    let in_order = manifest.in_run_order();
    for declared in &manifest.outputs {
        let norm = crate::manifest::normalize_declared_path(declared);
        let key = norm.to_lowercase();
        let prefix = format!("{key}/");
        let mut whole_creators: Vec<&str> = Vec::new();
        let mut all_creators: Vec<&str> = Vec::new();
        let mut whole_dir_creators: BTreeMap<(String, AssetKind), Vec<&str>> = BTreeMap::new();
        let mut inner_creators: BTreeMap<(String, AssetKind), Vec<&str>> = BTreeMap::new();
        let mut active_assets: Vec<(String, AssetKind)> = Vec::new();
        let declared_meta =
            std::fs::symlink_metadata(dir.join(declared.trim_end_matches('/'))).ok();
        let declared_is_dir =
            declared.ends_with('/') || declared_meta.as_ref().is_some_and(|m| m.is_dir());
        let declared_is_file =
            !declared.ends_with('/') && declared_meta.as_ref().is_some_and(|m| m.is_file());
        let mut dir_kind = declared_is_dir;
        for step in &in_order {
            let Some(sa) = graph.steps.get(&step.name) else {
                continue;
            };
            let step_active = !is_condition_skipped(outcomes, &step.name);
            let mut matched_whole = false;
            let mut matched_any = false;
            for created in &sa.creates {
                let prod_kind = sa
                    .declared_kind
                    .get(created)
                    .copied()
                    .unwrap_or_else(|| default_kind_for_declared_name(created));
                if !matches!(
                    prod_kind,
                    AssetKind::File | AssetKind::Directory | AssetKind::Pattern
                ) {
                    continue;
                }
                let prod_norm = crate::manifest::normalize_declared_path(created).to_lowercase();
                let pattern_is_inner = prod_kind == AssetKind::Pattern
                    && !declared_is_file
                    && (prod_norm.starts_with(&prefix)
                        || (declared_is_dir && pattern_can_match_under(&prod_norm, &key)));
                let is_whole = prod_norm == key
                    || (prod_kind == AssetKind::Directory
                        && key.starts_with(&format!("{prod_norm}/")))
                    || (prod_kind == AssetKind::Pattern
                        && !declared_is_dir
                        && !pattern_is_inner
                        && file_covered_by_asset(&key, &prod_norm, AssetKind::Pattern));
                let is_inner = !is_whole
                    && !declared_is_file
                    && (prod_norm.starts_with(&prefix)
                        || (prod_kind == AssetKind::Pattern
                            && pattern_can_match_under(&prod_norm, &key)));
                if is_whole || is_inner {
                    if step_active {
                        active_assets.push((prod_norm.clone(), prod_kind));
                    }
                    if is_whole {
                        matched_whole = true;
                        if prod_kind == AssetKind::Directory {
                            if prod_norm == key {
                                dir_kind = true;
                            }
                            whole_dir_creators
                                .entry((prod_norm, prod_kind))
                                .or_default()
                                .push(step.name.as_str());
                        }
                    } else {
                        dir_kind = true;
                        inner_creators
                            .entry((prod_norm, prod_kind))
                            .or_default()
                            .push(step.name.as_str());
                    }
                    matched_any = true;
                }
            }
            if matched_whole {
                whole_creators.push(step.name.as_str());
            }
            if matched_any {
                all_creators.push(step.name.as_str());
            }
        }
        let mut skipped_inner: Vec<(String, AssetKind)> = inner_creators
            .into_iter()
            .filter(|(_, steps)| {
                !steps.is_empty() && steps.iter().all(|c| is_condition_skipped(outcomes, c))
            })
            .map(|(asset, _)| asset)
            .collect();
        let all_skipped = !all_creators.is_empty()
            && all_creators
                .iter()
                .all(|c| is_condition_skipped(outcomes, c));
        if all_skipped && !whole_creators.is_empty() {
            skipped
                .whole
                .insert(key, if dir_kind { "directory" } else { "file" }.to_string());
            continue;
        }
        if !all_skipped {
            // When at least one creator is active alongside a condition-skipped whole-folder
            // creator (`Directory` at or above the declared output), treat the skipped folder
            // asset like a skipped `/**` glob: omit leftover files from the skipped folder
            // creator while `active_assets` keeps everything the active creator(s) cover.
            // (Any undeclared file in that shared folder is indistinguishable from a leftover
            // of the skipped folder maker and is omitted unless covered by an active creator.)
            for (asset, steps) in whole_dir_creators {
                if !steps.is_empty() && steps.iter().all(|c| is_condition_skipped(outcomes, c)) {
                    skipped_inner.push(asset);
                }
            }
        }
        if all_skipped {
            // Only inner paths inside this declared folder were created by skipped steps.
            // Mark the whole folder `not_made` only when it is absent or holds only files
            // (and their `.arcmeta` sidecars) accounted for by those skipped steps; if other
            // work populated the folder, hash the folder while omitting leftover skipped files.
            let path = declared.trim_end_matches('/');
            let mut parent = dir.to_path_buf();
            let parts: Vec<&str> = path.split('/').collect();
            let parent_has_symlink = parts[..parts.len().saturating_sub(1)].iter().any(|part| {
                parent.push(part);
                std::fs::symlink_metadata(&parent).is_ok_and(|m| m.file_type().is_symlink())
            });
            if !parent_has_symlink {
                let full = dir.join(path);
                match std::fs::symlink_metadata(&full) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        skipped.whole.insert(key, "directory".to_string());
                        continue;
                    }
                    Ok(meta) if meta.is_dir() => {
                        let mut files = Vec::new();
                        if walk_output_dir(&full, path, &mut files).is_ok()
                            && files
                                .iter()
                                .all(|rel| file_covered_by_skipped_inner(rel, &skipped_inner))
                        {
                            skipped.whole.insert(key, "directory".to_string());
                            continue;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !skipped_inner.is_empty() {
            skipped.omitted_inner.insert(
                key,
                OmittedInner {
                    skipped: skipped_inner,
                    active: active_assets,
                },
            );
        }
    }
    skipped
}

pub(crate) fn file_covered_by_skipped_inner(
    rel: &str,
    skipped_inner: &[(String, AssetKind)],
) -> bool {
    let rel_norm = crate::manifest::normalize_declared_path(rel).to_lowercase();
    let covered = |candidate: &str| {
        skipped_inner
            .iter()
            .any(|(asset, kind)| file_covered_by_asset(candidate, asset, *kind))
    };
    covered(&rel_norm) || rel_norm.strip_suffix(".arcmeta").is_some_and(covered)
}

fn file_covered_by_asset(rel_norm: &str, asset_norm: &str, kind: AssetKind) -> bool {
    match kind {
        AssetKind::File => rel_norm == asset_norm,
        AssetKind::Directory => {
            rel_norm == asset_norm || rel_norm.starts_with(&format!("{asset_norm}/"))
        }
        AssetKind::Pattern => {
            let pat_parts: Vec<&str> = asset_norm.split('/').collect();
            let path_parts: Vec<&str> = rel_norm.split('/').collect();
            crate::runner::pattern_matches(&pat_parts, &path_parts)
        }
        AssetKind::Table | AssetKind::Remote => false,
    }
}

/// Whether a glob pattern `pat_norm` can match files inside declared folder `dir_norm`
/// (for example `build/**/*.csv` matching files under `build/raw`).
pub(crate) fn pattern_can_match_under(pat_norm: &str, dir_norm: &str) -> bool {
    let pat_parts: Vec<&str> = pat_norm.split('/').collect();
    let dir_parts: Vec<&str> = dir_norm.split('/').collect();
    pattern_parts_can_match_under(&pat_parts, &dir_parts)
}

fn pattern_parts_can_match_under(pat: &[&str], dir: &[&str]) -> bool {
    match (pat.split_first(), dir.split_first()) {
        (Some(_), None) => true,
        (None, _) => false,
        (Some((&"**", rest)), Some((_, dir_below))) => {
            pattern_parts_can_match_under(rest, dir)
                || pattern_parts_can_match_under(pat, dir_below)
        }
        (Some((head, rest)), Some((dir_head, dir_below))) => {
            crate::runner::component_matches(head, dir_head)
                && pattern_parts_can_match_under(rest, dir_below)
        }
    }
}

/// Whether `step_name` was skipped in this run because a condition answered no (directly or
/// upstream).
pub(crate) fn is_condition_skipped(
    outcomes: &HashMap<String, StepOutcome>,
    step_name: &str,
) -> bool {
    outcomes.get(step_name).is_some_and(|o| {
        matches!(
            o.skip_reason,
            Some(crate::state::SkipReason::ConditionNo)
                | Some(crate::state::SkipReason::UpstreamSkipped)
        )
    })
}

/// The `.json` files in `runs_dir`, newest first by modified time (empty if the directory is
/// absent). A file whose modified time cannot be read sorts last.
pub fn contracts_by_age(runs_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(runs_dir) else {
        return Vec::new();
    };
    let mut found: Vec<(Option<std::time::SystemTime>, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("json"))
        .map(|entry| {
            (
                entry.metadata().and_then(|m| m.modified()).ok(),
                entry.path(),
            )
        })
        .collect();
    // Newest first; ties broken by name, later first, so the order is stable.
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, path)| path).collect()
}

/// The newest run log in `runs_dir` that reads as a contract and names the DuckDB it ran
/// on (`run.engine.duckdb_cli`). A record that is unreadable, such as a truncated file, or
/// names no engine, is skipped rather than an error, so a comparison is made against the
/// newest record that can answer it. `None` when there is none.
pub fn newest_contract_with_engine(runs_dir: &Path) -> Option<Contract> {
    contracts_by_age(runs_dir).into_iter().find_map(|path| {
        let text = std::fs::read_to_string(path).ok()?;
        let contract: Contract = serde_json::from_str(&text).ok()?;
        contract.run.engine.duckdb_cli.is_some().then_some(contract)
    })
}

/// Write the contract atomically to `<runs_dir>/<run_id>.json` (pretty-printed) after
/// scrubbing sensitive values held by `scrubber` from free-text and user-value fields only,
/// leaving enum-typed fields, identifiers, paths, hashes, and object keys intact so the
/// written record still deserialises as [`Contract`].
pub(crate) fn write_contract_scrubbed(
    runs_dir: &Path,
    run_id: &str,
    contract: &Contract,
    scrubber: &crate::secrets::SecretScrubber,
) -> std::io::Result<()> {
    let path = runs_dir.join(format!("{run_id}.json"));
    contract_json_scrubbed(contract, scrubber).and_then(|json| {
        debug_assert!(
            serde_json::from_str::<Contract>(&json).is_ok(),
            "written run contract must deserialise as Contract"
        );
        crate::edit::write_atomic(&path, json.as_bytes()).map_err(std::io::Error::other)
    })
}

/// The run contract as [`write_contract_scrubbed`] writes it.
pub(crate) fn contract_json_scrubbed(
    contract: &Contract,
    scrubber: &crate::secrets::SecretScrubber,
) -> std::io::Result<String> {
    let mut scrubbed = contract.clone();
    scrubber.scrub_contract(&mut scrubbed);
    serde_json::to_string_pretty(&scrubbed).map_err(std::io::Error::other)
}

/// What [`build_assets`] calls the files a list's step writes while it measures them.
/// They are recorded as kind `file`.
const LIST_FILES: &str = "list files";

/// When `step_name` last succeeded in `_arcform_state`, or `None` if it has never succeeded
/// or the database is not open.
fn last_made_at(conn: Option<&duckdb::Connection>, step_name: &str) -> Option<String> {
    let conn = conn?;
    conn.query_row(
        "SELECT CAST(last_run_at AS VARCHAR) FROM _arcform_state \
         WHERE step_name = ?1 AND status = 'success'",
        [step_name],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// Build the deduplicated asset list from the graph, measuring each asset where possible.
///
/// Each asset is measured net-new at run end: `file` assets are stat'd + hashed on disk
/// (reusing the `.arcmeta` sha256 when a fetch left one), relational assets get their
/// storage bytes + row count + a deterministic row hash. `dir` resolves the
/// relative file paths lineage lifted from the SQL (see [`crate::introspect`]).
fn build_assets(
    manifest: &Manifest,
    dir: &Path,
    graph: &AssetGraph,
    outcomes: &HashMap<String, StepOutcome>,
    conn: Option<&duckdb::Connection>,
) -> Vec<AssetEntry> {
    // Walk steps in declared order so producer selection is deterministic.
    // Normalise filesystem paths (`./build/out.csv` and `build/out.csv` share one entry)
    // while keeping tables distinct from same-named directories and explicitly path-shaped
    // files. When a step declares a bare `File` token matching a SQL table name (such as a
    // `command:` step's `produces: [orders]`), every `File` spelling of that name joins
    // the same entry so asset IDs stay unique and match `assets_match`.
    type AssetKey = (String, bool);
    let table_names: BTreeSet<&str> = manifest
        .in_run_order()
        .into_iter()
        .filter_map(|step| graph.steps.get(&step.name))
        .flat_map(|sa| {
            sa.declared_kind
                .iter()
                .filter(|(_, k)| **k == AssetKind::Table)
                .map(|(name, _)| name.as_str())
        })
        .collect();
    let bare_table_files: BTreeSet<&str> = manifest
        .in_run_order()
        .into_iter()
        .filter_map(|step| graph.steps.get(&step.name))
        .flat_map(|sa| sa.declared_kind.iter())
        .filter(|(raw, kind)| {
            **kind == AssetKind::File
                && table_names.contains(raw.as_str())
                && raw.as_str() == crate::manifest::normalize_declared_path(raw).to_lowercase()
        })
        .map(|(raw, _)| raw.as_str())
        .collect();
    let mut producers_by_asset: BTreeMap<AssetKey, Vec<String>> = BTreeMap::new();
    let mut creators_by_asset: BTreeMap<AssetKey, Vec<String>> = BTreeMap::new();
    let mut consumers: BTreeMap<AssetKey, Vec<String>> = BTreeMap::new();
    let mut universe: BTreeSet<AssetKey> = BTreeSet::new();
    let mut raw_for_step: BTreeMap<(&str, AssetKey), (String, AssetKind)> = BTreeMap::new();

    for step in manifest.in_run_order() {
        let Some(sa) = graph.steps.get(&step.name) else {
            continue;
        };
        let key_and_kind = |raw: &str| {
            let kind = sa
                .declared_kind
                .get(raw)
                .copied()
                .unwrap_or_else(|| default_kind_for_declared_name(raw));
            let key = match kind {
                AssetKind::File | AssetKind::Directory | AssetKind::Pattern => {
                    let norm = crate::manifest::normalize_declared_path(raw).to_lowercase();
                    let joins_table =
                        kind == AssetKind::File && bare_table_files.contains(norm.as_str());
                    (norm, !joins_table)
                }
                AssetKind::Table | AssetKind::Remote => (raw.to_string(), false),
            };
            (key, kind)
        };
        for produced in &sa.produces {
            let (key, kind) = key_and_kind(produced);
            universe.insert(key.clone());
            raw_for_step.insert((step.name.as_str(), key.clone()), (produced.clone(), kind));
            producers_by_asset
                .entry(key)
                .or_default()
                .push(step.name.clone());
        }
        for created in &sa.creates {
            let (key, _) = key_and_kind(created);
            creators_by_asset
                .entry(key)
                .or_default()
                .push(step.name.clone());
        }
        for read in &sa.reads {
            let (key, kind) = key_and_kind(read);
            universe.insert(key.clone());
            raw_for_step.insert((step.name.as_str(), key.clone()), (read.clone(), kind));
            let list = consumers.entry(key).or_default();
            if !list.contains(&step.name) {
                list.push(step.name.clone());
            }
        }
    }

    let tilde_steps: BTreeSet<&str> = manifest
        .leaves()
        .into_iter()
        .filter(|s| crate::runner::step_expands_tilde(s))
        .map(|s| s.name.as_str())
        .collect();
    let home = crate::runner::process_home_dir();

    universe
        .iter()
        .map(|key| {
            let name = &key.0;
            let (produced_by, from_earlier_run) = match producers_by_asset.get(key) {
                None => (None, None),
                Some(producers) => {
                    if let Some(active) = producers
                        .iter()
                        .find(|p| !is_condition_skipped(outcomes, p))
                    {
                        (Some(active.clone()), None)
                    } else {
                        // Every step touching this asset was skipped with condition_no or
                        // upstream_skipped. Only set `from_earlier_run` when at least one
                        // step creates the asset (and every creator was skipped); an asset
                        // that skipped steps only change (such as a hook-created table)
                        // was not skipped from creation.
                        let has_skipped_creator =
                            creators_by_asset.get(key).is_some_and(|creators| {
                                !creators.is_empty()
                                    && creators.iter().all(|c| is_condition_skipped(outcomes, c))
                            });
                        if has_skipped_creator {
                            let latest = creators_by_asset[key]
                                .iter()
                                .filter_map(|p| last_made_at(conn, p).map(|ts| (ts, p)))
                                .max_by(|a, b| a.0.cmp(&b.0));
                            match latest {
                                Some((ts, p)) => (Some(p.clone()), Some(ts)),
                                None => (producers.first().cloned(), None),
                            }
                        } else {
                            (producers.first().cloned(), None)
                        }
                    }
                }
            };
            let consumed_by = consumers.get(key).cloned().unwrap_or_default();
            let expand_tilde = produced_by
                .as_deref()
                .map(|step_name| tilde_steps.contains(step_name))
                .unwrap_or_else(|| {
                    consumed_by
                        .iter()
                        .any(|step_name| tilde_steps.contains(step_name.as_str()))
                });
            // The kind carried from wherever this asset was declared — the producing
            // step's own `declared_kind` when there is a producer (the step that
            // wrote it knows best what it wrote), else any step that reads it (an
            // external input still had its kind set at the point SQL introspection
            // or an operator's config declared it), else a name-based guess for the
            // one case nothing in the graph can answer (an asset referenced only via
            // `assets:` with no matching producer or reader — a manifest defect the
            // load-time warning already reports separately).
            let asset_kind = produced_by
                .as_deref()
                .and_then(|step_name| raw_for_step.get(&(step_name, key.clone())).map(|(_, k)| *k))
                .or_else(|| {
                    consumers.get(key).and_then(|readers| {
                        readers.iter().find_map(|step_name| {
                            raw_for_step
                                .get(&(step_name.as_str(), key.clone()))
                                .map(|(_, k)| *k)
                        })
                    })
                })
                .unwrap_or_else(|| default_kind_for_declared_name(name));
            let kind = match asset_kind {
                AssetKind::File | AssetKind::Directory | AssetKind::Remote => asset_kind.as_str(),
                // The files a list's step writes, one for each item: files, named by the
                // pattern over every item, with nothing to measure as one.
                AssetKind::Pattern
                    if produced_by
                        .as_deref()
                        .is_some_and(|step| manifest.in_a_list(step)) =>
                {
                    LIST_FILES
                }
                // A pattern is never one relation either, but nothing in this
                // report distinguishes it from a table with no producer today —
                // both are unmeasurable through the engine and land as "source".
                AssetKind::Pattern | AssetKind::Table => {
                    if produced_by.is_none() {
                        "source"
                    } else {
                        AssetKind::Table.as_str()
                    }
                }
            };
            // The name on disk, from the step that writes the asset, or one that reads it.
            let written = produced_by
                .iter()
                .chain(&consumed_by)
                .find_map(|step_name| {
                    let sa = graph.steps.get(step_name)?;
                    let raw = raw_for_step
                        .get(&(step_name.as_str(), key.clone()))
                        .map_or(name.as_str(), |(r, _)| r.as_str());
                    Some(sa.as_written(raw))
                })
                .unwrap_or(name.as_str());
            // Measure the asset net-new. Files and directories are measured on disk;
            // relational assets (table/source) are measured through the engine.
            let (path, bytes, row_count, content_hash) = match kind {
                // A URL is not read from disk or the engine: no path, bytes or hash.
                "remote" => (None, None, None, None),
                LIST_FILES => (Some(name.clone()), None, None, None),
                "file" => {
                    let (bytes, content_hash) = crate::runner::resolve_local_asset_path(
                        dir,
                        written,
                        home.as_deref(),
                        expand_tilde,
                    )
                    .map_or((None, None), |full| measure_file(&full));
                    (Some(name.clone()), bytes, None, content_hash)
                }
                "directory" => {
                    let (bytes, content_hash) = crate::runner::resolve_local_asset_path(
                        dir,
                        written,
                        home.as_deref(),
                        expand_tilde,
                    )
                    .map_or((None, None), |full| measure_directory(&full));
                    (Some(name.clone()), bytes, None, content_hash)
                }
                _ => {
                    let (bytes, content_hash) =
                        conn.map(|c| measure_table(c, name)).unwrap_or((None, None));
                    let row_count = conn.and_then(|c| table_row_count(c, name));
                    (None, bytes, row_count, content_hash)
                }
            };
            let kind = if kind == LIST_FILES { "file" } else { kind };
            AssetEntry {
                id: format!("{kind}:{name}"),
                kind: kind.to_string(),
                name: name.clone(),
                path,
                bytes,
                row_count,
                content_hash,
                produced_by,
                consumed_by,
                from_earlier_run,
            }
        })
        .collect()
}

/// On-disk measure for a `file` asset: byte length + content hash. The hash **reuses the
/// fetch sidecar's sha256** (`<file>.arcmeta`, see [`crate::ingress_meta`]) when present, so
/// a fetched artifact is never re-hashed under a second scheme; otherwise the file's bytes
/// are hashed directly. Both are sha256 hex — the single representation shared with tables.
/// Best-effort: an absent/unreadable file yields `(None, None)`.
fn measure_file(full: &Path) -> (Option<u64>, Option<String>) {
    let bytes = std::fs::metadata(full).ok().map(|m| m.len());
    let content_hash = crate::ingress_meta::read(full)
        .map(|m| m.sha256)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read(full)
                .ok()
                .map(|b| crate::state::content_hash(&b))
        });
    (bytes, content_hash)
}

/// On-disk measure for a `directory` asset: total byte length of every regular file
/// in the tree, plus [`crate::state::hash_directory_contents`] — the same hash
/// `produced_artifact_hash` uses for staleness, so a report and a staleness
/// decision can never quietly disagree about what a directory asset's content
/// identity is. No `.arcmeta` sidecar reuse here (unlike `measure_file`): a sidecar
/// is written per-file by the fetch operators, and a directory asset is a tree of
/// files, not one fetched artifact.
fn measure_directory(full: &Path) -> (Option<u64>, Option<String>) {
    let bytes = walk_file_sizes(full);
    let content_hash = crate::state::hash_directory_contents(full);
    (bytes, content_hash)
}

/// Sum of every regular file's byte length under `dir`, recursively. `None` when
/// the directory cannot be read at all (missing, permission-denied) — mirrors
/// `hash_directory_contents`'s own unreadable signal, so `bytes` and `content_hash`
/// go missing together rather than one reporting a stale partial answer.
fn walk_file_sizes(dir: &Path) -> Option<u64> {
    let mut total: u64 = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let read_dir = std::fs::read_dir(&current).ok()?;
        for entry in read_dir {
            let entry = entry.ok()?;
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                total += entry.metadata().ok()?.len();
            }
        }
    }
    Some(total)
}

/// SQL for a table's bytes as DuckDB stores them: the distinct storage blocks the table's
/// columns occupy (`block_id` and `additional_block_ids` from `pragma_storage_info`, each
/// `>= 0`; a constant segment has no block) times the database's `block_size`. Coarse, since
/// two tables sharing a block both count it, but stable and DuckDB's own account.
/// `duckdb_tables().estimated_size` is not used: it is a row estimate, not bytes.
/// `ident` is the table's name already quoted as an identifier; `pragma_storage_info`
/// refuses a view, so the query fails for one.
pub(crate) fn table_bytes_sql(ident: &str) -> String {
    let literal = ident.replace('\'', "''");
    format!(
        "(SELECT count(DISTINCT b) FROM (\n    \
         SELECT block_id AS b FROM pragma_storage_info('{literal}')\n    \
         UNION ALL SELECT unnest(additional_block_ids) FROM pragma_storage_info('{literal}')\n  \
         ) WHERE b >= 0)\n  \
         * (SELECT block_size FROM pragma_database_size() WHERE database_name = current_database())"
    )
}

/// `name` quoted as a SQL identifier, so a table called `order` reads as a table.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Engine-side measure for a relational asset: its storage bytes ([`table_bytes_sql`]) + a
/// deterministic content hash. The hash is `sha256` over the relation's rows rendered as
/// text and **ordered**, so it is independent of physical row order and shares the sha256-hex
/// representation used for files. Best-effort: a non-identifier name or any query failure
/// (missing/unqueryable relation, or a view, which has no storage) degrades to `None`, exactly
/// like [`table_row_count`].
fn measure_table(conn: &duckdb::Connection, name: &str) -> (Option<u64>, Option<String>) {
    if !is_simple_ident(name) {
        return (None, None);
    }
    let ident = quote_ident(name);
    let bytes = conn
        .query_row(&format!("SELECT {}", table_bytes_sql(&ident)), [], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .ok()
        .flatten()
        .filter(|n| *n >= 0)
        .map(|n| n as u64);
    // `CAST(<rel> AS VARCHAR)` renders each row as a struct literal; string_agg with an
    // ORDER BY makes the digest order-independent. sha256() returns lowercase hex.
    let hash_sql = format!(
        "SELECT sha256(coalesce(string_agg(r, '\n' ORDER BY r), '')) \
         FROM (SELECT CAST({ident} AS VARCHAR) AS r FROM {ident})"
    );
    let content_hash = conn
        .query_row(&hash_sql, [], |r| r.get::<_, String>(0))
        .ok();
    (bytes, content_hash)
}

/// Build a single step entry.
fn build_step(
    step: &Step,
    dir: &Path,
    graph: &AssetGraph,
    manifest: &Manifest,
    outcomes: &HashMap<String, StepOutcome>,
) -> StepEntry {
    let kind = if step.is_block() {
        StepKind::Block
    } else if step.wait.is_some() {
        StepKind::Wait
    } else if step.sql.is_some() {
        StepKind::Sql
    } else if step.is_check() {
        StepKind::Check
    } else if step.is_measure() {
        StepKind::Measure
    } else if step.op.is_some() {
        StepKind::Op
    } else {
        StepKind::Command
    };

    // op_ref: split the `name@constraint` reference and resolve the catalog version.
    let op_ref = step.op.as_ref().map(|reference| {
        let (name, constraint) = match reference.split_once('@') {
            Some((n, c)) => (n.trim().to_string(), Some(c.trim().to_string())),
            None => (reference.trim().to_string(), None),
        };
        let version_resolved = crate::operator::resolve(reference)
            .map(|op| op.version().to_string())
            .unwrap_or_default();
        OpRef {
            name,
            constraint,
            version_resolved,
        }
    });

    // resolved_with: the op's typed config, secret-looking values redacted.
    let resolved_with = if step.op.is_some() {
        match &step.with {
            Some(with) if !with.is_null() => serde_json::to_value(with).ok().map(|mut json| {
                redact_json(&mut json);
                json
            }),
            _ => None,
        }
    } else {
        None
    };

    // sql: keep the model text + hash + per-statement lineage.
    let sql = step.sql_file().map(|model_path| {
        let full = dir.join(model_path);
        let (sql_text, sql_hash, statements) = match std::fs::read(&full) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).to_string();
                let hash = crate::state::content_hash(&bytes);
                // Read as the step ran, as the asset graph reads it: a query on a connection
                // in that connection's dialect, any other in DuckDB's.
                let step_sql = crate::asset::read_step_sql(
                    manifest,
                    step,
                    &text,
                    None,
                    &crate::connection::connection_catalog(manifest),
                )
                .unwrap_or_else(|_| {
                    crate::introspect::read_sql_for_engine(&text, &manifest.engine)
                });
                let read_by = step_sql.read_by;
                let ranges = step_sql.byte_ranges;
                // Each statement's source byte range comes with its reading: from DuckDB's
                // tokens when DuckDB read the step, else from the lexical cut, dropped when
                // that cut counts the statements differently.
                let statements = step_sql
                    .statements
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| StatementInfo {
                        produces: a.outputs.into_iter().collect(),
                        reads: a.inputs.into_iter().collect(),
                        byte_range: ranges.get(i).copied().flatten().map(|(s, e)| [s, e]),
                        read_by: read_by.get(i).map(|r| r.as_str().to_string()),
                    })
                    .collect();
                (text, hash, statements)
            }
            Err(_) => (String::new(), String::new(), Vec::new()),
        };
        SqlInfo {
            model_path: model_path.to_string(),
            sql_text,
            sql_hash,
            statements,
        }
    });

    let outcome = outcomes.get(&step.name).cloned().unwrap_or(StepOutcome {
        state: "skipped".to_string(),
        attempts: 0,
        skip_reason: None,
        error: None,
        start_sec: None,
        duration_sec: None,
        report: None,
        check: None,
        measure: None,
        packs: Vec::new(),
        child_run: None,
        block_info: None,
        notes: Vec::new(),
    });

    // Effective retry policy: a step override wins, else the manifest default.
    // The Protocol's default `retry:` does not reach blocks.
    let effective_retry = if step.is_block() {
        step.retry.as_ref()
    } else {
        step.retry
            .as_ref()
            .or_else(|| manifest.defaults.as_ref().and_then(|d| d.retry.as_ref()))
    };
    let retry = effective_retry.map(|r| RetryInfo {
        max_attempts: r.max_attempts,
        backoff_sec: r.backoff_sec,
    });

    // ingress_meta: best-effort — a produced artifact with a sibling `.arcmeta`.
    let ingress_meta = graph.steps.get(&step.name).and_then(|sa| {
        sa.produces
            .iter()
            .find_map(|produced| crate::ingress_meta::read(&dir.join(sa.as_written(produced))))
            // When the source was asked is for arc's own preconditions, not the record.
            .map(|meta| FetchMeta {
                asked_unix: None,
                ..meta
            })
    });

    let block_info = outcome.block_info.or_else(|| {
        if step.is_block() {
            step.only_if.as_ref().map(|sql_text| BlockInfo {
                condition: Some(ConditionInfo {
                    sql_text: sql_text.clone(),
                    answer: None,
                }),
                ..BlockInfo::default()
            })
        } else {
            None
        }
    });

    StepEntry {
        name: step.name.clone(),
        kind,
        op_ref,
        resolved_with,
        sql,
        status: StatusInfo {
            state: outcome.state,
            skip_reason: outcome.skip_reason,
            error: outcome.error,
        },
        attempts: outcome.attempts,
        start_sec: outcome.start_sec,
        duration_sec: outcome.duration_sec,
        retry,
        timeout_sec: step.timeout_sec,
        io: IoInfo::default(),
        ingress_meta,
        report: outcome.report,
        narrative: Narrative::of_step(step),
        check: outcome.check,
        measure: outcome.measure,
        packs: outcome.packs,
        child_run: outcome.child_run,
        connection: crate::connection::resolved_step_connection(manifest, step)
            .map(|(name, _)| name.to_string()),
        block: manifest.block_of(&step.name).map(|b| b.name.clone()),
        block_info,
        notes: outcome.notes,
    }
}

/// Resolve each declared parameter's value and its source, mirroring the runner's
/// precedence (CLI > dotenv > default). Secret-looking values are redacted.
pub fn param_entries(
    manifest_params: &IndexMap<String, Param>,
    dotenv_vars: &HashMap<String, String>,
    cli_params: &[(String, String)],
) -> Vec<ParamEntry> {
    let cli: HashMap<&str, &str> = cli_params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let mut out = Vec::new();
    for (name, param) in manifest_params {
        let (value, source) = if let Some(v) = cli.get(name.as_str()) {
            (v.to_string(), "cli")
        } else if let Some(v) = &param.target_value {
            (v.clone(), "target")
        } else if let Some(v) = dotenv_vars.get(name) {
            (v.clone(), "env")
        } else if let Some(default) = &param.default {
            (default.clone(), "default")
        } else {
            // Missing required param — resolve_params already errored before this
            // point; skip defensively.
            continue;
        };
        let value = if is_secret_key(name) {
            REDACTED.to_string()
        } else {
            value
        };
        out.push(ParamEntry {
            key: name.clone(),
            value,
            source: source.to_string(),
        });
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Terminal DAG render
// ─────────────────────────────────────────────────────────────────────────────

/// A readable, dependency-free text DAG derived from the contract: assets as nodes
/// (kind + measured row count), with producer and consumer edges.
pub fn render_dag(contract: &Contract) -> String {
    let mut out = String::new();
    let n = contract.assets.len();
    out.push_str(&format!(
        "\nAsset graph ({n} node{}):\n",
        if n == 1 { "" } else { "s" }
    ));

    if contract.assets.is_empty() {
        out.push_str("  (no tracked assets)\n");
        return out;
    }

    for asset in &contract.assets {
        let rows = match asset.row_count {
            Some(count) => format!(", {count} row{}", if count == 1 { "" } else { "s" }),
            None => String::new(),
        };
        out.push_str(&format!("  {} [{}{}]\n", asset.name, asset.kind, rows));
        match &asset.produced_by {
            Some(producer) => out.push_str(&format!("      produced by  {producer}\n")),
            None => out.push_str("      produced by  (external source)\n"),
        }
        if !asset.consumed_by.is_empty() {
            out.push_str(&format!(
                "      feeds        {}\n",
                asset.consumed_by.join(", ")
            ));
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) const REDACTED: &str = "***REDACTED***";

/// What the published copy of a run log writes in place of a dotenv parameter's value.
pub(crate) const PUBLISHED_REDACTED: &str = "[redacted]";

/// Whether `value` is one of the markers a record writes in place of a parameter's value:
/// a secret-looking key's in the local record, or a dotenv value's in the published copy.
pub(crate) fn is_redaction_marker(value: &str) -> bool {
    value == REDACTED || value == PUBLISHED_REDACTED
}

/// Whether a config/param key name looks like it holds a secret.
pub(crate) fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "secret",
        "token",
        "password",
        "passwd",
        "credential",
        "api_key",
        "apikey",
        "access_key",
        "auth",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

/// Recursively replace secret-looking object values with a redaction marker.
fn redact_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if is_secret_key(key) {
                    *val = serde_json::Value::String(REDACTED.to_string());
                } else {
                    redact_json(val);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_json),
        _ => {}
    }
}

/// Whether `name` is a bare SQL identifier safe to interpolate into a count query.
pub(crate) fn is_simple_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Count rows in a relational asset. Returns `None` for non-identifier names or when
/// the relation doesn't exist / isn't countable — the guard that keeps a missing
/// table from erroring the run.
fn table_row_count(conn: &duckdb::Connection, name: &str) -> Option<i64> {
    if !is_simple_ident(name) {
        return None;
    }
    let sql = format!("SELECT count(*) FROM {}", quote_ident(name));
    conn.query_row(&sql, [], |r| r.get::<_, i64>(0)).ok()
}

/// SHA-256 of the manifest bytes (`arcform.yaml`), pinning the exact manifest run.
fn manifest_sha256(dir: &Path) -> Option<String> {
    std::fs::read(dir.join("arcform.yaml"))
        .ok()
        .map(|bytes| crate::state::content_hash(&bytes))
}

/// The commit `dir` is checked out at and whether its tree is dirty, or `None` when `dir` is not
/// in a git checkout, git is missing, or the checkout has no commit yet.
pub(crate) fn git_info(dir: &Path) -> Option<GitInfo> {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let commit = git(&["rev-parse", "--verify", "HEAD"])?;
    // A tree whose state cannot be read is not shown as clean.
    let dirty = git(&["status", "--porcelain", "--", ".", ":(exclude)build"])
        .is_none_or(|status| !status.is_empty());
    Some(GitInfo { commit, dirty })
}

/// Current UTC time as an ISO-8601 second-resolution string (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn now_iso() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86400;
    let tod = secs % 86400;
    let (hours, minutes, seconds) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let (year, month, day) = days_to_date(days);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

/// Convert days since the Unix epoch to (year, month, day). Howard Hinnant's
/// public-domain civil-from-days algorithm (matches the run-id timestamp logic).
fn days_to_date(days: u64) -> (u64, u64, u64) {
    let z = days + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_asset_measures_its_storage_bytes_not_its_row_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.duckdb");
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE big AS SELECT n, n * 2 AS m FROM range(1000000) r(n);\
                 CREATE TABLE \"order\" AS SELECT * FROM range(2) r(n);\
                 CREATE VIEW v AS SELECT 1 AS n; CHECKPOINT;",
            )
            .unwrap();
        }
        let conn = crate::scratch_duckdb::open(&db).unwrap();
        let block_size: i64 = conn
            .query_row(
                "SELECT block_size FROM pragma_database_size() \
                 WHERE database_name = current_database()",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // Block 0 is a block like any other: the first table written takes it.
        let first_block: i64 = conn
            .query_row(
                "SELECT min(block_id) FROM pragma_storage_info('big') WHERE block_id >= 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(first_block, 0);
        let positive_blocks: i64 = conn
            .query_row(
                "SELECT count(DISTINCT b) FROM (SELECT block_id AS b FROM pragma_storage_info('big') \
                 UNION ALL SELECT unnest(additional_block_ids) FROM pragma_storage_info('big')) \
                 WHERE b > 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (bytes, _) = measure_table(&conn, "big");
        let bytes = bytes.expect("a table is measured");
        assert_eq!(bytes, ((positive_blocks + 1) * block_size) as u64);
        // DuckDB's `estimated_size` for this table is 1000000, its row count.
        assert_ne!(bytes, 1_000_000);
        assert!(bytes > 0 && bytes % block_size as u64 == 0, "{bytes}");
        // The run log and the step's built-in measure give one figure.
        let measured = crate::check::measure_tables(&db, &["big".to_string()]);
        assert_eq!(measured["table:big.bytes"], Some(bytes as f64));
        let (bytes, hash) = measure_table(&conn, "order");
        assert!(bytes.is_some_and(|b| b > 0));
        assert!(hash.is_some(), "a keyword-named table is hashed");
        assert_eq!(table_row_count(&conn, "order"), Some(2));
        // Quoting the name leaves the content hash as it was for an ordinary name.
        let bare: String = conn
            .query_row(
                "SELECT sha256(coalesce(string_agg(r, '\n' ORDER BY r), '')) \
                 FROM (SELECT CAST(big AS VARCHAR) AS r FROM big)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(measure_table(&conn, "big").1, Some(bare));
        assert_eq!(measure_table(&conn, "v").0, None, "a view has no storage");
        assert_eq!(measure_table(&conn, "gone").0, None);
    }

    #[test]
    fn newest_contract_with_engine_skips_a_truncated_record_and_one_without_duckdb_cli() {
        let dir = tempfile::tempdir().unwrap();
        let record = |cli: serde_json::Value| {
            serde_json::json!({
                "contract_version": "b4/1",
                "run": {"run_id": "r", "attempt_id": "r",
                    "protocol": {"name": "t", "manifest_sha256": null, "dir": "."},
                    "engine": {"arc": "0", "duckdb": null, "duckdb_cli": cli,
                               "platform": null, "extensions": null},
                    "params": [], "started_at": null, "finished_at": null, "outcome": "success"},
                "assets": [], "steps": []
            })
            .to_string()
        };
        assert!(newest_contract_with_engine(dir.path()).is_none());
        std::fs::write(dir.path().join("a.json"), record("v1.5.6".into())).unwrap();
        std::fs::write(dir.path().join("b.json"), record(serde_json::Value::Null)).unwrap();
        std::fs::write(dir.path().join("c.json"), "{\"run\": {").unwrap();
        for (name, secs) in [("a.json", 1_000), ("b.json", 2_000), ("c.json", 3_000)] {
            std::fs::File::options()
                .write(true)
                .open(dir.path().join(name))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
        }
        let found = newest_contract_with_engine(dir.path()).unwrap();
        assert_eq!(found.run.engine.duckdb_cli.as_deref(), Some("v1.5.6"));
    }

    // `build_assets` classifies by `declared_kind` (carried from the SQL/operator
    // declaration), never by inspecting the name's shape — a File-kind produces
    // entry with no recognized extension, a Directory-kind entry with no operator
    // ever consulting its extension, a Table with a producer, and a Table with no
    // producer (an external "source") each land correctly. This replaced
    // `looks_like_file`'s standalone string tests once that function was removed —
    // the classification now only exists as part of the graph it is carried
    // through, so it is tested the same way.
    #[test]
    fn build_assets_classifies_by_declared_kind_not_by_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        std::fs::write(
            dir.path().join("models/load.sql"),
            "CREATE TABLE registry AS SELECT 1;",
        )
        .unwrap();

        let yaml = "name: test
steps:
  - name: load
    sql: models/load.sql
  - name: export
    op: parquet_export
    with:
      input: customers
      dest: build/out.avro
  - name: extract
    op: archive_extract
    with:
      archive: build/in.zip
      pattern: '\\.tsv$'
      dest: build/out
";
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let assets = build_assets(&manifest, dir.path(), &graph, &HashMap::new(), None);
        let by_name: BTreeMap<&str, &AssetEntry> =
            assets.iter().map(|a| (a.name.as_str(), a)).collect();

        // A Table this manifest produces.
        assert_eq!(by_name["registry"].kind, "table");
        assert_eq!(by_name["registry"].produced_by.as_deref(), Some("load"));
        // A Table nothing in this manifest produces — an external source.
        assert_eq!(by_name["customers"].kind, "source");
        assert!(by_name["customers"].produced_by.is_none());
        // A File produced under an extension no allowlist would recognize —
        // `parquet_export`'s `dest:` carries File from its own typed config, not
        // from `.avro` being on a list.
        assert_eq!(by_name["build/out.avro"].kind, "file");
        // A File read with no producer in this graph at all.
        assert_eq!(by_name["build/in.zip"].kind, "file");
        // A Directory — `archive_extract`'s pattern-only `dest:` — never mistaken
        // for a file because it happens to have no extension or because nothing
        // stats the filesystem to check.
        assert_eq!(by_name["build/out"].kind, "directory");
    }

    #[test]
    fn build_assets_normalises_paths_and_separates_tables_from_directories() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("models")).unwrap();
        std::fs::write(
            p.join("models/make_sales.sql"),
            "CREATE OR REPLACE TABLE sales AS SELECT 'east' AS region, 1 AS amt;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/write_a.sql"),
            "COPY (SELECT 1 AS n) TO './build/out.csv' (HEADER);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/write_b.sql"),
            "COPY (SELECT 2 AS n) TO 'build/out.csv' (HEADER);\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_out.sql"),
            "CREATE OR REPLACE TABLE summary AS SELECT * FROM read_csv('build/out.csv');\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/read_orders.sql"),
            "CREATE OR REPLACE TABLE order_count AS SELECT count(*) AS n FROM orders;\n",
        )
        .unwrap();
        std::fs::write(
            p.join("models/make_items.sql"),
            "CREATE OR REPLACE TABLE items AS SELECT 1 AS id;\n",
        )
        .unwrap();

        let manifest = Manifest::from_yaml_str(
            "name: norm_assets\nengine: duckdb\nsteps:\n  - name: make_sales\n    sql: models/make_sales.sql\n  - name: export_sales\n    op: archive_extract\n    with:\n      archive: build/in.zip\n      pattern: '\\.csv$'\n      dest: sales\n  - name: a_block\n    only_if: \"SELECT true\"\n    steps:\n      - name: write_a\n        sql: models/write_a.sql\n  - name: b_block\n    only_if: \"SELECT false\"\n    steps:\n      - name: write_b\n        sql: models/write_b.sql\n  - name: read_out\n    sql: models/read_out.sql\n  - name: seed_orders\n    command: true\n    produces: [orders]\n  - name: read_orders\n    sql: models/read_orders.sql\n  - name: read_orders_file\n    command: true\n    depends_on: [./orders]\n  - name: make_items\n    sql: models/make_items.sql\n  - name: read_items_file\n    command: true\n    depends_on: [./items]\n  - name: dup_paths\n    command: true\n    produces: [./build/dup.csv, build/dup.csv]\n    depends_on: [./build/in.csv, build/in.csv]\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, p);
        let mut outcomes = HashMap::new();
        outcomes.insert(
            "write_b".to_string(),
            StepOutcome {
                state: "skipped".to_string(),
                attempts: 0,
                skip_reason: Some(crate::state::SkipReason::ConditionNo),
                error: None,
                start_sec: None,
                duration_sec: None,
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: None,
                block_info: None,
                notes: Vec::new(),
            },
        );
        let assets = build_assets(&manifest, p, &graph, &outcomes, None);

        // Every run-log asset entry must carry a unique id.
        let unique_ids: BTreeSet<&str> = assets.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(unique_ids.len(), assets.len(), "{assets:?}");

        // Table `sales` and bare-named directory `sales` stay two distinct entries.
        let sales_entries: Vec<&AssetEntry> = assets.iter().filter(|a| a.name == "sales").collect();
        assert_eq!(sales_entries.len(), 2, "{sales_entries:?}");
        assert!(
            sales_entries
                .iter()
                .any(|a| a.kind == "table" && a.produced_by.as_deref() == Some("make_sales"))
        );
        assert!(
            sales_entries
                .iter()
                .any(|a| a.kind == "directory" && a.produced_by.as_deref() == Some("export_sales"))
        );

        // Table `items` and explicitly path-shaped `./items` (with no bare File token) stay
        // two distinct entries with distinct ids (`table:items` vs `file:items`).
        let item_entries: Vec<&AssetEntry> = assets.iter().filter(|a| a.name == "items").collect();
        assert_eq!(item_entries.len(), 2, "{item_entries:?}");
        assert!(
            item_entries
                .iter()
                .any(|a| a.kind == "table" && a.produced_by.as_deref() == Some("make_items"))
        );
        assert!(item_entries.iter().any(|a| {
            a.kind == "file" && a.produced_by.is_none() && a.consumed_by == vec!["read_items_file"]
        }));

        // Opposite blocks with `./build/out.csv` and `build/out.csv` merge into one entry
        // crediting the active producer with no `from_earlier_run`.
        let out_entries: Vec<&AssetEntry> = assets
            .iter()
            .filter(|a| a.name == "build/out.csv")
            .collect();
        assert_eq!(out_entries.len(), 1, "{out_entries:?}");
        assert_eq!(out_entries[0].produced_by.as_deref(), Some("write_a"));
        assert_eq!(out_entries[0].consumed_by, vec!["read_out"]);
        assert!(out_entries[0].from_earlier_run.is_none());

        // Bare `produces: [orders]` joins with SQL table `orders` and `./orders` into one
        // entry with unique id `file:orders` and full producer/consumer lineage.
        let order_entries: Vec<&AssetEntry> =
            assets.iter().filter(|a| a.name == "orders").collect();
        assert_eq!(order_entries.len(), 1, "{order_entries:?}");
        assert_eq!(order_entries[0].id, "file:orders");
        assert_eq!(order_entries[0].produced_by.as_deref(), Some("seed_orders"));
        assert_eq!(
            order_entries[0].consumed_by,
            vec!["read_orders", "read_orders_file"]
        );

        // Duplicate spellings on one step deduplicate in consumers and producers.
        let in_entry = assets.iter().find(|a| a.name == "build/in.csv").unwrap();
        assert_eq!(in_entry.consumed_by, vec!["dup_paths"]);
        let dup_entry = assets.iter().find(|a| a.name == "build/dup.csv").unwrap();
        assert_eq!(dup_entry.produced_by.as_deref(), Some("dup_paths"));
    }

    /// The graph names an asset in lower case, and the file on disk has the name the step
    /// gives it. Only a disk that tells the two apart can show the difference.
    #[test]
    fn a_fetched_file_is_found_under_its_name_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: test\nsteps:\n  - name: get\n    op: http_fetch\n    with:\n      \
             url: https://example.org/a\n      out: build/Prices.CSV\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let out = dir.path().join("build/Prices.CSV");
        std::fs::create_dir(dir.path().join("build")).unwrap();
        std::fs::write(&out, "a,b").unwrap();
        let meta = FetchMeta {
            url: "https://example.org/a".to_string(),
            sha256: crate::state::content_hash(b"a,b"),
            ..Default::default()
        };
        crate::ingress_meta::write(&out, &meta).unwrap();

        let step = &manifest.top_level_steps()[0];
        let entry = build_step(step, dir.path(), &graph, &manifest, &HashMap::new());
        assert_eq!(entry.ingress_meta.map(|m| m.url), Some(meta.url));
        let assets = build_assets(&manifest, dir.path(), &graph, &HashMap::new(), None);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].bytes, Some(3));
        assert_eq!(assets[0].content_hash, Some(meta.sha256));
    }

    /// `steps[i].packs` is additive under `b5/1`: written only for a step that ran with a
    /// pack, absent otherwise, and read back as empty from a record written without it.
    #[test]
    fn step_packs_are_recorded_under_b5_1_and_omitted_when_empty() {
        assert_eq!(CONTRACT_VERSION, "b5/1");
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: test\nsteps:\n  - name: export\n    op: parquet_export\n    with:\n      \
             input: customers\n      dest: build/out.parquet\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let usage = PackUsage {
            pack_id: "addr".into(),
            revision: "2026-01".into(),
            pack_sha256: "a".repeat(64),
            policy: "rolling".into(),
        };
        let outcome = |packs: Vec<PackUsage>| StepOutcome {
            state: "success".into(),
            attempts: 1,
            skip_reason: None,
            error: None,
            start_sec: Some(0.0),
            duration_sec: Some(0.1),
            report: None,
            check: None,
            measure: None,
            packs,
            child_run: None,
            block_info: None,
            notes: Vec::new(),
        };

        let with = HashMap::from([("export".to_string(), outcome(vec![usage.clone()]))]);
        let entry = build_step(
            &manifest.top_level_steps()[0],
            dir.path(),
            &graph,
            &manifest,
            &with,
        );
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            json["packs"],
            serde_json::json!([{
                "pack_id": "addr",
                "revision": "2026-01",
                "pack_sha256": "a".repeat(64),
                "policy": "rolling",
            }])
        );

        let without = HashMap::from([("export".to_string(), outcome(Vec::new()))]);
        let entry = build_step(
            &manifest.top_level_steps()[0],
            dir.path(),
            &graph,
            &manifest,
            &without,
        );
        let mut json = serde_json::to_value(&entry).unwrap();
        assert!(json.get("packs").is_none(), "{json}");

        // A record written before the field reads back with no packs.
        json.as_object_mut().unwrap().remove("packs");
        let read: StepEntry = serde_json::from_value(json).unwrap();
        assert!(read.packs.is_empty());
    }

    /// The contract of a one-step manifest whose SQL file holds `sql`, read with DuckDB's
    /// recorded answers, as the step's statements.
    fn statements_of(sql: &str) -> Vec<StatementInfo> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        std::fs::write(dir.path().join("models/load.sql"), sql).unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let entry = crate::introspect::test_reading::with(
            crate::introspect::test_reading::recorded,
            || {
                build_step(
                    &manifest.top_level_steps()[0],
                    dir.path(),
                    &graph,
                    &manifest,
                    &HashMap::new(),
                )
            },
        );
        entry.sql.expect("a SQL step").statements
    }

    // A step's statements are read as the step runs, as the asset graph reads them: a query
    // on a connection in its dialect, its tables placed on the connection and its result
    // landing locally; a DuckDB step's reads of an attached connection kept whole.
    #[test]
    fn contract_statements_follow_the_steps_connection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("recent.sql"), "SELECT * FROM orders").unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: test\nconnections:\n  app_db:\n    type: postgres\n    host: db.internal\n\
             steps:\n  - name: recent_orders\n    sql: recent.sql\n    connection: app_db\n",
        )
        .unwrap();
        let entry = crate::introspect::test_reading::with(
            |_| panic!("a query on a connection must not be read by DuckDB"),
            || {
                let graph = AssetGraph::build(&manifest, dir.path());
                build_step(
                    &manifest.top_level_steps()[0],
                    dir.path(),
                    &graph,
                    &manifest,
                    &HashMap::new(),
                )
            },
        );
        let statements = entry.sql.expect("a SQL step").statements;
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].reads, ["app_db.orders"]);
        assert_eq!(statements[0].produces, ["recent_orders"]);
        assert_eq!(entry.connection.as_deref(), Some("app_db"));

        std::fs::write(
            dir.path().join("copy.sql"),
            "CREATE TABLE orders_copy AS SELECT * FROM app_db.public.orders;",
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: test\nengine: duckdb\nconnections:\n  app_db:\n    type: postgres\n    \
             host: db.internal\nsteps:\n  - name: copy\n    sql: copy.sql\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let entry = build_step(
            &manifest.top_level_steps()[0],
            dir.path(),
            &graph,
            &manifest,
            &HashMap::new(),
        );
        let statements = entry.sql.expect("a SQL step").statements;
        assert_eq!(statements[0].reads, ["app_db.public.orders"]);
        assert!(graph.steps["copy"].reads.contains("app_db.public.orders"));
        assert_eq!(entry.connection, None);
    }

    // A step of another engine is recorded as sqlparser-rs read it in that engine's dialect,
    // with each statement's range in the file as written; DuckDB is not asked.
    #[test]
    fn a_non_duckdb_manifests_statements_are_read_in_its_dialect_without_duckdb() {
        let sql = "CREATE TABLE paths AS\nSELECT data\n#>> '{a,b}' AS p FROM events;\n\
                   SELECT DISTINCT ON (p) p FROM paths;\n";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        std::fs::write(dir.path().join("models/load.sql"), sql).unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: test\nengine: PostgreSQL\nsteps:\n  - name: load\n    sql: models/load.sql\n",
        )
        .unwrap();
        let entry = crate::introspect::test_reading::with(
            |_| panic!("a step of another engine must not be read by DuckDB"),
            || {
                let graph = AssetGraph::build(&manifest, dir.path());
                build_step(
                    &manifest.top_level_steps()[0],
                    dir.path(),
                    &graph,
                    &manifest,
                    &HashMap::new(),
                )
            },
        );
        let statements = entry.sql.expect("a SQL step").statements;
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[0].produces, ["paths"]);
        assert_eq!(statements[0].reads, ["events"]);
        assert_eq!(statements[1].reads, ["paths"]);
        for statement in &statements {
            assert_eq!(statement.read_by.as_deref(), Some("sqlparser"));
        }
        let slices: Vec<Option<&str>> = statements
            .iter()
            .map(|s| s.byte_range.map(|[start, end]| &sql[start..end]))
            .collect();
        assert_eq!(
            slices,
            [
                Some("CREATE TABLE paths AS\nSELECT data\n#>> '{a,b}' AS p FROM events;"),
                Some("SELECT DISTINCT ON (p) p FROM paths;")
            ]
        );
    }

    #[test]
    fn a_semicolon_inside_a_dollar_quoted_string_does_not_drop_the_ranges() {
        let sql = "SELECT $$a;b$$; CREATE TABLE t AS SELECT 1;";
        let statements = statements_of(sql);
        let slices: Vec<Option<&str>> = statements
            .iter()
            .map(|s| s.byte_range.map(|[start, end]| &sql[start..end]))
            .collect();
        assert_eq!(
            slices,
            [Some("SELECT $$a;b$$;"), Some("CREATE TABLE t AS SELECT 1;")],
            "both statements keep a range, and it covers the statement's text"
        );
        assert!(
            statements
                .iter()
                .all(|s| s.read_by.as_deref() == Some("duckdb")),
            "DuckDB read both: {statements:?}"
        );
    }

    #[test]
    fn a_dot_command_before_a_statement_does_not_move_its_range() {
        let sql = ".mode list\n# a note\nSELECT 1;\n-- c\nCREATE TABLE t AS\n  SELECT 2\n";
        let ranges: Vec<_> = statements_of(sql).iter().map(|s| s.byte_range).collect();
        assert_eq!(
            ranges
                .iter()
                .map(|r| r.map(|[start, end]| &sql[start..end]))
                .collect::<Vec<_>>(),
            [Some("SELECT 1;"), Some("CREATE TABLE t AS\n  SELECT 2")],
            "the lexical cut would start the first range at the dot command"
        );
    }

    #[test]
    fn simple_ident_guard() {
        assert!(is_simple_ident("customers"));
        assert!(is_simple_ident("_tmp1"));
        assert!(!is_simple_ident("build/out.parquet"));
        assert!(!is_simple_ident("1abc"));
        assert!(!is_simple_ident("drop table x; --"));
    }

    #[test]
    fn redaction_hits_secret_keys_only() {
        let mut json = serde_json::json!({
            "url": "https://example.com",
            "api_token": "hunter2",
            "headers": { "Authorization": "Bearer abc" },
        });
        redact_json(&mut json);
        assert_eq!(json["url"], serde_json::json!("https://example.com"));
        assert_eq!(json["api_token"], serde_json::json!(REDACTED));
        assert_eq!(
            json["headers"]["Authorization"],
            serde_json::json!(REDACTED)
        );
    }

    #[test]
    fn measure_file_hashes_bytes_when_no_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("out.parquet");
        std::fs::write(&f, b"hello world").unwrap();
        let (bytes, hash) = measure_file(&f);
        assert_eq!(bytes, Some(11), "byte length measured on disk");
        // sha256("hello world") — the file-bytes hash when there is no .arcmeta sidecar.
        assert_eq!(
            hash.as_deref(),
            Some("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"),
        );
    }

    #[test]
    fn measure_file_reuses_arcmeta_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("edgar.parquet");
        std::fs::write(&f, b"the actual downloaded bytes").unwrap();
        // A fetch left a sidecar recording the remote content identity — reuse it
        // verbatim rather than re-hashing the file under a second scheme.
        let meta = FetchMeta {
            url: "https://openlake.meridian.online/sec/company_tickers_exchange.parquet"
                .to_string(),
            sha256: "feedface00000000000000000000000000000000000000000000000000000000".to_string(),
            ..Default::default()
        };
        crate::ingress_meta::write(&f, &meta).unwrap();
        let (bytes, hash) = measure_file(&f);
        assert!(bytes.is_some(), "byte length still measured on disk");
        assert_eq!(
            hash.as_deref(),
            Some(meta.sha256.as_str()),
            "sidecar sha256 reused"
        );
    }

    #[test]
    fn measure_file_absent_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let (bytes, hash) = measure_file(&dir.path().join("nope.parquet"));
        assert!(bytes.is_none() && hash.is_none());
    }

    #[test]
    fn now_iso_is_well_formed() {
        let ts = now_iso();
        // YYYY-MM-DDTHH:MM:SSZ
        assert_eq!(ts.len(), 20, "unexpected timestamp: {ts}");
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[10..11], "T");
    }

    #[test]
    fn param_entries_track_source_and_redact_secrets() {
        let mut params: IndexMap<String, Param> = IndexMap::new();
        params.insert(
            "date".to_string(),
            Param {
                default: Some("2026-01-01".to_string()),
                target_value: None,
            },
        );
        params.insert(
            "mode".to_string(),
            Param {
                default: Some("local".to_string()),
                target_value: None,
            },
        );
        params.insert(
            "api_token".to_string(),
            Param {
                default: Some("sekret".to_string()),
                target_value: None,
            },
        );

        let mut dotenv = HashMap::new();
        dotenv.insert("mode".to_string(), "dotenv-mode".to_string());

        let cli = vec![("date".to_string(), "2026-07-18".to_string())];

        let entries = param_entries(&params, &dotenv, &cli);
        let by_key: HashMap<&str, &ParamEntry> =
            entries.iter().map(|e| (e.key.as_str(), e)).collect();

        assert_eq!(by_key["date"].source, "cli");
        assert_eq!(by_key["date"].value, "2026-07-18");
        assert_eq!(by_key["mode"].source, "env");
        assert_eq!(by_key["mode"].value, "dotenv-mode");
        assert_eq!(by_key["api_token"].source, "default");
        assert_eq!(by_key["api_token"].value, REDACTED);
    }

    /// A run log as `arc run` wrote it before the record named the DuckDB the SQL steps ran
    /// on: written by the commit before that change, on a fake engine, with the Protocol's
    /// directory replaced.
    const RECORD_BEFORE_STEPS_ENGINE: &str = r#"{
  "contract_version": "b4/1",
  "run": {
    "run_id": "20261001-225417-11c7d1ec",
    "attempt_id": "20261001-225417-11c7d1ec",
    "protocol": {
      "name": "old",
      "manifest_sha256": "9b163d9bd65fce144ee2b33a1beecd27dddf5ef41b1ba67ad52897555c9bd20a",
      "dir": "/home/analyst/old"
    },
    "engine": {
      "arc": "0.1.0",
      "duckdb": "v1.5.4"
    },
    "params": [],
    "started_at": "2026-10-01T22:54:17Z",
    "finished_at": "2026-10-01T22:54:17Z",
    "outcome": "success"
  },
  "assets": [
    {
      "id": "table:a",
      "kind": "table",
      "name": "a",
      "path": null,
      "bytes": null,
      "row_count": null,
      "content_hash": null,
      "produced_by": "load",
      "consumed_by": []
    }
  ],
  "steps": [
    {
      "name": "load",
      "kind": "sql",
      "op_ref": null,
      "resolved_with": null,
      "sql": {
        "model_path": "models/load.sql",
        "sql_text": "INSTALL mlpack FROM community;\nCREATE TABLE a AS SELECT 1 AS x;\n",
        "sql_hash": "4e3de9a8f1cfc449abbbd0844c79f0d44590cc08f392ec0c2e2e2112549e9375",
        "statements": [
          {
            "produces": [],
            "reads": [],
            "byte_range": [
              0,
              30
            ]
          },
          {
            "produces": [
              "a"
            ],
            "reads": [],
            "byte_range": [
              31,
              63
            ]
          }
        ]
      },
      "status": {
        "state": "success",
        "skip_reason": null
      },
      "attempts": 1,
      "duration_sec": 0.040102817,
      "retry": null,
      "timeout_sec": null,
      "io": {
        "stdout_path": null,
        "stderr_path": null
      },
      "ingress_meta": null,
      "report": null,
      "narrative": {
        "label": null,
        "stage": null,
        "doc": null
      }
    }
  ]
}"#;

    #[test]
    fn a_record_written_before_the_steps_engine_fields_reads_with_each_absent() {
        let contract: Contract = serde_json::from_str(RECORD_BEFORE_STEPS_ENGINE)
            .expect("a record in the shape arc wrote before reads into Contract");
        assert_eq!(contract.contract_version, "b4/1");
        let engine = &contract.run.engine;
        assert_eq!(engine.duckdb.as_deref(), Some("v1.5.4"));
        assert_eq!(engine.duckdb_cli, None);
        assert_eq!(engine.platform, None);
        assert_eq!(engine.extensions, None);
        assert!(engine.skipped_installs.is_empty());
        assert!(engine.extensions_unreported.is_empty());
        assert_eq!(contract.run.protocol.possible_copies, Vec::new());
        assert_eq!(contract.run.protocol.git, None);
        assert_eq!(contract.run.protocol.reference, None);
        let written = serde_json::to_value(&contract).unwrap();
        assert!(
            written["run"]["protocol"].get("reference").is_none(),
            "a record with no address leaves the field out"
        );
    }

    #[test]
    fn a_protocol_ref_names_a_namespace_a_name_and_a_full_commit() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let longest = format!("gleif/{}", "a".repeat(100));
        for good in [
            "gleif/lei",
            "test/open-dataset-tools",
            "m_a_p/x.y",
            &longest,
        ] {
            let text = format!("{good}@{commit}");
            assert_eq!(published_protocol_ref(&text), Ok(text.clone()));
        }
        for bad in [
            "".to_string(),
            "gleif/lei".to_string(),
            "gleif/lei@main".to_string(),
            format!("gleif/lei@{}", &commit[..12]),
            format!("gleif/lei@{}", commit.to_uppercase()),
            format!("lei@{commit}"),
            format!("a/b/c@{commit}"),
            format!("../lei@{commit}"),
            format!("gleif/a..b@{commit}"),
            format!("gleif/@{commit}"),
            format!("gleif/.lei@{commit}"),
            format!("gleif/l ei@{commit}"),
            format!("gleif/{}@{commit}", "a".repeat(101)),
            format!("gleif/lei@{commit}0"),
            format!("gleif/lei@{}", "g".repeat(40)),
            format!("gleif/lei@{commit}\n"),
            format!("https://user:pw@forge/gleif/lei@{commit}"),
        ] {
            assert!(
                published_protocol_ref(&bad).is_err(),
                "{bad:?} was accepted"
            );
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[test]
    fn git_info_names_the_commit_and_whether_the_tree_is_dirty() {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path();
        assert_eq!(
            git_info(p),
            None,
            "outside a checkout there is nothing to record"
        );
        run_git(p, &["init", "-q"]);
        assert_eq!(
            git_info(p),
            None,
            "a checkout with no commit has no commit to name"
        );
        std::fs::write(p.join("arcform.yaml"), "name: t\n").unwrap();
        run_git(p, &["add", "."]);
        run_git(p, &["commit", "-q", "-m", "one"]);
        let clean = git_info(p).unwrap();
        assert_eq!(clean.commit.len(), 40);
        assert!(!clean.dirty);
        // The run's own output does not make the tree dirty.
        std::fs::create_dir_all(p.join("build")).unwrap();
        std::fs::write(p.join("build/out"), "x").unwrap();
        assert!(!git_info(p).unwrap().dirty);
        // A SQL file beside the manifest does.
        std::fs::write(p.join("step.sql"), "select 1").unwrap();
        let dirty = git_info(p).unwrap();
        assert_eq!(dirty.commit, clean.commit);
        assert!(dirty.dirty);
    }

    #[test]
    fn a_check_that_failed_to_run_counts_as_failed_whatever_its_severity() {
        let section = |severity: &str, success: bool, error: Option<&str>| CheckSection {
            name: "c".into(),
            risk: "r".into(),
            severity: severity.into(),
            success,
            rows_returned: 0,
            sample: Vec::new(),
            sample_columns: Vec::new(),
            error: error.map(String::from),
            item: None,
        };
        let checks = [
            section("error", true, None),
            section("warn", true, None),
            section("warn", false, None),
            section("error", false, None),
            section("warn", false, Some("no such table")),
        ];
        assert_eq!(
            ChecksSummary::count(checks.iter()),
            ChecksSummary {
                passed: 2,
                warned: 1,
                failed: 2,
                not_run: 0,
            }
        );
    }

    #[test]
    fn a_measure_section_keeps_its_order_and_writes_null() {
        let mut values = IndexMap::new();
        values.insert("m.z".to_string(), None);
        values.insert("m.a".to_string(), Some(0.5));
        values.insert("table:t.row_count".to_string(), Some(3.0));
        let text = serde_json::to_string(&MeasureSection { values }).unwrap();
        assert_eq!(
            text,
            r#"{"values":{"m.z":null,"m.a":0.5,"table:t.row_count":3.0}}"#
        );
        let back: MeasureSection = serde_json::from_str(&text).unwrap();
        assert_eq!(
            back.values.keys().collect::<Vec<_>>(),
            ["m.z", "m.a", "table:t.row_count"]
        );
    }

    #[test]
    fn a_b4_record_reads_with_no_checks() {
        let contract: Contract = serde_json::from_str(RECORD_BEFORE_STEPS_ENGINE)
            .expect("a b4/1 record reads into Contract");
        assert_eq!(contract.contract_version, "b4/1");
        assert_eq!(contract.run.checks, ChecksSummary::default());
        assert!(contract.steps.iter().all(|s| s.check.is_none()));
        assert!(contract.steps.iter().all(|s| s.measure.is_none()));
    }

    // With a target, the newest run on it is loaded, and a run id of a run on another
    // target, or on none, is refused; without one, the newest run of any target.
    #[test]
    fn a_target_picks_the_newest_run_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let runs = runs_dir(dir.path());
        std::fs::create_dir_all(&runs).unwrap();
        let mut record: serde_json::Value =
            serde_json::from_str(RECORD_BEFORE_STEPS_ENGINE).unwrap();
        for (id, target) in [
            ("20261001-000001-aaaaaaaa", Some("prod")),
            ("20261001-000002-bbbbbbbb", Some("prod")),
            ("20261001-000003-cccccccc", None),
            ("20261001-000004-dddddddd", Some("staging")),
        ] {
            record["run"]["run_id"] = id.into();
            record["run"]["target"] = target.into();
            std::fs::write(runs.join(format!("{id}.json")), record.to_string()).unwrap();
        }
        let id = |run: Option<&str>, target: Option<&str>| {
            load_contract(dir.path(), run, target).map(|c| c.run.run_id)
        };
        assert_eq!(id(None, None).unwrap(), "20261001-000004-dddddddd");
        assert_eq!(id(None, Some("prod")).unwrap(), "20261001-000002-bbbbbbbb");
        assert_eq!(
            id(None, Some("staging")).unwrap(),
            "20261001-000004-dddddddd"
        );
        assert_eq!(
            id(Some("20261001-000001-aaaaaaaa"), Some("prod")).unwrap(),
            "20261001-000001-aaaaaaaa"
        );
        let err = id(Some("20261001-000003-cccccccc"), Some("prod"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ran on no target, not on target prod"),
            "{err}"
        );
        let err = id(Some("20261001-000004-dddddddd"), Some("prod"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ran on target staging, not on target prod"),
            "{err}"
        );
        let err = id(None, Some("qa")).unwrap_err().to_string();
        assert!(err.contains("has not run on target qa"), "{err}");
        // A newest record that cannot be read is refused with a target as without one: it
        // may be the target's newest run, so an older one is not shown in its place.
        std::fs::write(runs.join("20261001-000005-eeeeeeee.json"), "{").unwrap();
        for target in [None, Some("prod")] {
            let err = id(None, target).unwrap_err().to_string();
            assert!(err.contains("unreadable"), "{target:?}: {err}");
        }
    }

    #[test]
    fn old_record_reads() {
        let dir = tempfile::tempdir().unwrap();
        let runs = runs_dir(dir.path());
        std::fs::create_dir_all(&runs).unwrap();
        let id = "20261001-225417-11c7d1ec";
        assert!(!RECORD_BEFORE_STEPS_ENGINE.contains("\"outputs\""));
        std::fs::write(runs.join(format!("{id}.json")), RECORD_BEFORE_STEPS_ENGINE).unwrap();
        let contract =
            load_contract(dir.path(), Some(id), None).expect("a record without outputs loads");
        assert_eq!(contract.outputs, Vec::new());
    }

    #[test]
    fn the_steps_engine_names_each_extension_asked_about_with_what_duckdb_reported() {
        use crate::engine::{EngineReport, ReportedExtension};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mlpack.duckdb_extension");
        std::fs::write(&file, b"a build").unwrap();
        let hash = crate::fetch_cache::hash_file(&file).unwrap();
        let reported = |path: Option<PathBuf>, repository: &str, version: &str| ReportedExtension {
            path,
            repository: Some(repository.to_string()),
            version: Some(version.to_string()),
        };
        let report = EngineReport {
            version: Some("v1.5.3".into()),
            platform: Some("osx_arm64".into()),
            extensions: [
                ("mlpack", reported(Some(file), "community", "v1.5.5")),
                // A path arc cannot read: one that is not there, and a directory.
                (
                    "httpfs",
                    reported(Some(dir.path().join("gone")), "core", "827222f"),
                ),
                ("json", reported(Some(dir.path().into()), "core", "v1.5.3")),
                // DuckDB names no file.
                ("excel", reported(None, "core", "v1.5.3")),
            ]
            .into_iter()
            .map(|(name, ext)| (name.to_string(), ext))
            .collect(),
        };
        let names: Vec<String> = ["mlpack", "httpfs", "json", "excel", "spatial"]
            .map(String::from)
            .to_vec();
        let entry =
            |name: &str, repository: Option<&str>, version: Option<&str>, sha256: Option<&str>| {
                ExtensionEntry {
                    name: name.to_string(),
                    repository: repository.map(String::from),
                    version: version.map(String::from),
                    sha256: sha256.map(String::from),
                }
            };
        assert_eq!(
            steps_engine(report, &names, &Default::default(), &[]),
            StepsEngine {
                duckdb_cli: Some("v1.5.3".into()),
                platform: Some("osx_arm64".into()),
                extensions: vec![
                    entry("mlpack", Some("community"), Some("v1.5.5"), Some(&hash)),
                    entry("httpfs", Some("core"), Some("827222f"), None),
                    entry("json", Some("core"), Some("v1.5.3"), None),
                    entry("excel", Some("core"), Some("v1.5.3"), None),
                    // DuckDB lists nothing for it.
                    entry("spatial", None, None, None),
                ],
                skipped_installs: Vec::new(),
                extensions_unreported: Vec::new(),
            }
        );

        // DuckDB could not be asked.
        assert_eq!(
            steps_engine(
                EngineReport::default(),
                &names[..1],
                &Default::default(),
                &[]
            ),
            StepsEngine {
                duckdb_cli: None,
                platform: None,
                extensions: vec![entry("mlpack", None, None, None)],
                skipped_installs: Vec::new(),
                extensions_unreported: Vec::new(),
            }
        );
    }

    #[test]
    fn the_steps_engine_names_each_extension_a_step_loaded_after_the_ones_the_sql_installs() {
        use crate::engine::{BUILT_IN, EngineReport, LoadedExtensions, ReportedExtension};
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(format!("{name}.duckdb_extension"));
            std::fs::write(&path, format!("{name}'s build")).unwrap();
            let hash = crate::fetch_cache::hash_file(&path).unwrap();
            (path, hash)
        };
        let (httpfs, httpfs_hash) = file("httpfs");
        let (httpfs_loaded, _) = file("httpfs-loaded");
        let (fts, fts_hash) = file("fts");
        let (json, json_hash) = file("json");
        let reported = |path: Option<PathBuf>, repository: &str, version: &str| ReportedExtension {
            path,
            repository: Some(repository.to_string()),
            version: Some(version.to_string()),
        };
        let report = EngineReport {
            version: Some("v1.5.5".into()),
            platform: Some("linux_amd64".into()),
            extensions: [(
                "httpfs".to_string(),
                reported(Some(httpfs), "core", "v1.5.5"),
            )]
            .into_iter()
            .collect(),
        };
        let mut loaded = LoadedExtensions::default();
        loaded.add(vec![
            // The SQL installs it by name: its entry is the one the run gives when it ends.
            (
                "httpfs".into(),
                reported(Some(httpfs_loaded), "community", "0000000"),
            ),
            ("fts".into(), reported(Some(fts), "core", "v1.5.5")),
            // Built into DuckDB: covered by the version the record gives.
            (
                "parquet".into(),
                reported(Some(PathBuf::from(BUILT_IN)), "", ""),
            ),
            // Built into DuckDB, and loaded from a file an earlier `INSTALL` fetched.
            ("json".into(), reported(Some(json), "core", "v1.5.5")),
            // DuckDB names no file.
            ("excel".into(), reported(None, "core", "v1.5.5")),
        ]);
        let entry =
            |name: &str, repository: Option<&str>, version: Option<&str>, sha256: Option<&str>| {
                ExtensionEntry {
                    name: name.to_string(),
                    repository: repository.map(String::from),
                    version: version.map(String::from),
                    sha256: sha256.map(String::from),
                }
            };
        let names = vec!["httpfs".to_string(), "spatial".to_string()];
        assert_eq!(
            steps_engine(report, &names, &loaded, &[]).extensions,
            vec![
                entry("httpfs", Some("core"), Some("v1.5.5"), Some(&httpfs_hash)),
                entry("spatial", None, None, None),
                entry("fts", Some("core"), Some("v1.5.5"), Some(&fts_hash)),
                entry("json", Some("core"), Some("v1.5.5"), Some(&json_hash)),
                entry("excel", Some("core"), Some("v1.5.5"), None),
            ]
        );
    }

    #[test]
    fn steps_engine_carries_unreported_steps_and_omits_them_when_empty() {
        use crate::engine::{EngineReport, LoadedExtensions};
        let mut loaded = LoadedExtensions::default();
        let entry = UnreportedExtensions {
            place: "step 's'".into(),
            step: Some("s".into()),
            file: "models/s.sql".into(),
        };
        loaded.add_unreported(entry.clone());
        let se = steps_engine(EngineReport::default(), &[], &loaded, &[]);
        assert_eq!(se.extensions_unreported, vec![entry.clone()]);

        let engine_with = EngineInfo {
            arc: "0.2.0".into(),
            arc_git: None,
            duckdb: None,
            duckdb_cli: None,
            platform: None,
            extensions: Some(Vec::new()),
            skipped_installs: Vec::new(),
            extensions_unreported: vec![entry],
            connections: Vec::new(),
        };
        let v = serde_json::to_value(&engine_with).unwrap();
        assert_eq!(
            v["extensions_unreported"],
            serde_json::json!([{ "place": "step 's'", "step": "s", "file": "models/s.sql" }])
        );

        let engine_without = EngineInfo {
            arc: "0.2.0".into(),
            arc_git: None,
            duckdb: None,
            duckdb_cli: None,
            platform: None,
            extensions: Some(Vec::new()),
            skipped_installs: Vec::new(),
            extensions_unreported: Vec::new(),
            connections: Vec::new(),
        };
        let v_empty = serde_json::to_value(&engine_without).unwrap();
        // `build.rs`'s value is empty when the commit is unknown, and carries `-dirty` when
        // the source differed from it.
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(parse_build_commit(""), None);
        assert_eq!(
            parse_build_commit(sha),
            Some(GitInfo {
                commit: sha.into(),
                dirty: false
            })
        );
        assert_eq!(
            parse_build_commit(&format!("{sha}-dirty")),
            Some(GitInfo {
                commit: sha.into(),
                dirty: true
            })
        );
        assert!(v_empty.get("extensions_unreported").is_none());
        // An unknown build commit is left out, and a record written before the field existed
        // reads with it `None`.
        assert!(v_empty.get("arc_git").is_none());
        let old: EngineInfo = serde_json::from_value(serde_json::json!({
            "arc": "0.2.0", "duckdb": null, "duckdb_cli": null, "platform": null, "extensions": null
        }))
        .unwrap();
        assert_eq!(old.arc_git, None);
    }

    #[test]
    fn steps_engine_fills_missing_version_from_loaded_for_query_farm_extension() {
        use crate::engine::{EngineReport, LoadedExtensions, ReportedExtension};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("textplot.duckdb_extension");
        std::fs::write(&file, b"textplot binary").unwrap();
        let hash = crate::fetch_cache::hash_file(&file).unwrap();

        let mut report = EngineReport {
            version: Some("v2.0.0".into()),
            platform: Some("osx_arm64".into()),
            extensions: HashMap::new(),
        };
        report.extensions.insert(
            "textplot".into(),
            ReportedExtension {
                path: Some(file),
                repository: Some("query_farm".into()),
                version: None,
            },
        );
        let mut loaded = LoadedExtensions::default();
        loaded.add(vec![(
            "textplot".into(),
            ReportedExtension {
                path: None,
                repository: None,
                version: Some("32f0ce80ee".into()),
            },
        )]);

        let se = steps_engine(report, &["textplot".into()], &loaded, &[]);
        assert_eq!(
            se.extensions,
            vec![ExtensionEntry {
                name: "textplot".into(),
                repository: Some("query_farm".into()),
                version: Some("32f0ce80ee".into()),
                sha256: Some(hash),
            }]
        );
    }

    #[test]
    fn extract_flagged_checks_recurses_three_levels_deep_with_prefixed_names() {
        let make_check = |name: &str, success: bool, severity: &str, risk: &str| CheckSection {
            name: name.to_string(),
            risk: risk.to_string(),
            severity: severity.to_string(),
            success,
            rows_returned: if success { 0 } else { 2 },
            sample: Vec::new(),
            sample_columns: Vec::new(),
            error: None,
            item: None,
        };
        let make_step =
            |name: &str, check: Option<CheckSection>, child_run: Option<ChildRunInfo>| StepEntry {
                name: name.to_string(),
                kind: if check.is_some() {
                    StepKind::Check
                } else {
                    StepKind::Op
                },
                op_ref: None,
                resolved_with: None,
                sql: None,
                status: StatusInfo {
                    state: "success".to_string(),
                    skip_reason: None,
                    error: None,
                },
                attempts: 1,
                start_sec: Some(0.0),
                duration_sec: Some(0.1),
                retry: None,
                timeout_sec: None,
                io: IoInfo::default(),
                ingress_meta: None,
                report: None,
                narrative: Narrative::default(),
                check,
                measure: None,
                packs: Vec::new(),
                child_run,
                connection: None,
                block: None,
                block_info: None,
                notes: Vec::new(),
            };
        let make_contract = |proto: &str, steps: Vec<StepEntry>| Contract {
            contract_version: CONTRACT_VERSION.to_string(),
            run: RunInfo {
                run_id: "r1".to_string(),
                attempt_id: "r1".to_string(),
                protocol: ProtocolInfo {
                    name: proto.to_string(),
                    manifest_sha256: None,
                    dir: ".".to_string(),
                    possible_copies: Vec::new(),
                    git: None,
                    reference: None,
                },
                engine: EngineInfo {
                    arc: "0.3.0".to_string(),
                    arc_git: None,
                    duckdb: None,
                    duckdb_cli: None,
                    platform: None,
                    extensions: None,
                    skipped_installs: Vec::new(),
                    extensions_unreported: Vec::new(),
                    connections: Vec::new(),
                },
                params: Vec::new(),
                target: None,
                started_at: None,
                finished_at: None,
                outcome: "error".to_string(),
                error: None,
                checks: ChecksSummary::default(),
                notify: None,
            },
            assets: Vec::new(),
            steps,
            outputs: Vec::new(),
        };

        let contract_c = make_contract(
            "leaf_c",
            vec![
                make_step(
                    "c_pass",
                    Some(make_check("c_pass", true, "error", "pass risk")),
                    None,
                ),
                make_step(
                    "c_warn",
                    Some(make_check("c_warn", false, "warn", "warn risk")),
                    None,
                ),
                make_step(
                    "c_fail",
                    Some(make_check("c_fail", false, "error", "fail risk")),
                    None,
                ),
            ],
        );
        let flagged_c = extract_flagged_checks(&contract_c);
        assert_eq!(
            flagged_c
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["c_warn", "c_fail"]
        );

        let child_c_info = ChildRunInfo {
            protocol: "../c".to_string(),
            protocol_name: "leaf_c".to_string(),
            revision: None,
            source_hash: "h_c".to_string(),
            run_id: "rc".to_string(),
            log_path: "build/.arcform/subflows/c/work/build/.arcform/runs/rc.json".to_string(),
            outcome: "error".to_string(),
            checks: ChecksSummary {
                passed: 1,
                warned: 1,
                failed: 1,
                not_run: 0,
            },
            flagged_checks: flagged_c,
            failed_step: Some("c_fail".to_string()),
        };
        let contract_b = make_contract(
            "mid_b",
            vec![
                make_step("run_c", None, Some(child_c_info)),
                make_step(
                    "b_fail",
                    Some(make_check("b_fail", false, "error", "b risk")),
                    None,
                ),
            ],
        );
        let flagged_b = extract_flagged_checks(&contract_b);
        assert_eq!(
            flagged_b
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["run_c/c_warn", "run_c/c_fail", "b_fail"]
        );

        let child_b_info = ChildRunInfo {
            protocol: "../b".to_string(),
            protocol_name: "mid_b".to_string(),
            revision: None,
            source_hash: "h_b".to_string(),
            run_id: "rb".to_string(),
            log_path: "build/.arcform/subflows/b/work/build/.arcform/runs/rb.json".to_string(),
            outcome: "error".to_string(),
            checks: ChecksSummary {
                passed: 1,
                warned: 1,
                failed: 2,
                not_run: 0,
            },
            flagged_checks: flagged_b,
            failed_step: Some("b_fail".to_string()),
        };
        let contract_a = make_contract("top_a", vec![make_step("run_b", None, Some(child_b_info))]);
        let flagged_a = extract_flagged_checks(&contract_a);
        assert_eq!(
            flagged_a
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["run_b/run_c/c_warn", "run_b/run_c/c_fail", "run_b/b_fail"]
        );
    }

    #[test]
    fn write_contract_scrubbed_preserves_structured_fields_and_scrubs_free_text() {
        use crate::connection::{ConnectionDescriptor, ConnectionType};
        use crate::secrets::SecretScrubber;

        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path();
        let secret = "real-secret-token-999";
        let scrubber = SecretScrubber::new(vec!["postgres".to_string(), secret.to_string()]);

        let sql_text = "CREATE TABLE postgres_orders AS SELECT 1 AS ok;".to_string();
        let stmt_len = sql_text.len();
        let contract = Contract {
            contract_version: CONTRACT_VERSION.to_string(),
            run: RunInfo {
                run_id: "20261215-010203-postgres".to_string(),
                attempt_id: "20261215-010203-postgres".to_string(),
                protocol: ProtocolInfo {
                    name: "postgres_protocol".to_string(),
                    manifest_sha256: Some("a".repeat(64)),
                    dir: "/tmp/postgres_dir".to_string(),
                    possible_copies: vec![PossibleCopy {
                        file: "arcform-postgres.yaml".to_string(),
                        warning: format!("copy warning mentioning {secret} and postgres"),
                    }],
                    git: None,
                    reference: None,
                },
                engine: EngineInfo {
                    arc: "0.3.0".to_string(),
                    arc_git: None,
                    duckdb: Some("v2.0.1".to_string()),
                    duckdb_cli: Some("v2.0.1".to_string()),
                    platform: Some("osx_arm64".to_string()),
                    extensions: Some(vec![ExtensionEntry {
                        name: "postgres".to_string(),
                        repository: Some("core".to_string()),
                        version: Some("v2.0.1".to_string()),
                        sha256: None,
                    }]),
                    skipped_installs: Vec::new(),
                    extensions_unreported: Vec::new(),
                    connections: vec![ConnectionDescriptor {
                        name: "pg".to_string(),
                        r#type: ConnectionType::Postgres,
                        read_only: true,
                        host: Some("postgres.internal".to_string()),
                        port: Some(5432),
                        database: Some("postgres".to_string()),
                        schema: Some("public".to_string()),
                        path: None,
                        options: BTreeMap::from([("sslmode".to_string(), "require".to_string())]),
                    }],
                },
                params: vec![ParamEntry {
                    key: "postgres_param".to_string(),
                    value: format!("carries {secret} and postgres"),
                    source: "cli".to_string(),
                }],
                target: Some("postgres".to_string()),
                started_at: Some("2026-12-15T01:02:03Z".to_string()),
                finished_at: Some("2026-12-15T01:02:04Z".to_string()),
                outcome: "success".to_string(),
                error: Some(format!("run error quoting {secret} and postgres")),
                checks: ChecksSummary::default(),
                notify: Some(NotifyDelivery {
                    delivered: false,
                    attempts: 1,
                    status: Some(500),
                    error: Some(format!("webhook failed with {secret} on postgres")),
                }),
            },
            assets: vec![AssetEntry {
                id: "table:postgres_orders".to_string(),
                kind: "table".to_string(),
                name: "postgres_orders".to_string(),
                path: None,
                bytes: Some(1024),
                row_count: Some(1),
                content_hash: None,
                produced_by: Some("postgres_step".to_string()),
                consumed_by: Vec::new(),
                from_earlier_run: None,
            }],
            steps: vec![
                StepEntry {
                    name: "postgres_step".to_string(),
                    kind: StepKind::Sql,
                    op_ref: None,
                    resolved_with: None,
                    sql: Some(SqlInfo {
                        model_path: "models/postgres_orders.sql".to_string(),
                        sql_text: sql_text.clone(),
                        sql_hash: "b".repeat(64),
                        statements: vec![StatementInfo {
                            produces: vec!["postgres_orders".to_string()],
                            reads: Vec::new(),
                            byte_range: Some([0, stmt_len]),
                            read_by: Some("duckdb".to_string()),
                        }],
                    }),
                    status: StatusInfo {
                        state: "success".to_string(),
                        skip_reason: None,
                        error: None,
                    },
                    attempts: 1,
                    start_sec: Some(0.0),
                    duration_sec: Some(0.1),
                    retry: None,
                    timeout_sec: None,
                    io: IoInfo::default(),
                    ingress_meta: None,
                    report: Some(serde_json::json!({
                        "action": "registered",
                        "table": "main.postgres_orders"
                    })),
                    narrative: Narrative::default(),
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    connection: Some("pg".to_string()),
                    block: None,
                    block_info: None,
                    notes: Vec::new(),
                },
                StepEntry {
                    name: "postgres_check".to_string(),
                    kind: StepKind::Check,
                    op_ref: None,
                    resolved_with: None,
                    sql: None,
                    status: StatusInfo {
                        state: "failed".to_string(),
                        skip_reason: None,
                        error: Some(format!("step error quoting {secret} and postgres")),
                    },
                    attempts: 1,
                    start_sec: Some(0.1),
                    duration_sec: Some(0.1),
                    retry: None,
                    timeout_sec: None,
                    io: IoInfo::default(),
                    ingress_meta: None,
                    report: None,
                    narrative: Narrative::default(),
                    check: Some(CheckSection {
                        name: "postgres_check".to_string(),
                        risk: format!("risk citing {secret} and postgres"),
                        severity: "error".to_string(),
                        success: false,
                        rows_returned: 1,
                        sample: vec![vec![Some(format!("cell-{secret}-postgres")), None]],
                        sample_columns: vec!["postgres_col".to_string(), "other".to_string()],
                        error: Some(format!("duckdb error quoting {secret} and postgres")),
                        item: None,
                    }),
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    connection: None,
                    block: None,
                    block_info: None,
                    notes: Vec::new(),
                },
                StepEntry {
                    name: "fetch_op".to_string(),
                    kind: StepKind::Op,
                    op_ref: Some(OpRef {
                        name: "http_fetch".to_string(),
                        constraint: None,
                        version_resolved: "1.0.0".to_string(),
                    }),
                    resolved_with: Some(serde_json::json!({
                        "postgres": format!("https://example.test/?k={secret}"),
                        "nested": { "items": [format!("uses {secret}")] }
                    })),
                    sql: None,
                    status: StatusInfo {
                        state: "success".to_string(),
                        skip_reason: None,
                        error: None,
                    },
                    attempts: 1,
                    start_sec: Some(0.2),
                    duration_sec: Some(0.1),
                    retry: None,
                    timeout_sec: None,
                    io: IoInfo::default(),
                    ingress_meta: Some(FetchMeta {
                        url: format!("https://example.test/data?k={secret}"),
                        request_headers: BTreeMap::from([(
                            "X-Postgres-Auth".to_string(),
                            format!("Bearer {secret}"),
                        )]),
                        etag: Some("\"v1\"".to_string()),
                        last_modified: None,
                        sha256: "c".repeat(64),
                        content_sha256: None,
                        fetched_unix: Some(1_700_000_000),
                        asked_unix: None,
                    }),
                    report: None,
                    narrative: Narrative {
                        label: Some(format!("label {secret}")),
                        stage: Some(format!("stage {secret}")),
                        doc: Some(format!("doc {secret}")),
                        stage_authored: true,
                        group: Some(format!("group {secret}")),
                        tags: vec![format!("tag {secret}")],
                    },
                    check: None,
                    measure: None,
                    packs: Vec::new(),
                    child_run: None,
                    connection: None,
                    block: None,
                    block_info: None,
                    notes: Vec::new(),
                },
            ],
            outputs: Vec::new(),
        };

        write_contract_scrubbed(runs, "20261215-010203-postgres", &contract, &scrubber)
            .expect("write_contract_scrubbed must succeed");

        let raw = std::fs::read_to_string(runs.join("20261215-010203-postgres.json")).unwrap();
        assert!(
            !raw.contains(secret),
            "real secret must not appear anywhere in the local run log:\n{raw}"
        );
        let raw_json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            raw_json["run"]["engine"]["connections"][0]["type"],
            "postgres"
        );

        // Readers such as `newest_contract_with_engine` still deserialise the record cleanly.
        let loaded = newest_contract_with_engine(runs)
            .expect("newest_contract_with_engine must read the scrubbed contract back");
        assert_eq!(
            loaded.run.engine.connections[0].r#type,
            ConnectionType::Postgres
        );
        assert_eq!(
            loaded.run.engine.connections[0].database.as_deref(),
            Some("postgres")
        );
        assert_eq!(
            loaded.run.engine.extensions.as_ref().unwrap()[0].name,
            "postgres"
        );
        assert_eq!(loaded.run.protocol.name, "postgres_protocol");
        assert_eq!(
            loaded.run.protocol.possible_copies[0].file,
            "arcform-postgres.yaml"
        );
        assert_eq!(
            loaded.run.protocol.possible_copies[0].warning,
            "copy warning mentioning ***REDACTED*** and ***REDACTED***"
        );
        assert_eq!(loaded.run.params[0].key, "postgres_param");
        assert_eq!(
            loaded.run.params[0].value,
            "carries ***REDACTED*** and ***REDACTED***"
        );
        assert_eq!(
            loaded.run.error.as_deref(),
            Some("run error quoting ***REDACTED*** and ***REDACTED***")
        );
        assert_eq!(
            loaded.run.notify.as_ref().unwrap().error.as_deref(),
            Some("webhook failed with ***REDACTED*** on ***REDACTED***")
        );
        assert_eq!(loaded.assets[0].name, "postgres_orders");
        assert_eq!(loaded.steps[0].name, "postgres_step");
        assert_eq!(loaded.steps[0].status.error, None);
        assert_eq!(
            loaded.steps[1].status.error.as_deref(),
            Some("step error quoting ***REDACTED*** and ***REDACTED***")
        );
        assert_eq!(
            loaded.steps[0].sql.as_ref().unwrap().sql_text,
            sql_text,
            "SQL source text and byte_range stay intact"
        );
        assert_eq!(
            loaded.steps[0].report.as_ref().unwrap()["table"],
            "main.postgres_orders"
        );

        let check = loaded.steps[1].check.as_ref().unwrap();
        assert_eq!(check.name, "postgres_check");
        assert_eq!(check.severity, "error");
        assert_eq!(check.sample_columns, vec!["postgres_col", "other"]);
        assert_eq!(check.risk, "risk citing ***REDACTED*** and ***REDACTED***");
        assert_eq!(
            check.error.as_deref(),
            Some("duckdb error quoting ***REDACTED*** and ***REDACTED***")
        );
        assert_eq!(
            check.sample[0][0].as_deref(),
            Some("cell-***REDACTED***-***REDACTED***")
        );

        let resolved_with = loaded.steps[2].resolved_with.as_ref().unwrap();
        assert_eq!(
            resolved_with["postgres"],
            "https://example.test/?k=***REDACTED***"
        );
        assert_eq!(resolved_with["nested"]["items"][0], "uses ***REDACTED***");

        let meta = loaded.steps[2].ingress_meta.as_ref().unwrap();
        assert_eq!(meta.url, "https://example.test/data?k=***REDACTED***");
        assert_eq!(
            meta.request_headers
                .get("X-Postgres-Auth")
                .map(String::as_str),
            Some("Bearer ***REDACTED***")
        );

        assert_eq!(
            loaded.steps[2].narrative.label.as_deref(),
            Some("label ***REDACTED***")
        );
        assert_eq!(
            loaded.steps[2].narrative.stage.as_deref(),
            Some("stage ***REDACTED***")
        );
        assert_eq!(
            loaded.steps[2].narrative.doc.as_deref(),
            Some("doc ***REDACTED***")
        );
        assert_eq!(
            loaded.steps[2].narrative.group.as_deref(),
            Some("group ***REDACTED***")
        );
        assert_eq!(loaded.steps[2].narrative.tags, ["tag ***REDACTED***"]);
        assert!(loaded.steps[2].narrative.stage_authored);
    }

    #[test]
    fn a_steps_narrative_carries_its_stage_group_and_tags_and_an_old_record_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: test
steps:
  - name: fetch
    op: http_fetch@1
    with: { url: 'https://example.com/a.csv', out: data/a.csv }
  - name: tidy
    command: echo ok
    stage: Join
    group: cities_join
    tags: [plumbing, pre-join]
  - name: plain
    command: echo ok
",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let entry = |i: usize| {
            build_step(
                &manifest.top_level_steps()[i],
                dir.path(),
                &graph,
                &manifest,
                &HashMap::new(),
            )
        };

        let fetch = serde_json::to_value(entry(0)).unwrap();
        assert_eq!(
            fetch["narrative"],
            serde_json::json!({ "label": null, "stage": "acquire", "doc": null }),
            "an operator's default stage, with no `stage_authored`, `group` or `tags` key"
        );
        let tidy = serde_json::to_value(entry(1)).unwrap();
        assert_eq!(
            tidy["narrative"],
            serde_json::json!({
                "label": null,
                "stage": "join",
                "doc": null,
                "stage_authored": true,
                "group": "cities_join",
                "tags": ["plumbing", "pre-join"],
            })
        );
        let plain = serde_json::to_value(entry(2)).unwrap();
        assert_eq!(
            plain["narrative"],
            serde_json::json!({ "label": null, "stage": null, "doc": null }),
            "a step with none says what a record said before the fields existed"
        );

        // A narrative written before the fields existed reads with none of them.
        let old: Narrative = serde_json::from_value(
            serde_json::json!({ "label": null, "stage": null, "doc": null }),
        )
        .unwrap();
        assert!(!old.stage_authored);
        assert_eq!(old.group, None);
        assert!(old.tags.is_empty());
    }

    #[test]
    fn step_entry_without_child_run_deserialises_compatibly_on_b5_1() {
        assert_eq!(CONTRACT_VERSION, "b5/1");
        let dir = tempfile::tempdir().unwrap();
        let manifest =
            Manifest::from_yaml_str("name: test\nsteps:\n  - name: s\n    command: echo ok\n")
                .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let entry = build_step(
            &manifest.top_level_steps()[0],
            dir.path(),
            &graph,
            &manifest,
            &HashMap::new(),
        );
        let json = serde_json::to_value(&entry).unwrap();
        assert!(json.get("child_run").is_none(), "{json}");
        let parsed: StepEntry = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.child_run, None);
    }

    #[test]
    fn build_contract_folds_child_run_checks_into_run_summary_on_success_and_failure() {
        let dir = tempfile::tempdir().unwrap();
        let child_dir = dir.path().join("child");
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            child_dir.join("arcform.yaml"),
            "name: child\nsteps:\n  - name: c\n    command: echo ok\n",
        )
        .unwrap();
        let parent_dir = dir.path().join("parent");
        std::fs::create_dir_all(&parent_dir).unwrap();
        let yaml = "\
name: parent
steps:
  - name: top_pass
    check: models/top_pass.sql
    risk: top check risk
  - name: run_sub
    op: run_protocol@1
    with:
      protocol: ../child
  - name: skipped_sub
    op: run_protocol@1
    with:
      protocol: ../child
";
        std::fs::write(parent_dir.join("arcform.yaml"), yaml).unwrap();
        std::fs::create_dir_all(parent_dir.join("models")).unwrap();
        std::fs::write(
            parent_dir.join("models/top_pass.sql"),
            "SELECT 1 WHERE FALSE;\n",
        )
        .unwrap();

        let manifest = Manifest::load(&parent_dir).unwrap();
        let graph = AssetGraph::build(&manifest, &parent_dir);

        let top_pass_check = CheckSection {
            name: "top_pass".to_string(),
            risk: "top check risk".to_string(),
            severity: "error".to_string(),
            success: true,
            rows_returned: 0,
            sample: Vec::new(),
            sample_columns: Vec::new(),
            error: None,
            item: None,
        };
        let child_warn = CheckSection {
            name: "child_warn".to_string(),
            risk: "child warn risk".to_string(),
            severity: "warn".to_string(),
            success: false,
            rows_returned: 4,
            sample: vec![vec![Some("a".to_string())]],
            sample_columns: vec!["col".to_string()],
            error: None,
            item: None,
        };
        let success_child = ChildRunInfo {
            protocol: "../child".to_string(),
            protocol_name: "child".to_string(),
            revision: None,
            source_hash: "h1".to_string(),
            run_id: "r_child_ok".to_string(),
            log_path: "build/.arcform/subflows/run_sub-1/work/build/.arcform/runs/r_child_ok.json"
                .to_string(),
            outcome: "success".to_string(),
            checks: ChecksSummary {
                passed: 2,
                warned: 1,
                failed: 0,
                not_run: 0,
            },
            flagged_checks: vec![child_warn.clone()],
            failed_step: None,
        };

        let mut success_outcomes = HashMap::new();
        success_outcomes.insert(
            "top_pass".to_string(),
            StepOutcome {
                state: "success".to_string(),
                attempts: 1,
                skip_reason: None,
                error: None,
                start_sec: Some(0.0),
                duration_sec: Some(0.1),
                report: None,
                check: Some(top_pass_check),
                measure: None,
                packs: Vec::new(),
                child_run: None,
                block_info: None,
                notes: Vec::new(),
            },
        );
        success_outcomes.insert(
            "run_sub".to_string(),
            StepOutcome {
                state: "success".to_string(),
                attempts: 1,
                skip_reason: None,
                error: None,
                start_sec: Some(0.1),
                duration_sec: Some(0.2),
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: Some(success_child.clone()),
                block_info: None,
                notes: Vec::new(),
            },
        );
        success_outcomes.insert(
            "skipped_sub".to_string(),
            StepOutcome {
                state: "skipped".to_string(),
                attempts: 0,
                skip_reason: Some(crate::state::SkipReason::HashClean),
                error: None,
                start_sec: None,
                duration_sec: None,
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: None,
                block_info: None,
                notes: Vec::new(),
            },
        );

        let success_contract = build_contract(ContractInputs {
            manifest: &manifest,
            dir: &parent_dir,
            db_path: &parent_dir.join("missing.duckdb"),
            graph: &graph,
            run_id: "r_parent_ok",
            started_at: "2026-12-15T00:00:00Z",
            finished_at: "2026-12-15T00:00:01Z",
            outcome: "success",
            error: None,
            params: Vec::new(),
            step_outcomes: &success_outcomes,
            steps_engine: None,
            connections: Vec::new(),
            possible_copies: Vec::new(),
            git: None,
            reference: None,
            outputs: Vec::new(),
        });
        assert_eq!(
            success_contract.run.checks,
            ChecksSummary {
                passed: 3,
                warned: 1,
                failed: 0,
                not_run: 0,
            }
        );
        assert_eq!(
            success_contract.steps[1].child_run.as_ref(),
            Some(&success_child)
        );
        assert_eq!(success_contract.steps[2].child_run, None);

        let all = all_checks(&success_contract);
        assert_eq!(
            all.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["top_pass", "run_sub/child_warn"]
        );

        let child_fail = CheckSection {
            name: "child_fail".to_string(),
            risk: "child fail risk".to_string(),
            severity: "error".to_string(),
            success: false,
            rows_returned: 2,
            sample: Vec::new(),
            sample_columns: Vec::new(),
            error: None,
            item: None,
        };
        let failed_child = ChildRunInfo {
            protocol: "../child".to_string(),
            protocol_name: "child".to_string(),
            revision: None,
            source_hash: "h2".to_string(),
            run_id: "r_child_err".to_string(),
            log_path: "build/.arcform/subflows/run_sub-1/work/build/.arcform/runs/r_child_err.json"
                .to_string(),
            outcome: "error".to_string(),
            checks: ChecksSummary {
                passed: 1,
                warned: 1,
                failed: 1,
                not_run: 0,
            },
            flagged_checks: vec![child_warn, child_fail],
            failed_step: Some("child_fail".to_string()),
        };
        let mut fail_outcomes = HashMap::new();
        fail_outcomes.insert(
            "run_sub".to_string(),
            StepOutcome {
                state: "failed".to_string(),
                attempts: 1,
                skip_reason: None,
                error: Some("child run failed".to_string()),
                start_sec: Some(0.0),
                duration_sec: Some(0.2),
                report: None,
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: Some(failed_child.clone()),
                block_info: None,
                notes: Vec::new(),
            },
        );
        let fail_contract = build_contract(ContractInputs {
            manifest: &manifest,
            dir: &parent_dir,
            db_path: &parent_dir.join("missing.duckdb"),
            graph: &graph,
            run_id: "r_parent_err",
            started_at: "2026-12-15T00:00:00Z",
            finished_at: "2026-12-15T00:00:01Z",
            outcome: "error",
            error: Some("child run failed".to_string()),
            params: Vec::new(),
            step_outcomes: &fail_outcomes,
            steps_engine: None,
            connections: Vec::new(),
            possible_copies: Vec::new(),
            git: None,
            reference: None,
            outputs: Vec::new(),
        });
        assert_eq!(
            fail_contract.run.checks,
            ChecksSummary {
                passed: 1,
                warned: 1,
                failed: 1,
                not_run: 0,
            }
        );
        assert_eq!(
            fail_contract.steps[1].child_run.as_ref(),
            Some(&failed_child)
        );
        assert_eq!(fail_contract.steps[2].child_run, None);
    }

    #[test]
    fn postgres_connection_with_pgpassword_postgres_remains_readable_by_newest_contract_with_engine()
     {
        use crate::connection::ConnectionType;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("build")).unwrap();
        std::fs::create_dir_all(p.join("models")).unwrap();
        std::fs::write(p.join(".env"), "PGPASSWORD=postgres\n").unwrap();
        std::fs::write(
            p.join("models/postgres_items.sql"),
            "CREATE TABLE a AS SELECT 1 AS n;",
        )
        .unwrap();
        std::fs::write(
            p.join("arcform.yaml"),
            r#"name: postgres_protocol
db: build/postgres.duckdb
dotenv: [.env]
params:
  note:
    type: string
    default: "none"
connections:
  pg:
    type: postgres
    host: 127.0.0.1
    port: 5432
    database: postgres
steps:
  - name: postgres_step
    sql: models/postgres_items.sql
"#,
        )
        .unwrap();

        let engine = crate::engine::mock::MockEngine::new();
        {
            let mut report = engine.report.borrow_mut();
            report.version = Some("v2.0.1".to_string());
            report.platform = Some("osx_arm64".to_string());
        }
        let state = crate::state::mock::MockStateBackend::new();
        crate::runner::run_with_params(
            p,
            &engine,
            &state,
            true,
            &[("note".to_string(), "leaked-postgres-secret".to_string())],
        )
        .expect("run with PGPASSWORD=postgres should succeed");

        let runs = runs_dir(p);
        let contract = newest_contract_with_engine(&runs)
            .expect("newest_contract_with_engine must read the run record back");
        assert_eq!(contract.run.engine.connections.len(), 1);
        assert_eq!(
            contract.run.engine.connections[0].r#type,
            ConnectionType::Postgres
        );
        assert_eq!(
            contract.run.engine.connections[0].database.as_deref(),
            Some("postgres")
        );
        assert_eq!(contract.run.engine.duckdb_cli.as_deref(), Some("v2.0.1"));
        assert_eq!(contract.run.protocol.name, "postgres_protocol");
        assert_eq!(contract.steps[0].name, "postgres_step");
        assert_eq!(contract.run.params[0].value, "leaked-***REDACTED***-secret");

        let raw = std::fs::read_to_string(newest_contract(&runs).unwrap()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed["run"]["engine"]["connections"][0]["type"],
            "postgres"
        );
    }

    #[test]
    fn run_stream_set_scrubber_redacts_subsequent_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut stream = RunStream::create(dir.path(), "run_stream_scrub_test").with_scrubber(
            crate::secrets::SecretScrubber::new(vec!["initial_secret_12345".to_string()]),
        );
        stream.step("step_initial_secret_12345_late_secret_67890", "failed");
        stream.set_scrubber(crate::secrets::SecretScrubber::new(vec![
            "initial_secret_12345".to_string(),
            "late_secret_67890".to_string(),
        ]));
        stream.step("step_late_secret_67890", "failed");
        let path = dir.path().join("run_stream_scrub_test.jsonl");
        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert!(!lines[0].contains("initial_secret_12345"), "{}", lines[0]);
        assert!(lines[0].contains("late_secret_67890"), "{}", lines[0]);
        assert!(!lines[1].contains("late_secret_67890"), "{}", lines[1]);
        assert!(lines[1].contains("***REDACTED***"), "{}", lines[1]);
    }

    #[test]
    fn build_assets_expands_tilde_for_sql_and_command_only() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            r#"name: tilde_contract
steps:
  - name: op_step
    op: parquet_export@1
    with:
      input: orders
      dest: ~/op_out/orders.parquet
  - name: sql_step
    sql: models/export.sql
"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        std::fs::write(
            dir.path().join("models/export.sql"),
            "COPY orders TO '~/sql_out/orders.csv' (HEADER);\n",
        )
        .unwrap();
        // Operator file lives literally under dir/~/op_out/orders.parquet.
        let op_file = dir.path().join("~/op_out/orders.parquet");
        std::fs::create_dir_all(op_file.parent().unwrap()).unwrap();
        std::fs::write(&op_file, b"op-bytes").unwrap();

        let graph = crate::asset::AssetGraph::build(&manifest, dir.path());
        let assets = build_assets(&manifest, dir.path(), &graph, &HashMap::new(), None);

        let op_asset = assets
            .iter()
            .find(|a| a.name == "~/op_out/orders.parquet")
            .expect("operator asset");
        assert_eq!(op_asset.bytes, Some(8));
        assert!(op_asset.content_hash.is_some());

        // SQL output under ~/sql_out/orders.csv does not exist under dir or real HOME,
        // and must NOT fall back to a literal file under dir/~/.
        let literal_sql_file = dir.path().join("~/sql_out/orders.csv");
        std::fs::create_dir_all(literal_sql_file.parent().unwrap()).unwrap();
        std::fs::write(&literal_sql_file, b"stray-literal").unwrap();
        let assets_after = build_assets(&manifest, dir.path(), &graph, &HashMap::new(), None);
        let sql_asset = assets_after
            .iter()
            .find(|a| a.name == "~/sql_out/orders.csv")
            .expect("sql asset");
        assert_eq!(
            sql_asset.bytes, None,
            "SQL ~/ asset must not measure literal dir/~/sql_out/orders.csv"
        );
    }
}
