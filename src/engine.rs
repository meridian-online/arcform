use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::connection::RequiredExtension;
use crate::contract::{SkippedInstall, UnreportedExtensions};
use crate::duckdb_lineage::Refusal;
use crate::duckdb_tokens::FileTokens;
use crate::error::{Error, Result};
pub(crate) use crate::extension_meta::{
    ExtensionSource, QUERY_FARM_ALIAS, QUERY_FARM_KEY_FINGERPRINTS, QUERY_FARM_PREFIX,
    QUERY_FARM_PUBLIC_KEYS, VettedExtensionInfo, vetted_entry, vetted_extensions,
};

mod extension_pins;
mod extension_scan;

pub(crate) use extension_pins::{
    ExtensionPins, PinnedExtension, admit_connection_extensions, check_connection_extensions,
    check_extension_pins, ensure_declared_extensions, recheck_extension_pins,
    unvetted_version_warning,
};
use extension_scan::query_farm_setup_sql;
pub(crate) use extension_scan::{
    ExtensionRecheck, Origin, PreparedSql, ProtocolSql, RUNS_SQL, Tok, VETTED_EXTENSIONS_DOC,
    check_extension_installs, check_extension_installs_with_secrets, cli_batches_and_commands,
    cli_batches_mapped, is_tag_byte, protocol_sql, strip_unicode_spaces,
    strip_unicode_spaces_copies,
};

/// Information about the detected engine, returned by preflight.
#[derive(Debug, Clone)]
pub struct EngineInfo {
    /// Parsed semantic version of the installed engine CLI,
    /// or None if version output was unparseable.
    pub version: Option<semver::Version>,
    /// The version as the engine printed it (`v2.0.0-dev88614`) when it is a development
    /// build of a release's commit, which `version` then names as that release.
    pub dev_build: Option<String>,
    /// What the engine's `--version` printed, trimmed, for a message naming it.
    pub printed: String,
}

/// Output captured from a step execution.
/// Stdout is inherited (streams to terminal in real-time) unless output capture is active.
/// Stderr is captured for error reporting but also streamed for SQL steps.
#[derive(Debug)]
#[allow(dead_code)]
pub struct StepOutput {
    /// What the step's process wrote to stderr that has NOT already reached the
    /// terminal: a capturing operator's, held until its process exited. The runner
    /// prints it when the step succeeds. Empty where stderr was streamed live, so a
    /// line is never shown twice.
    pub stderr: String,
    /// Captured stdout from a command step when output capture is active.
    /// None for SQL steps and command steps without output capture.
    pub stdout: Option<String>,
    /// What an `op:` step reports about its own execution — `ducklake_publish`'s
    /// snapshot id, for one. The runner copies it into the run contract's step entry
    /// verbatim, so the record of a Run carries what the step did and not only that it
    /// succeeded. `None` for SQL and command steps and for operators that report nothing.
    pub report: Option<serde_json::Value>,
    /// Summary of a child protocol execution for a `run_protocol` step, if any.
    pub child_run: Option<crate::contract::ChildRunInfo>,
}

/// How many lines of a failed `command:`, `uv`, `bun` or `uvr` step's standard error its
/// [`Error::StepFailed`] keeps: enough for a script's own refusal and the traceback above it.
pub(crate) const FAILED_STEP_STDERR_LINES: usize = 20;

/// The most standard error a step's tail holds while the step runs. A long step that prints
/// progress for hours keeps only this much.
const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// How long arc waits, after a step's process exits, for its standard error to close. A
/// process the step left behind (`sleep 30 &`) inherits the pipe and holds it open.
pub(crate) const STDERR_GRACE: Duration = Duration::from_secs(2);

/// How long a step that passed waits for the rest of its standard error to reach the
/// terminal: long enough for what was still in the pipe, short enough that a process the
/// step left holding it does not hold the run up.
pub(crate) const STDERR_SETTLE: Duration = Duration::from_millis(200);

/// A child's standard error, streamed to the terminal as it arrives by a reader thread
/// that keeps its last [`STDERR_TAIL_BYTES`].
pub(crate) struct StderrTail {
    kept: std::sync::Arc<std::sync::Mutex<TailBuffer>>,
    done: Option<std::sync::mpsc::Receiver<()>>,
}

#[derive(Default)]
struct TailBuffer {
    bytes: Vec<u8>,
    /// Bytes were dropped from the front, so the first line may be cut.
    cut: bool,
}

impl TailBuffer {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > 2 * STDERR_TAIL_BYTES {
            let drop = self.bytes.len() - STDERR_TAIL_BYTES;
            self.bytes.drain(..drop);
            self.cut = true;
        }
    }
}

impl StderrTail {
    /// Take `child`'s piped standard error and start streaming it. A child with no piped
    /// standard error gives an empty tail.
    #[cfg(test)]
    pub(crate) fn start(child: &mut std::process::Child) -> Self {
        Self::start_scrubbed(child, None)
    }

    /// Take `child`'s piped standard error and start streaming it, scrubbing every line
    /// through `scrubber` (when non-empty) before writing to stderr and retaining the tail.
    pub(crate) fn start_scrubbed(
        child: &mut std::process::Child,
        scrubber: Option<&crate::secrets::SecretScrubber>,
    ) -> Self {
        let kept = std::sync::Arc::new(std::sync::Mutex::new(TailBuffer::default()));
        let Some(mut pipe) = child.stderr.take() else {
            return StderrTail { kept, done: None };
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let shared = std::sync::Arc::clone(&kept);
        let active_scrubber = scrubber.filter(|s| !s.is_empty()).cloned();
        std::thread::spawn(move || {
            if let Some(scrubber) = active_scrubber {
                crate::secrets::stream_scrubbed(pipe, &scrubber, |chunk| {
                    let _ = std::io::Write::write_all(&mut std::io::stderr(), chunk);
                    shared.lock().unwrap_or_else(|e| e.into_inner()).push(chunk);
                });
            } else {
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let _ = std::io::Write::write_all(&mut std::io::stderr(), &chunk[..n]);
                            shared
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(&chunk[..n]);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            let _ = done_tx.send(());
        });
        StderrTail {
            kept,
            done: Some(done_rx),
        }
    }

    /// The last [`FAILED_STEP_STDERR_LINES`] lines with text on them, once the child has
    /// exited: waits up to [`STDERR_GRACE`] for the pipe to close, then takes what came.
    pub(crate) fn finish(self) -> String {
        if let Some(done) = &self.done {
            let _ = done.recv_timeout(STDERR_GRACE);
        }
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        last_lines(&kept.bytes, kept.cut, FAILED_STEP_STDERR_LINES)
    }

    /// For a child that passed: wait up to [`STDERR_SETTLE`] for the rest of its standard
    /// error to reach the terminal, so it does not print after arc's next line or get lost
    /// when arc exits.
    pub(crate) fn settle(self) {
        if let Some(done) = &self.done {
            let _ = done.recv_timeout(STDERR_SETTLE);
        }
    }
}

/// One of a child's output pipes, read by a thread while the child runs and kept whole, so
/// the child cannot fill the pipe and stall.
pub(crate) struct CapturedPipe {
    kept: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl CapturedPipe {
    /// Start reading `pipe`. `None`, a child with no such pipe, gives no output.
    pub(crate) fn start(pipe: Option<impl Read + Send + 'static>) -> Self {
        let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared = std::sync::Arc::clone(&kept);
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Some(mut pipe) = pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            let _ = done_tx.send(());
        });
        CapturedPipe { kept, done }
    }

    /// The whole output, once the child has exited. A process the child left behind can hold
    /// the output open and still write to it, so this waits for it to close: for `left`, the
    /// rest of the step's timeout, or as long as it takes when that is `None`. Gives `None`
    /// when it is still open then. The wait is never shorter than [`STDERR_SETTLE`], so a
    /// child that exits just inside its timeout has what is still in the pipe read.
    pub(crate) fn finish(self, left: Option<Duration>) -> Option<Vec<u8>> {
        match left {
            None => self.done.recv().ok()?,
            Some(left) => self.done.recv_timeout(left.max(STDERR_SETTLE)).ok()?,
        }
        Some(self.take())
    }

    /// Like [`finish`], but returns `Err(partial)` containing whatever bytes were already
    /// read when the pipe remains open past `left`.
    pub(crate) fn finish_or_partial(
        self,
        left: Option<Duration>,
    ) -> std::result::Result<Vec<u8>, Vec<u8>> {
        let closed = match left {
            None => self.done.recv().is_ok(),
            Some(left) => self.done.recv_timeout(left.max(STDERR_SETTLE)).is_ok(),
        };
        let bytes = self.take();
        if closed { Ok(bytes) } else { Err(bytes) }
    }

    /// What came, once the child has exited and failed: waits up to [`STDERR_GRACE`] for the
    /// output to close, whole or not.
    pub(crate) fn finish_failed(self) -> Vec<u8> {
        let _ = self.done.recv_timeout(STDERR_GRACE);
        self.take()
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.kept.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The last `n` lines of `bytes` with text on them, joined by newlines, without trailing
/// whitespace. `cut` drops the first line, which may have lost its start.
fn last_lines(bytes: &[u8], cut: bool, n: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if cut && !lines.is_empty() {
        lines.remove(0);
    }
    let lines: Vec<&str> = lines
        .into_iter()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Trait for executing pipeline steps.
pub trait Engine {
    /// Execute a SQL file against a database.
    /// `env` contains ARC_PARAM_ variables to inject into the child process environment.
    /// `timeout` is the maximum duration before the step is killed.
    /// When the step passes and its DuckDB process answers which extensions it loaded, sets
    /// `loaded` to `Some(extensions)` (even when empty); a step that fails, times out, or
    /// gives no answer leaves `loaded` as `None`. `extra` carries the connection prelude
    /// the process runs first, and what it needs; [`SqlExecutionExtra::none`] adds nothing.
    fn execute_sql(
        &self,
        db_path: &Path,
        sql_path: &Path,
        env: &HashMap<String, String>,
        timeout: Option<Duration>,
        loaded: &mut Option<Vec<(String, ReportedExtension)>>,
        extra: SqlExecutionExtra<'_>,
    ) -> Result<StepOutput>;

    /// Execute a raw shell command.
    /// `env` contains ARC_PARAM_ and step-declared secret variables to inject into the child
    /// process environment after every variable in `strip_env` has been removed.
    /// If `capture_stdout` is true, stdout is piped and captured verbatim for `ARC_PARAM_`
    /// hand-off to downstream steps. Otherwise, when `scrubber` is non-empty, inherited stdout
    /// streams through a line-buffered scrubbing pipe.
    /// `timeout` is the maximum duration before the step is killed. Captured stdout still held
    /// open then, by a process the command left running, is a timeout too.
    #[expect(
        clippy::too_many_arguments,
        reason = "one over the limit counting `self`, and each argument is one part of how a command runs"
    )]
    fn execute_command(
        &self,
        command: &str,
        env: &HashMap<String, String>,
        strip_env: &BTreeSet<String>,
        readonly_vars: &[String],
        capture_stdout: bool,
        scrubber: Option<&crate::secrets::SecretScrubber>,
        timeout: Option<Duration>,
    ) -> Result<StepOutput>;

    /// Check that the engine CLI is available and return information about it.
    /// Returns EngineInfo with the detected version (or None if unparseable).
    fn preflight(&self) -> Result<EngineInfo>;

    /// The platform the DuckDB the steps run on installs extensions for, as
    /// `PRAGMA platform` prints it: `linux_amd64`.
    fn extension_platform(&self) -> Result<String>;

    /// Install the vetted extension `name` from `source` on the DuckDB the steps run on, without
    /// loading it, and return the installed file path (`install_path` in `duckdb_extensions()`, or
    /// the `repositories/<alias>/<name>.duckdb_extension` path for custom repositories), or `None`
    /// when no installed file is found. On a DuckDB that holds the extension already, DuckDB leaves
    /// the file as it is.
    fn install_vetted_extension(
        &self,
        name: &str,
        source: ExtensionSource,
    ) -> Result<Option<PathBuf>>;

    /// Install the build of the vetted extension `name` that `source` serves, over any file DuckDB
    /// holds for it, on the DuckDB the steps run on; then load it, and return the installed file
    /// path, or `None` when none is found. DuckDB checks an extension's signature when it loads
    /// it, so a file returned is one DuckDB loads.
    fn force_install_vetted_extension(
        &self,
        name: &str,
        source: ExtensionSource,
    ) -> Result<Option<PathBuf>>;

    /// What the DuckDB the steps run on reports of itself, and of each extension in
    /// `extensions` that `duckdb_extensions()` lists, for the run log. It installs and
    /// loads nothing. A question DuckDB does not answer gives a report with each value absent,
    /// since recording refuses no run.
    fn report(&self, extensions: &[String]) -> EngineReport;

    /// The lower-cased names and aliases of the extensions the DuckDB the steps run on reports
    /// compiled in (`install_mode = 'STATICALLY_LINKED'` in `duckdb_extensions()`). It
    /// installs and loads nothing. A question DuckDB does not answer gives an empty set, so
    /// arc skips an `INSTALL` only when the engine confirms the extension is compiled in.
    fn statically_linked_extensions(&self) -> BTreeSet<String>;

    /// Snapshot of DuckDB's extension catalog (`duckdb_extensions()`), registered extension
    /// repositories (`duckdb_extension_repositories()`), and extension search roots, queried
    /// without installing or loading anything.
    fn extension_catalog(&self) -> Result<ExtensionCatalog>;

    /// The tokens the DuckDB the steps run on reads in the SQL file holding `file`, as
    /// [`crate::duckdb_tokens::tokenize_file`] asks for them. The refusals read a SQL file
    /// from these alone, so a failure here refuses the file.
    fn tokenize(&self, file: &[u8]) -> std::result::Result<FileTokens, Refusal>;

    /// What the DuckDB the steps run on said when it could not answer `sql_tokenize` on
    /// `SELECT 1` at all, as a build without DuckDB's autocomplete extension cannot; `None`
    /// when it answered. A DuckDB that cannot be started, or answers in a way arc cannot
    /// read, is `None`, left to the check that asked it first.
    fn tokenizer_failure(&self) -> Option<String>;

    /// The DuckDB the steps run on, as a person can find it, with the version `printed`.
    fn which(&self, printed: &str) -> String;
}

/// What the DuckDB the steps run on reports, as [`Engine::report`] asks it. Each value is
/// `None` where DuckDB gives none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineReport {
    /// `SELECT version()`: `v1.5.5`.
    pub version: Option<String>,
    /// `PRAGMA platform`: `linux_amd64`.
    pub platform: Option<String>,
    /// What `duckdb_extensions()` gives for each extension asked about that it lists, by name.
    pub extensions: HashMap<String, ReportedExtension>,
}

/// What `duckdb_extensions()` gives for one extension.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReportedExtension {
    /// `install_path`: the installed file, or `(BUILT-IN)` for an extension linked into
    /// DuckDB that no `INSTALL` has fetched a file for.
    pub path: Option<PathBuf>,
    /// `installed_from`: `core`, `community`, or the address it was installed from.
    pub repository: Option<String>,
    /// `extension_version`.
    pub version: Option<String>,
}

