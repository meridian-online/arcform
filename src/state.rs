//! Run state tracking for selective execution.
//!
//! The `StateBackend` trait provides a pluggable interface for persisting
//! step execution state across runs. The default implementation uses DuckDB
//! tables co-located with the project's data.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// Record of a step's last execution state.
#[derive(Debug, Clone)]
pub struct StepState {
    /// SHA-256 hex digest of the SQL file contents (or, for an `op:` step, its
    /// operator ref + `with:` config) at last run.
    pub sql_hash: String,
    /// SHA-256 hex digest over every FILE asset this step produced, plus every file it
    /// reads that nothing in the manifest produces, as those files stood on disk right
    /// after the step's last success. Empty string for a row written before this field
    /// existed, or for a step with no file-typed produced/external-read assets — see
    /// [`crate::runner`]'s `produced_artifact_hash`, the only writer.
    pub artifact_hash: String,
    /// The local asset packs the step ran with at its last execution, as the
    /// fingerprint [`crate::local_assets::run_plan::pack_fingerprint`] writes: each pack's
    /// id and `pack_sha256`, sorted. Kept apart from `sql_hash` so removing a pack after a
    /// clean run does not make the step stale. Empty for a step that uses no pack and for
    /// a row written before this field existed.
    pub pack_hash: String,
    /// Manifest parameters this step referenced at its last execution, as a sorted JSON
    /// map of `<param_name> -> <sha256(value)>`. Kept apart from `sql_hash` so read-only
    /// staleness checks (`would_run`) can still check file/config staleness when a
    /// required parameter is unset, and so the runner can name which parameter changed.
    /// Keys starting `output:` hold the hashes of values captured with `output:`: the one
    /// this step captured, and each it read from an earlier step. Empty for a step with
    /// neither and for a row written before this field existed.
    pub param_hash: String,
    /// Serialised remote asset validators (`BTreeMap<String, RemoteValidator>` as JSON)
    /// captured when the step last succeeded. Empty for a step with no remote assets, a
    /// step whose remote asset yielded no certifiable validator, or a row written before
    /// this column existed.
    pub remote_state: String,
    /// What this step read from other steps in the manifest when it last succeeded: a file
    /// by its hash, a table by when the step that made it last ran. Each run compares it
    /// with what is there now, and a step that read the same is left fresh (see
    /// [`crate::runner`]'s `upstream_inputs`). Empty for a step that cannot skip, for a
    /// failure, and for a row written before this column existed. A marker of the format
    /// comes first, then each input's value and one SHA-256 hex digest over them all; arc
    /// 0.3.0 wrote that digest alone.
    pub input_hash: String,
    /// SHA-256 hex digest of the step's SQL/config at its most recent
    /// `StepStatus::Success`, preserved across subsequent failed attempts so a
    /// rename step that once succeeded stays recognised as owning its target on
    /// recovery. Empty when the step has never succeeded.
    pub last_success_sql_hash: String,
    /// When this row was last written, as text: the identity of the step's last
    /// execution, which changes every time it runs. A step reading a table another step
    /// produces records it in its `input_hash`, since a table has no bytes to compare.
    pub last_run_at: String,
    /// Result of last execution.
    pub status: StepStatus,
}

/// Status of a step's last execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepStatus {
    Success,
    Failed,
}

impl StepStatus {
    pub fn as_str(&self) -> &str {
        match self {
            StepStatus::Success => "success",
            StepStatus::Failed => "failed",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "success" => StepStatus::Success,
            _ => StepStatus::Failed,
        }
    }
}

/// Why a step was skipped as fresh — the typed reason threaded out of staleness
/// computation and recorded per step in the run contract. It distinguishes the three
/// freshness mechanisms so history selectors (`state:modified+`, diff mode) can tell a
/// hash-clean skip from a precondition-driven one, rather than seeing a bare `[skip]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// SQL/op content hash unchanged and no preconditions gated the step.
    HashClean,
    /// The step's preconditions all evaluated fresh (`fresh`/`command` kinds).
    PreconditionFresh,
    /// A `modified_after` clock precondition judged the file still within its period.
    PreconditionModifiedAfter,
    /// A `tool` precondition found every external binary or artifact the step declares
    /// still identical to what it was when the step last ran. Distinct from
    /// `hash_clean`, which is silent about anything the step did not produce.
    PreconditionTool,
    /// A publishing operator step was skipped because `--no-publish` disabled publishing.
    ChildPublishDisabled,
    /// The block's `only_if` condition answered no, so this step did not run.
    ConditionNo,
    /// Every step making an asset this step reads was skipped with `condition_no` or
    /// `upstream_skipped`, so this step did not run either.
    UpstreamSkipped,
}

impl SkipReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            SkipReason::HashClean => "hash_clean",
            SkipReason::PreconditionFresh => "precondition_fresh",
            SkipReason::PreconditionModifiedAfter => "precondition_modified_after",
            SkipReason::PreconditionTool => "precondition_tool",
            SkipReason::ChildPublishDisabled => "child_publish_disabled",
            SkipReason::ConditionNo => "condition_no",
            SkipReason::UpstreamSkipped => "upstream_skipped",
        }
    }
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Compute SHA-256 hex digest of a byte slice.
pub fn content_hash(content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    format!("{:x}", hasher.finalize())
}

/// Combined SHA-256 over a directory's contents, so a `Directory`-kind asset (a
/// `COPY … PARTITION_BY` target, or an `archive_extract` pattern-only `dest:`) is
/// answerable for drift the same way a `File` is answerable for its own bytes —
/// not skipped because it is a directory, and not satisfied by the directory node
/// merely existing while what is inside it changes underneath.
///
/// Walks every regular file in the tree (recursively, symlinks not followed), save the
/// record arc keeps beside a fetched file ([`crate::ingress_meta::is_sidecar`]), and
/// hashes each one's bytes, then hashes the sorted `(relative_path, file_hash)`
/// pairs together. Sorted so the combined digest is independent of readdir order;
/// keyed on relative path so a file moving to a different name inside the tree
/// changes the digest even if no byte anywhere changed. `None` when any part of the
/// walk fails to read: the directory itself missing or permission-denied, a
/// subdirectory that cannot be listed, or a single child file whose bytes cannot be
/// read — each of those is an `.ok()?` in the walk below. That is the same
/// unconditional-staleness signal an
/// unreadable file already produces, so an absent or damaged tree forces a re-run
/// exactly as a deleted file does.
pub fn hash_directory_contents(dir: &Path) -> Option<String> {
    hash_tree(dir, |path| !crate::ingress_meta::is_sidecar(path))
}

/// [`hash_directory_contents`] with every regular file counted, for deciding whether a
/// folder still holds only what arc wrote there and may be deleted.
pub(crate) fn hash_every_file(dir: &Path) -> Option<String> {
    hash_tree(dir, |_| true)
}

/// Hash every entry inside `dir` (regular files including `.arcmeta`, symlinks by their
/// raw link target without following, subdirectories, and any other entry) so list
/// ownership and cleanup checks detect any change, including `.arcmeta` files, symlinks,
/// or empty subdirectories.
pub(crate) fn hash_dir_for_cleanup(dir: &Path) -> Option<String> {
    let mut entries: Vec<(char, String, String)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let read_dir = std::fs::read_dir(&current).ok()?;
        for entry in read_dir {
            let entry = entry.ok()?;
            let path = entry.path();
            let rel = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            let file_type = entry.file_type().ok()?;
            if file_type.is_symlink() {
                let target = std::fs::read_link(&path).ok()?;
                entries.push(('L', rel, content_hash(target.to_string_lossy().as_bytes())));
            } else if file_type.is_dir() {
                entries.push(('D', rel, String::new()));
                stack.push(path);
            } else if file_type.is_file() {
                let bytes = std::fs::read(&path).ok()?;
                entries.push(('F', rel, content_hash(&bytes)));
            } else {
                entries.push(('O', rel, String::new()));
            }
        }
    }
    entries.sort();
    let mut buf = String::new();
    for (kind, rel, hash) in &entries {
        buf.push(*kind);
        buf.push('\0');
        buf.push_str(rel);
        buf.push('\0');
        buf.push_str(hash);
        buf.push('\n');
    }
    Some(content_hash(buf.as_bytes()))
}

fn hash_tree(dir: &Path, counts: impl Fn(&Path) -> bool) -> Option<String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let read_dir = std::fs::read_dir(&current).ok()?;
        for entry in read_dir {
            let entry = entry.ok()?;
            let path = entry.path();
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() && counts(&path) {
                let rel = path
                    .strip_prefix(dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                let bytes = std::fs::read(&path).ok()?;
                entries.push((rel, content_hash(&bytes)));
            }
            // Symlinks and other file types: neither hashed nor descended into —
            // a directory tree with a dangling symlink still hashes deterministically
            // over its real files rather than erroring the whole asset.
        }
    }
    entries.sort();
    let mut hasher = Sha256::new();
    for (rel, hash) in &entries {
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(hash.as_bytes());
        hasher.update(b"\n");
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// The time now in UTC, as SQL for a `TIMESTAMP` column. `current_timestamp` put in one is
/// the local time, which goes back when daylight saving ends, and [`StepState::last_run_at`]
/// says which of two steps ran later. A row arc 0.3.0 wrote keeps its local time until its
/// step runs again.
const UTC_NOW: &str = "make_timestamp(epoch_us(current_timestamp))";

/// What a step ran with, for [`StateBackend::record_step`]: each field as the one of the
/// same name in [`StepState`] describes it, and empty where that says a step has none.
#[derive(Debug, Clone, Copy, Default)]
pub struct RanWith<'a> {
    /// See [`StepState::sql_hash`].
    pub sql_hash: &'a str,
    /// See [`StepState::artifact_hash`].
    pub artifact_hash: &'a str,
    /// See [`StepState::pack_hash`].
    pub pack_hash: &'a str,
    /// See [`StepState::param_hash`].
    pub param_hash: &'a str,
    /// See [`StepState::remote_state`].
    pub remote_state: &'a str,
    /// See [`StepState::input_hash`].
    pub input_hash: &'a str,
}

/// A table in another database that a step made, as arc remembers it beside the step's
/// state: what lets a later run tell a table this Protocol created from one that was
/// already there. It is kept in the Protocol's own database file, so deleting that file
/// forgets it, as running on another computer does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeTable {
    /// Where the database is: `<type>://<host>:<port>/<database>`, or
    /// `<type>://<canonical path>` for a SQLite or DuckDB file. A connection pointed
    /// somewhere else has another address, and a table of the same name there is not
    /// this one.
    pub address: String,
    /// The table, with its schema: `public.region_summary`.
    pub table: String,
    /// The columns the step last wrote, each with its DuckDB type, in the step's order.
    pub columns: Vec<(String, String)>,
}

/// Trait for persisting step execution state across runs.
pub trait StateBackend {
    /// Initialise the backend (create tables, etc.). Idempotent.
    fn init(&self) -> Result<()>;

    /// Get the last recorded state for a step, or None if never run.
    fn get_step_state(&self, step_name: &str) -> Result<Option<StepState>>;

    /// Record a step's execution result: what it ran with, and its status.
    fn record_step(&self, step_name: &str, ran_with: RanWith<'_>, status: StepStatus)
    -> Result<()>;

    /// Record the start of a pipeline run. Returns a run ID.
    fn start_run(&self) -> Result<String>;

    /// Record the completion of a pipeline run.
    fn finish_run(
        &self,
        run_id: &str,
        steps_executed: usize,
        outcome: &str,
        total_retries: usize,
    ) -> Result<()>;

    /// Remember that `step_name` made `made`, replacing what was remembered for the
    /// step. A backend that keeps nothing between runs remembers nothing.
    fn record_made_table(&self, _step_name: &str, _made: &MadeTable) -> Result<()> {
        Ok(())
    }

    /// The table `step_name` is remembered to have made, if any.
    fn made_table(&self, _step_name: &str) -> Result<Option<MadeTable>> {
        Ok(None)
    }

    /// Remove any recorded state row for `step_name` (used when a list item answers
    /// `not_found` or leaves the list, so it runs fresh if it returns later). Returns
    /// `true` when an existing row was deleted.
    fn clear_step_state(&self, _step_name: &str) -> Result<bool> {
        Ok(false)
    }

    /// Update `artifact_hash` (and, when `Some`, `input_hash`) on an existing `success`
    /// row for `step_name`, leaving `last_run_at`, `sql_hash`, `made_table` and all other
    /// fields intact.
    fn update_step_hashes(
        &self,
        _step_name: &str,
        _artifact_hash: &str,
        _input_hash: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }

    /// Restore a previously saved [`StepState`] verbatim (preserving `last_run_at`,
    /// `last_success_sql_hash`, and any recorded `made_table`). Used when an all-`not_found`
    /// list fault rolls back per-item state rows.
    fn restore_step_state(&self, _step_name: &str, _state: &StepState) -> Result<()> {
        Ok(())
    }
}

/// DuckDB-backed state backend using the `duckdb` crate.
///
/// State tables are co-located in the project's database file.
/// Connection is opened/closed per operation to avoid file locking
/// conflicts with CLI-based step execution.
pub struct DuckDbStateBackend {
    db_path: std::path::PathBuf,
    /// The canonical Protocol directory, when the database is in arc's data folder:
    /// [`init`](StateBackend::init) names it in the clear beside the database.
    protocol_dir: Option<std::path::PathBuf>,
}

impl DuckDbStateBackend {
    pub fn new(db_path: &Path) -> Self {
        DuckDbStateBackend {
            db_path: db_path.to_path_buf(),
            protocol_dir: None,
        }
    }

    /// The state backend of the Protocol `manifest` in `dir`, on the database
    /// [`Manifest::db_path`](crate::manifest::Manifest::db_path) resolves: the one
    /// `db:` names, or one in arc's data folder, located once with the directory it is
    /// keyed to. Nothing is written until [`init`](StateBackend::init), so a run refused
    /// before it leaves nothing in arc's data folder.
    pub(crate) fn for_protocol(manifest: &crate::manifest::Manifest, dir: &Path) -> Result<Self> {
        match manifest.db {
            Some(_) => manifest.db_path(dir).map(|path| Self::new(&path)),
            None => crate::working_db::locate(&manifest.working_db_name(), dir).map(|db| {
                DuckDbStateBackend {
                    db_path: db.path,
                    protocol_dir: Some(db.protocol_dir),
                }
            }),
        }
    }