/// The `install_path` `duckdb_extensions()` gives an extension linked into DuckDB that no
/// `INSTALL` has fetched a file for.
pub const BUILT_IN: &str = "(BUILT-IN)";

/// One row from DuckDB's `duckdb_extensions()` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatalogExtension {
    pub(crate) name: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) installed: bool,
    pub(crate) install_mode: String,
    pub(crate) installed_from: String,
    pub(crate) install_path: Option<PathBuf>,
}

/// One row from DuckDB's `duckdb_extension_repositories()` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtensionRepository {
    pub(crate) name: String,
    pub(crate) prefix: String,
    pub(crate) key_fingerprints: Vec<String>,
}

/// Extension search roots reported by DuckDB, used to resolve custom-repository extension
/// files (`<root>/<version>/<platform>/repositories/<alias>/<name>.duckdb_extension`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtensionRepoPaths {
    pub(crate) version: String,
    pub(crate) platform: String,
    pub(crate) roots: Vec<PathBuf>,
}

/// Snapshot of DuckDB's extension catalog and registered repositories, queried without
/// installing or loading anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ExtensionCatalog {
    pub(crate) extensions: Vec<CatalogExtension>,
    pub(crate) repositories: Vec<ExtensionRepository>,
    pub(crate) repo_paths: Option<ExtensionRepoPaths>,
}

impl ExtensionCatalog {
    /// Look up an extension row by `extension_name` or any entry in `aliases`, ignoring ASCII
    /// case.
    pub(crate) fn find_extension(&self, name: &str) -> Option<&CatalogExtension> {
        self.extensions.iter().find(|ext| {
            ext.name.eq_ignore_ascii_case(name)
                || ext.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
        })
    }

    /// Whether the catalog reports `name` (or an alias of it) as statically linked.
    pub(crate) fn is_statically_linked(&self, name: &str) -> bool {
        self.find_extension(name)
            .is_some_and(|ext| ext.install_mode.eq_ignore_ascii_case("STATICALLY_LINKED"))
    }

    /// Whether `duckdb_extension_repositories()` registers `query_farm` with the exact pinned
    /// prefix and the exact pinned key-fingerprint set (order-independent, no missing or extra
    /// keys).
    pub(crate) fn query_farm_repo_valid(&self) -> bool {
        let expected_keys: BTreeSet<&str> = QUERY_FARM_KEY_FINGERPRINTS.iter().copied().collect();
        self.repositories.iter().any(|repo| {
            if !repo.name.eq_ignore_ascii_case(QUERY_FARM_ALIAS) || repo.prefix != QUERY_FARM_PREFIX
            {
                return false;
            }
            let actual_keys: BTreeSet<&str> = repo
                .key_fingerprints
                .iter()
                .map(String::as_str)
                .filter(|k| !k.is_empty())
                .collect();
            actual_keys == expected_keys
        })
    }

    /// Resolve `<root>/<version>/<platform>/repositories/<repo_alias>/<name>.duckdb_extension`
    /// on disk, returning the first matching file if present.
    pub(crate) fn repo_extension_path(&self, repo_alias: &str, name: &str) -> Option<PathBuf> {
        let paths = self.repo_paths.as_ref()?;
        let file_name = format!("{name}.duckdb_extension");
        paths
            .roots
            .iter()
            .map(|root| {
                root.join(&paths.version)
                    .join(&paths.platform)
                    .join("repositories")
                    .join(repo_alias)
                    .join(&file_name)
            })
            .find(|candidate| candidate.is_file())
    }
}

/// Readiness status of a single ensured DuckDB extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtensionEnsureStatus {
    StaticallyLinked,
    AlreadyInstalled,
    Installed,
}

/// Structured refusal category for [`EnsureEvent::Refused`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnsureRefusalCode {
    Unvetted,
    PinMismatch,
    InstallFailed,
    OfflineMissing,
}

/// Outcome of ensuring one declared DuckDB extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtensionEnsureOutcome {
    pub(crate) name: String,
    /// Canonical `extension_name` reported by DuckDB's catalog (for example `"sqlite_scanner"`
    /// when a step declares its alias `"sqlite"`), used when recording `run.engine.extensions`.
    pub(crate) canonical_name: String,
    pub(crate) source: ExtensionSource,
    pub(crate) status: ExtensionEnsureStatus,
    pub(crate) install_path: Option<PathBuf>,
    pub(crate) pinned: bool,
    pub(crate) sha256: Option<String>,
    pub(crate) warnings: Vec<String>,
}

/// Lifecycle event emitted while [`ensure_declared_extensions`] validates, installs, and
/// verifies extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EnsureEvent {
    Checking {
        extension: String,
        source: ExtensionSource,
    },
    Installing {
        extension: String,
        source: ExtensionSource,
    },
    Ready(ExtensionEnsureOutcome),
    Refused {
        extension: String,
        code: EnsureRefusalCode,
        message: String,
    },
}

/// Each extension DuckDB reported loaded in the process of a SQL step or hook that passed,
/// once, in the order the run first found it, with what that process reported of it; and each
/// SQL step or hook whose process ran and gave no answer when asked.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedExtensions {
    extensions: Vec<(String, ReportedExtension)>,
    unreported: Vec<UnreportedExtensions>,
}

impl LoadedExtensions {
    /// Add each extension in `answer` the run has not found, keeping what the process that
    /// first reported one gave for it.
    pub fn add(&mut self, answer: Vec<(String, ReportedExtension)>) {
        for (name, extension) in answer {
            if !self.extensions.iter().any(|(found, _)| *found == name) {
                self.extensions.push((name, extension));
            }
        }
    }

    /// Record the outcome of executing one SQL step or hook, ignoring errors where DuckDB
    /// never ran the file (`StepExecution` or `FileRead`).
    pub(crate) fn record_result(
        &mut self,
        source: &ProtocolSql,
        result: &Result<StepOutput>,
        answer: Option<Vec<(String, ReportedExtension)>>,
    ) {
        if !matches!(
            result,
            Err(Error::StepExecution { .. } | Error::FileRead { .. })
        ) {
            self.record(source, answer);
        }
    }

    /// Record the outcome of asking one SQL step's or hook's process which extensions it
    /// loaded: `Some(found)` when the process answered, or `None` when it ran and gave no
    /// answer.
    pub(crate) fn record(
        &mut self,
        source: &ProtocolSql,
        answer: Option<Vec<(String, ReportedExtension)>>,
    ) {
        match answer {
            Some(found) => self.add(found),
            None => self.add_unreported(UnreportedExtensions {
                place: source.place.clone(),
                step: source.step.clone(),
                file: source.file.clone(),
            }),
        }
    }

    /// Record that the SQL step or hook named by `entry` ran and gave no answer, once per
    /// `place`, in run order.
    pub fn add_unreported(&mut self, entry: UnreportedExtensions) {
        if !self.unreported.iter().any(|e| e.place == entry.place) {
            self.unreported.push(entry);
        }
    }

    /// Each extension found, in the order the run first found it.
    pub fn iter(&self) -> impl Iterator<Item = &(String, ReportedExtension)> {
        self.extensions.iter()
    }

    /// Each SQL step or hook that ran and gave no answer, in run order.
    pub fn unreported(&self) -> &[UnreportedExtensions] {
        &self.unreported
    }
}

/// A value DuckDB answered, or `None` when it answered an empty one.
fn given(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_string())
}

/// One extension's answer after its tag: its name, `installed_from`, `extension_version` and
/// `install_path`, separated by tabs, or `None` when it holds fewer.
fn read_extension(fields: &str) -> Option<(String, ReportedExtension)> {
    // The path last, so a tab in it stays in it.
    let mut fields = fields.splitn(4, '\t');
    let (Some(name), Some(repository), Some(version), Some(path)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return None;
    };
    Some((
        name.to_string(),
        ReportedExtension {
            path: given(path).map(PathBuf::from),
            repository: given(repository),
            version: given(version),
        },
    ))
}

/// Read the lines [`DuckDbEngine::report`]'s question prints after [`ANSWER_MARK`]: each a tag,
/// then its values, separated by tabs. A line with a tag it does not know is skipped.
fn read_report(answers: &[String]) -> EngineReport {
    let mut report = EngineReport::default();
    for answer in answers {
        match answer.split_once('\t') {
            Some(("version", version)) => report.version = given(version),
            Some(("platform", platform)) => report.platform = given(platform),
            Some(("extension", fields)) => report.extensions.extend(read_extension(fields)),
            _ => {}
        }
    }
    report
}

/// The arguments arc gives the DuckDB CLI after a SQL step's `-f <file>`, which ask DuckDB, in
/// the step's own process and once the file has run, which extensions it loaded, and write the
/// answer to `answer` and nowhere else. `None` when `answer` holds a `'`, which a dot command
/// cannot be given inside the quotes that hold it.
///
/// The CLI runs none of them after a file that fails, so a failed step gives no answer. After
/// one that passes they leave its exit code, stdout and stderr as the file left them.
/// `.bail off` comes first, so a question DuckDB refuses does not end the process with exit 1.
/// `.timer off`, since a step's `.timer on` prints its `Run Time` line to stdout and not where
/// `.once` sends the answer. `.mode list` and `.headers off`, so each line of the answer is a
/// line [`read_loaded`] reads. And `.once` sends the answer to `answer` rather than to stdout or
/// to a file the step's own `.output` names, for the one statement after it, with what a step's
/// `.echo on` or `.changes on` prints of that statement. A setting the step leaves that refuses
/// the question prints DuckDB's refusal to stderr: `.safe_mode` refuses `.once`, and
/// `disabled_filesystems = 'LocalFileSystem'` refuses `duckdb_extensions()`. With `.once`
/// refused the answer goes where the step's output goes, and holds no line: no header, and no
/// row, since `.safe_mode` turns external access off.
fn loaded_question(answer: &Path) -> Option<Vec<String>> {
    let answer = answer.to_str().filter(|path| !path.contains('\''))?;
    // `system.main.`, so a macro named `duckdb_extensions` in the Protocol's database is not
    // what answers; and no row once a step has turned external access off, where DuckDB
    // refuses `duckdb_extensions()` itself. The trailing `done` sentinel proves DuckDB ran
    // the question and read `duckdb_extensions()`, telling a step that answered and loaded
    // nothing apart from one that gave no answer; splitting its string keeps `.echo on` from
    // echoing a matching line when external access is off.
    let question = format!(
        "SELECT '{ANSWER_MARK}extension' || chr(9) || extension_name || chr(9) || coalesce(installed_from, '') || chr(9) || coalesce(extension_version, '') || chr(9) || coalesce(install_path, '') FROM system.main.duckdb_extensions() WHERE loaded AND current_setting('enable_external_access')::BOOLEAN UNION ALL SELECT '{ANSWER_MARK}' || 'done' WHERE current_setting('enable_external_access')::BOOLEAN AND (SELECT count(*) >= 0 FROM system.main.duckdb_extensions());"
    );
    let once = format!(".once '{answer}'");
    let commands = [
        ".bail off",
        ".timer off",
        ".mode list",
        ".headers off",
        &once,
        &question,
    ];
    Some(
        commands
            .iter()
            .flat_map(|command| ["-c".to_string(), command.to_string()])
            .collect(),
    )
}