    fn open(&self) -> Result<duckdb::Connection> {
        // The Protocol declares the db path (e.g. `db: build/edgar.db`); its parent dir
        // may not exist yet on a fresh checkout (the retired opaque pipelines did
        // `mkdir -p build` in their first step). Create it so `arc run` is self-
        // sufficient — otherwise opening the state db fails before any step runs.
        if let Some(parent) = self.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        crate::scratch_duckdb::open(&self.db_path).map_err(|e| Error::StateBackend(e.to_string()))
    }
}

impl StateBackend for DuckDbStateBackend {
    fn init(&self) -> Result<()> {
        if let Some(dir) = &self.protocol_dir {
            crate::working_db::mark(&self.db_path, dir)?;
        }
        let conn = self.open()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS _arcform_state (
                step_name TEXT PRIMARY KEY,
                sql_hash TEXT NOT NULL,
                last_run_at TIMESTAMP NOT NULL DEFAULT current_timestamp,
                status TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS _arcform_runs (
                run_id TEXT PRIMARY KEY,
                started_at TIMESTAMP NOT NULL DEFAULT current_timestamp,
                finished_at TIMESTAMP,
                steps_executed INTEGER,
                outcome TEXT
            );
            -- Migration: a state db created before artifact hashing existed has no
            -- such column. Idempotent, so every `init()` can run it unconditionally.
            -- The empty-string default never matches a freshly computed hash (see
            -- `produced_artifact_hash`), so the first post-upgrade run treats every
            -- step as artifact-stale exactly once and reseeds it — safe because it
            -- fails toward re-running, never toward skipping.
            ALTER TABLE _arcform_state ADD COLUMN IF NOT EXISTS artifact_hash TEXT DEFAULT '';
            -- Migration: a state db created before local asset packs has no pack_hash.
            -- The empty default reads as a step that used no pack, which every step
            -- written before packs existed was.
            ALTER TABLE _arcform_state ADD COLUMN IF NOT EXISTS pack_hash TEXT DEFAULT '';
            -- Migration: a state db created before parameter staleness has no param_hash.
            -- The empty default keeps steps that reference no manifest parameter fresh,
            -- and causes steps that reference one to re-run once to seed their fingerprint.
            ALTER TABLE _arcform_state ADD COLUMN IF NOT EXISTS param_hash TEXT DEFAULT '';
            -- Migration: a state db created before remote freshness checks has no
            -- remote_state. The empty default matches any step with no remote assets,
            -- and forces a step with remote assets to rerun once to capture validators.
            ALTER TABLE _arcform_state ADD COLUMN IF NOT EXISTS remote_state TEXT DEFAULT '';
            -- Migration: a state db created before upstream input hashing has no
            -- input_hash. The empty default never matches a computed hash, so a step an
            -- upstream re-run reaches runs once more and records one.
            ALTER TABLE _arcform_state ADD COLUMN IF NOT EXISTS input_hash TEXT DEFAULT '';
            -- Migration: preserve the SQL hash of each step's last successful run across
            -- later failures so idempotent rename re-runs recover cleanly.
            ALTER TABLE _arcform_state ADD COLUMN IF NOT EXISTS last_success_sql_hash TEXT DEFAULT '';
            -- Migration: a state db created before `database_write` has no made_table.
            -- The empty default reads as a step that made no table, so a table it wrote
            -- before is treated as one that was already there.
            ALTER TABLE _arcform_state ADD COLUMN IF NOT EXISTS made_table VARCHAR DEFAULT '';",
        )
        .map_err(|e| Error::StateBackend(e.to_string()))?;
        Ok(())
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<StepState>> {
        let conn = self.open()?;
        let mut stmt = conn
            .prepare(
                "SELECT sql_hash, coalesce(artifact_hash, ''), coalesce(pack_hash, ''), \
                 coalesce(param_hash, ''), coalesce(remote_state, ''), status, \
                 coalesce(input_hash, ''), CAST(last_run_at AS VARCHAR), \
                 CASE WHEN coalesce(last_success_sql_hash, '') <> '' THEN last_success_sql_hash \
                      WHEN status = 'success' THEN sql_hash ELSE '' END \
                 FROM _arcform_state WHERE step_name = ?1",
            )
            .map_err(|e| Error::StateBackend(e.to_string()))?;

        let result = stmt.query_row([step_name], |row| {
            let hash: String = row.get(0)?;
            let artifact_hash: String = row.get(1)?;
            let pack_hash: String = row.get(2)?;
            let param_hash: String = row.get(3)?;
            let remote_state: String = row.get(4)?;
            let status: String = row.get(5)?;
            let input_hash: String = row.get(6)?;
            let last_run_at: String = row.get(7)?;
            let last_success_sql_hash: String = row.get(8)?;
            Ok(StepState {
                sql_hash: hash,
                artifact_hash,
                pack_hash,
                param_hash,
                remote_state,
                input_hash,
                last_success_sql_hash,
                last_run_at,
                status: StepStatus::from_str(&status),
            })
        });

        match result {
            Ok(state) => Ok(Some(state)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(Error::StateBackend(e.to_string())),
        }
    }

    fn record_step(
        &self,
        step_name: &str,
        ran_with: RanWith<'_>,
        status: StepStatus,
    ) -> Result<()> {
        let RanWith {
            sql_hash,
            artifact_hash,
            pack_hash,
            param_hash,
            remote_state,
            input_hash,
        } = ran_with;
        let conn = self.open()?;
        let last_success_sql_hash = if status == StepStatus::Success {
            sql_hash.to_string()
        } else {
            match conn.query_row(
                "SELECT CASE WHEN coalesce(last_success_sql_hash, '') <> '' \
                 THEN last_success_sql_hash \
                 WHEN status = 'success' THEN sql_hash ELSE '' END \
                 FROM _arcform_state WHERE step_name = ?1",
                [step_name],
                |row| row.get::<_, String>(0),
            ) {
                Ok(hash) => hash,
                Err(duckdb::Error::QueryReturnedNoRows) => String::new(),
                Err(e) => return Err(Error::StateBackend(e.to_string())),
            }
        };
        conn.execute(
            &format!(
                "INSERT OR REPLACE INTO _arcform_state (step_name, sql_hash, artifact_hash, pack_hash, param_hash, remote_state, input_hash, last_success_sql_hash, last_run_at, status, made_table)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, {UTC_NOW}, ?9, \
             coalesce((SELECT made_table FROM _arcform_state WHERE step_name = ?1), ''))"
            ),
            duckdb::params![
                step_name,
                sql_hash,
                artifact_hash,
                pack_hash,
                param_hash,
                remote_state,
                input_hash,
                last_success_sql_hash,
                status.as_str()
            ],
        )
        .map_err(|e| Error::StateBackend(e.to_string()))?;
        Ok(())
    }

    fn start_run(&self) -> Result<String> {
        let run_id = format!("{}-{}", timestamp_id(), uuid_simple());
        let conn = self.open()?;
        conn.execute(
            "INSERT INTO _arcform_runs (run_id, started_at) VALUES (?1, current_timestamp)",
            [&run_id],
        )
        .map_err(|e| Error::StateBackend(e.to_string()))?;
        Ok(run_id)
    }

    fn finish_run(
        &self,
        run_id: &str,
        steps_executed: usize,
        outcome: &str,
        total_retries: usize,
    ) -> Result<()> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE _arcform_runs SET finished_at = current_timestamp, steps_executed = ?1, outcome = ?2 WHERE run_id = ?3",
            duckdb::params![steps_executed as i64, outcome, run_id],
        )
        .map_err(|e| Error::StateBackend(e.to_string()))?;
        // total_retries is the pipeline-wide roll-up; the durable per-step breakdown
        // (attempts + duration_sec per step) now lives in the run contract JSON, so this
        // aggregate is not persisted to the state table.
        let _ = total_retries;
        Ok(())
    }

    fn record_made_table(&self, step_name: &str, made: &MadeTable) -> Result<()> {
        let json = serde_json::to_string(made).map_err(|e| Error::StateBackend(e.to_string()))?;
        let conn = self.open()?;
        // The step's own row may not be written yet: the table is remembered as soon as
        // the write that made it has committed, before the step is recorded as done. A
        // row made here reads as a step that has not succeeded, until it is.
        conn.execute(
            "INSERT INTO _arcform_state (step_name, sql_hash, status, made_table) \
             VALUES (?1, '', 'failed', ?2) \
             ON CONFLICT (step_name) DO UPDATE SET made_table = excluded.made_table",
            duckdb::params![step_name, json],
        )
        .map_err(|e| Error::StateBackend(e.to_string()))?;
        Ok(())
    }

    fn made_table(&self, step_name: &str) -> Result<Option<MadeTable>> {
        let conn = self.open()?;
        let json = match conn.query_row(
            "SELECT coalesce(made_table, '') FROM _arcform_state WHERE step_name = ?1",
            [step_name],
            |row| row.get::<_, String>(0),
        ) {
            Ok(json) => json,
            Err(duckdb::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(Error::StateBackend(e.to_string())),
        };
        // A record this arc cannot read is no record: the table is then treated as one
        // that was already there, which refuses the write and never loses a row.
        Ok(serde_json::from_str(&json).ok())
    }

    fn clear_step_state(&self, step_name: &str) -> Result<bool> {
        let conn = self.open()?;
        // Preserve `made_table` when present: clearing an item's run state on `not_found`
        // or item removal does not drop the remote table, so `database_write` must still
        // know arc created it if the item later returns.
        let has_made: Option<(bool, bool)> = match conn.query_row(
            "SELECT coalesce(made_table, '') != '', \
                    status != 'failed' OR coalesce(sql_hash, '') != '' OR coalesce(artifact_hash, '') != '' \
             FROM _arcform_state WHERE step_name = ?1",
            [step_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ) {
            Ok(pair) => Some(pair),
            Err(duckdb::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(Error::StateBackend(e.to_string())),
        };
        match has_made {
            None => Ok(false),
            Some((false, _)) => {
                let deleted = conn
                    .execute(
                        "DELETE FROM _arcform_state WHERE step_name = ?1",
                        duckdb::params![step_name],
                    )
                    .map_err(|e| Error::StateBackend(e.to_string()))?;
                Ok(deleted > 0)
            }
            Some((true, false)) => Ok(false),
            Some((true, true)) => {
                conn.execute(
                    "UPDATE _arcform_state \
                     SET sql_hash = '', status = 'failed', artifact_hash = '', pack_hash = '', \
                         param_hash = '', remote_state = '', input_hash = '', \
                         last_success_sql_hash = '' \
                     WHERE step_name = ?1",
                    duckdb::params![step_name],
                )
                .map_err(|e| Error::StateBackend(e.to_string()))?;
                Ok(true)
            }
        }
    }

    fn update_step_hashes(
        &self,
        step_name: &str,
        artifact_hash: &str,
        input_hash: Option<&str>,
    ) -> Result<()> {
        let conn = self.open()?;
        match input_hash {
            Some(input_hash) => {
                conn.execute(
                    "UPDATE _arcform_state SET artifact_hash = ?1, input_hash = ?2 \
                     WHERE step_name = ?3 AND status = 'success'",
                    duckdb::params![artifact_hash, input_hash, step_name],
                )
                .map_err(|e| Error::StateBackend(e.to_string()))?;
            }
            None => {
                conn.execute(
                    "UPDATE _arcform_state SET artifact_hash = ?1 \
                     WHERE step_name = ?2 AND status = 'success'",
                    duckdb::params![artifact_hash, step_name],
                )
                .map_err(|e| Error::StateBackend(e.to_string()))?;
            }
        }
        Ok(())
    }

    fn restore_step_state(&self, step_name: &str, state: &StepState) -> Result<()> {
        let conn = self.open()?;
        conn.execute(
            "INSERT OR REPLACE INTO _arcform_state \
             (step_name, sql_hash, artifact_hash, pack_hash, param_hash, remote_state, \
              input_hash, last_success_sql_hash, last_run_at, status, made_table) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, CAST(?9 AS TIMESTAMP), ?10, \
             coalesce((SELECT made_table FROM _arcform_state WHERE step_name = ?1), ''))",
            duckdb::params![
                step_name,
                &state.sql_hash,
                &state.artifact_hash,
                &state.pack_hash,
                &state.param_hash,
                &state.remote_state,
                &state.input_hash,
                &state.last_success_sql_hash,
                &state.last_run_at,
                state.status.as_str(),
            ],
        )
        .map_err(|e| Error::StateBackend(e.to_string()))?;
        Ok(())
    }
}

impl DuckDbStateBackend {
    /// Every step's recorded state, read once and read-only, for a command that asks
    /// what a run would do without running.
    ///
    /// Nothing is written: a database that does not exist yet is not created, and is
    /// read as a Protocol that has never run, as is one with no state table. A state
    /// table from before artifact hashing reads each step's artifact hash as empty,
    /// the value [`init`](StateBackend::init)'s migration gives it.
    pub(crate) fn snapshot(&self) -> Result<StateSnapshot> {
        let mut steps = std::collections::HashMap::new();
        if !self.db_path.is_file() {
            return Ok(StateSnapshot { steps });
        }
        let failed = |e: duckdb::Error| {
            Error::StateBackend(format!(
                "cannot read the run state in {}: {e}",
                self.db_path.display()
            ))
        };
        let config = duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .and_then(|c| c.with("autoinstall_known_extensions", "false"))
            .map_err(failed)?;
        let conn = crate::scratch_duckdb::open_with_flags(&self.db_path, config).map_err(failed)?;
        let columns: Vec<String> = conn
            .prepare(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_name = '_arcform_state'",
            )
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get(0))?
                    .collect::<std::result::Result<_, _>>()
            })
            .map_err(failed)?;
        if columns.is_empty() {
            return Ok(StateSnapshot { steps });
        }
        let artifact_hash = if columns.iter().any(|c| c == "artifact_hash") {
            "coalesce(artifact_hash, '')"
        } else {
            "''"
        };
        let pack_hash = if columns.iter().any(|c| c == "pack_hash") {
            "coalesce(pack_hash, '')"
        } else {
            "''"
        };
        let param_hash = if columns.iter().any(|c| c == "param_hash") {
            "coalesce(param_hash, '')"
        } else {
            "''"
        };
        let remote_state = if columns.iter().any(|c| c == "remote_state") {
            "coalesce(remote_state, '')"
        } else {
            "''"
        };
        let input_hash = if columns.iter().any(|c| c == "input_hash") {
            "coalesce(input_hash, '')"
        } else {
            "''"
        };
        let last_success_sql_hash = if columns.iter().any(|c| c == "last_success_sql_hash") {
            "CASE WHEN coalesce(last_success_sql_hash, '') <> '' THEN last_success_sql_hash WHEN status = 'success' THEN sql_hash ELSE '' END"
        } else {
            "CASE WHEN status = 'success' THEN sql_hash ELSE '' END"
        };
        let mut stmt = conn
            .prepare(&format!(
                "SELECT step_name, sql_hash, {artifact_hash}, {pack_hash}, {param_hash}, {remote_state}, status, {input_hash}, CAST(last_run_at AS VARCHAR), {last_success_sql_hash} FROM _arcform_state"
            ))
            .map_err(failed)?;
        let rows = stmt
            .query_map([], |row| {
                let status: String = row.get(6)?;
                Ok((
                    row.get::<_, String>(0)?,
                    StepState {
                        sql_hash: row.get(1)?,
                        artifact_hash: row.get(2)?,
                        pack_hash: row.get(3)?,
                        param_hash: row.get(4)?,
                        remote_state: row.get(5)?,
                        input_hash: row.get(7)?,
                        last_success_sql_hash: row.get(9)?,
                        last_run_at: row.get(8)?,
                        status: StepStatus::from_str(&status),
                    },
                ))
            })
            .map_err(failed)?;
        for row in rows {
            let (name, state) = row.map_err(failed)?;
            steps.insert(name, state);
        }
        Ok(StateSnapshot { steps })
    }
}

/// Each step's recorded state as [`DuckDbStateBackend::snapshot`] read it: a state
/// backend that answers from what was read and refuses to record anything.
pub(crate) struct StateSnapshot {
    steps: std::collections::HashMap<String, StepState>,
}

impl StateBackend for StateSnapshot {
    fn init(&self) -> Result<()> {
        Ok(())
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<StepState>> {
        Ok(self.steps.get(step_name).cloned())
    }

    fn record_step(&self, step_name: &str, _: RanWith<'_>, _: StepStatus) -> Result<()> {
        Err(Error::StateBackend(format!(
            "a read-only snapshot of the run state cannot record step {step_name}"
        )))
    }

    fn start_run(&self) -> Result<String> {
        Err(Error::StateBackend(
            "a read-only snapshot of the run state cannot start a run".to_string(),
        ))
    }

    fn finish_run(&self, run_id: &str, _: usize, _: &str, _: usize) -> Result<()> {
        Err(Error::StateBackend(format!(
            "a read-only snapshot of the run state cannot finish run {run_id}"
        )))
    }
}

/// Compact timestamp string for run IDs (YYYYMMDD-HHMMSS in UTC).
fn timestamp_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Convert epoch seconds to date-time components.
    // Simplified UTC conversion — no leap-second handling needed for IDs.
    let days = secs / 86400;
    let time_of_day = secs % 86400;
    let hours = time_of_day / 3600;
    let minutes = (time_of_day % 3600) / 60;
    let seconds = time_of_day % 60;