/// What [`loaded_question`] wrote: `Some(extensions)` in the order DuckDB listed them when
/// the completion sentinel is present (even if `extensions` is empty), or `None` when DuckDB
/// gave no answer.
fn read_loaded(answer: &str) -> Option<Vec<(String, ReportedExtension)>> {
    let done = format!("{ANSWER_MARK}done");
    let tag = format!("{ANSWER_MARK}extension\t");
    let mut answered = false;
    let mut extensions = Vec::new();
    for line in answer.lines() {
        if line == done {
            answered = true;
        } else if let Some(fields) = line.strip_prefix(tag.as_str())
            && let Some(ext) = read_extension(fields)
        {
            extensions.push(ext);
        }
    }
    answered.then_some(extensions)
}

/// How many candidate names [`AnswerDir::create_unique`] tries when an earlier entry already
/// exists at the path.
const MAX_ANSWER_DIR_ATTEMPTS: usize = 64;

/// Per-call OS-seeded 64-bit value used to make temporary directory names unpredictable and
/// immune to stale directories left behind after a reused PID.
fn random_nonce() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// A directory of arc's own, outside the Protocol's, that a SQL step's process writes its
/// answer into, removed with everything in it when this is dropped. A check writes its
/// wrapper and reads its answer in one too.
pub(crate) struct AnswerDir(PathBuf);

impl AnswerDir {
    /// A new, empty directory under the system's temporary directory, or `None` when arc cannot
    /// make one. Each candidate includes a per-call random nonce and retries past any path that
    /// already exists (such as a directory left by an earlier SIGKILLed arc whose PID was
    /// reused), so a stale directory cannot collide with a fresh run.
    pub(crate) fn new() -> Option<Self> {
        Self::new_in(&std::env::temp_dir())
    }

    fn new_in(parent: &Path) -> Option<Self> {
        Self::create_unique(parent, |n| {
            format!(
                "arc-loaded-{}-{n}-{:016x}",
                std::process::id(),
                random_nonce()
            )
        })
    }

    fn create_unique(parent: &Path, mut make_name: impl FnMut(u64) -> String) -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        for _ in 0..MAX_ANSWER_DIR_ATTEMPTS {
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = parent.join(make_name(n));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Some(AnswerDir(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }

    /// The file the step's process writes its answer to.
    fn file(&self) -> PathBuf {
        self.0.join("loaded")
    }

    /// The directory itself.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Tighten this directory to owner-only (`0700` on Unix) and create a new file
    /// `name` inside it with mode `0600` (failing if it already exists).
    pub(crate) fn write_private_file(
        &self,
        name: &str,
        contents: &[u8],
    ) -> std::io::Result<PathBuf> {
        #[cfg(unix)]
        std::fs::set_permissions(&self.0, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let path = self.0.join(name);
        write_private(&path, contents)?;
        Ok(path)
    }
}

impl Drop for AnswerDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a SQL step's DuckDB process needs beyond its own file to reach the Protocol's
/// connections: the session prelude it runs first, the variables and files the prelude
/// reads, and the secret values nothing it prints may carry. [`SqlExecutionExtra::none`]
/// for a Protocol with no connection, which runs exactly as it did before connections.
#[derive(Clone, Copy)]
pub(crate) struct SqlExecutionExtra<'a> {
    /// The prelude's statements, run in the same process before the step's own.
    pub prelude_sql: Option<&'a str>,
    /// Variables the prelude reads, set on the DuckDB process and on nothing else.
    pub env_vars: &'a BTreeMap<String, String>,
    /// Files written at mode 0600 in the process's temporary directory, each path bound to
    /// its variable, and removed when the process exits.
    pub temp_files: &'a [crate::connection::PreludeTempFile],
    /// Values replaced by `[redacted]` in anything the process prints that arc keeps.
    pub secrets_to_scrub: &'a [String],
    /// Declared extensions to preload via `-cmd` before `-f <sql_path>`.
    pub preload_extensions: &'a [String],
    /// Declared secret environment variables stripped from the DuckDB child process before
    /// `env` and `env_vars` are applied.
    pub strip_env_vars: &'a BTreeSet<String>,
    /// Central run-level secret scrubber applied to streamed DuckDB stderr alongside the
    /// SQL prelude forms in `secrets_to_scrub`.
    pub scrubber: Option<&'a crate::secrets::SecretScrubber>,
}

impl SqlExecutionExtra<'static> {
    /// No prelude, no variables, no files and nothing to scrub.
    pub(crate) fn none() -> Self {
        static NO_VARS: BTreeMap<String, String> = BTreeMap::new();
        static NO_STRIP: BTreeSet<String> = BTreeSet::new();
        SqlExecutionExtra {
            prelude_sql: None,
            env_vars: &NO_VARS,
            temp_files: &[],
            secrets_to_scrub: &[],
            preload_extensions: &[],
            strip_env_vars: &NO_STRIP,
            scrubber: None,
        }
    }
}

/// A connection credential shorter than this is too likely to match ordinary text by
/// chance (`1`, `on`), so it is not scrubbed. The heuristic secrets a published run log is
/// refused for keep their own, longer floor there.
pub(crate) const MIN_SCRUBBED_LEN: usize = 4;

/// A value arc did not write itself but treats as a secret (a dotenv value whose name looks
/// secret, a credential an extension reads from the environment) shorter than this is too
/// likely to match by chance (`true`, `1`), so it is neither scrubbed nor refused in a
/// published record.
pub(crate) const MIN_HEURISTIC_SECRET_LEN: usize = 8;

/// What stands in for a secret value scrubbed from text arc keeps or prints.
pub(crate) const SCRUBBED: &str = "[redacted]";

/// Every form a credential takes in the session prelude, as DuckDB may print it back: as
/// resolved, as a SQL string literal writes it (`'` doubled), as a libpq connection
/// string writes it (`\` and `'` escaped with `\`), and that connection string inside a
/// SQL literal. A credential over several lines (a service-account file) also goes line
/// by line, since DuckDB's output is scrubbed a line at a time.
fn secret_forms(secrets: &[String]) -> Vec<String> {
    let mut forms: Vec<String> = Vec::new();
    for secret in secrets {
        let conninfo = secret.replace('\\', "\\\\").replace('\'', "\\'");
        let mut add = |form: String| {
            if form.len() >= MIN_SCRUBBED_LEN && !forms.contains(&form) {
                forms.push(form);
            }
        };
        add(secret.clone());
        add(secret.replace('\'', "''"));
        add(conninfo.clone());
        add(conninfo.replace('\'', "''"));
        if secret.contains('\n') {
            for line in secret.lines() {
                add(line.trim().to_string());
            }
        }
    }
    // The longest first, so a form holding a shorter one goes whole.
    forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
    forms
}

/// `text` with every form of every value in `secrets` ([`secret_forms`]) at least
/// [`MIN_SCRUBBED_LEN`] long replaced by [`SCRUBBED`].
pub(crate) fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    scrub_forms(text, &secret_forms(secrets))
}

fn scrub_forms(text: &str, forms: &[String]) -> String {
    let mut out = text.to_string();
    for form in forms {
        if out.contains(form.as_str()) {
            out = out.replace(form.as_str(), SCRUBBED);
        }
    }
    out
}

/// `error` with what DuckDB printed scrubbed of `secrets`, as [`scrub_secrets`] does, so
/// neither the terminal, the run log nor `arc test`'s error file is handed one.
pub(crate) fn scrub_error(error: Error, secrets: &[String]) -> Error {
    match error {
        Error::StepFailed { step, code, stderr } => Error::StepFailed {
            step,
            code,
            stderr: scrub_secrets(&stderr, secrets),
        },
        Error::SourceAnswered {
            step,
            answer,
            message,
        } => Error::SourceAnswered {
            step,
            answer,
            message: scrub_secrets(&message, secrets),
        },
        other => other,
    }
}

/// Write `contents` to `path` readable by its owner only, failing if anything is there.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    std::io::Write::write_all(&mut file, contents)
}

/// The file a step's process runs when it has a prelude: the prelude, with what its
/// statements print sent to a file of `answer`'s and not to the step's output, then the
/// step's own SQL. One file, so a failing prelude statement stops the process before the
/// step, and the step's statements keep their own line numbers (DuckDB counts a
/// statement's lines from its start). Written at mode 0600, since the prelude holds
/// secrets; `answer` removes it when the process is done.
const PRELUDE_ATTACHING_PREFIX: &str = "__arc_attaching:";
const PRELUDE_ATTACHED_MARKER: &str = "__arc_attached";

/// Extract the unquoted alias `<name>` from a prelude `ATTACH ... AS "<name>"...;` line.
fn prelude_attach_alias(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with("ATTACH ") {
        return None;
    }
    let after_as = trimmed.split_once(" AS \"")?.1;
    let mut name = String::new();
    let mut chars = after_as.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.peek() == Some(&'"') {
                chars.next();
                name.push('"');
            } else {
                return (!name.is_empty()).then_some(name);
            }
        } else {
            name.push(c);
        }
    }
    None
}

/// If `prelude.out` stopped inside an `ATTACH` statement (before its matching
/// [`PRELUDE_ATTACHED_MARKER`]), return the name of the connection that was being attached.
fn failing_prelude_connection(answer: &AnswerDir) -> Option<String> {
    let text = std::fs::read_to_string(answer.path().join("prelude.out")).ok()?;
    let mut current = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == PRELUDE_ATTACHED_MARKER {
            current = None;
        } else if let Some(name) = trimmed.strip_prefix(PRELUDE_ATTACHING_PREFIX)
            && !name.is_empty()
        {
            current = Some(name.to_string());
        }
    }
    current
}

/// Prefix DuckDB's stderr with the failing prelude connection name without single quotes so
/// [`crate::manifest::duckdb_error_is`] and [`crate::manifest::RetryPolicy::retries`] still
/// classify DuckDB's error header (`IO Error:`, `Connection Error:`, `Network Error:`, …).
fn prefix_failing_connection(conn: &str, stderr: &str) -> String {
    format!("connection {conn}: {stderr}")
}

fn write_prelude_step(
    answer: &AnswerDir,
    prelude: &str,
    step_sql: &[u8],
) -> std::io::Result<PathBuf> {
    let printed = answer.path().join("prelude.out");
    let mut text = Vec::new();
    // A path holding a quote cannot be named to `.output`; the prelude's results (a
    // `Success` row per secret) then reach the step's output, which holds no secret.
    let redirect = printed.to_str().filter(|p| !p.contains('\''));
    if let Some(path) = redirect {
        text.extend_from_slice(format!(".output '{path}'\n").as_bytes());
    }
    for line in prelude.lines() {
        let alias = redirect.and_then(|_| prelude_attach_alias(line));
        if let Some(ref alias) = alias {
            text.extend_from_slice(
                format!(".print {PRELUDE_ATTACHING_PREFIX}{alias}\n").as_bytes(),
            );
        }
        text.extend_from_slice(line.as_bytes());
        text.push(b'\n');
        if alias.is_some() {
            text.extend_from_slice(format!(".print {PRELUDE_ATTACHED_MARKER}\n").as_bytes());
        }
    }
    if redirect.is_some() {
        text.extend_from_slice(b".output\n");
    }
    text.extend_from_slice(step_sql);
    let path = answer.path().join("step.sql");
    write_private(&path, &text)?;
    Ok(path)
}