    // Days since 1970-01-01 to Y-M-D.
    let (year, month, day) = days_to_date(days);
    format!("{year:04}{month:02}{day:02}-{hours:02}{minutes:02}{seconds:02}")
}

/// Convert days since Unix epoch to (year, month, day).
fn days_to_date(days: u64) -> (u64, u64, u64) {
    // Algorithm from Howard Hinnant's date library (public domain).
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

/// Simple UUID-like string (no external dependency).
fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    format!("{:08x}", nanos)
}

#[cfg(test)]
pub mod mock {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// A recorded run: `(run_id, Option<(steps_executed, outcome)>)`.
    type MockRun = (String, Option<(usize, String)>);

    /// Mock state backend for testing.
    pub struct MockStateBackend {
        pub states: RefCell<HashMap<String, StepState>>,
        pub runs: RefCell<Vec<MockRun>>,
        pub init_called: RefCell<bool>,
        /// Total retries recorded by the last finish_run call.
        pub total_retries: std::cell::Cell<usize>,
        /// Counts `record_step` calls, standing in for the time a row was written.
        pub writes: std::cell::Cell<usize>,
        /// How many `get_step_state` calls succeed before one fails. `None` fails none,
        /// and it is `None` again once one has.
        pub reads_before_failure: std::cell::Cell<Option<usize>>,
        /// When `true`, `update_step_hashes` returns a state-backend error without mutating
        /// any recorded row.
        pub fail_update_step_hashes: std::cell::Cell<bool>,
        /// Number of `update_step_hashes` calls received.
        pub update_step_hashes_calls: std::cell::Cell<usize>,
        /// The table each step is remembered to have made.
        pub made: RefCell<HashMap<String, MadeTable>>,
    }

    impl MockStateBackend {
        pub fn new() -> Self {
            MockStateBackend {
                states: RefCell::new(HashMap::new()),
                runs: RefCell::new(Vec::new()),
                init_called: RefCell::new(false),
                total_retries: std::cell::Cell::new(0),
                writes: std::cell::Cell::new(0),
                reads_before_failure: std::cell::Cell::new(None),
                fail_update_step_hashes: std::cell::Cell::new(false),
                update_step_hashes_calls: std::cell::Cell::new(0),
                made: RefCell::new(HashMap::new()),
            }
        }
    }

    impl StateBackend for MockStateBackend {
        fn init(&self) -> Result<()> {
            *self.init_called.borrow_mut() = true;
            Ok(())
        }

        fn record_made_table(&self, step_name: &str, made: &MadeTable) -> Result<()> {
            self.made
                .borrow_mut()
                .insert(step_name.to_string(), made.clone());
            Ok(())
        }

        fn made_table(&self, step_name: &str) -> Result<Option<MadeTable>> {
            Ok(self.made.borrow().get(step_name).cloned())
        }

        fn clear_step_state(&self, step_name: &str) -> Result<bool> {
            Ok(self.states.borrow_mut().remove(step_name).is_some())
        }

        fn update_step_hashes(
            &self,
            step_name: &str,
            artifact_hash: &str,
            input_hash: Option<&str>,
        ) -> Result<()> {
            self.update_step_hashes_calls
                .set(self.update_step_hashes_calls.get() + 1);
            if self.fail_update_step_hashes.get() {
                return Err(Error::StateBackend("update_step_hashes failed".to_string()));
            }
            if let Some(state) = self.states.borrow_mut().get_mut(step_name)
                && state.status == StepStatus::Success
            {
                state.artifact_hash = artifact_hash.to_string();
                if let Some(input_hash) = input_hash {
                    state.input_hash = input_hash.to_string();
                }
            }
            Ok(())
        }

        fn restore_step_state(&self, step_name: &str, state: &StepState) -> Result<()> {
            self.states
                .borrow_mut()
                .insert(step_name.to_string(), state.clone());
            Ok(())
        }

        fn get_step_state(&self, step_name: &str) -> Result<Option<StepState>> {
            if let Some(left) = self.reads_before_failure.get() {
                self.reads_before_failure.set(left.checked_sub(1));
                if left == 0 {
                    return Err(Error::StateBackend("state read failed".to_string()));
                }
            }
            Ok(self.states.borrow().get(step_name).cloned())
        }

        fn record_step(
            &self,
            step_name: &str,
            ran_with: RanWith<'_>,
            status: StepStatus,
        ) -> Result<()> {
            let RanWith {
                sql_hash,
                artifact_hash,
                pack_hash,
                param_hash,
                remote_state,
                input_hash,
            } = ran_with;
            let mut states = self.states.borrow_mut();
            let last_success_sql_hash = if status == StepStatus::Success {
                sql_hash.to_string()
            } else {
                states
                    .get(step_name)
                    .map(|prev| prev.last_success_sql_hash.clone())
                    .unwrap_or_default()
            };
            states.insert(
                step_name.to_string(),
                StepState {
                    sql_hash: sql_hash.to_string(),
                    artifact_hash: artifact_hash.to_string(),
                    pack_hash: pack_hash.to_string(),
                    param_hash: param_hash.to_string(),
                    remote_state: remote_state.to_string(),
                    input_hash: input_hash.to_string(),
                    last_success_sql_hash,
                    last_run_at: {
                        self.writes.set(self.writes.get() + 1);
                        // Padded, so that later sorts after earlier, as a timestamp does.
                        format!("{:06}", self.writes.get())
                    },
                    status,
                },
            );
            Ok(())
        }

        fn start_run(&self) -> Result<String> {
            let id = format!("run-{}", self.runs.borrow().len() + 1);
            self.runs.borrow_mut().push((id.clone(), None));
            Ok(id)
        }