/// A SQL step's standard error, streamed to the terminal as it arrives by a reader thread
/// that keeps all of it, for the error of a step that fails. The thread leaves the caller
/// free to watch the step's time limit while DuckDB runs.
struct SqlStderr {
    kept: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl SqlStderr {
    /// Take `child`'s piped standard error and start streaming it, scrubbed of `secrets`: a
    /// prelude statement DuckDB refuses to parse is quoted back with its secret. When
    /// `secrets` holds a form worth scrubbing ([`secret_forms`]), or `scrubber` a value, each
    /// complete line is scrubbed and printed as soon as it arrives, and a trailing partial
    /// line when the process closes its stderr. A credential spanning several lines is
    /// matched line by line, since [`secret_forms`] holds each of its lines.
    fn start(
        child: &mut std::process::Child,
        secrets: &[String],
        scrubber: Option<&crate::secrets::SecretScrubber>,
    ) -> Self {
        let forms = secret_forms(secrets);
        let scrubber = scrubber.filter(|s| !s.is_empty()).cloned();
        let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (done_tx, done) = std::sync::mpsc::channel::<()>();
        let Some(mut pipe) = child.stderr.take() else {
            return SqlStderr { kept, done };
        };
        let shared = std::sync::Arc::clone(&kept);
        std::thread::spawn(move || {
            let emit = |text: &[u8]| {
                let _ = std::io::Write::write_all(&mut std::io::stderr(), text);
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(text);
            };
            let scrubs = !forms.is_empty() || scrubber.is_some();
            let emit_scrubbed = |line: &[u8]| {
                let mut text = scrub_forms(&String::from_utf8_lossy(line), &forms);
                if let Some(scrubber) = &scrubber {
                    text = scrubber.scrub(&text);
                }
                emit(text.as_bytes());
            };
            let mut buf = [0u8; 4096];
            let mut pending: Vec<u8> = Vec::new();
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) if !scrubs => emit(&buf[..n]),
                    Ok(n) => {
                        pending.extend_from_slice(&buf[..n]);
                        // Each whole line (or `\r`-terminated progress segment) goes out as soon as it is in, scrubbed.
                        while let Some(end) =
                            pending.iter().position(|b| *b == b'\n' || *b == b'\r')
                        {
                            let line: Vec<u8> = pending.drain(..=end).collect();
                            emit_scrubbed(&line);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if !pending.is_empty() {
                emit_scrubbed(&pending);
            }
            let _ = done_tx.send(());
        });
        SqlStderr { kept, done }
    }

    /// What the child wrote, scrubbed, once it has exited: waits up to `limit` for the pipe
    /// to close, then takes what came. A process the step left behind holds the pipe open.
    fn finish(self, limit: Duration) -> String {
        let _ = self.done.recv_timeout(limit);
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&kept).into_owned()
    }
}

/// How long a timed-out process has to stop after it is asked before it is killed.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Stop a timed-out `child` and every program it started, found with `ps`, returning once
/// they have all exited. For a program such as uvr that starts the real work as a child of
/// its own and, asked to stop, leaves it running. They are asked first (SIGTERM), and
/// whatever has not exited after `STOP_GRACE` is killed. Where `ps` is missing only
/// `child` is stopped.
///
/// They stay in arc's own process group, so that Ctrl-C still reaches them.
pub(crate) fn stop_with_descendants(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // SAFETY: `kill` takes no pointers.
        let signal = |pid: u32, signal: libc::c_int| {
            libc::pid_t::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, signal) } == 0)
        };
        // Held still while its children are listed, so it cannot start another meanwhile.
        signal(child.id(), libc::SIGSTOP);
        let listed = std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,ppid="])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        let mut running = descendants(&listed, child.id());
        for &pid in &running {
            signal(pid, libc::SIGTERM);
        }
        signal(child.id(), libc::SIGTERM);
        signal(child.id(), libc::SIGCONT);
        let asked = Instant::now();
        loop {
            let exited = matches!(child.try_wait(), Ok(Some(_)));
            // Signal 0 only asks whether the process is there.
            running.retain(|&pid| signal(pid, 0));
            if exited && running.is_empty() {
                return;
            }
            if asked.elapsed() >= STOP_GRACE {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for &pid in &running {
            signal(pid, libc::SIGKILL);
        }
        // Sends nothing if `child` was reaped above: its id may be another program's by now.
        let _ = child.kill();
        let _ = child.wait();
        // A kill takes a moment to land.
        let killed = Instant::now();
        while running.iter().any(|&pid| signal(pid, 0)) && killed.elapsed() < STOP_GRACE {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(not(unix))]
    stop(child);
}

/// The processes `root` started, and those they started, in a `ps` listing of each
/// process's id and its parent's.
#[cfg(unix)]
fn descendants(listed: &str, root: u32) -> Vec<u32> {
    let pairs: Vec<(u32, u32)> = listed
        .lines()
        .filter_map(|line| {
            let mut ids = line.split_whitespace().map(str::parse::<u32>);
            Some((ids.next()?.ok()?, ids.next()?.ok()?))
        })
        .collect();
    let mut found = vec![root];
    let mut at = 0;
    while let Some(&parent) = found.get(at) {
        for &(pid, ppid) in &pairs {
            if ppid == parent && !found.contains(&pid) {
                found.push(pid);
            }
        }
        at += 1;
    }
    found.split_off(1)
}

#[cfg(all(test, unix))]
mod descendants_tests {
    use super::descendants;

    #[test]
    fn a_process_and_all_it_started_are_found_and_no_other() {
        // 30 is listed before its parent, 20; 50 is another program's; 10 is its own parent.
        let listed = "  30 20\n10 10\n 20 10\n50 1\n40 30\nnot a line\n60 5\n";
        assert_eq!(descendants(listed, 10), [20, 30, 40]);
        assert_eq!(descendants(listed, 40), [0u32; 0]);
        assert_eq!(descendants("", 10), [0u32; 0]);
    }

    /// Start `script` in `sh`, and wait until it has printed a line to say it is ready.
    #[cfg(unix)]
    fn started(script: &str) -> std::process::Child {
        use std::io::BufRead;
        let mut child = std::process::Command::new("sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        child
    }

    #[cfg(unix)]
    #[test]
    fn a_program_with_no_children_that_ignores_the_request_is_killed() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = started("trap '' TERM; echo ready; exec sleep 30");
        super::stop_with_descendants(&mut child);
        let status = child.try_wait().unwrap().expect("still running");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_heeds_the_request_is_left_to_finish() {
        let mut child =
            started("trap 'sleep 0.3; exit 7' TERM; echo ready; while :; do sleep 0.05; done");
        let asked = std::time::Instant::now();
        super::stop_with_descendants(&mut child);
        assert!(
            asked.elapsed() < super::STOP_GRACE,
            "waited on after it exited"
        );
        let status = child.try_wait().unwrap().expect("still running");
        assert_eq!(status.code(), Some(7));
    }
}

/// Stop a timed-out `child` and reap it. It is asked first (SIGTERM), so `arc shell` can
/// stop the programs its line started, which a kill of the shell alone would leave
/// running; whatever has not exited after [`STOP_GRACE`] is killed.
fn stop(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `kill` takes no pointers; `pid` is this child's, not yet reaped.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let asked = Instant::now();
        while asked.elapsed() < STOP_GRACE {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = child.kill();
    let _ = child.wait(); // Reap the killed process.
}

/// Wait for a child process with an optional timeout.
/// Polls try_wait() at ~100ms intervals. On timeout, asks the child to stop (SIGTERM) and
/// kills it if it has not exited after [`STOP_GRACE`].
/// `pub(crate)` so the operator subprocess substrate shares the identical
/// stop-on-deadline semantics (the uv-run operators: splink, gleif).
pub(crate) fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Option<Duration>,
    step_name: &str,
) -> Result<std::process::ExitStatus> {
    wait_or_stop(child, timeout, step_name, stop)
}

/// [`wait_with_timeout`], stopping whatever the child started as well.
pub(crate) fn wait_with_timeout_on_all(
    child: &mut std::process::Child,
    timeout: Option<Duration>,
    step_name: &str,
) -> Result<std::process::ExitStatus> {
    wait_or_stop(child, timeout, step_name, stop_with_descendants)
}

fn wait_or_stop(
    child: &mut std::process::Child,
    timeout: Option<Duration>,
    step_name: &str,
    stop: fn(&mut std::process::Child),
) -> Result<std::process::ExitStatus> {
    let Some(deadline_duration) = timeout else {
        // No timeout — wait normally.
        return child.wait().map_err(|e| Error::StepExecution {
            step: step_name.to_string(),
            source: e,
        });
    };

    let deadline = Instant::now() + deadline_duration;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    stop(child);
                    return Err(Error::StepTimeout {
                        step: step_name.to_string(),
                    });
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return Err(Error::StepExecution {
                    step: step_name.to_string(),
                    source: e,
                });
            }
        }
    }
}

/// Names the DuckDB executable arc runs. A program that ships arc sets it, because an
/// app started outside a login shell does not see the PATH a terminal user has.
pub const DUCKDB_BIN_ENV: &str = "ARC_DUCKDB_BIN";

/// The DuckDB versions arc is tested on. Enforced on every run with a SQL step, whether or
/// not the manifest states an `engine_version:`; a manifest's constraint narrows this and
/// never widens it. It starts at [`OLDEST_ENGINE`].
pub const SUPPORTED_ENGINE_RANGE: &str = ">=2.0, <3";

/// The oldest DuckDB arc accepts, where [`SUPPORTED_ENGINE_RANGE`] starts: the major release
/// of the DuckDB library arc links. arc links DuckDB 2.0, and a database file it creates
/// carries a storage version a 1.x DuckDB refuses to open, so no override reaches below
/// this. arc 0.2.1 is the release for DuckDB 1.5.
pub const OLDEST_ENGINE: &str = "2.0.0";

/// The DuckDB release arc is tested on, which a message naming DuckDB's installer pins.
/// `scripts/check_duckdb_version.py` fails when it differs from the version Cargo.lock links,
/// as it does for `DUCKDB_RECOMMENDED` in `scripts/install.sh` and CI's `DUCKDB_VERSION`.
pub const DUCKDB_RECOMMENDED: &str = "v2.0.1";

/// How to install DuckDB's release build, which has the autocomplete extension arc reads
/// tokens from and downloads community extensions, pinned to [`DUCKDB_RECOMMENDED`]: DuckDB's
/// own installer, then the `PATH` entry or [`DUCKDB_BIN_ENV`] that has arc run it.
///
/// The installer always puts a pinned version in `~/.duckdb/cli/<version>`; it moves
/// `~/.duckdb/cli/latest` there only while that version is DuckDB's newest release, so the
/// directory named is the version's own.
pub(crate) fn release_install_fix() -> String {
    let version = DUCKDB_RECOMMENDED.trim_start_matches('v');
    let dir = format!("~/.duckdb/cli/{version}");
    format!(
        "Install DuckDB's release build with DuckDB's own installer, pinned to the version arc \
         is tested on: `curl https://install.duckdb.org | DUCKDB_VERSION={version} sh`, which \
         installs it to {dir}. Then put {dir} first on PATH, or set {DUCKDB_BIN_ENV}={dir}/duckdb."
    )
}

/// Why a DuckDB whose tokenizer does not answer cannot be read, naming it as `which` does,
/// from `error`, what it said. Built without DuckDB's autocomplete extension is said as fact
/// only when DuckDB's error names that extension or `sql_tokenize`; any other error is
/// quoted, on one line: DuckDB's error can run to several (its message, a blank line, then
/// `LINE 1:` and a caret), and the refusal and the warning that quote it are one line each.
pub(crate) fn no_tokenizer_cause(which: &str, error: &str) -> String {
    let lower = error.to_lowercase();
    let why = if lower.contains("autocomplete") || lower.contains("sql_tokenize") {
        "cannot read SQL into tokens, because it was built without DuckDB's autocomplete \
         extension"
            .to_string()
    } else {
        format!(
            "could not answer DuckDB's tokenizer, `sql_tokenize`, and said \"{}\"",
            one_line(error)
        )
    };
    format!("{which} {why}. arc needs those tokens to check what each SQL step installs.")
}

/// `text` on one line: each line trimmed, blank lines dropped, and the rest joined by a space.
fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The DuckDB `program` names, as a person can find it, with the version it printed, as
/// the subject of a sentence: the path `ARC_DUCKDB_BIN` gives, or the file the search path
/// finds for `duckdb`. A printed version holds brackets of its own, so it is quoted:
/// "the duckdb on PATH, `/usr/bin/duckdb`, which prints `v2.0.0 (Cyanoptera) d54cbbe3df`,".
pub(crate) fn which_duckdb(program: &DuckDbProgram, printed: &str) -> String {
    let path = match program {
        DuckDbProgram::Told(path) | DuckDbProgram::Given(path) => Some(path.clone()),
        DuckDbProgram::SearchPath => on_search_path("duckdb"),
    };
    let mut which = match program {
        DuckDbProgram::Told(_) => format!("the DuckDB {DUCKDB_BIN_ENV} names"),
        DuckDbProgram::Given(_) => "the named DuckDB".to_string(),
        DuckDbProgram::SearchPath => "the duckdb on PATH".to_string(),
    };
    if let Some(path) = &path {
        which.push_str(&format!(", `{}`", path.display()));
    }
    let printed = printed.trim();
    if !printed.is_empty() {
        which.push_str(&format!(", which prints `{printed}`,"));
    } else if path.is_some() {
        which.push(',');
    }
    which
}