        fn finish_run(
            &self,
            run_id: &str,
            steps_executed: usize,
            outcome: &str,
            total_retries: usize,
        ) -> Result<()> {
            if let Some(run) = self
                .runs
                .borrow_mut()
                .iter_mut()
                .find(|(id, _)| id == run_id)
            {
                run.1 = Some((steps_executed, outcome.to_string()));
            }
            self.total_retries.set(total_retries);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A run on a target with no `db:` keeps its state in the target's own database in
    // arc's data folder, the one its steps build, never in the database a run on no
    // target uses, so freshness never crosses targets. Locating writes nothing.
    #[test]
    fn a_targets_state_lives_in_its_own_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest =
            crate::manifest::Manifest::from_yaml_str("name: p\ntargets:\n  prod: {}\n").unwrap();
        let untargeted = DuckDbStateBackend::for_protocol(&manifest, dir.path()).unwrap();
        manifest.select_target(dir.path(), Some("prod")).unwrap();
        let prod = DuckDbStateBackend::for_protocol(&manifest, dir.path()).unwrap();
        assert_eq!(prod.db_path, manifest.db_path(dir.path()).unwrap());
        assert!(
            prod.db_path.ends_with("p.prod.duckdb"),
            "{}",
            prod.db_path.display()
        );
        assert_ne!(prod.db_path, untargeted.db_path);
        assert!(
            prod.protocol_dir.is_some(),
            "the data folder's marker is still written"
        );
    }