/// The first file called `name` on `PATH` that the user may run, as the operating system
/// would find it.
fn on_search_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|meta| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    meta.is_file() && meta.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                {
                    meta.is_file()
                }
            })
        })
}

/// What `program --version` printed, trimmed, or nothing when it printed nothing or failed.
// Read by the graph-only warning, which the lib's tests do not start a DuckDB for.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn printed_version(program: &DuckDbProgram) -> String {
    program
        .command()
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The commit of each DuckDB release arc knows, by release tag. A development build, such as
/// Homebrew's, is built from a release's commit and prints a pre-release version with that
/// commit after it; [`parse_engine_version`] takes it for the release when the two match.
const RELEASE_COMMITS: [(&str, &str); 2] = [
    ("2.0.0", "d54cbbe3df17e8e5ce68312f483b4155836112aa"),
    ("2.0.1", "8d78114e90a53823803660bf821f6073ac87da8c"),
];

/// Set to any non-empty value, lifts [`SUPPORTED_ENGINE_RANGE`] for a person who accepts
/// an engine arc was not tested on. The run warns, and a manifest's own `engine_version:`
/// still refuses what it refused before.
pub const ALLOW_UNTESTED_ENGINE_ENV: &str = "ARC_ALLOW_UNTESTED_ENGINE";

/// Whether [`ALLOW_UNTESTED_ENGINE_ENV`] is set to a non-empty value. The engine check and the
/// check on the version a token answer came from both read it here, so the one variable lifts
/// both: a DuckDB 3.x the override runs is also one whose tokens arc reads.
pub(crate) fn untested_engine_allowed() -> bool {
    std::env::var_os(ALLOW_UNTESTED_ENGINE_ENV).is_some_and(|v| !v.is_empty())
}

/// Validates an explicit DuckDB path (`ARC_DUCKDB_BIN` or `ReadOptions::duckdb`),
/// making a relative path absolute and checking that it is an executable file.
pub(crate) fn validate_duckdb_path(path: &Path) -> std::result::Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("it is empty".to_string());
    }
    let path_abs = std::path::absolute(path).map_err(|e| e.to_string())?;
    let meta = std::fs::metadata(&path_abs).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err("not executable".to_string());
        }
    }
    Ok(path_abs)
}

/// The DuckDB executable arc runs: the one `ARC_DUCKDB_BIN` names when it is set, else
/// `duckdb` found on the search path.
///
/// A set variable is final. When it names something that is not an executable file the
/// run is refused and PATH is not consulted, so a told engine can never silently become
/// a different install. A relative value is made absolute against the working directory,
/// because a bare file name handed to `Command::new` is itself a PATH lookup.
pub(crate) fn duckdb_program() -> Result<DuckDbProgram> {
    match std::env::var_os(DUCKDB_BIN_ENV) {
        None => Ok(DuckDbProgram::SearchPath),
        Some(raw) => {
            let path = PathBuf::from(raw);
            let path_abs =
                validate_duckdb_path(&path).map_err(|reason| Error::EngineBinInvalid {
                    var: DUCKDB_BIN_ENV,
                    path,
                    reason,
                })?;
            Ok(DuckDbProgram::Told(path_abs))
        }
    }
}

/// Where the DuckDB executable came from, so a failure can name the route that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DuckDbProgram {
    /// `ARC_DUCKDB_BIN`, made absolute.
    Told(PathBuf),
    /// An explicit path passed by a caller (such as `ReadOptions::duckdb`), made absolute.
    // Constructed by `introspect::resolve_duckdb_program`, which only runs outside lib tests.
    #[cfg_attr(test, allow(dead_code))]
    Given(PathBuf),
    /// `duckdb`, resolved on PATH by the operating system.
    SearchPath,
}

/// The variable the DuckDB 2.0 shell reads to decide it is being run by an agent. Set by
/// the harness an agent works in (`AI_AGENT`, `CLAUDECODE` and the like), it turns the shell's
/// output into markdown and adds a banner on stderr, which arc cannot read as DuckDB's
/// answer. `0` turns it off.
pub(crate) const AGENT_MODE_ENV: &str = "DUCKDB_AGENT_MODE";

impl DuckDbProgram {
    /// A command for this DuckDB, run out of agent mode ([`AGENT_MODE_ENV`]). Every DuckDB
    /// process arc starts itself is built here.
    pub(crate) fn command(&self) -> Command {
        let mut command = match self {
            DuckDbProgram::Told(path) | DuckDbProgram::Given(path) => Command::new(path),
            DuckDbProgram::SearchPath => Command::new("duckdb"),
        };
        command.env(AGENT_MODE_ENV, "0");
        command
    }

    /// The program as a person reads it: the path told, else `duckdb`.
    pub(crate) fn display_name(&self) -> String {
        match self {
            DuckDbProgram::Told(path) | DuckDbProgram::Given(path) => {
                path.to_string_lossy().into_owned()
            }
            DuckDbProgram::SearchPath => "duckdb".to_string(),
        }
    }
}

/// Whether `name` is one arc writes into an `INSTALL` as it is: ASCII letters, digits and
/// `_`, and not empty.
fn is_plain_extension_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// What arc prints before each value it asks DuckDB for, so a line a `~/.duckdbrc` prints
/// is not read as the answer.
const ANSWER_MARK: &str = "arc-answer:";

/// Run `sql` on an in-memory DuckDB, as a step's DuckDB is started and with no Protocol
/// database, and return each value it printed after [`ANSWER_MARK`]. `what` names the
/// question in the error when DuckDB exits non-zero.
fn ask_duckdb(sql: &str, what: &str) -> Result<Vec<String>> {
    ask_duckdb_with(&duckdb_program()?, sql, what)
}

fn ask_duckdb_with(program: &DuckDbProgram, sql: &str, what: &str) -> Result<Vec<String>> {
    let output = program
        .command()
        .args(["-noheader", "-list", "-c", sql])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::EngineQuery {
            what: what.to_string(),
            reason: e.to_string(),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::EngineQuery {
            what: what.to_string(),
            reason: format!("it exited with {}: {}", output.status, stderr.trim()),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix(ANSWER_MARK))
        .map(str::to_string)
        .collect())
}