    // One moment is recorded as one time whatever zone the machine is in, so a step that
    // runs after the clocks go back is still the later one.
    #[test]
    fn a_step_is_recorded_at_the_same_time_in_every_time_zone() {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        // One transaction, within which the current time stands still.
        conn.execute_batch("BEGIN").unwrap();
        let recorded = |zone: &str| -> String {
            conn.execute_batch(&format!("SET TimeZone = '{zone}'"))
                .unwrap();
            conn.query_row(
                &format!("SELECT CAST(CAST({UTC_NOW} AS TIMESTAMP) AS VARCHAR)"),
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(recorded("Australia/Sydney"), recorded("America/New_York"));
    }

    // What a step made in another database is remembered from the moment its write
    // lands, before the step is recorded at all, and each later record of the step
    // keeps it.
    #[test]
    fn a_made_table_is_remembered_across_records_of_its_step() {
        let dir = tempfile::tempdir().unwrap();
        let backend = DuckDbStateBackend::new(&dir.path().join("build/state.duckdb"));
        backend.init().unwrap();
        assert_eq!(backend.made_table("send").unwrap(), None);

        let made = MadeTable {
            address: "postgres://db.example:5432/app".to_string(),
            table: "public.region_summary".to_string(),
            columns: vec![("region".to_string(), "VARCHAR".to_string())],
        };
        backend.record_made_table("send", &made).unwrap();
        assert_eq!(backend.made_table("send").unwrap(), Some(made.clone()));
        let before = backend.get_step_state("send").unwrap().unwrap();
        assert_eq!(
            before.status,
            StepStatus::Failed,
            "a step with only a made table has not succeeded"
        );

        for status in [StepStatus::Failed, StepStatus::Success] {
            let ran_with = RanWith {
                sql_hash: "abc",
                ..RanWith::default()
            };
            backend.record_step("send", ran_with, status).unwrap();
            assert_eq!(backend.made_table("send").unwrap(), Some(made.clone()));
        }
        assert_eq!(backend.made_table("summary").unwrap(), None);

        let wider = MadeTable {
            columns: vec![
                ("region".to_string(), "VARCHAR".to_string()),
                ("tax".to_string(), "DOUBLE".to_string()),
            ],
            ..made
        };
        backend.record_made_table("send", &wider).unwrap();
        assert_eq!(backend.made_table("send").unwrap(), Some(wider));
        let after = backend.get_step_state("send").unwrap().unwrap();
        assert_eq!(
            (after.sql_hash.as_str(), after.status),
            ("abc", StepStatus::Success),
            "recording a made table leaves the step's own record alone"
        );
    }

    #[test]
    fn a_snapshot_reads_what_was_recorded_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("build/state.duckdb");
        let backend = DuckDbStateBackend::new(&db);

        let never_run = backend.snapshot().unwrap();
        assert!(never_run.get_step_state("load").unwrap().is_none());
        assert!(!db.exists(), "a snapshot creates no database");

        backend.init().unwrap();
        backend
            .record_step(
                "load",
                RanWith {
                    sql_hash: "abc",
                    artifact_hash: "def",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        let snapshot = backend.snapshot().unwrap();
        let load = snapshot.get_step_state("load").unwrap().unwrap();
        assert_eq!(
            (load.sql_hash.as_str(), load.artifact_hash.as_str()),
            ("abc", "def")
        );
        assert_eq!(load.status, StepStatus::Success);
        assert!(snapshot.get_step_state("other").unwrap().is_none());
        assert!(
            snapshot
                .record_step(
                    "load",
                    RanWith {
                        sql_hash: "x",
                        artifact_hash: "y",
                        ..RanWith::default()
                    },
                    StepStatus::Failed
                )
                .is_err()
        );
    }

    /// A state table written before local asset packs has no `pack_hash` column. `init`
    /// adds it, each existing row reads it as empty (a step that used no pack), and a
    /// recorded fingerprint reads back as written, through the backend and a snapshot.
    #[test]
    fn state_backend_migrates_pre_pack_hash_database_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE _arcform_state (step_name TEXT PRIMARY KEY, sql_hash TEXT NOT NULL, \
                 last_run_at TIMESTAMP NOT NULL DEFAULT current_timestamp, status TEXT NOT NULL, \
                 artifact_hash TEXT DEFAULT ''); \
                 INSERT INTO _arcform_state (step_name, sql_hash, status, artifact_hash) \
                 VALUES ('load', 'abc', 'success', 'def');",
            )
            .unwrap();
        let backend = DuckDbStateBackend::new(&db);

        let before = backend.snapshot().unwrap();
        assert_eq!(
            before.get_step_state("load").unwrap().unwrap().pack_hash,
            ""
        );

        backend.init().unwrap();
        backend.init().unwrap(); // idempotent
        let load = backend.get_step_state("load").unwrap().unwrap();
        assert_eq!(
            (
                load.sql_hash.as_str(),
                load.artifact_hash.as_str(),
                load.pack_hash.as_str()
            ),
            ("abc", "def", "")
        );
        assert_eq!(load.status, StepStatus::Success);

        backend
            .record_step(
                "probe",
                RanWith {
                    sql_hash: "h",
                    artifact_hash: "a",
                    pack_hash: "addr@0123",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert_eq!(
            backend.get_step_state("probe").unwrap().unwrap().pack_hash,
            "addr@0123"
        );
        let snapshot = backend.snapshot().unwrap();
        assert_eq!(
            snapshot.get_step_state("probe").unwrap().unwrap().pack_hash,
            "addr@0123"
        );
        assert_eq!(
            snapshot.get_step_state("load").unwrap().unwrap().pack_hash,
            ""
        );
    }

    /// A state table written before parameter staleness has no `param_hash` column. `init`
    /// adds it, existing rows read it as empty, and a recorded fingerprint reads back as
    /// written through both the backend and a read-only snapshot.
    #[test]
    fn state_backend_migrates_pre_param_hash_database_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE _arcform_state (step_name TEXT PRIMARY KEY, sql_hash TEXT NOT NULL, \
                 last_run_at TIMESTAMP NOT NULL DEFAULT current_timestamp, status TEXT NOT NULL, \
                 artifact_hash TEXT DEFAULT '', pack_hash TEXT DEFAULT ''); \
                 INSERT INTO _arcform_state (step_name, sql_hash, status, artifact_hash, pack_hash) \
                 VALUES ('load', 'abc', 'success', 'def', 'p@1');",
            )
            .unwrap();
        let backend = DuckDbStateBackend::new(&db);

        let before = backend.snapshot().unwrap();
        assert_eq!(
            before.get_step_state("load").unwrap().unwrap().param_hash,
            ""
        );

        backend.init().unwrap();
        backend.init().unwrap(); // idempotent
        let load = backend.get_step_state("load").unwrap().unwrap();
        assert_eq!(
            (
                load.sql_hash.as_str(),
                load.artifact_hash.as_str(),
                load.pack_hash.as_str(),
                load.param_hash.as_str()
            ),
            ("abc", "def", "p@1", "")
        );
        assert_eq!(load.status, StepStatus::Success);

        let fp = r#"{"year":"0123"}"#;
        backend
            .record_step(
                "trending",
                RanWith {
                    sql_hash: "h",
                    artifact_hash: "a",
                    param_hash: fp,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert_eq!(
            backend
                .get_step_state("trending")
                .unwrap()
                .unwrap()
                .param_hash,
            fp
        );
        let snapshot = backend.snapshot().unwrap();
        assert_eq!(
            snapshot
                .get_step_state("trending")
                .unwrap()
                .unwrap()
                .param_hash,
            fp
        );
        assert_eq!(
            snapshot.get_step_state("load").unwrap().unwrap().param_hash,
            ""
        );
    }

    /// A state table written before remote freshness checks has no `remote_state` column.
    /// `init` adds it, existing rows read it as empty, and recorded remote validators
    /// round-trip through both the backend and a read-only snapshot.
    #[test]
    fn state_backend_migrates_pre_remote_state_database_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("pre_remote.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE _arcform_state (step_name TEXT PRIMARY KEY, sql_hash TEXT NOT NULL, \
                 last_run_at TIMESTAMP NOT NULL DEFAULT current_timestamp, status TEXT NOT NULL, \
                 artifact_hash TEXT DEFAULT '', pack_hash TEXT DEFAULT '', param_hash TEXT DEFAULT ''); \
                 INSERT INTO _arcform_state (step_name, sql_hash, status, artifact_hash, pack_hash, param_hash) \
                 VALUES ('load', 'abc', 'success', 'def', '', '');",
            )
            .unwrap();
        let backend = DuckDbStateBackend::new(&db);

        let before = backend.snapshot().unwrap();
        assert_eq!(
            before.get_step_state("load").unwrap().unwrap().remote_state,
            ""
        );

        backend.init().unwrap();
        backend.init().unwrap(); // idempotent
        assert_eq!(
            backend
                .get_step_state("load")
                .unwrap()
                .unwrap()
                .remote_state,
            ""
        );

        let validators = r#"{"https://example.org/a.csv":{"etag":"\"v1\""}}"#;
        backend
            .record_step(
                "remote",
                RanWith {
                    sql_hash: "h",
                    artifact_hash: "a",
                    remote_state: validators,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert_eq!(
            backend
                .get_step_state("remote")
                .unwrap()
                .unwrap()
                .remote_state,
            validators
        );
        let snapshot = backend.snapshot().unwrap();
        assert_eq!(
            snapshot
                .get_step_state("remote")
                .unwrap()
                .unwrap()
                .remote_state,
            validators
        );
    }

    /// A state table written before upstream input hashing has no `input_hash` column.
    /// Its rows read it as empty, before and after `init` adds it, and a recorded one
    /// round-trips through both the backend and a read-only snapshot.
    #[test]
    fn state_backend_migrates_pre_input_hash_database_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("pre_input.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE _arcform_state (step_name TEXT PRIMARY KEY, sql_hash TEXT NOT NULL, \
                 last_run_at TIMESTAMP NOT NULL DEFAULT current_timestamp, status TEXT NOT NULL, \
                 artifact_hash TEXT DEFAULT '', pack_hash TEXT DEFAULT '', param_hash TEXT DEFAULT '', \
                 remote_state TEXT DEFAULT ''); \
                 INSERT INTO _arcform_state (step_name, sql_hash, status) VALUES ('load', 'abc', 'success');",
            )
            .unwrap();
        let backend = DuckDbStateBackend::new(&db);
        let input =
            |b: &dyn StateBackend, step: &str| b.get_step_state(step).unwrap().unwrap().input_hash;
        assert_eq!(input(&backend.snapshot().unwrap(), "load"), "");

        backend.init().unwrap();
        backend.init().unwrap(); // idempotent
        assert_eq!(input(&backend, "load"), "");

        backend
            .record_step(
                "shape",
                RanWith {
                    sql_hash: "h",
                    artifact_hash: "a",
                    input_hash: "in1",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert_eq!(input(&backend, "shape"), "in1");
        assert_eq!(input(&backend.snapshot().unwrap(), "shape"), "in1");
    }

    /// A state table written before artifact hashing has no `artifact_hash` column;
    /// each step reads as having an empty one, as `init`'s migration would give it.
    #[test]
    fn a_snapshot_of_a_state_table_before_artifact_hashing_reads_it_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE _arcform_state (step_name TEXT PRIMARY KEY, sql_hash TEXT NOT NULL, \
                 last_run_at TIMESTAMP NOT NULL DEFAULT current_timestamp, status TEXT NOT NULL); \
                 INSERT INTO _arcform_state (step_name, sql_hash, status) VALUES ('load', 'abc', 'success');",
            )
            .unwrap();
        let load = DuckDbStateBackend::new(&db)
            .snapshot()
            .unwrap()
            .get_step_state("load")
            .unwrap()
            .unwrap();
        assert_eq!(load.sql_hash, "abc");
        assert_eq!(load.artifact_hash, "");
    }

    // A populated directory hashes deterministically, independent of readdir order —
    // two identical trees (built via different insertion order) hash equal.
    #[test]
    fn hash_directory_contents_is_order_independent() {
        let dir_a = std::env::temp_dir().join(format!("arc-hdc-a-{}", std::process::id()));
        let dir_b = std::env::temp_dir().join(format!("arc-hdc-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        std::fs::create_dir_all(dir_a.join("sub")).unwrap();
        std::fs::create_dir_all(dir_b.join("sub")).unwrap();

        std::fs::write(dir_a.join("a.txt"), b"one").unwrap();
        std::fs::write(dir_a.join("sub/b.txt"), b"two").unwrap();
        // Same content, opposite write order.
        std::fs::write(dir_b.join("sub/b.txt"), b"two").unwrap();
        std::fs::write(dir_b.join("a.txt"), b"one").unwrap();

        let hash_a = hash_directory_contents(&dir_a);
        let hash_b = hash_directory_contents(&dir_b);
        assert!(hash_a.is_some());
        assert_eq!(
            hash_a, hash_b,
            "directory hash must not depend on readdir order"
        );

        std::fs::remove_dir_all(&dir_a).unwrap();
        std::fs::remove_dir_all(&dir_b).unwrap();
    }

    // Emptying a directory (files removed, directory itself kept) must change the
    // hash — this is round 7's regression: `fs::metadata().is_dir()` alone treats a
    // present-but-emptied directory identically to a populated one, so corruption
    // stands forever at exit 0. A content-manifest hash cannot make that mistake.
    #[test]
    fn hash_directory_contents_changes_when_emptied() {
        let dir = std::env::temp_dir().join(format!("arc-hdc-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("part-0.parquet"), b"partition bytes").unwrap();

        let populated = hash_directory_contents(&dir);
        std::fs::remove_file(dir.join("part-0.parquet")).unwrap();
        let emptied = hash_directory_contents(&dir);

        assert!(populated.is_some());
        assert!(emptied.is_some());
        assert_ne!(
            populated, emptied,
            "emptying a directory while keeping it present must change the hash"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    // An absent directory hashes to None — the same unconditional-staleness signal
    // an unreadable file already gives.
    #[test]
    fn hash_directory_contents_none_when_absent() {
        let dir = std::env::temp_dir().join(format!("arc-hdc-absent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(hash_directory_contents(&dir), None);
    }

    // StateBackend trait compiles and MockStateBackend works.
    #[test]
    fn test_mock_state_backend() {
        let backend = mock::MockStateBackend::new();
        backend.init().unwrap();
        assert!(*backend.init_called.borrow());

        // No state initially.
        assert!(backend.get_step_state("foo").unwrap().is_none());

        // Record and retrieve.
        backend
            .record_step(
                "foo",
                RanWith {
                    sql_hash: "abc123",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        let state = backend.get_step_state("foo").unwrap().unwrap();
        assert_eq!(state.sql_hash, "abc123");
        assert_eq!(state.status, StepStatus::Success);
    }

    // Run tracking in mock.
    #[test]
    fn test_mock_run_tracking() {
        let backend = mock::MockStateBackend::new();
        let run_id = backend.start_run().unwrap();
        backend.finish_run(&run_id, 3, "success", 0).unwrap();

        let runs = backend.runs.borrow();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1.as_ref().unwrap().0, 3);
        assert_eq!(runs[0].1.as_ref().unwrap().1, "success");
    }

    // DuckDbStateBackend creates tables on first use.
    #[test]
    fn test_duckdb_backend_init() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let backend = DuckDbStateBackend::new(&db_path);

        backend.init().unwrap();

        // Verify tables exist by querying them.
        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM _arcform_state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        let count: i64 = conn
            .query_row("SELECT count(*) FROM _arcform_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        // Idempotent: calling init again should not fail.
        backend.init().unwrap();
    }

    // The state db's parent dir is created on open — a fresh all-config Protocol
    // (`db: build/x.db`) has no `build/` yet (the retired opaque pipelines did
    // `mkdir -p build`), and opening the state db must not fail before any step runs.
    #[test]
    fn init_creates_missing_db_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        // `build/` does NOT exist yet — mirrors a fresh checkout.
        let db_path = dir.path().join("build").join("x.db");
        assert!(!db_path.parent().unwrap().exists());

        let backend = DuckDbStateBackend::new(&db_path);
        backend.init().unwrap(); // must not error on the missing parent

        assert!(
            db_path.exists(),
            "state db (and its parent) should be created"
        );
        // Tables are usable.
        backend
            .record_step(
                "s",
                RanWith {
                    sql_hash: "h",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert_eq!(backend.get_step_state("s").unwrap().unwrap().sql_hash, "h");
    }

    // SQL content hash stored correctly.
    #[test]
    fn test_content_hash_stored() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let backend = DuckDbStateBackend::new(&db_path);
        backend.init().unwrap();

        let sql = "CREATE TABLE foo (id INT);";
        let hash = content_hash(sql.as_bytes());
        backend
            .record_step(
                "load",
                RanWith {
                    sql_hash: &hash,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();

        let state = backend.get_step_state("load").unwrap().unwrap();
        assert_eq!(state.sql_hash, hash);
        assert_eq!(state.status, StepStatus::Success);
    }

    // Run history recorded.
    #[test]
    fn test_run_history() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let backend = DuckDbStateBackend::new(&db_path);
        backend.init().unwrap();

        let run_id = backend.start_run().unwrap();
        backend.finish_run(&run_id, 5, "success", 0).unwrap();

        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        let (steps, outcome): (i64, String) = conn
            .query_row(
                "SELECT steps_executed, outcome FROM _arcform_runs WHERE run_id = ?1",
                [&run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(steps, 5);
        assert_eq!(outcome, "success");
    }

    // Content hash is deterministic.
    #[test]
    fn test_content_hash_deterministic() {
        let hash1 = content_hash(b"SELECT 1;");
        let hash2 = content_hash(b"SELECT 1;");
        assert_eq!(hash1, hash2);

        let hash3 = content_hash(b"SELECT 2;");
        assert_ne!(hash1, hash3);
    }

    #[test]
    fn test_clear_step_state_reports_whether_row_was_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let backend = DuckDbStateBackend::new(&db_path);
        backend.init().unwrap();

        assert!(!backend.clear_step_state("missing").unwrap());
        backend
            .record_step(
                "fetch:ACME",
                RanWith {
                    sql_hash: "h1",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert!(backend.clear_step_state("fetch:ACME").unwrap());
        assert!(!backend.clear_step_state("fetch:ACME").unwrap());
        assert!(backend.get_step_state("fetch:ACME").unwrap().is_none());

        // Rows with a recorded `made_table` clear their run state while preserving
        // `made_table` so returning list items can still update the table arc created.
        let made = MadeTable {
            address: "duckdb:///tmp/warehouse.duckdb".to_string(),
            table: "acme_prices".to_string(),
            columns: vec![("v".to_string(), "INTEGER".to_string())],
        };
        backend.record_made_table("write:ACME", &made).unwrap();
        backend
            .record_step(
                "write:ACME",
                RanWith {
                    sql_hash: "h2",
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
        assert!(backend.clear_step_state("write:ACME").unwrap());
        assert!(!backend.clear_step_state("write:ACME").unwrap());
        assert_eq!(backend.made_table("write:ACME").unwrap(), Some(made));
        assert_eq!(
            backend
                .get_step_state("write:ACME")
                .unwrap()
                .unwrap()
                .status,
            StepStatus::Failed
        );

        // Default trait implementation on read-only snapshot returns Ok(false).
        let snap = backend.snapshot().unwrap();
        assert!(!snap.clear_step_state("anything").unwrap());
    }

    #[test]
    fn restore_step_state_preserves_timestamps_last_success_and_made_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.duckdb");
        let backend = DuckDbStateBackend::new(&db);
        backend.init().unwrap();

        let made = MadeTable {
            address: "duckdb:///tmp/w.duckdb".to_string(),
            table: "acme_prices".to_string(),
            columns: vec![("v".to_string(), "INTEGER".to_string())],
        };
        backend.record_made_table("prep:ACME", &made).unwrap();
        backend
            .record_step(
                "prep:ACME",
                RanWith {
                    sql_hash: "sql-v1",
                    artifact_hash: "art-v1",
                    pack_hash: "pack-v1",
                    param_hash: "param-v1",
                    remote_state: "rem-v1",
                    input_hash: "in-v1",
                },
                StepStatus::Success,
            )
            .unwrap();
        let saved = backend.get_step_state("prep:ACME").unwrap().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(5));
        backend
            .record_step(
                "prep:ACME",
                RanWith {
                    sql_hash: "sql-v2",
                    artifact_hash: "art-v2",
                    ..RanWith::default()
                },
                StepStatus::Failed,
            )
            .unwrap();
        let mutated = backend.get_step_state("prep:ACME").unwrap().unwrap();
        assert_ne!(mutated.last_run_at, saved.last_run_at);

        backend.restore_step_state("prep:ACME", &saved).unwrap();
        let restored = backend.get_step_state("prep:ACME").unwrap().unwrap();
        assert_eq!(restored.sql_hash, saved.sql_hash);
        assert_eq!(restored.artifact_hash, saved.artifact_hash);
        assert_eq!(restored.pack_hash, saved.pack_hash);
        assert_eq!(restored.param_hash, saved.param_hash);
        assert_eq!(restored.remote_state, saved.remote_state);
        assert_eq!(restored.input_hash, saved.input_hash);
        assert_eq!(restored.last_success_sql_hash, saved.last_success_sql_hash);
        assert_eq!(restored.last_run_at, saved.last_run_at);
        assert_eq!(restored.status, saved.status);
        assert_eq!(backend.made_table("prep:ACME").unwrap(), Some(made));
    }
}