/// The lower-cased names and aliases of the extensions `program` reports compiled in
/// (`install_mode = 'STATICALLY_LINKED'` in `duckdb_extensions()`).
fn statically_linked_extensions_of(program: &DuckDbProgram) -> BTreeSet<String> {
    let sql = format!(
        "SELECT '{ANSWER_MARK}' || lower(name) FROM (\
            SELECT extension_name AS name FROM system.main.duckdb_extensions() \
            WHERE install_mode = 'STATICALLY_LINKED' \
            UNION \
            SELECT unnest(aliases) AS name FROM system.main.duckdb_extensions() \
            WHERE install_mode = 'STATICALLY_LINKED'\
        ) ORDER BY name;"
    );
    ask_duckdb_with(program, &sql, "report its statically linked extensions")
        .map(|answers| {
            answers
                .into_iter()
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// DuckDB CLI engine implementation. It resolves its executable on every call through
/// [`duckdb_program`], so the version preflight and the SQL steps reach the same one.
pub struct DuckDbEngine;

impl Engine for DuckDbEngine {
    fn execute_sql(
        &self,
        db_path: &Path,
        sql_path: &Path,
        env: &HashMap<String, String>,
        timeout: Option<Duration>,
        loaded: &mut Option<Vec<(String, ReportedExtension)>>,
        extra: SqlExecutionExtra<'_>,
    ) -> Result<StepOutput> {
        let step_name = sql_path.display().to_string();
        // Removed when this returns, whichever way it returns, with the prelude and every
        // temporary file written into it.
        let answer = AnswerDir::new();
        let question = answer
            .as_ref()
            .and_then(|answer| loaded_question(&answer.file()))
            .unwrap_or_default();
        let unwritable = |e: std::io::Error| Error::StepExecution {
            step: step_name.clone(),
            source: std::io::Error::new(
                e.kind(),
                format!("arc could not write the session prelude to a temporary directory: {e}"),
            ),
        };
        let mut connection_env: Vec<(String, std::ffi::OsString)> = extra
            .env_vars
            .iter()
            .map(|(k, v)| (k.clone(), v.into()))
            .collect();
        let mut run_path = sql_path.to_path_buf();
        if extra.prelude_sql.is_some() || !extra.temp_files.is_empty() {
            let Some(answer) = answer.as_ref() else {
                return Err(unwritable(std::io::Error::other(
                    "no temporary directory could be made",
                )));
            };
            #[cfg(unix)]
            std::fs::set_permissions(
                answer.path(),
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )
            .map_err(unwritable)?;
            for (i, file) in extra.temp_files.iter().enumerate() {
                let path = answer.path().join(format!("connection-{i}"));
                write_private(&path, file.contents.as_bytes()).map_err(unwritable)?;
                connection_env.push((file.env_var.clone(), path.into_os_string()));
            }
            if let Some(prelude) = extra.prelude_sql {
                let step_sql = std::fs::read(sql_path).map_err(|e| Error::FileRead {
                    path: sql_path.to_path_buf(),
                    source: e,
                })?;
                run_path = write_prelude_step(answer, prelude, &step_sql).map_err(unwritable)?;
            }
        }
        // Run before the step's file, so the step's own `extra_http_headers` still wins, and
        // only for a step that can reach the network: setting the header loads httpfs, which
        // a step reading only local data would otherwise load, and record, for nothing. The
        // step's own SQL decides, and the prelude only where it attaches something over HTTP
        // or an object store, not wherever it holds a `://`. A value that cannot go in a
        // header refused the run before any step, so here, as at every other request, such a
        // value is left out.
        let caller = crate::user_agent::caller()
            .ok()
            .flatten()
            .filter(|_| {
                extra
                    .prelude_sql
                    .is_some_and(crate::user_agent::prelude_may_reach_network)
                    || std::fs::read_to_string(sql_path)
                        .is_ok_and(|sql| crate::user_agent::sql_may_reach_network(&sql))
            })
            .map(|caller| vec!["-cmd".to_string(), crate::user_agent::duckdb_sql(&caller)])
            .unwrap_or_default();
        let preload = preload_cmd_args(extra.preload_extensions)?;
        let prelude_forms = secret_forms(extra.secrets_to_scrub);
        let active_scrubber = extra.scrubber.filter(|s| !s.is_empty());
        let pipe_scrubbed_stdout = !prelude_forms.is_empty() || active_scrubber.is_some();
        let mut cmd = duckdb_program()?.command();
        crate::secrets::strip_secret_vars(&mut cmd, extra.strip_env_vars);
        let mut child = cmd
            .arg(db_path)
            .args(caller)
            .args(preload)
            .arg("-f")
            .arg(&run_path)
            .args(question)
            // Every name arc adds here starts `ARC_` (a parameter is `ARC_PARAM_<NAME>`), so
            // nothing a Protocol declares sets `PATH` or `DUCKDB_AGENT_MODE` for the step: it
            // runs the DuckDB arc asked for the version and the file's tokens.
            .envs(env)
            // What the connection prelude reads (a token, a credentials file's path), set on
            // this process only.
            .envs(connection_env)
            .stdout(if pipe_scrubbed_stdout {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::StepExecution {
                step: step_name.clone(),
                source: e,
            })?;

        let scrubbed_stdout = if pipe_scrubbed_stdout {
            let scrubber = active_scrubber.cloned().unwrap_or_default();
            let pre_max_len = prelude_forms.first().map_or(0, String::len);
            let pre_scrub = (!prelude_forms.is_empty()).then(|| {
                let forms = prelude_forms;
                Box::new(move |text: &str| scrub_forms(text, &forms)) as crate::secrets::PreScrubFn
            });
            Some(crate::secrets::ScrubbedStdout::start_with_transform(
                &mut child,
                scrubber,
                pre_max_len,
                pre_scrub,
            ))
        } else {
            None
        };

        let stderr = SqlStderr::start(&mut child, extra.secrets_to_scrub, extra.scrubber);
        let waited = wait_with_timeout(&mut child, timeout, &step_name);
        // A failure's text is its error, so it waits longer for the whole of it.
        let failed = waited.as_ref().is_ok_and(|status| !status.success());
        let stderr = stderr.finish(if failed { STDERR_GRACE } else { STDERR_SETTLE });
        let status = waited?;

        if !status.success() {
            if let Some(out) = scrubbed_stdout {
                out.wait(STDERR_GRACE);
            }
            let stderr = match answer.as_ref().and_then(failing_prelude_connection) {
                Some(conn) => prefix_failing_connection(&conn, &stderr),
                None => stderr,
            };
            let code = status.code().unwrap_or(1);
            return Err(Error::StepFailed {
                step: String::new(),
                code,
                stderr,
            });
        }
        if let Some(out) = scrubbed_stdout {
            out.wait(STDERR_SETTLE);
        }
        if let Some(answer) = answer
            && let Ok(text) = std::fs::read_to_string(answer.file())
            && let Some(found) = read_loaded(&text)
        {
            // No file, or one without the completion sentinel, leaves `loaded` as `None`:
            // recording refuses no step, and the run log names the step as unreported.
            *loaded = Some(found);
        }

        // `stderr` is already on the terminal: `SqlStderr` wrote it as it arrived,
        // so it is not handed back to be printed again.
        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }

    fn execute_command(
        &self,
        command: &str,
        env: &HashMap<String, String>,
        strip_env: &BTreeSet<String>,
        readonly_vars: &[String],
        capture_stdout: bool,
        scrubber: Option<&crate::secrets::SecretScrubber>,
        timeout: Option<Duration>,
    ) -> Result<StepOutput> {
        let active_scrubber = scrubber.filter(|s| !s.is_empty());
        let pipe_scrubbed_stdout = !capture_stdout && active_scrubber.is_some();
        let stdout_cfg = if capture_stdout || pipe_scrubbed_stdout {
            Stdio::piped()
        } else {
            Stdio::inherit()
        };
        // Stderr streams to the terminal as it arrives, and its last lines are kept for
        // the error of a step that fails, so `arc test`'s `fails_with` can match a
        // script's own refusal and not only its exit code.
        let mut cmd = crate::shell::command_with_readonly(command, readonly_vars);
        crate::secrets::strip_secret_vars(&mut cmd, strip_env);
        if pipe_scrubbed_stdout
            && !env.contains_key("PYTHONUNBUFFERED")
            && std::env::var_os("PYTHONUNBUFFERED").is_none()
        {
            cmd.env("PYTHONUNBUFFERED", "1");
        }
        let mut child = cmd
            .envs(env)
            .stdout(stdout_cfg)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::StepExecution {
                step: command.to_string(),
                source: e,
            })?;
        let scrubbed_stdout = if pipe_scrubbed_stdout {
            active_scrubber.map(|s| crate::secrets::ScrubbedStdout::start(&mut child, s.clone()))
        } else {
            None
        };
        let stderr = StderrTail::start_scrubbed(&mut child, active_scrubber);

        // If capturing, read stdout on its own thread while the command runs: the command
        // cannot fill the pipe and stall, and its timeout is counted from its start.
        // Keep captured stdout verbatim for `ARC_PARAM_` hand-off between steps: it is not
        // printed or written to the run record, and any later output or error is scrubbed at
        // its own boundary.
        let captured = capture_stdout.then(|| CapturedPipe::start(child.stdout.take()));

        let started = Instant::now();
        let status = wait_with_timeout(&mut child, timeout, command)?;

        // A failure waits up to two seconds for the tail; a step that passed waits only a
        // moment, so a process it left holding its standard error does not hold it up.
        if !status.success() {
            if let Some(out) = scrubbed_stdout {
                out.wait(STDERR_GRACE);
            }
            let code = status.code().unwrap_or(1);
            return Err(Error::StepFailed {
                step: String::new(),
                code,
                stderr: stderr.finish(),
            });
        }
        if let Some(out) = scrubbed_stdout {
            out.wait(STDERR_SETTLE);
        }
        let captured_stdout = match captured {
            Some(out) => {
                let left = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
                let bytes = out.finish(left).ok_or_else(|| Error::StepTimeout {
                    step: command.to_string(),
                })?;
                let text = String::from_utf8(bytes).unwrap_or_default();
                Some(text.trim_end_matches('\n').to_string())
            }
            None => None,
        };
        stderr.settle();

        Ok(StepOutput {
            stderr: String::new(),
            stdout: captured_stdout,
            report: None,
            child_run: None,
        })
    }

    fn preflight(&self) -> Result<EngineInfo> {
        let program = duckdb_program()?;
        let output = program.command().arg("--version").output();

        match (output, program) {
            (Ok(o), _) if o.status.success() => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                let parsed = parse_engine_version(&stdout);
                Ok(EngineInfo {
                    version: parsed.as_ref().map(|p| p.version.clone()),
                    dev_build: parsed.and_then(|p| p.dev_build),
                    printed: stdout.trim().to_string(),
                })
            }
            (output, DuckDbProgram::Told(path)) => Err(Error::EngineBinInvalid {
                var: DUCKDB_BIN_ENV,
                path,
                reason: match output {
                    Ok(o) => format!("`--version` exited with {}", o.status),
                    Err(e) => format!("`--version` could not start: {e}"),
                },
            }),
            (_, DuckDbProgram::Given(_)) => {
                unreachable!("DuckDbProgram::Given is not returned by duckdb_program")
            }
            (_, DuckDbProgram::SearchPath) => Err(Error::EngineNotFound {
                engine: "duckdb".to_string(),
            }),
        }
    }

    fn extension_platform(&self) -> Result<String> {
        let what = "report its platform";
        let sql = format!("SELECT '{ANSWER_MARK}' || platform FROM pragma_platform();");
        ask_duckdb(&sql, what)?
            .into_iter()
            .next()
            .filter(|platform| !platform.is_empty())
            .ok_or_else(|| Error::EngineQuery {
                what: what.to_string(),
                reason: "it printed no platform".to_string(),
            })
    }

    fn install_vetted_extension(
        &self,
        name: &str,
        source: ExtensionSource,
    ) -> Result<Option<PathBuf>> {
        match source {
            ExtensionSource::Core => install_and_name(
                name,
                &format!("INSTALL {name} FROM core;"),
                &format!("install {name} from DuckDB's core repository"),
            ),
            ExtensionSource::Community => install_and_name(
                name,
                &format!("INSTALL {name} FROM community;"),
                &format!("install {name} from the community registry"),
            ),
            ExtensionSource::QueryFarm => install_query_farm_and_name(
                name,
                &format!(
                    "{} INSTALL {name} FROM {QUERY_FARM_ALIAS};",
                    query_farm_setup_sql()
                ),
                &format!("install {name} from Query.Farm's repository"),
            ),
        }
    }

    fn force_install_vetted_extension(
        &self,
        name: &str,
        source: ExtensionSource,
    ) -> Result<Option<PathBuf>> {
        match source {
            ExtensionSource::Core => install_and_name(
                name,
                &format!("FORCE INSTALL {name} FROM core; LOAD {name};"),
                &format!("install and load the build of {name} DuckDB's core repository serves"),
            ),
            ExtensionSource::Community => install_and_name(
                name,
                &format!("FORCE INSTALL {name} FROM community; LOAD {name};"),
                &format!("install and load the build of {name} the community registry serves"),
            ),
            ExtensionSource::QueryFarm => install_query_farm_and_name(
                name,
                &format!(
                    "{} FORCE INSTALL {name} FROM {QUERY_FARM_ALIAS}; LOAD {name} FROM {QUERY_FARM_ALIAS};",
                    query_farm_setup_sql()
                ),
                &format!("install and load the build of {name} Query.Farm's repository serves"),
            ),
        }
    }

    fn report(&self, extensions: &[String]) -> EngineReport {
        let mut sql = format!(
            "SELECT '{ANSWER_MARK}version' || chr(9) || version(); \
             SELECT '{ANSWER_MARK}platform' || chr(9) || platform FROM pragma_platform();"
        );
        if !extensions.is_empty() {
            let names: Vec<String> = extensions
                .iter()
                .map(|name| format!("'{}'", name.replace('\'', "''")))
                .collect();
            sql.push_str(&format!(
                " SELECT '{ANSWER_MARK}extension' || chr(9) || extension_name || chr(9) || coalesce(installed_from, '') || chr(9) || coalesce(extension_version, '') || chr(9) || coalesce(install_path, '') FROM duckdb_extensions() WHERE extension_name IN ({});",
                names.join(", ")
            ));
        }
        let query_farm_names: Vec<&str> = extensions
            .iter()
            .filter(|name| {
                vetted_entry(name).is_some_and(|entry| entry.source == ExtensionSource::QueryFarm)
            })
            .map(String::as_str)
            .collect();
        if !query_farm_names.is_empty() {
            sql.push_str(&format!(" {}", extension_dir_queries()));
        }
        ask_duckdb(
            &sql,
            "report its version, its platform and the extensions it holds",
        )
        .map(|answers| {
            let mut report = read_report(&answers);
            for name in query_farm_names {
                // `duckdb_extensions()` lists main-directory installs (such as a stale community
                // stub) rather than `repositories/query_farm/` files, so always resolve the
                // repository path and never let a main-directory entry stand in for it.
                if let Some(path) = resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, name) {
                    report.extensions.insert(
                        name.to_string(),
                        ReportedExtension {
                            path: Some(path),
                            repository: Some(QUERY_FARM_ALIAS.to_string()),
                            version: None,
                        },
                    );
                } else {
                    report.extensions.remove(name);
                }
            }
            report
        })
        .unwrap_or_default()
    }

    fn statically_linked_extensions(&self) -> BTreeSet<String> {
        duckdb_program()
            .map(|program| statically_linked_extensions_of(&program))
            .unwrap_or_default()
    }

    fn extension_catalog(&self) -> Result<ExtensionCatalog> {
        let program = duckdb_program()?;
        extension_catalog_of(&program)
    }

    fn tokenize(&self, file: &[u8]) -> std::result::Result<FileTokens, Refusal> {
        match duckdb_program() {
            // The asset graph reads the same answer for the same bytes.
            Ok(program) => crate::duckdb_tokens::shared_tokens(&program, file),
            // A file with no SQL asks nothing, so it has nothing to refuse even then. The
            // program named is the one `ARC_DUCKDB_BIN` gives, which is what failed.
            Err(e) => crate::duckdb_tokens::tokenize_with(file, &mut |_| {
                Err(Refusal::NotRun {
                    program: std::env::var_os(DUCKDB_BIN_ENV).map_or_else(
                        || DuckDbProgram::SearchPath.display_name(),
                        |bin| bin.to_string_lossy().into_owned(),
                    ),
                    reason: e.to_string(),
                })
            }),
        }
    }

    fn tokenizer_failure(&self) -> Option<String> {
        crate::duckdb_tokens::tokenizer_failure(&duckdb_program().ok()?)
    }

    fn which(&self, printed: &str) -> String {
        duckdb_program().map_or_else(
            |_| "the DuckDB arc runs".to_string(),
            |program| which_duckdb(&program, printed),
        )
    }
}

/// Run `install`, SQL that installs the extension `name`, and return the file DuckDB then
/// names as its `install_path`, or `None` when it names none. `what` names the question in
/// the error when DuckDB exits non-zero.
fn install_and_name(name: &str, install: &str, what: &str) -> Result<Option<PathBuf>> {
    // The name comes from the vetted list, whose names are plain identifiers; one that is
    // not is refused rather than written into SQL.
    if !is_plain_extension_name(name) {
        return Err(Error::EngineQuery {
            what: format!("install {name}"),
            reason: "arc installs an extension by a plain name alone".to_string(),
        });
    }
    let sql = format!(
        "{install} SELECT '{ANSWER_MARK}' || install_path FROM system.main.duckdb_extensions() \
         WHERE (lower(extension_name) = lower('{name}') OR list_contains(aliases, lower('{name}'))) \
         AND installed;"
    );
    Ok(ask_duckdb(&sql, what)?
        .into_iter()
        .find(|path| !path.is_empty())
        .map(PathBuf::from))
}

/// SQL statements that ask DuckDB for the settings governing where it keeps installed extensions.
fn extension_dir_queries() -> String {
    format!(
        "SELECT '{ANSWER_MARK}ext_dir' || chr(9) || unnest(current_setting('extension_directories')::VARCHAR[]); \
         SELECT '{ANSWER_MARK}ext_dir_legacy' || chr(9) || coalesce(current_setting('extension_directory'), ''); \
         SELECT '{ANSWER_MARK}home_dir' || chr(9) || coalesce(current_setting('home_directory'), ''); \
         SELECT '{ANSWER_MARK}env_home' || chr(9) || coalesce(nullif(getenv('HOME'), ''), getenv('USERPROFILE'), '');"
    )
}

/// Run `install`, SQL that installs `name` from Query.Farm's repository with pinned keys, and
/// return the installed file path under
/// `<extension_directory>/<version>/<platform>/repositories/query_farm/<name>.duckdb_extension`.
///
/// Always resolves the `repositories/query_farm/` path rather than reading
/// `duckdb_extensions().install_path`, because `duckdb_extensions()` omits custom-repository
/// files and can instead report a stale main-directory community stub of the same name.
fn install_query_farm_and_name(name: &str, install: &str, what: &str) -> Result<Option<PathBuf>> {
    if !is_plain_extension_name(name) {
        return Err(Error::EngineQuery {
            what: format!("install {name}"),
            reason: "arc installs an extension by a plain name alone".to_string(),
        });
    }
    let sql = format!(
        "{install} \
         SELECT '{ANSWER_MARK}version' || chr(9) || version(); \
         SELECT '{ANSWER_MARK}platform' || chr(9) || platform FROM pragma_platform(); \
         {}",
        extension_dir_queries()
    );
    let answers = ask_duckdb(&sql, what)?;
    Ok(resolve_repo_extension_path(
        &answers,
        QUERY_FARM_ALIAS,
        name,
    ))
}

/// Expand a leading `~` or `~/` (or `~\` on Windows) against `home`, matching DuckDB's path
/// handling for extension directory settings and local `COPY ... TO` paths.
pub(crate) fn expand_home_dir(dir: &str, home: Option<&str>) -> PathBuf {
    if let Some(home) = home {
        if dir == "~" {
            return PathBuf::from(home);
        }
        if let Some(rest) = dir.strip_prefix("~/").or_else(|| dir.strip_prefix("~\\")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(dir)
}

/// Build `-cmd` arguments that preload each declared step/hook extension before `-f <sql_path>`.
fn preload_cmd_args(preload_extensions: &[String]) -> Result<Vec<String>> {
    if preload_extensions.is_empty() {
        return Ok(Vec::new());
    }
    let mut refs = Vec::with_capacity(preload_extensions.len());
    for ext in preload_extensions {
        if !is_plain_extension_name(ext) {
            return Err(Error::EngineQuery {
                what: format!("preload extension {ext}"),
                reason: "arc preloads an extension by a plain name alone".to_string(),
            });
        }
        refs.push(ext.as_str());
    }
    let sql = crate::record::load_extensions_sql(&refs);
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        Ok(Vec::new())
    } else {
        Ok(vec!["-cmd".to_string(), trimmed.to_string()])
    }
}

/// Query `program` once for `duckdb_extensions()`, `duckdb_extension_repositories()`, and
/// extension search roots without installing or loading any extension.
fn extension_catalog_of(program: &DuckDbProgram) -> Result<ExtensionCatalog> {
    let sql = format!(
        "SELECT '{ANSWER_MARK}ext' || chr(9) || extension_name || chr(9) || installed::VARCHAR \
         || chr(9) || coalesce(install_mode, '') || chr(9) || coalesce(installed_from, '') \
         || chr(9) || coalesce(install_path, '') || chr(9) || \
         array_to_string(coalesce(aliases, []::VARCHAR[]), ',') \
         FROM system.main.duckdb_extensions(); \
         SELECT '{ANSWER_MARK}repo' || chr(9) || repository_name || chr(9) || coalesce(prefix, '') \
         || chr(9) || array_to_string(coalesce(key_fingerprints, []::VARCHAR[]), ',') \
         FROM system.main.duckdb_extension_repositories(); \
         SELECT '{ANSWER_MARK}version' || chr(9) || version(); \
         SELECT '{ANSWER_MARK}platform' || chr(9) || platform FROM pragma_platform(); \
         {}",
        extension_dir_queries()
    );
    let answers = ask_duckdb_with(
        program,
        &sql,
        "read its extension catalog and registered repositories",
    )?;
    Ok(parse_extension_catalog(&answers))
}

/// Parse tagged `arc-answer:` lines from [`extension_catalog_of`] into an [`ExtensionCatalog`].
fn parse_extension_catalog(answers: &[String]) -> ExtensionCatalog {
    let mut extensions = Vec::new();
    let mut repositories = Vec::new();
    for answer in answers {
        let mut fields = answer.split('\t');
        match fields.next() {
            Some("ext") => {
                let (
                    Some(name),
                    Some(installed),
                    Some(install_mode),
                    Some(installed_from),
                    Some(install_path),
                    Some(aliases_raw),
                ) = (
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                    fields.next(),
                )
                else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                let aliases = aliases_raw
                    .split(',')
                    .map(str::trim)
                    .filter(|a| !a.is_empty())
                    .map(str::to_string)
                    .collect();
                extensions.push(CatalogExtension {
                    name: name.to_string(),
                    aliases,
                    installed: installed.eq_ignore_ascii_case("true"),
                    install_mode: install_mode.to_string(),
                    installed_from: installed_from.to_string(),
                    install_path: given(install_path).map(PathBuf::from),
                });
            }
            Some("repo") => {
                let (Some(name), Some(prefix), Some(keys_raw)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                let key_fingerprints = keys_raw
                    .split(',')
                    .map(str::trim)
                    .filter(|k| !k.is_empty() && !k.eq_ignore_ascii_case("null"))
                    .map(str::to_string)
                    .collect();
                repositories.push(ExtensionRepository {
                    name: name.to_string(),
                    prefix: prefix.to_string(),
                    key_fingerprints,
                });
            }
            _ => {}
        }
    }
    let repo_paths = parse_repo_paths(answers);
    ExtensionCatalog {
        extensions,
        repositories,
        repo_paths,
    }
}

/// Parse DuckDB version, platform, and extension directory roots from `arc-answer:` lines.
fn parse_repo_paths(answers: &[String]) -> Option<ExtensionRepoPaths> {
    let mut version: Option<String> = None;
    let mut platform: Option<String> = None;
    let mut ext_dirs: Vec<String> = Vec::new();
    let mut ext_dir_legacy: Option<String> = None;
    let mut home_dir: Option<String> = None;
    let mut env_home: Option<String> = None;
    for answer in answers {
        match answer.split_once('\t') {
            Some(("version", v)) => version = given(v),
            Some(("platform", p)) => platform = given(p),
            Some(("ext_dir", d)) if !d.is_empty() => ext_dirs.push(d.to_string()),
            Some(("ext_dir_legacy", d)) => ext_dir_legacy = given(d),
            Some(("home_dir", h)) => home_dir = given(h),
            Some(("env_home", h)) => env_home = given(h),
            _ => {}
        }
    }
    let version = version?;
    let platform = platform?;
    let home = home_dir.as_deref().or(env_home.as_deref());
    let roots: Vec<PathBuf> = if !ext_dirs.is_empty() {
        ext_dirs
            .iter()
            .map(|dir| expand_home_dir(dir, home))
            .collect()
    } else if let Some(dir) = ext_dir_legacy {
        vec![expand_home_dir(&dir, home)]
    } else {
        vec![PathBuf::from(home?).join(".duckdb").join("extensions")]
    };
    Some(ExtensionRepoPaths {
        version,
        platform,
        roots,
    })
}

/// Resolve the on-disk `.duckdb_extension` file for an extension installed from a custom
/// repository `repo_alias`, from the tagged `arc-answer:` lines DuckDB printed.
///
/// Follows DuckDB v2.0.0's extension directory precedence (`extension_directories`, then
/// deprecated `extension_directory`, then `<home_directory>/.duckdb/extensions`, then
/// `<HOME>/.duckdb/extensions`) and checks
/// `<root>/<version>/<platform>/repositories/<repo_alias>/<name>.duckdb_extension`.
fn resolve_repo_extension_path(
    answers: &[String],
    repo_alias: &str,
    name: &str,
) -> Option<PathBuf> {
    let paths = parse_repo_paths(answers)?;
    let file_name = format!("{name}.duckdb_extension");
    paths
        .roots
        .into_iter()
        .map(|root| {
            root.join(&paths.version)
                .join(&paths.platform)
                .join("repositories")
                .join(repo_alias)
                .join(&file_name)
        })
        .find(|candidate| candidate.is_file())
}

/// What [`parse_engine_version`] found, and the development build it took for a release.
pub(crate) struct ParsedEngineVersion {
    pub(crate) version: semver::Version,
    /// The version as the engine printed it, `v2.0.0-dev88614`, when it is a development
    /// build taken for the release in `version`.
    pub(crate) dev_build: Option<String>,
}

/// Parse a version string from engine CLI output.
///
/// Handles formats like:
/// - "v2.0.0 (Cyanoptera) d54cbbe3df"
/// - "v0.10.0 1234abc"
/// - "1.5.2"
///
/// A development build of a release's own commit is that release: Homebrew's DuckDB 2.0.0
/// prints `v2.0.0-dev88614 (Development Version) d54cbbe3df`, the commit of the v2.0.0 tag,
/// and parses as 2.0.0, so arc's range and a Protocol's `engine_version:` see the release.
/// A development build of any other commit keeps its pre-release.
///
/// Returns None if the version cannot be parsed.
pub(crate) fn parse_engine_version(output: &str) -> Option<ParsedEngineVersion> {
    // Find the first token that looks like a version (with or without leading 'v').
    for token in output.split_whitespace() {
        let stripped = token.strip_prefix('v').unwrap_or(token);
        if let Ok(ver) = semver::Version::parse(stripped) {
            if !ver.pre.is_empty() && printed_commit_is_release(output, &ver) {
                let release = semver::Version::new(ver.major, ver.minor, ver.patch);
                return Some(ParsedEngineVersion {
                    version: release,
                    dev_build: Some(token.to_string()),
                });
            }
            return Some(ParsedEngineVersion {
                version: ver,
                dev_build: None,
            });
        }
    }
    None
}

/// Whether the source id the engine prints after its version, the last word of `output`, is
/// a prefix of the commit of the release tag for `ver`'s major, minor and patch. A prefix
/// shorter than seven characters proves nothing and is not taken.
fn printed_commit_is_release(output: &str, ver: &semver::Version) -> bool {
    let Some(id) = output.split_whitespace().last() else {
        return false;
    };
    let release = format!("{}.{}.{}", ver.major, ver.minor, ver.patch);
    id.len() >= 7
        && RELEASE_COMMITS
            .iter()
            .any(|(tag, commit)| *tag == release && commit.starts_with(id))
}

#[cfg(test)]
#[allow(dead_code)]
pub mod mock {
    use super::*;
    use std::cell::RefCell;
    use std::fs;

    /// Records all calls for test assertions.
    pub struct MockEngine {
        pub calls: RefCell<Vec<MockCall>>,
        /// If set, fail on every call.
        pub should_fail: RefCell<Option<(i32, String)>>,
        /// If set, fail only on the Nth execution call (0-indexed, excludes preflight).
        pub fail_on_call: RefCell<Option<usize>>,
        /// Tracks the current execution call index (excludes preflight).
        exec_count: RefCell<usize>,
        /// If true, preflight returns EngineNotFound.
        pub preflight_should_fail: RefCell<bool>,
        /// Version to report from preflight. Defaults to 2.0.0, inside the range arc is
        /// tested on, so a test that does not care about the version is not refused by it.
        pub version: RefCell<Option<semver::Version>>,
        /// Simulated stdout for command steps with capture_stdout=true.
        pub simulated_stdout: RefCell<Option<String>>,
        /// If true, return StepTimeout when timeout is Some(_).
        pub timeout_should_fire: RefCell<bool>,
        /// The platform `extension_platform` reports; `None` makes it fail.
        pub platform: RefCell<Option<String>>,
        /// What `install_community_extension` answers for each name: the installed file,
        /// no file, or a failure's reason. A name not here names no file.
        pub installs: RefCell<HashMap<String, std::result::Result<Option<PathBuf>, String>>>,
        /// What `report` answers. Asking it is not one of `calls`, which the tests in
        /// `runner.rs` count; `reported` holds what each ask named.
        pub report: RefCell<EngineReport>,
        /// The extensions each call of `report` asked about, in order.
        pub reported: RefCell<Vec<Vec<String>>>,
        /// What a SQL step's or hook's process reports it loaded when the step passes, by the
        /// file name of its SQL. A file not here reports an empty list unless named in
        /// `unreported_loads`.
        pub loads: RefCell<HashMap<String, Vec<(String, ReportedExtension)>>>,
        /// SQL file names whose passing step gives no answer (simulating external access off,
        /// `.safe_mode`, or a missing answer file).
        pub unreported_loads: RefCell<HashSet<String>>,
        /// How many times `tokenize` was asked.
        pub tokenized: RefCell<usize>,
        /// If set, `tokenize` fails with this reason.
        pub tokens_failure: RefCell<Option<String>>,
        /// What `tokenizer_failure` says the DuckDB said; `None`, a tokenizer that answers,
        /// unless set.
        pub tokenizer_failure: RefCell<Option<String>>,
        /// How many times `tokenizer_failure` was asked.
        pub probed: RefCell<usize>,
        /// The lower-cased extension names and aliases `statically_linked_extensions` reports.
        /// Asking it is not one of `calls`, which tests in `runner.rs` count.
        pub statically_linked: RefCell<BTreeSet<String>>,
        /// How many times `statically_linked_extensions` was asked.
        pub statically_linked_asks: RefCell<usize>,
        /// Snapshot returned by `extension_catalog()`. Entries in `statically_linked` not
        /// already listed here are mirrored automatically as `STATICALLY_LINKED`.
        pub catalog: RefCell<ExtensionCatalog>,
        /// Files each command line writes when it runs, as a real command would.
        pub command_writes: RefCell<HashMap<String, Vec<CommandWrite>>>,
        /// Called with each command line as it runs, for a test that does in-process what an
        /// operator step would.
        pub on_command: RefCell<Option<CommandCallback>>,
        /// When set, `execute_command` returns a non-retryable `Error::StepExecution`.
        pub execution_error: RefCell<Option<String>>,
    }

    /// What a mock command does in-process, given its command line.
    pub type CommandCallback = Box<dyn Fn(&str)>;

    /// A file a mock command writes when it runs: its path and its bytes.
    pub type CommandWrite = (std::path::PathBuf, Vec<u8>);

    #[derive(Debug, Clone)]
    pub enum MockCall {
        Sql {
            db_path: String,
            sql_content: String,
            env: HashMap<String, String>,
            /// The connection prelude the process would run first.
            prelude: Option<String>,
            /// The variables the prelude adds to the process.
            connection_env: BTreeMap<String, String>,
            /// The variables bound to the prelude's temporary files.
            temp_file_vars: Vec<String>,
            /// Declared step/hook extensions preloaded via `-cmd`.
            preload_extensions: Vec<String>,
        },
        Command {
            command: String,
            env: HashMap<String, String>,
            capture_stdout: bool,
        },
        Preflight,
        Platform,
        Install {
            name: String,
        },
    }

    impl MockEngine {
        pub fn new() -> Self {
            MockEngine {
                calls: RefCell::new(Vec::new()),
                should_fail: RefCell::new(None),
                fail_on_call: RefCell::new(None),
                exec_count: RefCell::new(0),
                preflight_should_fail: RefCell::new(false),
                version: RefCell::new(Some(semver::Version::new(2, 0, 0))),
                simulated_stdout: RefCell::new(None),
                timeout_should_fire: RefCell::new(false),
                platform: RefCell::new(Some("linux_amd64".to_string())),
                installs: RefCell::new(HashMap::new()),
                report: RefCell::new(EngineReport::default()),
                reported: RefCell::new(Vec::new()),
                loads: RefCell::new(HashMap::new()),
                unreported_loads: RefCell::new(HashSet::new()),
                tokenized: RefCell::new(0),
                tokens_failure: RefCell::new(None),
                tokenizer_failure: RefCell::new(None),
                probed: RefCell::new(0),
                statically_linked: RefCell::new(BTreeSet::new()),
                statically_linked_asks: RefCell::new(0),
                catalog: RefCell::new(ExtensionCatalog::default()),
                command_writes: RefCell::new(HashMap::new()),
                on_command: RefCell::new(None),
                execution_error: RefCell::new(None),
            }
        }

        /// Make `execute_command` return a non-retryable `Error::StepExecution`.
        pub fn set_execution_error(&self, message: &str) {
            *self.execution_error.borrow_mut() = Some(message.to_string());
        }

        /// Make `command` write `bytes` to `path` each time it runs.
        pub fn set_command_writes(&self, command: &str, path: &std::path::Path, bytes: &[u8]) {
            self.command_writes
                .borrow_mut()
                .entry(command.to_string())
                .or_default()
                .push((path.to_path_buf(), bytes.to_vec()));
        }

        /// Set what `install_community_extension` answers for `name`.
        pub fn set_install(
            &self,
            name: &str,
            answer: std::result::Result<Option<PathBuf>, String>,
        ) {
            self.installs.borrow_mut().insert(name.to_string(), answer);
        }

        /// Set simulated stdout for command steps with capture_stdout=true.
        pub fn set_simulated_stdout(&self, stdout: &str) {
            *self.simulated_stdout.borrow_mut() = Some(stdout.to_string());
        }

        /// Make the mock return StepTimeout when a timeout is provided.
        pub fn set_timeout_fire(&self) {
            *self.timeout_should_fire.borrow_mut() = true;
        }

        /// Set the version that preflight will report.
        pub fn set_version(&self, version: Option<semver::Version>) {
            *self.version.borrow_mut() = version;
        }

        /// Fail on every execution call.
        pub fn set_failure(&self, code: i32, stderr: &str) {
            *self.should_fail.borrow_mut() = Some((code, stderr.to_string()));
        }

        /// Make preflight return EngineNotFound.
        pub fn set_preflight_failure(&self) {
            *self.preflight_should_fail.borrow_mut() = true;
        }

        /// Fail only on the Nth execution call (0-indexed, excludes preflight).
        pub fn set_fail_on_call(&self, n: usize, code: i32, stderr: &str) {
            *self.fail_on_call.borrow_mut() = Some(n);
            *self.should_fail.borrow_mut() = Some((code, stderr.to_string()));
        }

        /// Check if this execution call should fail.
        fn should_fail_now(&self) -> Option<(i32, String)> {
            let current = *self.exec_count.borrow();
            *self.exec_count.borrow_mut() += 1;

            if let Some(fail_at) = *self.fail_on_call.borrow() {
                if current == fail_at {
                    return self.should_fail.borrow().clone();
                }
                return None;
            }

            // No fail_on_call set — use global should_fail.
            self.should_fail.borrow().clone()
        }
    }

    impl Engine for MockEngine {
        fn execute_sql(
            &self,
            db_path: &Path,
            sql_path: &Path,
            env: &HashMap<String, String>,
            timeout: Option<Duration>,
            loaded: &mut Option<Vec<(String, ReportedExtension)>>,
            extra: SqlExecutionExtra<'_>,
        ) -> Result<StepOutput> {
            let sql_content = fs::read_to_string(sql_path).map_err(|e| Error::FileRead {
                path: sql_path.to_path_buf(),
                source: e,
            })?;

            self.calls.borrow_mut().push(MockCall::Sql {
                db_path: db_path.display().to_string(),
                sql_content,
                env: env.clone(),
                prelude: extra.prelude_sql.map(str::to_string),
                connection_env: extra.env_vars.clone(),
                temp_file_vars: extra.temp_files.iter().map(|f| f.env_var.clone()).collect(),
                preload_extensions: extra.preload_extensions.to_vec(),
            });

            // Simulate timeout if configured and a timeout was provided.
            if timeout.is_some() && *self.timeout_should_fire.borrow() {
                return Err(Error::StepTimeout {
                    step: sql_path.display().to_string(),
                });
            }

            if let Some((code, stderr)) = self.should_fail_now() {
                return Err(Error::StepFailed {
                    step: String::new(),
                    code,
                    stderr,
                });
            }
            let file = sql_path.file_name().unwrap().to_string_lossy();
            if !self.unreported_loads.borrow().contains(file.as_ref()) {
                *loaded = Some(
                    self.loads
                        .borrow()
                        .get(file.as_ref())
                        .cloned()
                        .unwrap_or_default(),
                );
            }

            Ok(StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: None,
            })
        }

        fn execute_command(
            &self,
            command: &str,
            env: &HashMap<String, String>,
            _strip_env: &BTreeSet<String>,
            _readonly_vars: &[String],
            capture_stdout: bool,
            scrubber: Option<&crate::secrets::SecretScrubber>,
            timeout: Option<Duration>,
        ) -> Result<StepOutput> {
            self.calls.borrow_mut().push(MockCall::Command {
                command: command.to_string(),
                env: env.clone(),
                capture_stdout,
            });
            for (path, bytes) in self
                .command_writes
                .borrow()
                .get(command)
                .into_iter()
                .flatten()
            {
                std::fs::write(path, bytes).expect("a mock command writes its file");
            }
            if let Some(callback) = self.on_command.borrow().as_ref() {
                callback(command);
            }

            // Simulate timeout if configured and a timeout was provided.
            if timeout.is_some() && *self.timeout_should_fire.borrow() {
                return Err(Error::StepTimeout {
                    step: command.to_string(),
                });
            }

            if let Some(message) = self.execution_error.borrow().clone() {
                return Err(Error::StepExecution {
                    step: command.to_string(),
                    source: std::io::Error::other(message),
                });
            }

            if let Some((code, stderr)) = self.should_fail_now() {
                let stderr = match scrubber {
                    Some(s) => s.scrub(&stderr),
                    None => stderr,
                };
                return Err(Error::StepFailed {
                    step: String::new(),
                    code,
                    stderr,
                });
            }

            let stdout = if capture_stdout {
                Some(self.simulated_stdout.borrow().clone().unwrap_or_default())
            } else {
                None
            };

            Ok(StepOutput {
                stderr: String::new(),
                stdout,
                report: None,
                child_run: None,
            })
        }

        fn preflight(&self) -> Result<EngineInfo> {
            self.calls.borrow_mut().push(MockCall::Preflight);
            if *self.preflight_should_fail.borrow() {
                return Err(Error::EngineNotFound {
                    engine: "duckdb".to_string(),
                });
            }
            Ok(EngineInfo {
                version: self.version.borrow().clone(),
                dev_build: None,
                printed: String::new(),
            })
        }

        fn extension_platform(&self) -> Result<String> {
            self.calls.borrow_mut().push(MockCall::Platform);
            self.platform
                .borrow()
                .clone()
                .ok_or_else(|| Error::EngineQuery {
                    what: "report its platform".to_string(),
                    reason: "the mock was told to fail".to_string(),
                })
        }

        fn install_vetted_extension(
            &self,
            name: &str,
            source: ExtensionSource,
        ) -> Result<Option<PathBuf>> {
            self.calls.borrow_mut().push(MockCall::Install {
                name: name.to_string(),
            });
            match self.installs.borrow().get(name) {
                None => Ok(None),
                Some(Ok(path)) => Ok(path.clone()),
                Some(Err(reason)) => Err(Error::EngineQuery {
                    what: format!("install {name} from {}", source.description()),
                    reason: reason.clone(),
                }),
            }
        }

        /// `arc run` never force-installs, so a call here fails the test that made it.
        /// `arc upgrade`, the one caller, is tested on a fake DuckDB in
        /// `tests/vetted_extensions.rs`.
        fn force_install_vetted_extension(
            &self,
            name: &str,
            _source: ExtensionSource,
        ) -> Result<Option<PathBuf>> {
            panic!("the mock engine was asked to force-install {name}, which arc run never does")
        }

        /// The tokens DuckDB v2.0.1 gave for the file, as `crate::duckdb_tokens::recorded`
        /// holds them.
        fn tokenize(&self, file: &[u8]) -> std::result::Result<FileTokens, Refusal> {
            *self.tokenized.borrow_mut() += 1;
            let failure = self.tokens_failure.borrow().clone();
            crate::duckdb_tokens::tokenize_with(file, &mut |texts| match &failure {
                Some(reason) => Err(Refusal::Unreadable(reason.clone())),
                None => crate::duckdb_tokens::recorded::ask(texts),
            })
        }

        fn tokenizer_failure(&self) -> Option<String> {
            *self.probed.borrow_mut() += 1;
            self.tokenizer_failure.borrow().clone()
        }

        fn which(&self, _printed: &str) -> String {
            "the mock DuckDB".to_string()
        }

        fn report(&self, extensions: &[String]) -> EngineReport {
            self.reported.borrow_mut().push(extensions.to_vec());
            self.report.borrow().clone()
        }

        fn statically_linked_extensions(&self) -> BTreeSet<String> {
            *self.statically_linked_asks.borrow_mut() += 1;
            self.statically_linked.borrow().clone()
        }

        fn extension_catalog(&self) -> Result<ExtensionCatalog> {
            let mut catalog = self.catalog.borrow().clone();
            for name in self.statically_linked.borrow().iter() {
                if catalog.find_extension(name).is_none() {
                    catalog.extensions.push(CatalogExtension {
                        name: name.clone(),
                        aliases: Vec::new(),
                        installed: true,
                        install_mode: "STATICALLY_LINKED".to_string(),
                        installed_from: String::new(),
                        install_path: Some(PathBuf::from(BUILT_IN)),
                    });
                }
            }
            Ok(catalog)
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod extension_tests;
