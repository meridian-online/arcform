use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::connection::RequiredExtension;
use crate::contract::{SkippedInstall, UnreportedExtensions};
use crate::duckdb_lineage::Refusal;
use crate::duckdb_tokens::{BatchTokens, FileTokens, Token, TokenCache, to_tok};
use crate::error::{Error, Result};
pub(crate) use crate::extension_meta::{
    ExtensionSource, QUERY_FARM_ALIAS, QUERY_FARM_KEY_FINGERPRINTS, QUERY_FARM_PREFIX,
    QUERY_FARM_PUBLIC_KEYS, VettedExtensionInfo, vetted_entry, vetted_extensions,
};
use crate::manifest::{Manifest, Step};

/// The tokens of each string a `query(…)` call is given, by its text: [`FileTokens::literals`].
type Literals = BTreeMap<String, Vec<Token>>;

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
    #[allow(clippy::too_many_arguments)]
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
    text.extend_from_slice(prelude.as_bytes());
    if !prelude.ends_with('\n') {
        text.push(b'\n');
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
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Stop a timed-out `child` and every program it started, found with `ps`, returning once
/// they have all exited. For a program such as uvr that starts the real work as a child of
/// its own and, asked to stop, leaves it running. They are asked first (SIGTERM), and
/// whatever has not exited after [`STOP_GRACE`] is killed. Where `ps` is missing only
/// `child` is stopped.
///
/// They stay in arc's own process group, so that Ctrl-C still reaches them.
fn stop_with_descendants(child: &mut std::process::Child) {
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

// ---- The community extensions a Protocol's SQL installs ----

/// The page every refusal and warning about an extension points to.
pub(crate) const VETTED_EXTENSIONS_DOC: &str =
    "https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md";

/// Settings that move where DuckDB fetches an extension from without an `INSTALL` naming
/// the address. After `SET custom_extension_repository = '/tmp/ext'` a bare
/// `INSTALL mlpack;` resolves under `/tmp/ext`, and `autoinstall_extension_repository` does
/// the same for an extension DuckDB installs on its own when a function needs one.
const EXTENSION_REPOSITORY_SETTINGS: [&str; 2] = [
    "custom_extension_repository",
    "autoinstall_extension_repository",
];

/// The settings that move where DuckDB keeps and finds the extensions it installs and the
/// trusted extension repository metadata it verifies them against: `extension_directory`, the
/// list `extension_directories`, `extension_repository_directory`, and `home_directory`, under
/// which DuckDB keeps both when none of the others is set. A step that sets one installs to a
/// directory the check of each pinned extension does not read, or redirects a custom repository
/// away from its pinned public keys. DuckDB v2.0.0's `duckdb_settings()` lists
/// `extension_directories`, `extension_repository_directory` and `home_directory` and no other
/// that moves them; it no longer lists the deprecated `extension_directory`, which it still sets.
/// A test holds the list to what the DuckDB CLI it runs lists.
const EXTENSION_DIRECTORY_SETTINGS: [&str; 4] = [
    "extension_directory",
    "extension_directories",
    "extension_repository_directory",
    "home_directory",
];

/// The setting that says which extension repositories DuckDB lets a statement add, and which it
/// trusts. DuckDB 2.0.1 defaults it to `'hosts'`, under which `CREATE EXTENSION REPOSITORY
/// <host>` fetches that host's definition and adds it to the trust store with no opt-in. A
/// statement naming it is refused unless it sets one of [`ADMITTED_REPOSITORY_POLICIES`].
const REPOSITORY_POLICY_SETTING: &str = "allow_extension_repositories";

/// `'allowed'`, which registering `query_farm` by its prefix needs, and the two values that
/// narrow what DuckDB adds and trusts. A running database accepts no change back to `'hosts'`.
const ADMITTED_REPOSITORY_POLICIES: [&str; 3] = ["allowed", "hosts_only", "forbidden"];

/// An extension repository arc admits: registered under its alias with its URL prefix and
/// every one of its public keys pinned, never by host name, which DuckDB 2.0.1 answers by
/// fetching and trusting whatever keys that host serves.
#[derive(Debug)]
pub(crate) struct PinnedRepository {
    /// The name SQL installs from: `INSTALL <name> FROM <alias>`.
    pub alias: &'static str,
    /// The URL prefix `WITH PREFIX` takes.
    pub prefix: &'static str,
    /// The repository's full public keys (SPKI base64), as `USING PUBLIC KEY` takes them.
    pub public_keys: &'static [&'static str],
    /// The oldest DuckDB release that installs from it.
    pub min_duckdb: &'static str,
}

/// The extension repositories arc admits beyond DuckDB's own and the community registry.
/// The AWS repository, which serves `athena` and `redshift`, joins once its keys are pinned;
/// until then a connection needing either is refused before any step runs.
pub(crate) const PINNED_REPOSITORIES: &[PinnedRepository] = &[PinnedRepository {
    alias: QUERY_FARM_ALIAS,
    prefix: QUERY_FARM_PREFIX,
    public_keys: &QUERY_FARM_PUBLIC_KEYS,
    min_duckdb: "2.0.0",
}];

/// The pinned repository registered under `alias`, in any case.
fn pinned_repository(alias: &str) -> Option<&'static PinnedRepository> {
    PINNED_REPOSITORIES
        .iter()
        .find(|repo| repo.alias.eq_ignore_ascii_case(alias))
}

/// A repository as prose names it.
fn repository_label(alias: &str) -> String {
    match alias {
        QUERY_FARM_ALIAS => "Query.Farm".to_string(),
        "aws" => "AWS".to_string(),
        other => format!("'{other}'"),
    }
}

/// SQL that enables custom extension repositories and registers `repo` with every pinned
/// public key, replacing any prior registration.
fn repository_setup_sql(repo: &PinnedRepository) -> String {
    let keys: Vec<String> = repo.public_keys.iter().map(|k| format!("'{k}'")).collect();
    format!(
        "SET allow_extension_repositories = 'allowed'; \
         CREATE OR REPLACE EXTENSION REPOSITORY {} WITH PREFIX '{}' \
         USING PUBLIC KEY {};",
        repo.alias,
        repo.prefix,
        keys.join(", ")
    )
}
/// SQL that enables custom extension repositories and registers `query_farm` with both pinned
/// public keys, replacing any prior registration.
pub(crate) fn query_farm_setup_sql() -> String {
    repository_setup_sql(
        pinned_repository(QUERY_FARM_ALIAS).expect("Query.Farm is a pinned repository"),
    )
}

/// Normalise a public key string as DuckDB's `USING PUBLIC KEY` accepts it: strip optional PEM
/// header/footer markers and ASCII whitespace, leaving the base64 body.
fn normalize_public_key(key: &str) -> String {
    let trimmed = key.trim();
    let body = trimmed
        .strip_prefix("-----BEGIN PUBLIC KEY-----")
        .and_then(|rest| rest.strip_suffix("-----END PUBLIC KEY-----"))
        .unwrap_or(trimmed);
    body.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

/// The settings that hand a step's SQL to a parser other than DuckDB's own, whose comments and
/// strings arc does not read. In DuckDB v2.0.0, `allow_parser_override_extension` set to
/// `'fallback'` or `'strict'` lets an extension that registers a `parser_override` claim each
/// batch the CLI hands over (`src/main/parse_iterator.cpp:39-74`), and `current_dialect` hands
/// the batches after it to a dialect an extension registers, with a tokenizer of the dialect's
/// own (`src/main/parser_context.cpp:27-34`,
/// `src/include/duckdb/parser/peg/dialect_extension.hpp:73`), which can escape with a
/// backslash or quote with another character
/// (`src/include/duckdb/parser/peg/tokenizer/tokenizer.hpp:62-66`). No extension in v2.0.0's
/// tree registers either. A statement naming one is refused, whatever value it sets.
/// Everything before the switch is read by DuckDB's own rules, the only ones in force until
/// it runs: v2.0.0 resolves the override once per batch, before its first statement, and
/// tokenises each batch once, before any of it runs (`src/main/parse_iterator.cpp:42-43`,
/// `137-147`).
///
/// A string naming one is refused too, as SQL a step can write to a file DuckDB runs later,
/// such as `~/.duckdbrc`. DuckDB 2.0 removed `enable_peg_parser()`, which switched 1.5 to its
/// second parser: its PEG parser is the only one, and the name is a catalog error.
const PARSER_SWITCHES: [&str; 2] = ["allow_parser_override_extension", "current_dialect"];

/// The functions that run SQL held in their argument: `query()` a `SELECT` in a string, and
/// `json_execute_serialized_sql()` one serialized as JSON. A step can assemble that argument
/// while it runs, as `'FROM ' || 'secret_table'`, and arc reads only its text. In v2.0.0 each
/// takes a single `SELECT` alone (`src/function/table/query_function.cpp:90-93`,
/// `extension/json/json_functions/json_serialize_sql.cpp:170-203`), and no function a
/// `SELECT` calls sets a setting, so what they run cannot be an `INSTALL` or a parser switch.
pub(crate) const RUNS_SQL: [&str; 2] = ["query", "json_execute_serialized_sql"];

/// The words after which a name is one a statement declares or writes to, and a column list
/// can follow it: `CREATE TABLE query (a INT)` makes a table called `query`. DuckDB takes no
/// call there: `CREATE TABLE query(getvariable('q'))` does not parse.
const NAMED_BEFORE_A_COLUMN_LIST: [&str; 6] =
    ["table", "view", "into", "exists", "with", "recursive"];

/// A token of DuckDB SQL, as much of one as the extension check reads:
/// [`crate::duckdb_tokens::to_tok`] makes them from DuckDB's own tokens.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    /// A keyword or an identifier; `quoted` for a `"double-quoted"` or `` `backticked` ``
    /// one, kept as written.
    Word { text: String, quoted: bool },
    /// A string constant: `'…'`, `E'…'`, `X'…'`, `$$…$$` or `$tag$…$tag$`. `raw` is the text
    /// between the quotes as DuckDB's parser strips it, which is what an `INSTALL` takes as
    /// its name; `text` is what the string evaluates to, which differs from `raw` only for
    /// an `E'…'` string holding a backslash.
    Str { text: String, raw: String },
    /// Any other character outside a comment: `;`, an operator, a digit, a parenthesis.
    Other(char),
}

/// Where one `INSTALL` or `LOAD … FROM` asks DuckDB to fetch or load an extension from.
#[derive(Debug, Clone, PartialEq)]
enum InstallFrom {
    /// DuckDB's own repository: no `FROM`, or `FROM core`.
    Core,
    /// `FROM community`.
    Community,
    /// `FROM query_farm`.
    QueryFarm,
    /// A repository alias other than `core`, `community` and `query_farm`, such as `core_nightly`.
    Alias(String),
    /// `FROM '<directory or address>'`.
    Address(String),
}

/// The check's verdict on a `CREATE [OR REPLACE] EXTENSION REPOSITORY …` statement.
#[derive(Debug, Clone, PartialEq)]
enum RepoStatement {
    /// A repository in [`PINNED_REPOSITORIES`] (today `query_farm`), with its `WITH PREFIX`
    /// and every one of its pinned public keys in `USING PUBLIC KEY`.
    Admitted,
    /// Any other repository statement, with the reason arc refuses it.
    Refused(String),
}

/// One place where a step's SQL can run SQL that is not in its file, which the check does not
/// read for an extension that SQL installs. Ordered as the warning names two on one line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RunTimeSql {
    /// A function in [`RUNS_SQL`], by the name arc prints, called on anything but one string
    /// literal, or on a literal whose text makes such a call.
    Call(&'static str),
    /// `IMPORT DATABASE`, or `import_database`: runs the SQL files of a directory, which a
    /// step can write with `COPY`.
    ImportDatabase,
    /// A string or a quoted name holding `.duckdbrc`, the file the DuckDB CLI runs before
    /// each step's file.
    Duckdbrc,
}

impl std::fmt::Display for RunTimeSql {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunTimeSql::Call(name) => write!(f, "{name}()"),
            RunTimeSql::ImportDatabase => f.write_str("IMPORT DATABASE"),
            RunTimeSql::Duckdbrc => f.write_str(".duckdbrc"),
        }
    }
}

/// One thing a Protocol's SQL says about where DuckDB installs or loads an extension from, or a
/// place where it runs SQL the check does not read.
#[derive(Debug, Clone, PartialEq)]
enum ExtensionSql {
    /// `[FORCE] INSTALL <name> [FROM <repository>]`, the name lower-cased as DuckDB does.
    Install { name: String, from: InstallFrom },
    /// `INSTALL '<path>'`: a name DuckDB reads as a file or an address, because it holds
    /// a `.`, a `/` or a `\`.
    InstallPath(String),
    /// `LOAD <name> FROM <repository>`, the name lower-cased as DuckDB does. Bare `LOAD <name>`
    /// with no `FROM` is not emitted here.
    Load { name: String, from: InstallFrom },
    /// `LOAD '<path>' [FROM <repository>]`: a name holding a `.`, a `/` or a `\`, which
    /// DuckDB loads as the file it names.
    LoadPath(String),
    /// `CREATE [OR REPLACE] EXTENSION REPOSITORY …`: admitted only for `query_farm` with the
    /// exact prefix and both pinned public keys.
    ExtensionRepository(RepoStatement),
    /// A setting in [`EXTENSION_REPOSITORY_SETTINGS`] or [`EXTENSION_DIRECTORY_SETTINGS`],
    /// named outside a comment or a string, or [`REPOSITORY_POLICY_SETTING`] named other than
    /// to set an admitted value.
    Setting(String),
    /// A name in [`PARSER_SWITCHES`], named outside a comment.
    ParserSwitch(String),
    /// SQL the step builds or writes while it runs, which draws a warning and not a refusal.
    RunTime(RunTimeSql),
}

// ---- A SQL file as DuckDB's CLI reads it ----
//
// `arc run` hands a SQL step to `duckdb <db> -f <file>`. What reaches DuckDB's tokenizer is not
// the file: the CLI reads it a line at a time, skips some lines, and hands the parser one
// batch of lines at a time (`ShellState::ProcessInput`, `tools/shell/shell.cpp:3135-3266`);
// the parser then replaces some unicode spaces before its tokenizer runs over the whole batch
// (`ShellState::ExecuteSQL`, `shell.cpp:1082-1132`, and `src/main/parse_iterator.cpp:18-20`,
// `137-147`). Each function below copies one of those steps from DuckDB v2.0.0's source, cited
// by file and line, and says where it differs from v1.5.5's. A step is copied as far as it
// changes which text DuckDB reads as SQL, and no further. What DuckDB's tokenizer reads in
// each batch is asked of DuckDB itself, in `crate::duckdb_tokens`.
//
// Two things v2.0.0 adds change no rule here. A batch that is not valid UTF-8 is refused
// before any of it runs (`src/parser/parser.cpp:78-89`, `240-247`), and the CLI stops at it;
// arc reads the batch and those after it all the same, which refuses more and never less.
// And the CLI runs a bare name as `SELECT * FROM name` (`SET active_grammar_extensions`,
// `shell.cpp:1313`), which changes what a batch's statements are and not its tokens.

/// The lines DuckDB's CLI reads from a file, each with the file line it starts on, as
/// `local_getline` reads them with `fgets` (`tools/shell/shell.cpp:531-562`, as in v1.5.5): a
/// line ends at `\n`, and a NUL byte ends what the line keeps of the `fgets` chunk it is in. The rest of that chunk is dropped, and the next
/// chunk joins the line, which for a short line is the next line of the file. A chunk holds
/// the room left in a buffer that starts at 100 bytes and grows to twice its size and 100
/// more whenever 100 bytes are not left, less one byte for the NUL `fgets` writes.
///
/// The `\r` DuckDB drops before each `\n` is kept: every rule after this one reads a `\r` as
/// it reads a space. So is a last line the CLI would not return because a NUL left it empty:
/// an empty line is no SQL.
fn cli_lines(bytes: &[u8]) -> Vec<CliLine> {
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut origin = Origin::default();
    let mut size = 100;
    let mut starts_on = 1;
    let mut base = 0;
    for (index, physical) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        let mut at = 0;
        // Each pass reads one chunk of at least one byte, so a pass per byte is enough.
        for _ in 0..physical.len() {
            while line.len() + 100 > size {
                size = size * 2 + 100;
            }
            let take = (size - line.len() - 1).min(physical.len() - at);
            let kept = physical[at..at + take]
                .iter()
                .take_while(|&&b| b != 0)
                .count();
            line.extend_from_slice(&physical[at..at + kept]);
            origin.push_bytes(base + at, kept);
            at += take;
            if line.last() == Some(&b'\n') {
                line.pop();
                origin.pop();
                lines.push(CliLine {
                    bytes: std::mem::take(&mut line),
                    starts_on,
                    origin: std::mem::take(&mut origin),
                });
                size = 100;
                starts_on = index + 2;
            }
        }
        base += physical.len();
    }
    lines.push(CliLine {
        bytes: line,
        starts_on,
        origin,
    });
    lines
}

/// One line the CLI reads: its bytes, the file line it starts on, and where each byte came
/// from in the file.
struct CliLine {
    bytes: Vec<u8>,
    starts_on: usize,
    origin: Origin,
}

/// Where each byte of a text came from in the file it was made from, as runs of bytes that
/// are consecutive in both. The text is a file's lines after the CLI's cuts and the parser's
/// unicode-space pass, so most of it is a few long runs: a dropped line, a NUL, or a unicode
/// space replaced by a space each start a new one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Origin {
    /// Each run's first byte in the text and in the file, in text order.
    runs: Vec<(usize, usize)>,
    /// The text's length.
    len: usize,
}

impl Origin {
    /// Adds `count` bytes that start at `file` in the file.
    fn push_bytes(&mut self, file: usize, count: usize) {
        if count == 0 {
            return;
        }
        let continues = self
            .runs
            .last()
            .is_some_and(|&(text, at)| at + (self.len - text) == file);
        if !continues {
            self.runs.push((self.len, file));
        }
        self.len += count;
    }

    /// Drops the last byte.
    fn pop(&mut self) {
        self.len = self.len.saturating_sub(1);
        if self.runs.last().is_some_and(|&(text, _)| text >= self.len) {
            self.runs.pop();
        }
    }

    /// Adds `other` after this text.
    fn append(&mut self, other: &Origin) {
        for &(text, file) in &other.runs {
            let start = self.len + text;
            // A run that continues this text's last is not added again.
            let continues = self
                .runs
                .last()
                .is_some_and(|&(t, at)| at + (start - t) == file);
            if !continues {
                self.runs.push((start, file));
            }
        }
        self.len += other.len;
    }

    /// The file byte the text's byte `pos` came from, if it came from one.
    pub(crate) fn at(&self, pos: usize) -> Option<usize> {
        if pos >= self.len {
            return None;
        }
        let run = self.runs.partition_point(|&(text, _)| text <= pos);
        let &(text, file) = self.runs.get(run.checked_sub(1)?)?;
        Some(file + (pos - text))
    }

    /// This text after a pass that copied bytes of it into a new text: `copies` gives each
    /// run of the new text as its first byte there and in this text, and `len` is the new
    /// text's length.
    pub(crate) fn through(&self, copies: &[(usize, usize)], len: usize) -> Origin {
        let mut out = Origin::default();
        for (n, &(to, from)) in copies.iter().enumerate() {
            let end = copies.get(n + 1).map_or(len, |next| next.0);
            let mut at = from;
            let mut left = end - to;
            while left > 0 {
                let run = self.runs.partition_point(|&(text, _)| text <= at);
                let Some(&(text, file)) = run.checked_sub(1).and_then(|r| self.runs.get(r)) else {
                    return Origin::default();
                };
                let run_end = self.runs.get(run).map_or(self.len, |next| next.0);
                let take = left.min(run_end.saturating_sub(at));
                if take == 0 {
                    return Origin::default();
                }
                out.push_bytes(file + (at - text), take);
                at += take;
                left -= take;
            }
        }
        out
    }
}

/// A space to the CLI's own tests of a line: DuckDB's `CharacterIsSpace`
/// (`tools/shell/shell.cpp:430-432`, `src/include/duckdb/common/string_util.hpp:55-57`), which
/// counts a vertical tab where `SQLIsComplete` does not.
fn is_cli_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// Whether `z` holds only spaces and comments, as the CLI's `_all_whitespace` reads it
/// (`tools/shell/shell.cpp:2879-2907`, as in v1.5.5): a `/* */` comment does not nest, and one
/// left open is not whitespace; a `--` comment runs to `\n`.
fn all_whitespace(z: &[u8]) -> bool {
    let mut i = 0;
    while let Some(&b) = z.get(i) {
        i = match (b, z.get(i + 1)) {
            _ if is_cli_space(b) => i + 1,
            (b'/', Some(b'*')) => match z[i + 2..].windows(2).position(|w| w == b"*/") {
                Some(k) => i + 2 + k + 2,
                None => return false,
            },
            (b'-', Some(b'-')) => match z[i..].iter().position(|&b| b == b'\n') {
                Some(k) => i + k,
                None => return true,
            },
            _ => return false,
        };
    }
    true
}

/// A byte DuckDB allows in a dollar-quote tag: a letter, `_`, or a byte above ASCII, and a
/// digit anywhere but first. The CLI, the parser's pre-pass and the scanner agree on it.
fn is_tag_byte(b: u8, first: bool) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 || !first && b.is_ascii_digit()
}

/// Whether the CLI hands the lines it holds to the parser now, as its `SQLIsComplete` reads
/// them (`tools/shell/shell.cpp:2939-3061`): when they end in a `;` outside a string, a quoted
/// name or a comment. This is not the tokenizer's reading: a `/* */` comment does not nest, a
/// backslash escapes nothing, a `--` comment runs to `\n` alone, and a `$tag$` opens
/// anywhere, inside a word too. Each difference moves where a batch ends, and so which lines
/// after it are read as SQL.
///
/// v2.0.0 reads a backtick as it reads a `'` or a `"`, running to the next backtick
/// (`shell.cpp:3036-3050`), where v1.5.5 left the case commented out: on 2.0,
/// ``SELECT 1 AS `x;`` holds the batch open, and a `.` or `#` line after it is SQL.
fn sql_is_complete(z: &[u8]) -> bool {
    let mut semicolon = false;
    let mut i = 0;
    while let Some(&b) = z.get(i) {
        let rest = &z[i + 1..];
        // Where what opens at `i` ends, and whether it is `;`; `None` for a space or a
        // comment, which leaves the state as it was.
        let (end, token) = match b {
            b';' => (i + 1, Some(true)),
            b' ' | b'\r' | b'\t' | b'\n' | b'\x0c' => (i + 1, None),
            b'/' if rest.first() == Some(&b'*') => {
                match rest[1..].windows(2).position(|w| w == b"*/") {
                    Some(k) => (i + 2 + k + 2, None),
                    None => return false,
                }
            }
            b'-' if rest.first() == Some(&b'-') => match rest.iter().position(|&b| b == b'\n') {
                Some(k) => (i + 1 + k, None),
                None => return semicolon,
            },
            b'$' => {
                let tag = rest
                    .iter()
                    .enumerate()
                    .take_while(|&(k, &b)| is_tag_byte(b, k == 0))
                    .count();
                if rest.get(tag) == Some(&b'$') {
                    let delim = [b"$", &rest[..tag], b"$"].concat();
                    let body = i + tag + 2;
                    match (body..z.len()).find(|&k| z[k..].starts_with(&delim)) {
                        Some(k) => (k + delim.len(), None),
                        None => return false,
                    }
                } else {
                    (i + 1, Some(false))
                }
            }
            b'\'' | b'"' | b'`' => match rest.iter().position(|&q| q == b) {
                Some(k) => (i + 1 + k + 1, None),
                None => return false,
            },
            _ => (i + 1, Some(false)),
        };
        if let Some(is_semicolon) = token {
            semicolon = is_semicolon;
        }
        i = end;
    }
    semicolon
}

/// One batch [`cli_batches_mapped`] cuts.
pub(crate) struct CliBatch {
    pub(crate) text: Vec<u8>,
    /// The file line each of its lines starts on.
    pub(crate) lines: Vec<usize>,
    /// Where each byte of `text` came from in the file.
    pub(crate) origin: Origin,
}

/// The batches of SQL DuckDB's CLI hands its parser from a file, each with the file line
/// each of its lines starts on, as the CLI's `ProcessInput` cuts them
/// (`tools/shell/shell.cpp:3135-3266`; for a file, as in v1.5.5). A line whose first byte is
/// `\x03` drops the lines held so far (`shell.cpp:3174-3187`). A line starting with `.` or
/// `#` while no line is held is a dot command or a comment, and is not SQL, whatever quote or
/// comment it opens (`shell.cpp:3206-3221`). Any other line is held, and the lines held go to
/// the parser together once a line holding a `;` completes them by [`sql_is_complete`]
/// (`shell.cpp:3244`), or at the end of the file (`shell.cpp:3260-3262`). Lines that hold only
/// spaces and comments are dropped (`shell.cpp:3200-3205`, `3253-3258`).
///
/// A dot command can itself run SQL or a program, such as `.read` and `.shell`; what it runs
/// is not read here.
///
/// Each batch also says where each of its bytes came from in the file. The `\n` the CLI puts
/// between two lines of a batch is given the byte after the line before it.
pub(crate) fn cli_batches_mapped(bytes: &[u8]) -> Vec<CliBatch> {
    let mut batches = Vec::new();
    let mut sql = Vec::new();
    let mut lines = Vec::new();
    let mut origin = Origin::default();
    for CliLine {
        bytes: line,
        starts_on,
        origin: line_origin,
    } in cli_lines(bytes)
    {
        if line.first() == Some(&0x03) {
            sql.clear();
            lines.clear();
            origin = Origin::default();
            continue;
        }
        if sql.is_empty() && matches!(line.first(), Some(b'.' | b'#')) {
            continue;
        }
        let prior = sql.len();
        if !sql.is_empty() {
            sql.push(b'\n');
            let after = origin.len.checked_sub(1).and_then(|last| origin.at(last));
            origin.push_bytes(after.map_or(0, |at| at + 1), 1);
        }
        sql.extend_from_slice(&line);
        origin.append(&line_origin);
        lines.push(starts_on);
        if sql[prior..].contains(&b';') && sql_is_complete(&sql) {
            batches.push(CliBatch {
                text: std::mem::take(&mut sql),
                lines: std::mem::take(&mut lines),
                origin: std::mem::take(&mut origin),
            });
        } else if all_whitespace(&sql) {
            sql.clear();
            lines.clear();
            origin = Origin::default();
        }
    }
    // The CLI hands over what is left unless it is only spaces and comments, which hold no
    // statement to find.
    batches.push(CliBatch {
        text: sql,
        lines,
        origin,
    });
    batches
}

/// The length of the unicode space DuckDB's parser replaces with a space at the start of
/// `q`, if one is there: U+00A0, U+2000 to U+200B, U+202F, U+205F, U+2060, U+3000, and
/// U+FEFF, the byte-order mark some editors write at the start of a file.
fn unicode_space_len(q: &[u8]) -> Option<usize> {
    match q {
        [0xC2, 0xA0, ..] => Some(2),
        [0xE2, 0x80, 0x80..=0x8B | 0xAF, ..]
        | [0xE2, 0x81, 0x9F | 0xA0, ..]
        | [0xE3, 0x80, 0x80, ..]
        | [0xEF, 0xBB, 0xBF, ..] => Some(3),
        _ => None,
    }
}

/// A batch as DuckDB's tokenizer receives it: each unicode space in [`unicode_space_len`]
/// replaced with a space, as the parser's `StripUnicodeSpaces` pre-pass does
/// (`src/parser/parser.cpp:94-200`, with `ReplaceUnicodeSpaces` at `51-64`; both bodies are
/// unchanged from v1.5.5), except inside what the pre-pass
/// reads as a string or a comment. That is not the tokenizer's reading: a
/// `'` or `"` opens a string until the next of the same quote, a `$` and a tag open a
/// dollar-quoted string, a `--` comment ends at `\n` or `\r`, and `/* */` is not a comment.
/// So a `'` inside a block comment opens a string for the pre-pass, and a U+200B after it
/// stays, to be read by the tokenizer as part of a word.
///
/// v2.0.0 makes the pass once (`Parser::NormalizeSQLString`, `src/parser/parser.cpp:240-247`),
/// where v1.5.5 repeated it until it replaced nothing; a second pass would replace nothing,
/// because a space opens nothing and a unicode space after a `$` is read as part of a tag.
pub(crate) fn strip_unicode_spaces(q: &[u8]) -> Vec<u8> {
    strip_unicode_spaces_copies(q).0
}

/// [`strip_unicode_spaces`], with the runs of `q` it copied: each as its first byte in the
/// result and in `q`. A replaced unicode space is a run of its own, from the space's first
/// byte.
pub(crate) fn strip_unicode_spaces_copies(q: &[u8]) -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut out = Vec::new();
    let mut copies: Vec<(usize, usize)> = Vec::new();
    let mut copy = |out: &Vec<u8>, from: usize| {
        if copies
            .last()
            .is_none_or(|&(to, at)| at + (out.len() - to) != from)
        {
            copies.push((out.len(), from));
        }
    };
    let mut pos = 0;
    while pos < q.len() {
        let rest = &q[pos..];
        if let Some(len) = unicode_space_len(rest) {
            copy(&out, pos);
            out.push(b' ');
            pos += len;
            continue;
        }
        let end = match rest {
            [quote @ (b'\'' | b'"'), tail @ ..] => tail
                .iter()
                .position(|b| b == quote)
                .map_or(q.len(), |k| pos + k + 2),
            [b'-', b'-', ..] => rest
                .iter()
                .position(|&b| b == b'\n' || b == b'\r')
                .map_or(q.len(), |k| pos + k),
            [b'$', next, ..] if *next == b'$' || is_tag_byte(*next, true) => {
                let tag = rest[1..]
                    .iter()
                    .take_while(|&&b| is_tag_byte(b, false))
                    .count();
                let close = pos + 1 + tag;
                match q.get(close) {
                    // The search for the closing tag starts at the opening tag's last `$`,
                    // and ends on the closing tag's last `$`, which is read again.
                    Some(b'$') => {
                        let delim = [b"$", &q[pos + 1..close], b"$"].concat();
                        (close..q.len())
                            .find(|&k| q[k..].starts_with(&delim))
                            .map_or(q.len(), |k| k + delim.len() - 1)
                    }
                    // Not a tag: read on from the byte that ended it.
                    Some(_) => close,
                    None => q.len(),
                }
            }
            _ => pos + 1,
        };
        copy(&out, pos);
        out.extend_from_slice(&q[pos..end]);
        pos = end;
    }
    (out, copies)
}

/// Every place in a SQL file that says where DuckDB installs an extension from, and every
/// place where it runs SQL that is not in the file, each with the file line it is on, read
/// from the file's tokens as the DuckDB that runs it gave them: each batch
/// [`cli_batches_mapped`] cuts, after [`strip_unicode_spaces`], read alone.
fn scan_extension_sql(tokens: &FileTokens) -> Vec<(ExtensionSql, usize)> {
    let mut found = Vec::new();
    for batch in &tokens.batches {
        let toks = to_tok(batch.text.as_bytes(), &batch.tokens);
        let run_time = scan_run_time_sql(&toks, &tokens.literals)
            .into_iter()
            .map(|(shape, line)| (ExtensionSql::RunTime(shape), line));
        // A batch holds one `\n` between each two of its lines, and nothing else adds one.
        let last = batch.lines.last().copied().unwrap_or(1);
        for (finding, line) in scan_tokens(&toks).into_iter().chain(run_time) {
            found.push((finding, batch.lines.get(line - 1).copied().unwrap_or(last)));
        }
    }
    found
}

/// Every place in one batch's tokens where the SQL that runs is not in the file, each with
/// its line in the batch: a call in [`unread_calls`]; `IMPORT DATABASE` or `import_database`,
/// in any letter case and whatever follows; and a string or a quoted name whose text holds
/// `.duckdbrc` in any letter case, since macOS's default file system does not tell
/// `.DuckDBrc` from `.duckdbrc`. `import_database` is one word to DuckDB's tokenizer, as `_`
/// is a word character, so `PRAGMA import_database('imp')` is looked for by its own name.
/// A string is read both as it evaluates and as it is written.
///
/// These are shapes, not a boundary: a path to `.duckdbrc` assembled from pieces is not among
/// them. A step that writes over a later step's or hook's SQL file is not a shape either: that
/// file is read again just before it runs, by [`ExtensionRecheck::check`].
fn scan_run_time_sql(toks: &[(Tok, usize)], literals: &Literals) -> Vec<(RunTimeSql, usize)> {
    let mut found: Vec<(RunTimeSql, usize)> = unread_calls(toks, literals)
        .into_iter()
        .map(|(name, line)| (RunTimeSql::Call(name), line))
        .collect();
    for (k, (tok, line)) in toks.iter().enumerate() {
        let shape = match (tok, toks.get(k + 1).map(|(next, _)| next)) {
            (Tok::Word { text, .. }, Some(Tok::Word { text: next, .. }))
                if text.eq_ignore_ascii_case("import") && next.eq_ignore_ascii_case("database") =>
            {
                RunTimeSql::ImportDatabase
            }
            (Tok::Word { text, .. }, _) if text.eq_ignore_ascii_case("import_database") => {
                RunTimeSql::ImportDatabase
            }
            (Tok::Word { text, quoted: true }, _) if text.to_lowercase().contains(".duckdbrc") => {
                RunTimeSql::Duckdbrc
            }
            (Tok::Str { text, raw }, _)
                if [text, raw]
                    .iter()
                    .any(|t| t.to_lowercase().contains(".duckdbrc")) =>
            {
                RunTimeSql::Duckdbrc
            }
            _ => continue,
        };
        found.push((shape, *line));
    }
    found
}

/// Each call in `toks` to a function in [`RUNS_SQL`] whose argument arc does not read, by the
/// function's name, with the line of the call. The name is read in any letter case, quoted or
/// not and after a schema, as DuckDB runs `FROM "query"('SELECT 1')` and
/// `FROM system.main.query('SELECT 1')`; a name a column list follows is not a call.
/// `literals` holds the tokens of each string a `query(…)` call is given.
fn unread_calls(toks: &[(Tok, usize)], literals: &Literals) -> Vec<(&'static str, usize)> {
    let mut found = Vec::new();
    for (k, (tok, line)) in toks.iter().enumerate() {
        let Tok::Word { text, .. } = tok else {
            continue;
        };
        let Some(name) = RUNS_SQL
            .into_iter()
            .find(|name| text.eq_ignore_ascii_case(name))
        else {
            continue;
        };
        let [(Tok::Other('('), _), argument @ ..] = &toks[k + 1..] else {
            continue;
        };
        if names_a_table(&toks[..k]) || reads_argument(name, argument, literals) {
            continue;
        }
        found.push((name, *line));
    }
    found
}

/// Whether the name after `before` is one a statement declares or writes to: after a word in
/// [`NAMED_BEFORE_A_COLUMN_LIST`], read past a schema such as `main.`.
fn names_a_table(before: &[(Tok, usize)]) -> bool {
    let mut before = before;
    while let [rest @ .., (Tok::Word { .. }, _), (Tok::Other('.'), _)] = before {
        before = rest;
    }
    matches!(
        before.last(),
        Some((Tok::Word { text, .. }, _))
            if NAMED_BEFORE_A_COLUMN_LIST.iter().any(|word| text.eq_ignore_ascii_case(word))
    )
}

/// Whether arc reads the SQL a call to `name` runs, from the tokens after its `(`: one string
/// literal and the `)`, whose text makes no call arc does not read. `query()` runs the literal
/// as SQL, which DuckDB's parser reads after its unicode-space pass, and whose tokens
/// `literals` holds; a literal it does not hold is read as making such a call. The
/// serialized SQL `json_execute_serialized_sql()` runs is read by [`serialized_calls`].
fn reads_argument(name: &str, argument: &[(Tok, usize)], literals: &Literals) -> bool {
    let [
        (Tok::Str { text: literal, .. }, _),
        (Tok::Other(')'), _),
        ..,
    ] = argument
    else {
        return false;
    };
    if name == "query" {
        let literal =
            String::from_utf8_lossy(&strip_unicode_spaces(literal.as_bytes())).into_owned();
        literals.get(&literal).is_some_and(|tokens| {
            unread_calls(&to_tok(literal.as_bytes(), tokens), literals).is_empty()
        })
    } else {
        !serialized_calls(literal)
    }
}

/// Whether SQL serialized as JSON, as `json_execute_serialized_sql()` takes it, calls a
/// function in [`RUNS_SQL`]: an object whose `function_name` is one, at any depth. DuckDB
/// runs `query('SELECT ' || '42')` from its serialized form. Text arc cannot read as JSON is
/// read as making such a call, and so is JSON in which an object repeats a key: DuckDB v2.0.0
/// reads the first of two `function_name` keys, where serde_json keeps the last.
fn serialized_calls(json: &str) -> bool {
    /// Any JSON value, refused when an object at any depth names one key twice.
    struct NoRepeatedKeys;

    impl<'de> serde::Deserialize<'de> for NoRepeatedKeys {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            struct Visit;
            impl<'de> serde::de::Visitor<'de> for Visit {
                type Value = NoRepeatedKeys;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("JSON whose objects name each key once")
                }
                fn visit_bool<E>(self, _: bool) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_i64<E>(self, _: i64) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_u64<E>(self, _: u64) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_f64<E>(self, _: f64) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_str<E>(self, _: &str) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_unit<E>(self) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> std::result::Result<NoRepeatedKeys, A::Error> {
                    while seq.next_element::<NoRepeatedKeys>()?.is_some() {}
                    Ok(NoRepeatedKeys)
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<NoRepeatedKeys, A::Error> {
                    let mut keys = std::collections::HashSet::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if !keys.insert(key) {
                            return Err(serde::de::Error::custom("an object repeats a key"));
                        }
                        map.next_value::<NoRepeatedKeys>()?;
                    }
                    Ok(NoRepeatedKeys)
                }
            }
            deserializer.deserialize_any(Visit)
        }
    }

    fn calls(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(map) => map.iter().any(|(key, value)| {
                key == "function_name"
                    && value
                        .as_str()
                        .is_some_and(|name| RUNS_SQL.iter().any(|f| name.eq_ignore_ascii_case(f)))
                    || calls(value)
            }),
            serde_json::Value::Array(items) => items.iter().any(calls),
            _ => false,
        }
    }
    // The first parse refuses text that is not JSON, so the second always reads a value.
    serde_json::from_str::<NoRepeatedKeys>(json).is_err()
        || serde_json::from_str(json).is_ok_and(|value| calls(&value))
}

/// The warning for one step or hook whose SQL holds places in [`scan_run_time_sql`], naming
/// each by its line, in line order, and each shape a line holds once. The scan gives a batch's
/// calls before its other shapes, and one line can hold a shape twice with another between.
fn run_time_warning(source: &ProtocolSql, mut shapes: Vec<(RunTimeSql, usize)>) -> String {
    shapes.sort_by_key(|(shape, line)| (*line, shape.clone()));
    shapes.dedup();
    let places: Vec<String> = shapes
        .iter()
        .map(|(shape, line)| format!("{shape} on line {line}"))
        .collect();
    format!(
        "{} ({}) can run or write SQL that is not in its file: {}. arc does not read the SQL a step builds or writes while it runs, for an extension that SQL installs; running it anyway ({VETTED_EXTENSIONS_DOC})",
        source.place,
        source.file,
        places.join(", ")
    )
}

/// Whether token `k` begins a top-level statement, or immediately follows
/// `EXPLAIN [ANALYZE] [(…)]` at the start of one. Used for `LOAD` and
/// `CREATE EXTENSION REPOSITORY` so expressions such as `SELECT load x FROM t` are not mistaken
/// for them.
fn is_statement_start(toks: &[(Tok, usize)], k: usize) -> bool {
    let stmt_start = toks[..k]
        .iter()
        .rposition(|(tok, _)| *tok == Tok::Other(';'))
        .map_or(0, |semi| semi + 1);
    if stmt_start == k {
        return true;
    }
    let mut i = stmt_start;
    if !matches!(
        toks.get(i),
        Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case("explain")
    ) {
        return false;
    }
    i += 1;
    if matches!(
        toks.get(i),
        Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case("analyze")
    ) {
        i += 1;
    }
    if matches!(toks.get(i), Some((Tok::Other('('), _))) {
        let mut depth = 0usize;
        while i < k {
            match toks[i].0 {
                Tok::Other('(') => depth += 1,
                Tok::Other(')') => {
                    depth -= 1;
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    }
    if matches!(
        toks.get(i),
        Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case("analyze")
    ) {
        i += 1;
    }
    i == k
}

/// Whether `tok` is an unquoted keyword equal to `kw` (ASCII case-insensitive).
fn is_kw(tok: Option<&(Tok, usize)>, kw: &str) -> bool {
    matches!(tok, Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case(kw))
}

/// Parse a `CREATE [OR REPLACE] EXTENSION REPOSITORY …` statement starting at `stmt[0]`
/// (`CREATE`) through the token before `;` (or end of batch). Returns `None` when `stmt` is some
/// other `CREATE` statement (`CREATE TABLE`, `CREATE SECRET`, etc.).
fn parse_create_extension_repository(stmt: &[(Tok, usize)]) -> Option<RepoStatement> {
    let mut i = 1;
    if is_kw(stmt.get(i), "or") && is_kw(stmt.get(i + 1), "replace") {
        i += 2;
    }
    if is_kw(stmt.get(i), "temp")
        || is_kw(stmt.get(i), "temporary")
        || is_kw(stmt.get(i), "persistent")
    {
        i += 1;
    }
    if !(is_kw(stmt.get(i), "extension") && is_kw(stmt.get(i + 1), "repository")) {
        return None;
    }
    i += 2;
    if is_kw(stmt.get(i), "if") && is_kw(stmt.get(i + 1), "not") && is_kw(stmt.get(i + 2), "exists")
    {
        i += 3;
    }
    let repo = match repository_name(&stmt[i..]) {
        Some((name, read)) => {
            i += read;
            name
        }
        None => {
            return Some(RepoStatement::Refused(
                "creates an extension repository with an unreadable name".to_string(),
            ));
        }
    };
    let Some(pinned) = pinned_repository(&repo) else {
        let aliases: Vec<&str> = PINNED_REPOSITORIES.iter().map(|r| r.alias).collect();
        let verb = if aliases.len() == 1 { "is" } else { "are" };
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo}; only {} {verb} vetted",
            aliases.join(", ")
        )));
    };
    let (alias, expected) = (pinned.alias, pinned.prefix);
    let label = repository_label(alias);
    let all_keys = if pinned.public_keys.len() == 2 {
        "both"
    } else {
        "all"
    };
    if !(is_kw(stmt.get(i), "with") && is_kw(stmt.get(i + 1), "prefix")) {
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} without WITH PREFIX '{expected}'"
        )));
    }
    i += 2;
    let prefix = match stmt.get(i) {
        Some((Tok::Str { text, .. }, _)) => {
            i += 1;
            text
        }
        _ => {
            return Some(RepoStatement::Refused(format!(
                "creates the extension repository {repo} without WITH PREFIX '{expected}'"
            )));
        }
    };
    if prefix != expected {
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} with prefix '{prefix}'; {alias} must use '{expected}'"
        )));
    }
    if !(is_kw(stmt.get(i), "using")
        && is_kw(stmt.get(i + 1), "public")
        && (is_kw(stmt.get(i + 2), "key") || is_kw(stmt.get(i + 2), "keys")))
    {
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} without pinning {all_keys} {label} public keys with USING PUBLIC KEY"
        )));
    }
    i += 3;
    let mut keys = Vec::new();
    loop {
        match stmt.get(i) {
            Some((Tok::Str { text, .. }, _)) => {
                keys.push(normalize_public_key(text));
                i += 1;
            }
            _ => {
                return Some(RepoStatement::Refused(format!(
                    "creates the extension repository {repo} with invalid USING PUBLIC KEY arguments"
                )));
            }
        }
        if i == stmt.len() {
            break;
        }
        if matches!(stmt.get(i), Some((Tok::Other(','), _))) {
            i += 1;
        } else {
            return Some(RepoStatement::Refused(format!(
                "creates the extension repository {repo} with unexpected tokens after USING PUBLIC KEY"
            )));
        }
    }
    let all_pinned = keys
        .iter()
        .all(|k| pinned.public_keys.contains(&k.as_str()));
    let has_all = pinned
        .public_keys
        .iter()
        .all(|pinned| keys.iter().any(|k| k == pinned));
    if all_pinned && has_all {
        Some(RepoStatement::Admitted)
    } else {
        Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} without pinning {all_keys} {label} public keys"
        )))
    }
}

/// The repository name `toks` opens with, and how many tokens it takes: a word, or a host
/// name such as `my-host.example.com` or `3m.com`, which DuckDB 2.0 reads whole as the name
/// of the repository registered for that host. A label that opens with digits reaches this as
/// one [`Tok::Other`] for each digit, then any word after them. A `.` or `-` after a label
/// joins the next, so such a name is never read as the label it starts with. `None` when
/// `toks` opens with neither a word nor a digit.
fn repository_name(toks: &[(Tok, usize)]) -> Option<(String, usize)> {
    let (mut name, mut read) = (String::new(), 0);
    loop {
        while let Some((Tok::Other(digit @ '0'..='9'), _)) = toks.get(read) {
            name.push(*digit);
            read += 1;
        }
        if let Some((Tok::Word { text, .. }, _)) = toks.get(read) {
            name.push_str(text);
            read += 1;
        }
        match toks.get(read) {
            Some((Tok::Other(joiner @ ('.' | '-')), _)) if read > 0 => {
                name.push(*joiner);
                read += 1;
            }
            _ => break,
        }
    }
    (read > 0).then_some((name, read))
}

/// Map the repository after `FROM` in `INSTALL` or `LOAD … FROM`, the tokens `after`, to
/// [`InstallFrom`].
fn parse_install_from(after: &[(Tok, usize)]) -> Option<InstallFrom> {
    // Anything but a single word is a host name.
    if let Some((name, read)) = repository_name(after)
        && (read > 1 || !matches!(after.first(), Some((Tok::Word { .. }, _))))
    {
        return Some(InstallFrom::Alias(name));
    }
    match &after.first()?.0 {
        Tok::Word { text, .. } if text == "core" => Some(InstallFrom::Core),
        Tok::Word { text, .. } if text == "community" => Some(InstallFrom::Community),
        Tok::Word { text, .. } if text == QUERY_FARM_ALIAS => Some(InstallFrom::QueryFarm),
        Tok::Word { text, .. } => Some(InstallFrom::Alias(text.clone())),
        Tok::Str { text: address, .. } => Some(InstallFrom::Address(address.clone())),
        // `INSTALL x FROM;` does not parse, and DuckDB runs nothing of it.
        Tok::Other(_) => None,
    }
}

/// Whether the tokens after [`REPOSITORY_POLICY_SETTING`] set it to one of
/// [`ADMITTED_REPOSITORY_POLICIES`] and end the statement there.
fn sets_an_admitted_policy(after: &[(Tok, usize)]) -> bool {
    let assigns = matches!(after.first(), Some((Tok::Other('='), _))) || is_kw(after.first(), "to");
    let value = match after.get(1) {
        Some((Tok::Word { text, .. } | Tok::Str { text, .. }, _)) => text,
        _ => return false,
    };
    assigns
        && ADMITTED_REPOSITORY_POLICIES
            .iter()
            .any(|policy| value.eq_ignore_ascii_case(policy))
        && matches!(after.get(2), None | Some((Tok::Other(';'), _)))
}

/// Every place in one batch's tokens that says where DuckDB installs or loads an extension from,
/// each with its line in the batch.
///
/// `INSTALL` is looked for anywhere in a statement and not only at its start, because
/// DuckDB runs one that follows `EXPLAIN ANALYZE`. `LOAD … FROM` and
/// `CREATE EXTENSION REPOSITORY` are checked at statement start (including after
/// `EXPLAIN [ANALYZE]`). A repository alias is compared as written, because DuckDB refuses
/// `FROM Community` and `LOAD … FROM Query_Farm` as unknown repositories.
fn scan_tokens(toks: &[(Tok, usize)]) -> Vec<(ExtensionSql, usize)> {
    let mut found = Vec::new();
    let mut skip_until = 0usize;
    for (k, (tok, line)) in toks.iter().enumerate() {
        if k < skip_until {
            continue;
        }
        let switch = match tok {
            Tok::Word { text, .. } => PARSER_SWITCHES
                .iter()
                .find(|name| text.eq_ignore_ascii_case(name)),
            Tok::Str { text, raw } => {
                let (text, raw) = (text.to_ascii_lowercase(), raw.to_ascii_lowercase());
                PARSER_SWITCHES
                    .iter()
                    .find(|name| text.contains(*name) || raw.contains(*name))
            }
            Tok::Other(_) => None,
        };
        if let Some(name) = switch {
            found.push((ExtensionSql::ParserSwitch(name.to_string()), *line));
        }
        let Tok::Word { text, quoted } = tok else {
            continue;
        };
        if let Some(setting) = EXTENSION_REPOSITORY_SETTINGS
            .iter()
            .chain(&EXTENSION_DIRECTORY_SETTINGS)
            .find(|s| text.eq_ignore_ascii_case(s))
        {
            found.push((ExtensionSql::Setting(setting.to_string()), *line));
            continue;
        }
        if text.eq_ignore_ascii_case(REPOSITORY_POLICY_SETTING) {
            if !sets_an_admitted_policy(&toks[k + 1..]) {
                let setting = REPOSITORY_POLICY_SETTING.to_string();
                found.push((ExtensionSql::Setting(setting), *line));
            }
            continue;
        }
        if !*quoted && text.eq_ignore_ascii_case("create") && is_statement_start(toks, k) {
            let stmt_end = toks[k..]
                .iter()
                .position(|(t, _)| *t == Tok::Other(';'))
                .map_or(toks.len(), |offset| k + offset);
            if let Some(verdict) = parse_create_extension_repository(&toks[k..stmt_end]) {
                found.push((ExtensionSql::ExtensionRepository(verdict), *line));
            }
            continue;
        }
        if !*quoted && text.eq_ignore_ascii_case("load") && is_statement_start(toks, k) {
            let name = match toks.get(k + 1) {
                Some((Tok::Word { text, quoted }, _))
                    if *quoted || !text.eq_ignore_ascii_case("from") =>
                {
                    text
                }
                Some((Tok::Str { raw, .. }, _)) => raw,
                _ => continue,
            };
            // DuckDB loads a name holding a `.`, a `/` or a `\` as the file it names, with or
            // without a `FROM`: a build no pin covers, so it is refused either way.
            if name.contains(['.', '/', '\\']) {
                found.push((ExtensionSql::LoadPath(name.clone()), *line));
            } else if is_kw(toks.get(k + 2), "from")
                && toks.len() > k + 3
                && let Some(from) = parse_install_from(&toks[k + 3..])
            {
                found.push((
                    ExtensionSql::Load {
                        name: name.to_lowercase(),
                        from,
                    },
                    *line,
                ));
            }
            continue;
        }
        // `t.install` is a column, not a statement.
        if *quoted
            || !text.eq_ignore_ascii_case("install")
            || k > 0 && toks[k - 1].0 == Tok::Other('.')
        {
            continue;
        }
        // DuckDB v2.0+ supports `[FORCE] INSTALL AND LOAD <ext> [FROM <repo>]`.
        // Skip the consumed `AND LOAD` tokens so `LOAD` is not double-processed, while
        // still visiting the extension name and following tokens in later iterations.
        let is_and_load = is_kw(toks.get(k + 1), "and") && is_kw(toks.get(k + 2), "load");
        let name_idx = if is_and_load {
            skip_until = k + 3;
            k + 3
        } else {
            k + 1
        };
        let name = match toks.get(name_idx) {
            Some((Tok::Word { text, quoted }, _))
                if *quoted || !text.eq_ignore_ascii_case("from") =>
            {
                text
            }
            // DuckDB installs the string as it is written: `INSTALL E'a\x5fb'` installs a
            // file `a\x5fb`, so a backslash in it makes it a path.
            Some((Tok::Str { raw, .. }, _)) => raw,
            _ => continue,
        };
        if name.contains(['.', '/', '\\']) {
            found.push((ExtensionSql::InstallPath(name.clone()), *line));
            continue;
        }
        let from = if is_kw(toks.get(name_idx + 1), "from") && toks.len() > name_idx + 2 {
            let Some(from) = parse_install_from(&toks[name_idx + 2..]) else {
                continue;
            };
            from
        } else {
            InstallFrom::Core
        };
        let name = name.to_lowercase();
        found.push((ExtensionSql::Install { name, from }, *line));
    }
    found
}

/// One SQL file a Protocol runs, and the step or hook that runs it.
pub(crate) struct ProtocolSql {
    /// `step 'load'`, or `hook on_init 'setup'`.
    pub(crate) place: String,
    /// The step's name, or `None` for a hook: what `ARC_FAILED_STEP` names when the check
    /// just before it runs refuses it.
    pub(crate) step: Option<String>,
    /// The file as the manifest names it.
    pub(crate) file: String,
    pub(crate) path: PathBuf,
}

impl ProtocolSql {
    /// The SQL file `step` runs, or `None` when it runs a command or an operator.
    pub(crate) fn step(step: &Step, dir: &Path) -> Option<Self> {
        Self::new(
            format!("step '{}'", step.name),
            Some(step.name.clone()),
            step,
            dir,
        )
    }

    /// The SQL file the hook in `slot` runs, or `None` when it runs a command.
    pub(crate) fn hook(slot: &str, hook: &Step, dir: &Path) -> Option<Self> {
        Self::new(format!("hook {slot} '{}'", hook.name), None, hook, dir)
    }

    fn new(place: String, name: Option<String>, step: &Step, dir: &Path) -> Option<Self> {
        step.sql_file().map(|file| ProtocolSql {
            place,
            step: name,
            file: file.to_string(),
            path: dir.join(file),
        })
    }
}

/// Every SQL file a Protocol's steps and hooks run: the steps in order, then the hooks.
pub(crate) fn protocol_sql(manifest: &Manifest, dir: &Path) -> Vec<ProtocolSql> {
    let hooks = [
        ("on_init", &manifest.hooks.on_init),
        ("on_success", &manifest.hooks.on_success),
        ("on_failure", &manifest.hooks.on_failure),
        ("on_exit", &manifest.hooks.on_exit),
    ];
    let steps = manifest
        .steps
        .iter()
        .filter_map(|step| ProtocolSql::step(step, dir));
    let hooks = hooks
        .into_iter()
        .filter_map(|(slot, hook)| ProtocolSql::hook(slot, hook.as_ref()?, dir));
    steps.chain(hooks).collect()
}

/// What [`check_extension_installs`] found in a Protocol it did not refuse.
#[derive(Debug, PartialEq)]
pub(crate) struct ExtensionInstalls {
    /// One warning for each vetted extension whose entry does not name the engine's
    /// version, then one for each step or hook whose SQL can run or write SQL that is not
    /// in its file.
    pub(crate) warnings: Vec<String>,
    /// Each vetted community extension the SQL installs `FROM community`, once, in the order
    /// the Protocol first installs it.
    pub(crate) installed: Vec<String>,
    /// Each extension the SQL installs by name, from DuckDB's own repository or `FROM
    /// community`, once, in the order the Protocol first installs it: what the run log
    /// names first, before each other extension a step's process reports it loaded.
    pub(crate) recorded: Vec<String>,
    /// The tokens of each file the check read, which the check of each file just before it
    /// runs reads again when the file has not changed.
    pub(crate) tokens: TokenCache,
}

/// What the check reads in one SQL file: a line for each statement it refuses, each vetted
/// community extension the file installs `FROM community`, once, in the order the file first
/// installs it, each extension it installs by name from DuckDB's own repository or `FROM
/// community`, likewise, and each place the file runs SQL that is not in it.
struct FileCheck {
    refusals: Vec<String>,
    installed: Vec<&'static VettedExtensionInfo>,
    recorded: Vec<String>,
    shapes: Vec<(RunTimeSql, usize)>,
}

/// Add each name in `names` that `list` does not hold to its end, in order.
fn add_new(list: &mut Vec<String>, names: impl IntoIterator<Item = String>) {
    for name in names {
        if !list.contains(&name) {
            list.push(name);
        }
    }
}

/// Check the SQL file `source` runs, whose tokens are `tokens`, as
/// [`check_extension_installs`] checks each file.
fn check_file(source: &ProtocolSql, tokens: &FileTokens) -> FileCheck {
    let vetted = vetted_extensions();
    let mut found = FileCheck {
        refusals: Vec::new(),
        installed: Vec::new(),
        recorded: Vec::new(),
        shapes: Vec::new(),
    };
    fn record_vetted(found: &mut FileCheck, entry: &'static VettedExtensionInfo, name: String) {
        if !found.installed.iter().any(|seen| seen.name == entry.name) {
            found.installed.push(entry);
        }
        add_new(&mut found.recorded, [name]);
    }
    for (finding, line) in scan_extension_sql(tokens) {
        let why = match finding {
            ExtensionSql::RunTime(shape) => {
                found.shapes.push((shape, line));
                continue;
            }
            ExtensionSql::ExtensionRepository(RepoStatement::Admitted) => continue,
            ExtensionSql::ExtensionRepository(RepoStatement::Refused(reason)) => reason,
            ExtensionSql::Install {
                name,
                from: InstallFrom::Core,
            } => {
                add_new(&mut found.recorded, [name]);
                continue;
            }
            ExtensionSql::Install {
                name,
                from: InstallFrom::Community,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::Community => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "installs {name} from the community registry, and {name} is vetted from {}, not community",
                    entry.source.alias()
                ),
                None => format!(
                    "installs {name} from the community registry, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Install {
                name,
                from: InstallFrom::QueryFarm,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::QueryFarm => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "installs {name} from Query.Farm's repository, and {name} is vetted from {}, not {QUERY_FARM_ALIAS}",
                    entry.source.alias()
                ),
                None => format!(
                    "installs {name} from Query.Farm's repository, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Install {
                name,
                from: InstallFrom::Alias(repository),
            } => format!(
                "installs {name} from the repository {repository}; a vetted extension is installed FROM community or FROM {QUERY_FARM_ALIAS}"
            ),
            ExtensionSql::Install {
                name,
                from: InstallFrom::Address(address),
            } => format!("installs {name} from the address '{address}'"),
            ExtensionSql::InstallPath(path) => {
                format!("installs the extension at '{path}'")
            }
            ExtensionSql::Load {
                from: InstallFrom::Core,
                ..
            } => continue,
            ExtensionSql::Load {
                name,
                from: InstallFrom::Community,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::Community => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "loads {name} from the community registry, and {name} is vetted from {}, not community",
                    entry.source.alias()
                ),
                None => format!(
                    "loads {name} from the community registry, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Load {
                name,
                from: InstallFrom::QueryFarm,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::QueryFarm => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "loads {name} from Query.Farm's repository, and {name} is vetted from {}, not {QUERY_FARM_ALIAS}",
                    entry.source.alias()
                ),
                None => format!(
                    "loads {name} from Query.Farm's repository, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Load {
                name,
                from: InstallFrom::Alias(repository),
            } => format!(
                "loads {name} from the repository {repository}; a vetted extension is loaded FROM community or FROM {QUERY_FARM_ALIAS}"
            ),
            ExtensionSql::Load {
                name,
                from: InstallFrom::Address(address),
            } => format!("loads {name} from the address '{address}'"),
            ExtensionSql::LoadPath(path) => {
                format!("loads the extension at '{path}'")
            }
            ExtensionSql::Setting(setting) if setting == REPOSITORY_POLICY_SETTING => format!(
                "names the setting {setting}, which decides which extension repositories DuckDB adds and trusts; a step may only set it to 'allowed', 'hosts_only' or 'forbidden'"
            ),
            ExtensionSql::Setting(setting)
                if EXTENSION_DIRECTORY_SETTINGS.contains(&setting.as_str()) =>
            {
                format!(
                    "names the setting {setting}, which moves where DuckDB keeps the extensions it installs"
                )
            }
            ExtensionSql::Setting(setting) => format!(
                "names the setting {setting}, which moves where DuckDB installs an extension from"
            ),
            ExtensionSql::ParserSwitch(name) if name == "current_dialect" => format!(
                "names {name}, which hands the SQL after it to a dialect an extension registers, whose tokenizer and grammar arc does not read"
            ),
            ExtensionSql::ParserSwitch(name) => format!(
                "names {name}, which switches DuckDB to a second parser whose comments and strings arc does not read"
            ),
        };
        found.refusals.push(format!(
            "{} ({}, line {line}) {why}",
            source.place, source.file
        ));
    }
    found
}

/// Refuse a Protocol whose SQL installs a DuckDB extension off the vetted list, before a
/// step runs; otherwise return the vetted community extensions it installs, one warning
/// for each whose entry does not name the engine's version, and one for each step or hook
/// whose SQL can run or write SQL that is not in its file, as [`scan_run_time_sql`] finds it.
///
/// Refused: `INSTALL <name> FROM community` for a name not on the list; an `INSTALL` from
/// an address or from a repository other than `core` and `community`; an `INSTALL` whose
/// name is a path or an address; a statement naming a setting in
/// [`EXTENSION_REPOSITORY_SETTINGS`] or [`EXTENSION_DIRECTORY_SETTINGS`], or
/// [`REPOSITORY_POLICY_SETTING`] other than to set an admitted value; and a statement
/// naming a name in [`PARSER_SWITCHES`]. An `INSTALL` from `core` is not checked, and neither
/// is `LOAD`, because SQL does not say where a loaded extension was installed from. No
/// variable lifts the refusal.
///
/// It reads each file as it is before the run, and [`ExtensionRecheck::check`] reads each
/// step's and hook's file again, and checks it again, just before it runs. Neither is a
/// boundary: a `command:` step can start a DuckDB
/// of its own and install what it likes, and a process an earlier step leaves running can
/// write a file after the check just before it runs has read it.
///
/// Each file is read from the tokens `engine`'s DuckDB gives for it. A file it gives no
/// tokens for, or tokens arc cannot read, is refused: arc does not fall back to a reading of
/// its own.
pub(crate) fn check_extension_installs(
    sql: &[ProtocolSql],
    engine_version: Option<&semver::Version>,
    engine: &dyn Engine,
) -> Result<ExtensionInstalls> {
    check_extension_installs_with_secrets(sql, &[], engine_version, engine)
}

/// [`check_extension_installs`], also checking the DuckDB extensions required by top-level
/// `manifest.secrets:` declarations so an unvetted or mis-sourced community secret extension
/// is refused before step 1, and any vetted community secret extension flows into
/// [`check_extension_pins`].
pub(crate) fn check_extension_installs_with_secrets(
    sql: &[ProtocolSql],
    secret_extensions: &[crate::secrets::RequiredSecretExtension],
    engine_version: Option<&semver::Version>,
    engine: &dyn Engine,
) -> Result<ExtensionInstalls> {
    let mut tokens = TokenCache::default();
    let mut refusals = Vec::new();
    let mut installed: Vec<&VettedExtensionInfo> = Vec::new();
    let mut recorded = Vec::new();
    let mut unread = Vec::new();
    for source in sql {
        // A file that is not there before the run is checked just before the step or hook
        // that runs it.
        let Ok(bytes) = std::fs::read(&source.path) else {
            continue;
        };
        let found = match tokens.get(&bytes, |file| engine.tokenize(file)) {
            Ok(file_tokens) => check_file(source, file_tokens),
            Err(refusal) => return Err(not_read(source, refusal)),
        };
        refusals.extend(found.refusals);
        for entry in found.installed {
            if !installed.iter().any(|seen| seen.name == entry.name) {
                installed.push(entry);
            }
        }
        add_new(&mut recorded, found.recorded);
        if !found.shapes.is_empty() {
            unread.push((source, found.shapes));
        }
    }
    let vetted = vetted_extensions();
    for ext in secret_extensions {
        match ext.repository.as_str() {
            "core" => {
                // Core secret extensions (`httpfs`, `azure`) are permitted without a vetted-list
                // entry. Do not pre-record them in `recorded`: the run log records extensions
                // that steps actually install or report loaded.
            }
            "community" => match vetted.iter().find(|entry| entry.name == ext.name) {
                Some(entry) if entry.source == ExtensionSource::Community => {
                    if !installed.iter().any(|seen| seen.name == entry.name) {
                        installed.push(entry);
                    }
                    add_new(&mut recorded, [ext.name.clone()]);
                }
                Some(entry) => {
                    for secret in &ext.secrets {
                        refusals.push(format!(
                            "secrets.{secret} requires extension {} from the community registry, \
                             and {} is vetted from {}, not community",
                            ext.name,
                            ext.name,
                            entry.source.alias()
                        ));
                    }
                }
                None => {
                    for secret in &ext.secrets {
                        refusals.push(format!(
                            "secrets.{secret} requires extension {} from the community registry, \
                             and {} is not on the vetted list",
                            ext.name, ext.name
                        ));
                    }
                }
            },
            other => {
                for secret in &ext.secrets {
                    refusals.push(format!(
                        "secrets.{secret} requires extension {} from repository '{other}', \
                         which is not permitted",
                        ext.name
                    ));
                }
            }
        }
    }
    if !refusals.is_empty() {
        return Err(Error::ExtensionRefused { refusals });
    }
    let names = installed
        .iter()
        .map(|entry| entry.name.to_string())
        .collect();
    let warnings = installed
        .into_iter()
        .filter_map(|entry| unvetted_version_warning(entry, engine_version))
        .chain(
            unread
                .into_iter()
                .map(|(source, shapes)| run_time_warning(source, shapes)),
        )
        .collect();
    Ok(ExtensionInstalls {
        warnings,
        installed: names,
        recorded,
        tokens,
    })
}

/// The refusal of the SQL file `source` runs when DuckDB gave no tokens for it, or tokens arc
/// cannot read.
fn not_read(source: &ProtocolSql, refusal: Refusal) -> Error {
    let reason = match refusal {
        Refusal::NotStarted { program, reason } | Refusal::NotRun { program, reason } => {
            format!("DuckDB `{program}` did not answer: {reason}")
        }
        Refusal::Unreadable(reason) => reason,
        not_2 @ Refusal::NotDuckDb2 { .. } => not_2.to_string(),
    };
    Error::SqlNotRead {
        place: source.place.clone(),
        step: source.step.clone(),
        file: source.file.clone(),
        reason,
    }
}

/// One standalone `INSTALL [AND LOAD] <name> [FROM core]` statement in a SQL file that may be
/// skipped if the DuckDB running the step reports `<name>` statically linked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CoreInstallCandidate {
    /// Lower-cased extension name as written in the statement.
    extension: String,
    /// 1-based line in the file where the statement starts.
    line: usize,
    /// `[start, end)` byte offsets of the full statement in the file (recorded in `SkippedInstall`).
    byte_range: (usize, usize),
    /// `[start, end)` byte offsets to replace with ASCII spaces in the rewritten SQL.
    /// Equals `byte_range` for `INSTALL <name> [FROM core]`; covers only the `INSTALL ... AND `
    /// prefix before `LOAD` for `INSTALL AND LOAD <name> [FROM core]` so `LOAD` stays intact.
    blank_range: (usize, usize),
}

/// Every standalone `INSTALL [AND LOAD] <name>` or `INSTALL [AND LOAD] <name> FROM core`
/// statement in `file`, read from `tokens` (DuckDB's own tokenization of each CLI batch),
/// with its file byte range.
///
/// Not matched: `FORCE INSTALL`, any `FROM` repository other than `core`, an address or file
/// path (`INSTALL '<path>'`), a statement with `VERSION` or other clauses, or an `INSTALL`
/// inside a comment, string, dot command, `#` line or runtime SQL such as `query(...)`.
fn core_install_candidates(file: &[u8], tokens: &FileTokens) -> Vec<CoreInstallCandidate> {
    let mut found = Vec::new();
    for batch in &tokens.batches {
        let mut stmt_start = 0;
        let mut words: Vec<&Token> = Vec::new();
        for (i, token) in batch.tokens.iter().enumerate() {
            if token.word == ";" {
                if let Some(candidate) = match_core_install(
                    batch,
                    &batch.tokens[stmt_start..i],
                    &words,
                    token.start,
                    true,
                    file,
                ) {
                    found.push(candidate);
                }
                words.clear();
                stmt_start = i + 1;
            } else if !token.is_comment() {
                words.push(token);
            }
        }
        if let Some(candidate) = match_core_install(
            batch,
            &batch.tokens[stmt_start..],
            &words,
            batch.text.len(),
            false,
            file,
        ) {
            found.push(candidate);
        }
    }
    found
}

/// Match one statement of `batch` as a standalone `INSTALL [AND LOAD] <name>` or
/// `INSTALL [AND LOAD] <name> FROM core`, returning its lower-cased extension name, 1-based
/// file line, full statement `[start, end)` byte range, and `[start, end)` byte range to blank.
/// `end` is the byte offset of the terminating `;` when `terminated` is true.
fn match_core_install(
    batch: &BatchTokens,
    stmt_tokens: &[Token],
    words: &[&Token],
    end: usize,
    terminated: bool,
    file: &[u8],
) -> Option<CoreInstallCandidate> {
    let (first, last) = (*words.first()?, *words.last()?);
    let toks = to_tok(batch.text.as_bytes(), stmt_tokens);
    let (name_tok, is_and_load) = match toks.as_slice() {
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
        ] if kw.eq_ignore_ascii_case("install") => (name, false),
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
            (
                Tok::Word {
                    text: from_kw,
                    quoted: false,
                },
                _,
            ),
            (Tok::Word { text: repo, .. }, _),
        ] if kw.eq_ignore_ascii_case("install")
            && from_kw.eq_ignore_ascii_case("from")
            && repo == "core" =>
        {
            (name, false)
        }
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: and_kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: load_kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
        ] if kw.eq_ignore_ascii_case("install")
            && and_kw.eq_ignore_ascii_case("and")
            && load_kw.eq_ignore_ascii_case("load") =>
        {
            (name, true)
        }
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: and_kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: load_kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
            (
                Tok::Word {
                    text: from_kw,
                    quoted: false,
                },
                _,
            ),
            (Tok::Word { text: repo, .. }, _),
        ] if kw.eq_ignore_ascii_case("install")
            && and_kw.eq_ignore_ascii_case("and")
            && load_kw.eq_ignore_ascii_case("load")
            && from_kw.eq_ignore_ascii_case("from")
            && repo == "core" =>
        {
            (name, true)
        }
        _ => return None,
    };
    let raw_name = match name_tok {
        Tok::Word { text, quoted } if *quoted || !text.eq_ignore_ascii_case("from") => text,
        Tok::Str { raw, .. } => raw,
        _ => return None,
    };
    if raw_name.contains(['.', '/', '\\']) {
        return None;
    }
    let batch_start = first.start;
    let batch_end = if terminated {
        end.checked_add(1)?
    } else {
        last.start.checked_add(last.word.len())?
    };
    let file_start = batch.origin.at(batch_start)?;
    let file_end = batch.origin.at(batch_end.checked_sub(1)?)?.checked_add(1)?;
    if file_start >= file_end || file_end > file.len() {
        return None;
    }
    let blank_end = if is_and_load {
        let load_tok = words
            .get(2)
            .filter(|t| t.word.eq_ignore_ascii_case("load"))?;
        let file_load_start = batch.origin.at(load_tok.start)?;
        if file_start >= file_load_start || file_load_start >= file_end {
            return None;
        }
        file_load_start
    } else {
        file_end
    };
    if let Ok(text) = std::str::from_utf8(file)
        && (!text.is_char_boundary(file_start)
            || !text.is_char_boundary(blank_end)
            || !text.is_char_boundary(file_end))
    {
        return None;
    }
    let batch_line = batch.text.get(..batch_start)?.matches('\n').count();
    let line = batch
        .lines
        .get(batch_line)
        .copied()
        .unwrap_or_else(|| batch.lines.last().copied().unwrap_or(1));
    Some(CoreInstallCandidate {
        extension: raw_name.to_lowercase(),
        line,
        byte_range: (file_start, file_end),
        blank_range: (file_start, blank_end),
    })
}

/// Blank out each candidate in `candidates` whose extension is in `statically_linked`, returning
/// the rewritten SQL bytes and the recorded [`SkippedInstall`] entries, or `None` when none match.
///
/// Each skipped span's bytes are replaced with ASCII spaces, keeping `\n`, `\r` and `\0`
/// intact so line numbers, column offsets and CLI line reading of every following statement stay
/// identical to the Protocol's file. For `INSTALL AND LOAD`, only the `INSTALL ... AND ` prefix
/// is blanked so `LOAD <name> [FROM core];` stays intact.
fn strip_statically_linked_installs(
    source: &ProtocolSql,
    file: &[u8],
    candidates: Vec<CoreInstallCandidate>,
    statically_linked: &BTreeSet<String>,
) -> Option<(Vec<u8>, Vec<SkippedInstall>)> {
    let matched: Vec<CoreInstallCandidate> = candidates
        .into_iter()
        .filter(|c| statically_linked.contains(&c.extension))
        .collect();
    if matched.is_empty() {
        return None;
    }
    let mut rewritten = file.to_vec();
    let mut skipped = Vec::with_capacity(matched.len());
    for candidate in matched {
        let (start, end) = candidate.byte_range;
        let (blank_start, blank_end) = candidate.blank_range;
        let statement = String::from_utf8_lossy(&file[start..end]).into_owned();
        for b in &mut rewritten[blank_start..blank_end] {
            if !matches!(*b, b'\n' | b'\r' | 0) {
                *b = b' ';
            }
        }
        skipped.push(SkippedInstall {
            place: source.place.clone(),
            step: source.step.clone(),
            file: source.file.clone(),
            extension: candidate.extension,
            statement,
            line: candidate.line,
            byte_range: [start, end],
        });
    }
    Some((rewritten, skipped))
}

/// The SQL file `execute_sql` runs for a step or hook: either the Protocol's own file, or a
/// temporary copy with skipped `INSTALL` statements blanked out (removed when this is dropped).
pub(crate) struct PreparedSql {
    path: PathBuf,
    _temp: Option<AnswerDir>,
}

impl PreparedSql {
    fn original(path: &Path) -> Self {
        PreparedSql {
            path: path.to_path_buf(),
            _temp: None,
        }
    }

    /// Write `bytes` into a fresh temporary directory under the original file's name so the
    /// Protocol's file on disk stays unchanged.
    pub(crate) fn copy(original: &Path, bytes: &[u8]) -> Result<Self> {
        let failed = |source: std::io::Error| Error::StepExecution {
            step: original.display().to_string(),
            source,
        };
        let temp = AnswerDir::new().ok_or_else(|| {
            failed(std::io::Error::other(
                "arc could not make a temporary directory for the step's SQL",
            ))
        })?;
        let file_name = original
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("step.sql"));
        let copy_path = temp.path().join(file_name);
        std::fs::write(&copy_path, bytes).map_err(failed)?;
        Ok(PreparedSql {
            path: copy_path,
            _temp: Some(temp),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn is_copy(&self) -> bool {
        self._temp.is_some()
    }
}

/// The check of each SQL step's and hook's file just before it runs, for a file a step
/// earlier in the run wrote over or wrote where there was none. It holds what the checks
/// before the run found, and what each check since has found, so a file that has not changed
/// since the check before the run read it draws nothing: it holds no statement that check
/// refused, each extension it installs has been compared with its pin, and each warning it
/// draws has been printed. It also caches which extensions the DuckDB CLI reports statically
/// linked and records any `INSTALL` statements skipped for them.
#[derive(Default)]
pub(crate) struct ExtensionRecheck {
    /// Each vetted community extension a check has found.
    installed: Vec<String>,
    /// Each extension a file a check passed installs by name, from DuckDB's own repository
    /// or `FROM community`, once, in the order the run first found it.
    recorded: Vec<String>,
    /// Each pinned extension a check installed and found equal to its pin.
    pinned: Vec<PinnedExtension>,
    /// Each extension DuckDB reported loaded in the process of a SQL step or hook that passed,
    /// which the run log names after `recorded`.
    loaded: LoadedExtensions,
    /// The extensions (names and aliases, lower-cased) the DuckDB CLI reports statically
    /// linked, asked lazily once per run only when a file holds a candidate `INSTALL`.
    statically_linked: Option<BTreeSet<String>>,
    /// Each `INSTALL` statement skipped for a statically linked extension, in execution order.
    skipped_installs: Vec<SkippedInstall>,
    /// Each warning printed so far.
    warned: HashSet<String>,
    /// The tokens of each file a check has read, shared with the check before the run.
    tokens: TokenCache,
    pins: ExtensionPins,
    engine_version: Option<semver::Version>,
}

impl ExtensionRecheck {
    /// From what the checks before the run found: the vetted extensions
    /// [`check_extension_installs`] found, the extensions [`check_extension_pins`] found equal
    /// to their pins, and each warning the two printed.
    pub(crate) fn new(
        installs: ExtensionInstalls,
        pinned: Vec<PinnedExtension>,
        pin_warnings: Vec<String>,
        pins: &ExtensionPins,
        engine_version: Option<&semver::Version>,
    ) -> Self {
        ExtensionRecheck {
            installed: installs.installed,
            recorded: installs.recorded,
            pinned,
            loaded: LoadedExtensions::default(),
            statically_linked: None,
            skipped_installs: Vec::new(),
            warned: installs.warnings.into_iter().chain(pin_warnings).collect(),
            tokens: installs.tokens,
            pins: pins.clone(),
            engine_version: engine_version.cloned(),
        }
    }

    /// Each pinned extension a check found equal to its pin, before the run or just before a
    /// step or hook ran, which [`recheck_extension_pins`] hashes again when the run ends.
    pub(crate) fn pinned(&self) -> &[PinnedExtension] {
        &self.pinned
    }

    /// Each extension a file a check passed installs by name, from DuckDB's own repository or
    /// `FROM community`, once, in the order the run first found it: the extensions the run
    /// record names first, before each other extension a step's process reports it loaded.
    pub(crate) fn recorded(&self) -> &[String] {
        &self.recorded
    }

    /// Each extension DuckDB reported loaded in the process of a SQL step or hook that passed:
    /// the extensions the run log names after [`Self::recorded`].
    pub(crate) fn loaded(&self) -> &LoadedExtensions {
        &self.loaded
    }

    /// What a SQL step or hook adds each extension its process reported loaded to.
    pub(crate) fn loaded_mut(&mut self) -> &mut LoadedExtensions {
        &mut self.loaded
    }

    /// Each `INSTALL` statement skipped for a statically linked extension during this run.
    pub(crate) fn skipped_installs(&self) -> &[SkippedInstall] {
        &self.skipped_installs
    }

    /// The extensions (names and aliases, lower-cased) `engine` reports statically linked,
    /// asked once per run and shared with the check of each file.
    pub(crate) fn statically_linked(&mut self, engine: &dyn Engine) -> &BTreeSet<String> {
        self.statically_linked
            .get_or_insert_with(|| engine.statically_linked_extensions())
    }

    /// Add what [`check_connection_extensions`] found before the run: the extensions equal
    /// to their pins, hashed again when the run ends, and the warnings it gave, which the
    /// check of a file then does not print again.
    pub(crate) fn add_connection_extensions(
        &mut self,
        pinned: Vec<PinnedExtension>,
        warnings: &[String],
    ) {
        for found in pinned {
            if !self.pinned.contains(&found) {
                self.pinned.push(found);
            }
        }
        self.warned.extend(warnings.iter().cloned());
    }

    /// Fold what [`ensure_declared_extensions`] validated and ensured before the run into
    /// this recheck state: canonical extension names join `recorded` (for
    /// `run.engine.extensions`, avoiding duplicate or null-provenance entries when a step
    /// declares an alias such as `sqlite`), third-party names join `installed` (so per-step
    /// SQL rechecks do not duplicate work), pinned extensions join `pinned` (for end-of-run
    /// tamper recheck), and warnings are remembered so they are not printed twice.
    pub(crate) fn add_declared_extensions(
        &mut self,
        outcomes: &[ExtensionEnsureOutcome],
        pinned: Vec<PinnedExtension>,
        warnings: &[String],
    ) {
        add_new(
            &mut self.recorded,
            outcomes.iter().map(|o| o.canonical_name.clone()),
        );
        for outcome in outcomes {
            if outcome.source != ExtensionSource::Core
                && !self.installed.iter().any(|seen| seen == &outcome.name)
            {
                self.installed.push(outcome.name.clone());
            }
        }
        for found in pinned {
            if !self.pinned.contains(&found) {
                self.pinned.push(found);
            }
        }
        self.warned.extend(warnings.iter().cloned());
    }

    /// Just before the step or hook `source` names runs: read its file again, refuse it on
    /// what [`check_extension_installs`] refuses in a file, and check each vetted community
    /// extension it installs that no check has found against its pin, as
    /// [`check_extension_pins`] does. Returns each warning those two give that the run has not
    /// printed. A file arc cannot open is left to the engine, which reports it when it runs
    /// the file next; a file whose tokens DuckDB does not give, or gives in a form arc cannot
    /// read, is refused with [`Error::SqlNotRead`].
    pub(crate) fn check(
        &mut self,
        engine: &dyn Engine,
        source: &ProtocolSql,
    ) -> Result<Vec<String>> {
        let Ok(bytes) = std::fs::read(&source.path) else {
            return Ok(Vec::new());
        };
        self.check_bytes(engine, source, &bytes)
    }

    /// [`Self::check`], plus preparing the SQL file to hand to DuckDB: if the file contains any
    /// standalone `INSTALL <name>` or `INSTALL <name> FROM core` for an extension `engine`
    /// reports statically linked, writes a temporary copy with those statements blanked out and
    /// records each skip. Otherwise returns the Protocol's original path unchanged.
    pub(crate) fn check_and_prepare(
        &mut self,
        engine: &dyn Engine,
        source: &ProtocolSql,
    ) -> Result<(Vec<String>, PreparedSql)> {
        let Ok(bytes) = std::fs::read(&source.path) else {
            self.skipped_installs
                .retain(|entry| entry.place != source.place);
            return Ok((Vec::new(), PreparedSql::original(&source.path)));
        };
        let warnings = self.check_bytes(engine, source, &bytes)?;
        let candidates = {
            let file_tokens = self
                .tokens
                .get(&bytes, |file| engine.tokenize(file))
                .map_err(|refusal| not_read(source, refusal))?;
            core_install_candidates(&bytes, file_tokens)
        };
        // Replace any skips recorded by an earlier retry attempt of this same step/hook.
        self.skipped_installs
            .retain(|entry| entry.place != source.place);
        let prepared = if candidates.is_empty() {
            PreparedSql::original(&source.path)
        } else {
            let statically_linked = self
                .statically_linked
                .get_or_insert_with(|| engine.statically_linked_extensions());
            match strip_statically_linked_installs(source, &bytes, candidates, statically_linked) {
                Some((rewritten, skipped)) => {
                    let copy = PreparedSql::copy(&source.path, &rewritten)?;
                    self.skipped_installs.extend(skipped);
                    copy
                }
                None => PreparedSql::original(&source.path),
            }
        };
        Ok((warnings, prepared))
    }

    fn check_bytes(
        &mut self,
        engine: &dyn Engine,
        source: &ProtocolSql,
        bytes: &[u8],
    ) -> Result<Vec<String>> {
        let found = match self.tokens.get(bytes, |file| engine.tokenize(file)) {
            Ok(file_tokens) => check_file(source, file_tokens),
            Err(refusal) => return Err(not_read(source, refusal)),
        };
        if !found.refusals.is_empty() {
            return Err(Error::ExtensionRefusedBeforeItRan {
                place: source.place.clone(),
                step: source.step.clone(),
                refusals: found.refusals,
            });
        }
        let new: Vec<&VettedExtensionInfo> = found
            .installed
            .into_iter()
            .filter(|entry| !self.installed.iter().any(|seen| seen == entry.name))
            .collect();
        let names: Vec<String> = new.iter().map(|entry| entry.name.to_string()).collect();
        let (pinned, pin_warnings) =
            check_extension_pins(engine, &names, &self.pins, self.engine_version.as_ref())
                .map_err(|e| match e {
                    Error::ExtensionPinRefused { refusals } => {
                        Error::ExtensionPinRefusedBeforeItRan {
                            place: source.place.clone(),
                            step: source.step.clone(),
                            refusals,
                        }
                    }
                    e => e,
                })?;
        let unread = (!found.shapes.is_empty()).then(|| run_time_warning(source, found.shapes));
        let warnings = new
            .into_iter()
            .filter_map(|entry| unvetted_version_warning(entry, self.engine_version.as_ref()))
            .chain(unread)
            .chain(pin_warnings)
            .filter(|warning| self.warned.insert(warning.clone()))
            .collect();
        self.installed.extend(names);
        add_new(&mut self.recorded, found.recorded);
        self.pinned.extend(pinned);
        Ok(warnings)
    }
}

/// The warning for a vetted extension whose entry does not name `engine_version`, or `None`
/// when it names it. `arc run` and `arc upgrade` print it and go ahead.
pub(crate) fn unvetted_version_warning(
    entry: &VettedExtensionInfo,
    engine_version: Option<&semver::Version>,
) -> Option<String> {
    let engine = engine_version.map(|v| format!("v{v}"));
    if engine
        .as_deref()
        .is_some_and(|v| entry.duckdb_versions.contains(&v))
    {
        return None;
    }
    let vetted_on = entry.duckdb_versions.join(", ");
    let engine = engine.as_deref().map_or_else(
        || "arc could not read this engine's version".to_string(),
        |v| format!("this engine is DuckDB {v}"),
    );
    Some(format!(
        "{} is vetted on DuckDB {vetted_on}, and {engine}; running it anyway ({VETTED_EXTENSIONS_DOC})",
        entry.name
    ))
}

/// A community extension the check before the run installed and found equal to its pin,
/// which [`recheck_extension_pins`] hashes again when the run ends.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PinnedExtension {
    pub(crate) name: String,
    /// The DuckDB version the pin is for, as DuckDB prints it: `v1.5.5`.
    pub(crate) version: String,
    pub(crate) platform: String,
    pub(crate) pin: String,
    /// The file DuckDB named as the extension's `install_path`.
    pub(crate) path: PathBuf,
}

/// The pins under a manifest's `extensions:` key: name, DuckDB version, platform, SHA-256.
pub(crate) type ExtensionPins = BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>;

/// Before any step or hook runs: install each community extension in `installed` that
/// `pins` pins for the engine's DuckDB version and platform, on the DuckDB the steps run on,
/// and refuse the run when the installed file's SHA-256 differs from its pin, when the
/// install fails, or when DuckDB names no installed file. Return the extensions it found
/// equal to their pins, and one warning for each extension in `installed` with no pin for
/// this version and platform.
///
/// DuckDB is asked its platform only when an extension in `installed` has a pin for the
/// engine's version, so a Protocol with no pin makes the engine calls it made before pins.
/// With no engine version, no pin can be chosen, and each extension is unpinned.
pub(crate) fn check_extension_pins(
    engine: &dyn Engine,
    installed: &[String],
    pins: &ExtensionPins,
    engine_version: Option<&semver::Version>,
) -> Result<(Vec<PinnedExtension>, Vec<String>)> {
    let version = engine_version.map(|v| format!("v{v}"));
    let for_version = |name: &String| {
        version
            .as_ref()
            .and_then(|v| pins.get(name)?.get(v))
            .filter(|platforms| !platforms.is_empty())
    };
    let mut refusals = Vec::new();
    let platform = if installed.iter().any(|name| for_version(name).is_some()) {
        match engine.extension_platform() {
            Ok(platform) => Some(platform),
            Err(e) => {
                for name in installed.iter().filter(|name| for_version(name).is_some()) {
                    refusals.push(format!(
                        "{name} has a pin for DuckDB {}, and arc could not choose it: {e}",
                        version.as_deref().unwrap_or_default()
                    ));
                }
                return Err(Error::ExtensionPinRefused { refusals });
            }
        }
    } else {
        None
    };
    let mut pinned = Vec::new();
    let mut warnings = Vec::new();
    for name in installed {
        let source = vetted_entry(name)
            .map(|entry| entry.source)
            .unwrap_or(ExtensionSource::Community);
        let served_by = source.description();
        let pin = for_version(name)
            .zip(platform.as_ref())
            .and_then(|(platforms, platform)| platforms.get(platform));
        let (Some(version), Some(platform), Some(pin)) = (&version, &platform, pin) else {
            let place = match (&version, &platform) {
                (None, _) => {
                    "arc could not read this engine's DuckDB version to choose one".to_string()
                }
                (Some(v), None) => format!("for DuckDB {v}"),
                (Some(v), Some(p)) => format!("for DuckDB {v} on {p}"),
            };
            warnings.push(format!(
                "{name} has no pin under the extensions: key of arcform.yaml ({place}), so arc runs whichever build DuckDB installs; `arc upgrade {name}` pins the build {served_by} serves ({VETTED_EXTENSIONS_DOC})"
            ));
            continue;
        };
        let at = format!("{name} on DuckDB {version}, {platform}");
        let path = match engine.install_vetted_extension(name, source) {
            Ok(Some(path)) => path,
            Ok(None) => {
                refusals.push(format!(
                    "{at}: DuckDB named no installed file for {name} after installing it"
                ));
                continue;
            }
            Err(e) => {
                refusals.push(format!(
                    "{at}: arc could not install {name} to compare it with its pin: {e}"
                ));
                continue;
            }
        };
        match crate::fetch_cache::hash_file(&path) {
            Ok(found) if found == *pin => pinned.push(PinnedExtension {
                name: name.clone(),
                version: version.clone(),
                platform: platform.clone(),
                pin: pin.clone(),
                path,
            }),
            Ok(found) => refusals.push(format!(
                "{at}: pinned {pin}, and the installed file {} hashes to {found}; `arc upgrade {name}` installs the build {served_by} serves and pins it",
                path.display()
            )),
            Err(e) => refusals.push(format!(
                "{at}: arc could not read the installed file {}: {e}",
                path.display()
            )),
        }
    }
    if !refusals.is_empty() {
        return Err(Error::ExtensionPinRefused { refusals });
    }
    Ok((pinned, warnings))
}

/// Before any step runs: refuse a run whose connections need an extension arc does not
/// admit, and pin-check the vetted ones, as [`check_extension_installs`] and
/// [`check_extension_pins`] do for the extensions a Protocol's SQL installs.
///
/// `required` is a session prelude's `required_extensions`. A `core` extension passes. A
/// `community` one must be on the vetted list as a community extension, and then goes
/// through [`check_extension_pins`] against `manifest_extensions`. Any other repository
/// must be in [`PINNED_REPOSITORIES`], with the extension vetted from it, on a DuckDB at
/// least as new as both the extension and the repository need. Every refusal is returned at
/// once, one line each, naming the connection. Returns the extensions found equal to their
/// pins, and the warnings for vetted extensions with no pin or not vetted on this version.
pub(crate) fn check_connection_extensions(
    required: &[RequiredExtension],
    engine_version: Option<&semver::Version>,
    manifest_extensions: &ExtensionPins,
    engine: &dyn Engine,
) -> Result<(Vec<PinnedExtension>, Vec<String>)> {
    let vetted = admit_connection_extensions(required, engine_version)?;
    let names: Vec<String> = vetted.iter().map(|entry| entry.name.to_string()).collect();
    let (pinned, pin_warnings) =
        check_extension_pins(engine, &names, manifest_extensions, engine_version)?;
    let warnings = vetted
        .into_iter()
        .filter_map(|entry| unvetted_version_warning(entry, engine_version))
        .chain(pin_warnings)
        .collect();
    Ok((pinned, warnings))
}

/// The repository and vetting half of [`check_connection_extensions`], with no engine
/// asked: refuse a connection's extension arc does not admit, every refusal at once, one
/// line each, naming the connection. Returns the vetted entries of the community and
/// pinned-repository extensions, which still have their pins to be checked; a `core`
/// extension passes and is not returned. Read-only inspection uses it on its own.
pub(crate) fn admit_connection_extensions(
    required: &[RequiredExtension],
    engine_version: Option<&semver::Version>,
) -> Result<Vec<&'static VettedExtensionInfo>> {
    let mut refusals = Vec::new();
    let mut vetted: Vec<&'static VettedExtensionInfo> = Vec::new();
    for ext in required {
        let at = format!(
            "connection '{}' needs the {} extension",
            ext.connection, ext.name
        );
        let source = match ext.repository.as_str() {
            "core" => continue,
            "community" => ExtensionSource::Community.alias(),
            alias => {
                let floors: Vec<&str> = ext
                    .min_duckdb
                    .iter()
                    .map(String::as_str)
                    .chain(pinned_repository(alias).map(|repo| repo.min_duckdb))
                    .collect();
                // A floor arc cannot read is not dropped: it refuses.
                if let Some(bad) = floors
                    .iter()
                    .find(|min| semver::Version::parse(min).is_err())
                {
                    refusals.push(format!(
                        "{at} from the {} extension repository, which needs DuckDB >={bad}, \
                         and arc cannot read that version",
                        repository_label(alias)
                    ));
                    continue;
                }
                let too_old = floors
                    .iter()
                    .filter_map(|min| semver::Version::parse(min).ok())
                    .filter(|min| engine_version.is_none_or(|found| found < min))
                    .max();
                if let Some(min) = too_old {
                    let found = engine_version.map_or_else(
                        || "arc could not read this engine's version".to_string(),
                        |v| format!("this engine is DuckDB {v}"),
                    );
                    refusals.push(format!(
                        "{at} from the {} extension repository, which needs DuckDB >={min}, and {found}",
                        repository_label(alias)
                    ));
                    continue;
                }
                match pinned_repository(alias) {
                    Some(repo) => repo.alias,
                    None => {
                        refusals.push(format!(
                            "{at}, and arc has pinned no public key for the {} extension repository yet, so it cannot install from it",
                            repository_label(alias)
                        ));
                        continue;
                    }
                }
            }
        };
        match vetted_entry(&ext.name) {
            Some(entry) if entry.source.alias() == source => {
                if !vetted.iter().any(|seen| seen.name == entry.name) {
                    vetted.push(entry);
                }
            }
            _ => refusals.push(format!(
                "{at} from {source}, and {} is not on the vetted list as a {source} extension",
                ext.name
            )),
        }
    }
    if !refusals.is_empty() {
        return Err(Error::ExtensionRefused { refusals });
    }
    Ok(vetted)
}

/// Compile-time static core extensions built into every standard DuckDB release.
const STATIC_CORE_EXTENSIONS: &[&str] = &[
    "core_functions",
    "icu",
    "json",
    "parquet",
    "autocomplete",
    "shell",
];

/// Unified classifier for a declared DuckDB extension name:
///
/// 1. If `name` is in `vetted_extensions.json`, returns its vetted source (`Community` or `QueryFarm`).
/// 2. Otherwise, if `name` is in [`STATIC_CORE_EXTENSIONS`] or reported by `catalog`
///    (`duckdb_extensions()`, matching `extension_name` or `aliases`, case-insensitively) with
///    `install_mode = 'STATICALLY_LINKED'`, `installed = false`, or `installed_from = 'core'`,
///    returns [`ExtensionSource::Core`].
/// 3. Otherwise (including an unvetted third-party extension manually installed on disk with
///    `installed_from = 'community'` or `install_mode = 'UNKNOWN'`), returns an error naming the
///    extension.
pub(crate) fn classify_extension(
    name: &str,
    catalog: &ExtensionCatalog,
) -> std::result::Result<ExtensionSource, String> {
    let lower = name.to_ascii_lowercase();
    if !is_plain_extension_name(&lower) {
        return Err(format!(
            "extension '{name}' is not a plain extension name and is not on the vetted list"
        ));
    }
    if let Some(entry) = vetted_entry(&lower) {
        return Ok(entry.source);
    }
    if STATIC_CORE_EXTENSIONS.contains(&lower.as_str()) {
        return Ok(ExtensionSource::Core);
    }
    if let Some(ext) = catalog.find_extension(&lower)
        && (ext.install_mode.eq_ignore_ascii_case("STATICALLY_LINKED")
            || !ext.installed
            || ext.installed_from.eq_ignore_ascii_case("core"))
    {
        return Ok(ExtensionSource::Core);
    }
    Err(format!(
        "extension '{name}' is not a DuckDB core extension and is not on the vetted list"
    ))
}

/// Validate, install, pin-check, and report readiness for every declared DuckDB extension
/// outside step SQL.
///
/// Used by `arc run` preflight:
/// - Classifies every declared extension before running any `INSTALL`, refusing unvetted
///   extensions (including locally installed unvetted community extensions) with
///   [`Error::ExtensionRefused`].
/// - Checks `engine.statically_linked_extensions()` first so statically linked extensions
///   (including a compiled-in vetted extension such as `finetype` carrying a top-level pin)
///   skip `INSTALL`, emit one warning when pinned, and succeed without touching disk or network.
/// - Respects `offline`: refuses missing local extensions (or a missing/unpinned `query_farm`
///   repository definition) with [`Error::ExtensionEnsureFailed`] without calling `INSTALL`.
/// - Verifies SHA-256 pins for pinned third-party extensions, returning [`PinnedExtension`]s
///   for end-of-run tamper rechecks and refusing mismatches with [`Error::ExtensionPinRefused`].
pub(crate) fn ensure_declared_extensions(
    engine: &dyn Engine,
    declared: &[String],
    pins: &ExtensionPins,
    engine_version: Option<&semver::Version>,
    offline: bool,
    mut on_event: impl FnMut(EnsureEvent),
) -> Result<(
    Vec<ExtensionEnsureOutcome>,
    Vec<PinnedExtension>,
    Vec<String>,
)> {
    if declared.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }

    let mut unique: Vec<String> = Vec::with_capacity(declared.len());
    for raw in declared {
        let lower = raw.to_ascii_lowercase();
        if !unique.iter().any(|seen| seen == &lower) {
            unique.push(lower);
        }
    }

    let catalog = engine.extension_catalog()?;

    // Phase 1: Classify every declared extension before installing anything.
    let mut classified: Vec<(String, ExtensionSource)> = Vec::with_capacity(unique.len());
    let mut unvetted_refusals: Vec<String> = Vec::new();
    for name in &unique {
        match classify_extension(name, &catalog) {
            Ok(source) => classified.push((name.clone(), source)),
            Err(message) => {
                on_event(EnsureEvent::Refused {
                    extension: name.clone(),
                    code: EnsureRefusalCode::Unvetted,
                    message: message.clone(),
                });
                unvetted_refusals.push(message);
            }
        }
    }
    if !unvetted_refusals.is_empty() {
        return Err(Error::ExtensionRefused {
            refusals: unvetted_refusals,
        });
    }

    let version = engine_version.map(|v| format!("v{v}"));
    let for_version = |name: &str| {
        version
            .as_ref()
            .and_then(|v| pins.get(name)?.get(v))
            .filter(|platforms| !platforms.is_empty())
    };

    // Resolve platform lazily only when at least one declared third-party extension carries a
    // pin for the active DuckDB version.
    let needs_platform = classified
        .iter()
        .any(|(name, source)| *source != ExtensionSource::Core && for_version(name).is_some());
    let platform_result: Option<Result<String>> =
        needs_platform.then(|| engine.extension_platform());
    if let Some(Err(ref e)) = platform_result {
        let mut refusals = Vec::new();
        for (name, source) in &classified {
            let is_static = catalog.is_statically_linked(name);
            if *source != ExtensionSource::Core && !is_static && for_version(name).is_some() {
                let msg = format!(
                    "{name} has a pin for DuckDB {}, and arc could not choose it: {e}",
                    version.as_deref().unwrap_or_default()
                );
                on_event(EnsureEvent::Refused {
                    extension: name.clone(),
                    code: EnsureRefusalCode::PinMismatch,
                    message: msg.clone(),
                });
                refusals.push(msg);
            }
        }
        if !refusals.is_empty() {
            return Err(Error::ExtensionPinRefused { refusals });
        }
    }
    let platform = platform_result.and_then(Result::ok);

    // Phase 2: Check static-link skip, local readiness, install if online, and verify pins.
    let mut outcomes = Vec::with_capacity(classified.len());
    let mut pinned_list = Vec::new();
    let mut all_warnings = Vec::new();
    let mut pin_refusals = Vec::new();
    let mut ensure_refusals = Vec::new();

    for (name, source) in classified {
        on_event(EnsureEvent::Checking {
            extension: name.clone(),
            source,
        });
        let canonical_name = if source == ExtensionSource::Core {
            catalog
                .find_extension(&name)
                .map(|ext| ext.name.to_ascii_lowercase())
                .unwrap_or_else(|| name.clone())
        } else {
            name.clone()
        };
        let mut ext_warnings = Vec::new();
        if source != ExtensionSource::Core
            && let Some(entry) = vetted_entry(&name)
            && let Some(w) = unvetted_version_warning(entry, engine_version)
        {
            ext_warnings.push(w);
        }

        // Statically linked fast path (checked before source-specific install/pin branches so
        // compiled-in vetted third-party extensions such as `finetype` on Store succeed cleanly).
        if catalog.is_statically_linked(&name) {
            if source != ExtensionSource::Core {
                let has_pin = match (&version, &platform) {
                    (Some(_), Some(plat)) => {
                        for_version(&name).is_some_and(|plats| plats.contains_key(plat))
                    }
                    (Some(_), None) => for_version(&name).is_some(),
                    _ => false,
                };
                if has_pin {
                    ext_warnings.push(format!(
                        "{name} is statically linked into this DuckDB build, so its manifest file pin cannot be checked; running the built-in build"
                    ));
                }
            }
            all_warnings.extend(ext_warnings.iter().cloned());
            let outcome = ExtensionEnsureOutcome {
                name,
                canonical_name,
                source,
                status: ExtensionEnsureStatus::StaticallyLinked,
                install_path: Some(PathBuf::from(BUILT_IN)),
                pinned: false,
                sha256: None,
                warnings: ext_warnings,
            };
            on_event(EnsureEvent::Ready(outcome.clone()));
            outcomes.push(outcome);
            continue;
        }

        match source {
            ExtensionSource::Core => {
                let local_core = catalog
                    .find_extension(&name)
                    .filter(|ext| ext.installed && ext.installed_from.eq_ignore_ascii_case("core"));
                let (status, install_path) = if let Some(ext) = local_core {
                    (
                        ExtensionEnsureStatus::AlreadyInstalled,
                        ext.install_path.clone(),
                    )
                } else if offline {
                    let message = format!(
                        "{name} is not installed locally and this run is offline (--offline or {}); run without --offline (and unset {}) so arc can install it",
                        crate::local_assets::run_plan::OFFLINE_ENV,
                        crate::local_assets::run_plan::OFFLINE_ENV
                    );
                    on_event(EnsureEvent::Refused {
                        extension: name.clone(),
                        code: EnsureRefusalCode::OfflineMissing,
                        message: message.clone(),
                    });
                    ensure_refusals.push(message);
                    continue;
                } else {
                    on_event(EnsureEvent::Installing {
                        extension: name.clone(),
                        source,
                    });
                    match engine.install_vetted_extension(&name, ExtensionSource::Core) {
                        Ok(path) => (ExtensionEnsureStatus::Installed, path),
                        Err(e) => {
                            let message =
                                format!("arc could not install core extension {name}: {e}");
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::InstallFailed,
                                message: message.clone(),
                            });
                            ensure_refusals.push(message);
                            continue;
                        }
                    }
                };
                let sha256 = install_path
                    .as_deref()
                    .and_then(|p| crate::fetch_cache::hash_file(p).ok());
                all_warnings.extend(ext_warnings.iter().cloned());
                let outcome = ExtensionEnsureOutcome {
                    name,
                    canonical_name,
                    source,
                    status,
                    install_path,
                    pinned: false,
                    sha256,
                    warnings: ext_warnings,
                };
                on_event(EnsureEvent::Ready(outcome.clone()));
                outcomes.push(outcome);
            }
            ExtensionSource::Community | ExtensionSource::QueryFarm => {
                let served_by = source.description();
                let pin = for_version(&name)
                    .zip(platform.as_ref())
                    .and_then(|(platforms, plat)| platforms.get(plat));
                if pin.is_none() {
                    let place = match (&version, &platform) {
                        (None, _) => {
                            "arc could not read this engine's DuckDB version to choose one"
                                .to_string()
                        }
                        (Some(v), None) => format!("for DuckDB {v}"),
                        (Some(v), Some(p)) => format!("for DuckDB {v} on {p}"),
                    };
                    ext_warnings.push(format!(
                        "{name} has no pin under the extensions: key of arcform.yaml ({place}), so arc runs whichever build DuckDB installs; `arc upgrade {name}` pins the build {served_by} serves ({VETTED_EXTENSIONS_DOC})"
                    ));
                }

                let local_ready = match source {
                    ExtensionSource::Community => catalog
                        .find_extension(&name)
                        .filter(|ext| {
                            ext.installed && ext.installed_from.eq_ignore_ascii_case("community")
                        })
                        .and_then(|ext| ext.install_path.clone()),
                    ExtensionSource::QueryFarm => {
                        if catalog.query_farm_repo_valid() {
                            catalog.repo_extension_path(QUERY_FARM_ALIAS, &name)
                        } else {
                            None
                        }
                    }
                    ExtensionSource::Core => unreachable!(),
                };

                let (status, path) = if let Some(path) = local_ready {
                    (ExtensionEnsureStatus::AlreadyInstalled, path)
                } else if offline {
                    let message = if source == ExtensionSource::QueryFarm
                        && !catalog.query_farm_repo_valid()
                        && catalog
                            .repo_extension_path(QUERY_FARM_ALIAS, &name)
                            .is_some()
                    {
                        format!(
                            "{name} needs the pinned query_farm repository definition to be registered, and this run is offline (--offline or {}); run without --offline (and unset {}) so arc can register it",
                            crate::local_assets::run_plan::OFFLINE_ENV,
                            crate::local_assets::run_plan::OFFLINE_ENV
                        )
                    } else {
                        format!(
                            "{name} is not installed locally and this run is offline (--offline or {}); run without --offline (and unset {}) so arc can install it",
                            crate::local_assets::run_plan::OFFLINE_ENV,
                            crate::local_assets::run_plan::OFFLINE_ENV
                        )
                    };
                    on_event(EnsureEvent::Refused {
                        extension: name.clone(),
                        code: EnsureRefusalCode::OfflineMissing,
                        message: message.clone(),
                    });
                    ensure_refusals.push(message);
                    continue;
                } else {
                    on_event(EnsureEvent::Installing {
                        extension: name.clone(),
                        source,
                    });
                    match engine.install_vetted_extension(&name, source) {
                        Ok(Some(path)) => (ExtensionEnsureStatus::Installed, path),
                        Ok(None) => {
                            let message = format!(
                                "DuckDB named no installed file for {name} after installing it"
                            );
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::InstallFailed,
                                message: message.clone(),
                            });
                            ensure_refusals.push(message);
                            continue;
                        }
                        Err(e) => {
                            let message =
                                format!("arc could not install {name} from {served_by}: {e}");
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::InstallFailed,
                                message: message.clone(),
                            });
                            ensure_refusals.push(message);
                            continue;
                        }
                    }
                };

                let (is_pinned, sha256) = if let (Some(ver), Some(plat), Some(expected_pin)) =
                    (&version, &platform, pin)
                {
                    let at = format!("{name} on DuckDB {ver}, {plat}");
                    match crate::fetch_cache::hash_file(&path) {
                        Ok(found) if found == *expected_pin => {
                            pinned_list.push(PinnedExtension {
                                name: name.clone(),
                                version: ver.clone(),
                                platform: plat.clone(),
                                pin: expected_pin.clone(),
                                path: path.clone(),
                            });
                            (true, Some(found))
                        }
                        Ok(found) => {
                            let message = format!(
                                "{at}: pinned {expected_pin}, and the installed file {} hashes to {found}; `arc upgrade {name}` installs the build {served_by} serves and pins it",
                                path.display()
                            );
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::PinMismatch,
                                message: message.clone(),
                            });
                            pin_refusals.push(message);
                            continue;
                        }
                        Err(e) => {
                            let message = format!(
                                "{at}: arc could not read the installed file {}: {e}",
                                path.display()
                            );
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::PinMismatch,
                                message: message.clone(),
                            });
                            pin_refusals.push(message);
                            continue;
                        }
                    }
                } else {
                    (false, crate::fetch_cache::hash_file(&path).ok())
                };

                all_warnings.extend(ext_warnings.iter().cloned());
                let outcome = ExtensionEnsureOutcome {
                    name,
                    canonical_name,
                    source,
                    status,
                    install_path: Some(path),
                    pinned: is_pinned,
                    sha256,
                    warnings: ext_warnings,
                };
                on_event(EnsureEvent::Ready(outcome.clone()));
                outcomes.push(outcome);
            }
        }
    }

    if !pin_refusals.is_empty() {
        pin_refusals.extend(ensure_refusals);
        return Err(Error::ExtensionPinRefused {
            refusals: pin_refusals,
        });
    }
    if !ensure_refusals.is_empty() {
        return Err(Error::ExtensionEnsureFailed {
            refusals: ensure_refusals,
        });
    }

    Ok((outcomes, pinned_list, all_warnings))
}

/// When the run ends: hash each file [`check_extension_pins`] found equal to its pin
/// again, and fail the run when one differs, because a step replaced it.
pub(crate) fn recheck_extension_pins(pinned: &[PinnedExtension]) -> Result<()> {
    let changes: Vec<String> = pinned
        .iter()
        .filter_map(|ext| {
            let at = format!("{} on DuckDB {}, {}", ext.name, ext.version, ext.platform);
            match crate::fetch_cache::hash_file(&ext.path) {
                Ok(found) if found == ext.pin => None,
                Ok(found) => Some(format!(
                    "{at}: pinned {}, and when the run ended {} hashed to {found}",
                    ext.pin,
                    ext.path.display()
                )),
                Err(e) => Some(format!(
                    "{at}: pinned {}, and when the run ended {} could not be read: {e}",
                    ext.pin,
                    ext.path.display()
                )),
            }
        })
        .collect();
    if changes.is_empty() {
        Ok(())
    } else {
        Err(Error::ExtensionChanged { changes })
    }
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
    }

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
            }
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

            // Simulate timeout if configured and a timeout was provided.
            if timeout.is_some() && *self.timeout_should_fire.borrow() {
                return Err(Error::StepTimeout {
                    step: command.to_string(),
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
mod tests {
    use super::*;

    #[test]
    fn what_a_source_answered_is_scrubbed() {
        let e = Error::SourceAnswered {
            step: "get".to_string(),
            answer: crate::error::Answer::Missing,
            message: "no key-0123456789 here".to_string(),
        };
        let Error::SourceAnswered { step, message, .. } =
            scrub_error(e, &["key-0123456789".to_string()])
        else {
            panic!("another error");
        };
        assert_eq!(step, "get");
        assert_eq!(message, format!("no {SCRUBBED} here"));
    }

    #[test]
    fn scrubbing_replaces_the_longest_secret_first_and_leaves_short_values() {
        let secrets = vec![
            "sup3rs3cret".to_string(),
            "sup3rs3cretvalue".to_string(),
            String::new(),
            "abc".to_string(),
        ];
        assert_eq!(
            scrub_secrets("PASSWORD 'sup3rs3cretvalue' and sup3rs3cret, abc", &secrets),
            "PASSWORD '[redacted]' and [redacted], abc"
        );
        assert_eq!(scrub_secrets("nothing here", &[]), "nothing here");
        match scrub_error(
            Error::StepFailed {
                step: "s".into(),
                code: 1,
                stderr: "Parser Error: near 'sup3rs3cretvalue'".into(),
            },
            &secrets,
        ) {
            Error::StepFailed { stderr, .. } => {
                assert_eq!(stderr, "Parser Error: near '[redacted]'")
            }
            other => panic!("{other:?}"),
        }
    }

    // A credential holding a quote or a backslash is not in the prelude as resolved: a SQL
    // literal doubles its `'`, and a libpq connection string escapes `'` and `\` with `\`
    // before a literal quotes it again. Every one of those forms goes.
    #[test]
    fn every_form_a_secret_takes_in_the_prelude_is_scrubbed() {
        let secret = r"pa'ss\w0rd".to_string();
        let forms = [
            r"pa'ss\w0rd",
            r"pa''ss\w0rd",
            r"pa\'ss\\w0rd",
            r"pa\''ss\\w0rd",
        ];
        for form in forms {
            let text = format!("LINE 1: ... PASSWORD '{form}' BOGUS");
            let out = scrub_secrets(&text, std::slice::from_ref(&secret));
            assert_eq!(out, "LINE 1: ... PASSWORD '[redacted]' BOGUS", "{form}");
        }
        // A credential the prelude writes goes from four characters up.
        assert_eq!(
            scrub_secrets("pw=hunt", &["hunt".to_string()]),
            "pw=[redacted]"
        );
        assert_eq!(scrub_secrets("pw=abc", &["abc".to_string()]), "pw=abc");
        // One over several lines goes line by line too, as stderr is scrubbed a line at
        // a time.
        let key = "-----BEGIN KEY-----\nMIIEabcdefgh\n-----END KEY-----".to_string();
        assert!(!scrub_secrets("bad key MIIEabcdefgh\n", &[key]).contains("MIIEabcdefgh"));
    }

    // DuckDB's stderr still streams with a secret to scrub: each line goes out scrubbed as
    // it is written, and the text kept for the error is scrubbed the same way.
    #[cfg(unix)]
    #[test]
    fn stderr_is_scrubbed_a_line_at_a_time() {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("printf 'one sup3rs3cret\\n' >&2; printf 'two sup3r' >&2; printf 's3cret' >&2")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = SqlStderr::start(&mut child, &["sup3rs3cret".to_string()], None);
        child.wait().unwrap();
        let text = stderr.finish(STDERR_GRACE);
        assert_eq!(text, "one [redacted]\ntwo [redacted]");
    }

    // A process a step left behind holds the pipe open; what the step wrote is still handed
    // back, without waiting for that process.
    #[cfg(unix)]
    #[test]
    fn a_sql_steps_stderr_is_read_without_waiting_for_a_process_it_left() {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("echo refused >&2; sleep 20 >/dev/null &")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let stderr = SqlStderr::start(&mut child, &[], None);
        child.wait().unwrap();
        assert_eq!(stderr.finish(STDERR_GRACE), "refused\n");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_prelude_and_the_step_go_in_one_private_file_with_the_preludes_output_set_aside() {
        let answer = AnswerDir::new().unwrap();
        let path = write_prelude_step(
            &answer,
            "CREATE TEMP SECRET s (TYPE postgres, PASSWORD 'p');\nATTACH 'x' AS \"x\";",
            b"SELECT 1;\n",
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let printed = answer.path().join("prelude.out");
        assert_eq!(
            text,
            format!(
                ".output '{}'\nCREATE TEMP SECRET s (TYPE postgres, PASSWORD 'p');\nATTACH 'x' AS \"x\";\n.output\nSELECT 1;\n",
                printed.display()
            )
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let dir = answer.path().to_path_buf();
        drop(answer);
        assert!(!dir.exists(), "the prelude goes with its directory");
    }

    #[test]
    fn a_failed_command_keeps_its_stderr_and_a_passing_one_returns_promptly() {
        let env = HashMap::new();
        let no_strip = BTreeSet::new();
        match DuckDbEngine.execute_command(
            "echo 'first' >&2; echo 'the refusal' >&2; exit 4",
            &env,
            &no_strip,
            &[],
            false,
            None,
            None,
        ) {
            Err(Error::StepFailed { code, stderr, .. }) => {
                assert_eq!(code, 4);
                assert_eq!(stderr, "first\nthe refusal");
            }
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }
        // A process left behind holds the pipe open; a step that passed does not wait on it.
        let started = Instant::now();
        let out = DuckDbEngine
            .execute_command(
                "sleep 5 >/dev/null & echo done",
                &env,
                &no_strip,
                &[],
                true,
                None,
                None,
            )
            .unwrap();
        assert_eq!(out.stdout.as_deref(), Some("done"));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    // A timeout stops the programs a line started, not only the shell running it: brush
    // never replaces itself with the line's program, so killing it alone would leave the
    // program running.
    #[test]
    fn a_timeout_stops_the_programs_a_command_line_started() {
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let pid_file = |name: &str| dir.path().join(name).display().to_string();
        let no_strip = BTreeSet::new();
        for (name, line) in [
            ("alone", "sh -c 'echo $$ > {}; exec sleep 30'"),
            (
                "in_background",
                "sh -c 'echo $$ > {}; exec sleep 30' & echo started; wait",
            ),
            ("in_a_pipeline", "sh -c 'echo $$ > {}; exec sleep 30' | cat"),
            // These run on threads of brush's own, which dropping the shell does not reach.
            (
                "in_a_substitution",
                "x=$(sh -c 'echo $$ > {}; exec sleep 30')",
            ),
            ("in_a_subshell", "( sh -c 'echo $$ > {}; exec sleep 30' )"),
            (
                "in_a_loop_stage",
                "echo a | while read l; do sh -c 'echo $$ > {}; exec sleep 30'; done",
            ),
        ] {
            let file = pid_file(name);
            let line = line.replace("{}", &file);
            // Long enough for the line to start its program on a loaded machine.
            let timeout = Duration::from_secs(3);
            let started = Instant::now();
            match DuckDbEngine.execute_command(
                &line,
                &env,
                &no_strip,
                &[],
                false,
                None,
                Some(timeout),
            ) {
                Err(Error::StepTimeout { .. }) => {}
                other => panic!("{name}: expected StepTimeout, got {:?}", other.map(|_| ())),
            }
            assert!(started.elapsed() < Duration::from_secs(15), "{name}");
            let pid = std::fs::read_to_string(&file)
                .unwrap_or_else(|e| panic!("{name}: the program never started: {e}"));
            let pid = pid.trim();
            // A killed program is gone once reaped; its new parent may take a moment.
            let alive = || {
                Command::new("kill")
                    .args(["-0", pid])
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while alive() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let outlived = alive();
            if outlived {
                let _ = Command::new("kill").arg(pid).status();
            }
            assert!(!outlived, "{name}: the line's program outlived its timeout");
        }
    }

    fn capture(line: &str, timeout: Duration) -> Result<StepOutput> {
        DuckDbEngine.execute_command(
            line,
            &HashMap::new(),
            &BTreeSet::new(),
            &[],
            true,
            None,
            Some(timeout),
        )
    }

    #[test]
    fn a_captured_command_past_its_timeout_is_stopped_and_reported_as_timed_out() {
        let dir = tempfile::tempdir().unwrap();
        let finished = dir.path().join("finished");
        let line = format!("echo started; sleep 8; echo x > {}", finished.display());
        let started = Instant::now();
        match capture(&line, Duration::from_secs(2)) {
            Err(Error::StepTimeout { .. }) => {}
            other => panic!("expected StepTimeout, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(7));
        // Past when the line would have finished, had it been left running.
        std::thread::sleep(Duration::from_secs(10).saturating_sub(started.elapsed()));
        assert!(!finished.exists(), "the line ran on after its timeout");
    }

    #[test]
    fn a_captured_command_within_its_timeout_hands_on_its_whole_output() {
        // More than a pipe holds, so the line cannot exit unless its output is read as it runs.
        let out = capture("seq 1 100000", Duration::from_secs(60)).unwrap();
        let expected: Vec<String> = (1..=100_000).map(|n| n.to_string()).collect();
        assert!(out.stdout.as_deref() == Some(expected.join("\n").as_str()));

        // What a program the line left running writes after the line exits is output too.
        let out = capture(
            "sh -c 'sleep 1; echo late' & echo first",
            Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(out.stdout.as_deref(), Some("first\nlate"));
    }

    // Output still open at the limit is not whole, so the step does not pass with part of it.
    // The limit counts from the line's start: `sleep 7` closes the output after the limit, but
    // sooner than five seconds after the line exits, so a wait counted from there would pass.
    #[test]
    fn captured_output_held_open_past_the_timeout_is_a_timeout() {
        let line = "sleep 7 & sleep 3; echo first";
        match capture(line, Duration::from_secs(5)) {
            Err(Error::StepTimeout { step }) => assert_eq!(step, line),
            other => panic!("expected StepTimeout, got {other:?}"),
        }
    }

    #[test]
    fn settle_waits_a_moment_for_a_held_pipe_and_no_longer() {
        // `sleep` holds the pipe open after `sh` exits, so the reader is not done.
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 3 >/dev/null &")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let tail = StderrTail::start(&mut child);
        child.wait().unwrap();
        let started = Instant::now();
        tail.settle();
        let waited = started.elapsed();
        assert!(waited >= STDERR_SETTLE, "{waited:?}");
        assert!(waited < Duration::from_secs(2), "{waited:?}");
    }

    #[test]
    fn the_tail_is_the_last_lines_with_text_and_drops_a_cut_first_line() {
        assert_eq!(last_lines(b"a\n\n b  \nc\n", false, 2), " b\nc");
        assert_eq!(last_lines(b"rtial\nwhole\n", true, 5), "whole");
        assert_eq!(last_lines(b"", false, 5), "");
        let mut buf = TailBuffer::default();
        buf.push(&vec![b'x'; 3 * STDERR_TAIL_BYTES]);
        assert!(buf.cut && buf.bytes.len() == STDERR_TAIL_BYTES);
    }

    // Every arc build must link a DuckDB that reports the release, not a development
    // version, or it looks its extensions up under a commit hash.
    #[test]
    fn the_linked_duckdb_reports_the_release_version() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let version: String = conn
            .query_row("SELECT version()", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            version, DUCKDB_RECOMMENDED,
            "link DuckDB's release library (DUCKDB_LIB_DIR); a development build such as \
             Homebrew's library reports a development version"
        );
    }

    // The bundled build compiles ICU in, so a time-zone expression needs no `INSTALL icu`.
    #[test]
    fn the_linked_duckdb_has_icu() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(
            "SET autoinstall_known_extensions = false; SET autoload_known_extensions = false",
        )
        .unwrap();
        let hour: i64 = conn
            .query_row(
                "SELECT hour(TIMESTAMPTZ '2026-01-01 00:00:00+00' AT TIME ZONE 'Asia/Tokyo')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hour, 9);
    }

    fn parse_version(output: &str) -> Option<semver::Version> {
        parse_engine_version(output).map(|parsed| parsed.version)
    }

    // Parse version with codename (standard DuckDB format).
    #[test]
    fn test_lrp_parse_version_with_codename() {
        let version = parse_version("v1.5.2 (Variegata) 8a5851971f");
        assert_eq!(version.unwrap(), semver::Version::new(1, 5, 2));
    }

    // A development build of a release's own commit is that release.
    #[test]
    fn a_tokenizer_error_naming_autocomplete_or_sql_tokenize_is_said_as_a_missing_extension() {
        for error in [
            "Extension Autoloading Error: the required extension 'autocomplete'",
            "Catalog Error: Table Function with name sql_tokenize does not exist!",
        ] {
            assert_eq!(
                no_tokenizer_cause("the duckdb on PATH", error),
                "the duckdb on PATH cannot read SQL into tokens, because it was built without \
                 DuckDB's autocomplete extension. arc needs those tokens to check what each SQL \
                 step installs.",
                "{error}"
            );
        }
    }

    #[test]
    fn any_other_tokenizer_error_is_quoted_rather_than_named() {
        assert_eq!(
            no_tokenizer_cause(
                "the duckdb on PATH",
                "Out of Memory Error: could not allocate"
            ),
            "the duckdb on PATH could not answer DuckDB's tokenizer, `sql_tokenize`, and said \
             \"Out of Memory Error: could not allocate\". arc needs those tokens to check what \
             each SQL step installs."
        );
    }

    // DuckDB's error can run to several lines; the one-line refusal and warning quote it on
    // one, and the sentence goes on after it.
    #[test]
    fn a_multi_line_tokenizer_error_is_quoted_on_one_line() {
        let error =
            "Parser Error: syntax error at or near \"x\"\n\nLINE 1: SELECT x\n               ^\n";
        let cause = no_tokenizer_cause("the duckdb on PATH", error);
        assert_eq!(
            cause,
            "the duckdb on PATH could not answer DuckDB's tokenizer, `sql_tokenize`, and said \
             \"Parser Error: syntax error at or near \"x\" LINE 1: SELECT x ^\". arc needs those \
             tokens to check what each SQL step installs."
        );
        assert!(!cause.contains('\n'), "{cause}");
        let warning = crate::introspect::no_tokenizer_warning("the duckdb on PATH", error);
        assert!(!warning.contains('\n'), "{warning}");
        let refusal = crate::error::Error::NoTokenizer {
            which: "the duckdb on PATH".to_string(),
            error: error.to_string(),
        }
        .to_string();
        assert!(!refusal.contains('\n'), "{refusal}");
    }

    #[test]
    fn a_told_duckdb_is_named_by_its_path_with_its_printed_version_quoted() {
        let told = DuckDbProgram::Told(PathBuf::from("/opt/duckdb"));
        assert_eq!(
            which_duckdb(&told, "v2.0.0-dev88614 (Development Version) d54cbbe3df\n"),
            "the DuckDB ARC_DUCKDB_BIN names, `/opt/duckdb`, which prints \
             `v2.0.0-dev88614 (Development Version) d54cbbe3df`,"
        );
        assert_eq!(
            which_duckdb(&told, ""),
            "the DuckDB ARC_DUCKDB_BIN names, `/opt/duckdb`,"
        );
    }

    #[test]
    fn a_dev_build_of_a_release_commit_parses_as_the_release() {
        let parsed =
            parse_engine_version("v2.0.0-dev88614 (Development Version) d54cbbe3df").unwrap();
        assert_eq!(parsed.version, semver::Version::new(2, 0, 0));
        assert_eq!(parsed.dev_build.as_deref(), Some("v2.0.0-dev88614"));
        let release = parse_engine_version("v2.0.0 (Cyanoptera) d54cbbe3df").unwrap();
        assert_eq!(release.version, semver::Version::new(2, 0, 0));
        assert!(release.dev_build.is_none());
    }

    // Another commit, a commit too short to tell, or another version keeps the pre-release.
    #[test]
    fn a_dev_build_of_the_2_0_1_commit_is_that_release() {
        let parsed = parse_engine_version("v2.0.1-dev1 (Development Version) 8d78114e90").unwrap();
        assert_eq!(parsed.version, semver::Version::new(2, 0, 1));
    }

    #[test]
    fn a_dev_build_of_any_other_commit_keeps_its_pre_release() {
        for output in [
            "v2.0.0-dev88614 (Development Version) 0123456789",
            "v2.0.0-dev88614 (Development Version) d54cb",
            "v2.0.1-dev88614 (Development Version) d54cbbe3df",
            "v2.0.0-dev88614",
        ] {
            let parsed = parse_engine_version(output).unwrap();
            assert!(!parsed.version.pre.is_empty(), "{output}");
            assert!(parsed.dev_build.is_none(), "{output}");
        }
    }

    // Parse version without codename.
    #[test]
    fn test_lrp_parse_version_without_codename() {
        let version = parse_version("v0.10.0 1234abc");
        assert_eq!(version.unwrap(), semver::Version::new(0, 10, 0));
    }

    // Parse bare version (no leading 'v').
    #[test]
    fn test_lrp_parse_bare_version() {
        let version = parse_version("1.5.2");
        assert_eq!(version.unwrap(), semver::Version::new(1, 5, 2));
    }

    // Unparseable output returns None.
    #[test]
    fn test_lrp_unparseable_version_returns_none() {
        assert!(parse_version("not a version").is_none());
        assert!(parse_version("").is_none());
        assert!(parse_version("duckdb").is_none());
    }

    // MockEngine returns configurable version.
    #[test]
    fn test_lrp_mock_engine_configurable_version() {
        let engine = mock::MockEngine::new();

        // Default is 2.0.0, inside the supported range.
        let info = engine.preflight().unwrap();
        assert_eq!(info.version.unwrap(), semver::Version::new(2, 0, 0));

        // Set custom version.
        engine.set_version(Some(semver::Version::new(2, 1, 0)));
        let info = engine.preflight().unwrap();
        assert_eq!(info.version.unwrap(), semver::Version::new(2, 1, 0));

        // Set None (unparseable).
        engine.set_version(None);
        let info = engine.preflight().unwrap();
        assert!(info.version.is_none());
    }

    fn lex_simple_batch(sql: &str) -> FileTokens {
        let mut tokens = Vec::new();
        let bytes = sql.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i].is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                let start = i;
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: sql[start..i].to_string(),
                });
                continue;
            }
            if bytes[i] == b'\'' {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: sql[start..i].to_string(),
                });
                continue;
            }
            if bytes[i] == b'"' {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: sql[start..i].to_string(),
                });
                continue;
            }
            if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: sql[start..i].to_string(),
                });
                continue;
            }
            tokens.push(Token {
                start: i,
                token_type: String::new(),
                word: (bytes[i] as char).to_string(),
            });
            i += 1;
        }
        let line_count = sql.matches('\n').count() + 1;
        let mut origin = Origin::default();
        origin.push_bytes(0, sql.len());
        FileTokens {
            version: "v2.0.1".to_string(),
            batches: vec![BatchTokens {
                text: sql.to_string(),
                lines: (1..=line_count).collect(),
                origin,
                tokens,
            }],
            literals: BTreeMap::new(),
        }
    }

    #[test]
    fn install_and_load_guard_refuses_unvetted_and_paths_and_admits_vetted() {
        let source = ProtocolSql {
            place: "step 's'".into(),
            step: Some("s".into()),
            file: "models/s.sql".into(),
            path: PathBuf::from("models/s.sql"),
        };

        // Refused INSTALL AND LOAD / FORCE INSTALL AND LOAD forms.
        for (label, sql, needle) in [
            (
                "unvetted community",
                "INSTALL AND LOAD anofox_forecast FROM community;",
                "anofox_forecast",
            ),
            (
                "comment between INSTALL and AND",
                "INSTALL /* c */ AND LOAD shellfs FROM query_farm;",
                "shellfs",
            ),
            (
                "force install and load unvetted",
                "FORCE INSTALL AND LOAD anofox_forecast FROM community;",
                "anofox_forecast",
            ),
            (
                "mixed case",
                "install and load Anofox_Forecast from community;",
                "anofox_forecast",
            ),
            (
                "install and load path",
                "INSTALL AND LOAD '/tmp/x.duckdb_extension';",
                "/tmp/x.duckdb_extension",
            ),
            (
                "wrong repo for vetted ext",
                "INSTALL AND LOAD webbed FROM query_farm;",
                "vetted from community",
            ),
        ] {
            let file_tokens = lex_simple_batch(sql);
            let check = check_file(&source, &file_tokens);
            assert!(
                !check.refusals.is_empty(),
                "[{label}] expected refusal for `{sql}`, got none (installed={:?}, recorded={:?})",
                check.installed,
                check.recorded
            );
            assert!(
                check.refusals.iter().any(|r| r.contains(needle)),
                "[{label}] expected {needle:?} in {:?}",
                check.refusals
            );
        }

        // Admitted vetted INSTALL AND LOAD forms record both `installed` and `recorded`.
        for (label, sql, expected_name) in [
            (
                "vetted community",
                "INSTALL AND LOAD webbed FROM community;",
                "webbed",
            ),
            (
                "vetted query_farm",
                "INSTALL AND LOAD textplot FROM query_farm;",
                "textplot",
            ),
            (
                "force vetted community",
                "FORCE INSTALL AND LOAD webbed FROM community;",
                "webbed",
            ),
        ] {
            let file_tokens = lex_simple_batch(sql);
            let check = check_file(&source, &file_tokens);
            assert!(
                check.refusals.is_empty(),
                "[{label}] unexpected refusals: {:?}",
                check.refusals
            );
            assert_eq!(
                check.installed.iter().map(|e| e.name).collect::<Vec<_>>(),
                vec![expected_name],
                "[{label}] installed"
            );
            assert_eq!(check.recorded, vec![expected_name], "[{label}] recorded");
        }
    }

    #[test]
    fn install_and_load_strip_statically_linked_blanks_only_install_and_prefix() {
        let source = ProtocolSql {
            place: "step 's'".into(),
            step: Some("s".into()),
            file: "models/s.sql".into(),
            path: PathBuf::from("models/s.sql"),
        };
        let statically_linked = BTreeSet::from(["spatial".to_string()]);

        // Blanks only `INSTALL AND ` prefix, leaving `LOAD spatial [FROM core];` and line numbers intact.
        for (label, sql, expected_sql) in [
            (
                "bare",
                "INSTALL AND LOAD spatial;\nSELECT 1;\n",
                "            LOAD spatial;\nSELECT 1;\n",
            ),
            (
                "from core",
                "INSTALL AND LOAD spatial FROM core;\nSELECT 1;\n",
                "            LOAD spatial FROM core;\nSELECT 1;\n",
            ),
            (
                "multiline with comment",
                "INSTALL /* c */\nAND LOAD spatial;\nSELECT 1;\n",
                "               \n    LOAD spatial;\nSELECT 1;\n",
            ),
        ] {
            let tokens = lex_simple_batch(sql);
            let candidates = core_install_candidates(sql.as_bytes(), &tokens);
            let (rewritten, skipped) = strip_statically_linked_installs(
                &source,
                sql.as_bytes(),
                candidates,
                &statically_linked,
            )
            .unwrap_or_else(|| panic!("[{label}] expected rewrite for `{sql}`"));
            assert_eq!(
                String::from_utf8(rewritten).unwrap(),
                expected_sql,
                "[{label}] rewritten SQL"
            );
            assert_eq!(skipped.len(), 1, "[{label}] skip count");
            assert_eq!(skipped[0].extension, "spatial", "[{label}]");
        }

        // FORCE INSTALL AND LOAD and non-core INSTALL AND LOAD must remain unskipped.
        for (label, sql) in [
            ("force", "FORCE INSTALL AND LOAD spatial;\n"),
            (
                "from community",
                "INSTALL AND LOAD spatial FROM community;\n",
            ),
            (
                "from query_farm",
                "INSTALL AND LOAD spatial FROM query_farm;\n",
            ),
            ("versioned", "INSTALL AND LOAD spatial VERSION 'v1.0.0';\n"),
            (
                "path",
                "INSTALL AND LOAD '/tmp/spatial.duckdb_extension';\n",
            ),
        ] {
            let tokens = lex_simple_batch(sql);
            let candidates = core_install_candidates(sql.as_bytes(), &tokens);
            assert!(
                candidates.is_empty(),
                "[{label}] must not match as candidate: {candidates:?}"
            );
        }
    }

    #[test]
    fn declared_extensions_unified_classifier_and_unvetted_installed_refusal() {
        let catalog = ExtensionCatalog {
            extensions: vec![
                CatalogExtension {
                    name: "fts".into(),
                    aliases: vec![],
                    installed: false,
                    install_mode: "NOT_INSTALLED".into(),
                    installed_from: String::new(),
                    install_path: None,
                },
                CatalogExtension {
                    name: "spatial".into(),
                    aliases: vec![],
                    installed: true,
                    install_mode: "REPOSITORY".into(),
                    installed_from: "core".into(),
                    install_path: Some(PathBuf::from("/ext/spatial.duckdb_extension")),
                },
                CatalogExtension {
                    name: "sqlite_scanner".into(),
                    aliases: vec!["sqlite".into(), "sqlite3".into()],
                    installed: false,
                    install_mode: "NOT_INSTALLED".into(),
                    installed_from: String::new(),
                    install_path: None,
                },
                CatalogExtension {
                    name: "anofox_forecast".into(),
                    aliases: vec![],
                    installed: true,
                    install_mode: "REPOSITORY".into(),
                    installed_from: "community".into(),
                    install_path: Some(PathBuf::from("/ext/anofox_forecast.duckdb_extension")),
                },
                CatalogExtension {
                    name: "dropped_local".into(),
                    aliases: vec![],
                    installed: true,
                    install_mode: "UNKNOWN".into(),
                    installed_from: String::new(),
                    install_path: Some(PathBuf::from("/ext/dropped_local.duckdb_extension")),
                },
            ],
            repositories: vec![],
            repo_paths: None,
        };

        assert_eq!(
            classify_extension("fts", &catalog),
            Ok(ExtensionSource::Core)
        );
        assert_eq!(
            classify_extension("spatial", &catalog),
            Ok(ExtensionSource::Core)
        );
        assert_eq!(
            classify_extension("sqlite", &catalog),
            Ok(ExtensionSource::Core)
        );
        assert_eq!(
            classify_extension("json", &catalog),
            Ok(ExtensionSource::Core)
        );
        assert_eq!(
            classify_extension("webbed", &catalog),
            Ok(ExtensionSource::Community)
        );
        assert_eq!(
            classify_extension("textplot", &catalog),
            Ok(ExtensionSource::QueryFarm)
        );
        for unvetted in [
            "anofox_forecast",
            "dropped_local",
            "shellfs",
            "http_client",
            "/tmp/x.duckdb_extension",
        ] {
            assert!(
                classify_extension(unvetted, &catalog).is_err(),
                "{unvetted} must be refused"
            );
        }
    }

    #[test]
    fn declared_extensions_statically_linked_skips_install_and_warns_once_for_pinned_finetype() {
        let engine = mock::MockEngine::new();
        engine.set_version(Some(semver::Version::new(2, 0, 1)));
        *engine.platform.borrow_mut() = Some("osx_arm64".into());
        {
            let mut sl = engine.statically_linked.borrow_mut();
            sl.insert("spatial".into());
            sl.insert("finetype".into());
        }
        let mut pins = ExtensionPins::new();
        pins.entry("finetype".into())
            .or_default()
            .entry("v2.0.1".into())
            .or_default()
            .insert("osx_arm64".into(), "a".repeat(64));

        let mut events = Vec::new();
        let (outcomes, pinned, warnings) = ensure_declared_extensions(
            &engine,
            &["spatial".into(), "finetype".into()],
            &pins,
            Some(&semver::Version::new(2, 0, 1)),
            false,
            |event| events.push(event),
        )
        .expect("statically linked spatial and pinned finetype succeed");

        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].name, "spatial");
        assert_eq!(outcomes[0].source, ExtensionSource::Core);
        assert_eq!(outcomes[0].status, ExtensionEnsureStatus::StaticallyLinked);
        assert_eq!(outcomes[0].install_path, Some(PathBuf::from(BUILT_IN)));
        assert!(!outcomes[0].pinned);
        assert!(outcomes[0].warnings.is_empty());

        assert_eq!(outcomes[1].name, "finetype");
        assert_eq!(outcomes[1].source, ExtensionSource::Community);
        assert_eq!(outcomes[1].status, ExtensionEnsureStatus::StaticallyLinked);
        assert_eq!(outcomes[1].install_path, Some(PathBuf::from(BUILT_IN)));
        assert!(!outcomes[1].pinned);
        assert_eq!(
            warnings,
            vec![
                "finetype is statically linked into this DuckDB build, so its manifest file pin cannot be checked; running the built-in build"
            ]
        );
        assert!(pinned.is_empty());
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, mock::MockCall::Install { .. })),
            "statically linked extensions must not trigger INSTALL"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, EnsureEvent::Installing { .. })),
            "statically linked extensions must not emit Installing"
        );
    }

    #[test]
    fn declared_extensions_ensure_installs_pins_offline_and_query_farm_repo() {
        let dir = tempfile::tempdir().unwrap();
        let version = semver::Version::new(2, 0, 1);

        // 1. Unvetted locally installed community extension refuses before installing anything.
        let engine = mock::MockEngine::new();
        engine.set_version(Some(version.clone()));
        engine.catalog.borrow_mut().extensions.extend([
            CatalogExtension {
                name: "fts".into(),
                aliases: vec![],
                installed: false,
                install_mode: "NOT_INSTALLED".into(),
                installed_from: String::new(),
                install_path: None,
            },
            CatalogExtension {
                name: "anofox_forecast".into(),
                aliases: vec![],
                installed: true,
                install_mode: "REPOSITORY".into(),
                installed_from: "community".into(),
                install_path: Some(dir.path().join("anofox_forecast.duckdb_extension")),
            },
        ]);
        let mut events = Vec::new();
        let err = ensure_declared_extensions(
            &engine,
            &["fts".into(), "anofox_forecast".into()],
            &ExtensionPins::new(),
            Some(&version),
            false,
            |e| events.push(e),
        )
        .unwrap_err();
        assert!(matches!(err, Error::ExtensionRefused { .. }), "{err:?}");
        assert!(
            events.iter().any(|e| matches!(
                e,
                EnsureEvent::Refused {
                    extension,
                    code: EnsureRefusalCode::Unvetted,
                    ..
                } if extension == "anofox_forecast"
            )),
            "{events:?}"
        );
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|c| matches!(c, mock::MockCall::Install { .. })),
            "must refuse unvetted before installing fts"
        );

        // 2. Offline refuses missing core extension without calling INSTALL.
        let mut events = Vec::new();
        let err = ensure_declared_extensions(
            &engine,
            &["fts".into()],
            &ExtensionPins::new(),
            Some(&version),
            true,
            |e| events.push(e),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::ExtensionEnsureFailed { .. }),
            "{err:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                EnsureEvent::Refused {
                    extension,
                    code: EnsureRefusalCode::OfflineMissing,
                    ..
                } if extension == "fts"
            )),
            "{events:?}"
        );

        // 3. Query.Farm: valid pinned repo + file on disk succeeds offline as AlreadyInstalled;
        //    mismatched key fingerprint refuses offline and heals via install when online.
        let qf_file = dir
            .path()
            .join("v2.0.1/linux_amd64/repositories/query_farm/textplot.duckdb_extension");
        std::fs::create_dir_all(qf_file.parent().unwrap()).unwrap();
        std::fs::write(&qf_file, b"textplot-v1").unwrap();
        let qf_hash = crate::fetch_cache::hash_file(&qf_file).unwrap();
        let mut pins = ExtensionPins::new();
        pins.entry("textplot".into())
            .or_default()
            .entry("v2.0.1".into())
            .or_default()
            .insert("linux_amd64".into(), qf_hash.clone());

        let engine = mock::MockEngine::new();
        engine.set_version(Some(version.clone()));
        *engine.platform.borrow_mut() = Some("linux_amd64".into());
        engine.catalog.borrow_mut().repo_paths = Some(ExtensionRepoPaths {
            version: "v2.0.1".into(),
            platform: "linux_amd64".into(),
            roots: vec![dir.path().to_path_buf()],
        });
        engine
            .catalog
            .borrow_mut()
            .repositories
            .push(ExtensionRepository {
                name: QUERY_FARM_ALIAS.into(),
                prefix: QUERY_FARM_PREFIX.into(),
                key_fingerprints: vec![
                    crate::extension_meta::QUERY_FARM_KEY_FINGERPRINTS[1].into(),
                    crate::extension_meta::QUERY_FARM_KEY_FINGERPRINTS[0].into(),
                ],
            });
        let (outcomes, pinned, warnings) = ensure_declared_extensions(
            &engine,
            &["textplot".into()],
            &pins,
            Some(&version),
            true,
            |_| {},
        )
        .expect("valid pinned query_farm repo + file succeeds offline");
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].status, ExtensionEnsureStatus::AlreadyInstalled);
        assert!(outcomes[0].pinned);
        assert_eq!(outcomes[0].sha256.as_deref(), Some(qf_hash.as_str()));
        assert_eq!(pinned.len(), 1);
        assert!(warnings.is_empty());

        // Tamper the registered repository key fingerprints -> offline refuses; online heals.
        engine.catalog.borrow_mut().repositories[0].key_fingerprints = vec!["sha256:0000".into()];
        let err = ensure_declared_extensions(
            &engine,
            &["textplot".into()],
            &pins,
            Some(&version),
            true,
            |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::ExtensionEnsureFailed { .. }),
            "{err:?}"
        );

        engine.set_install("textplot", Ok(Some(qf_file.clone())));
        let mut events = Vec::new();
        let (outcomes, pinned, _) = ensure_declared_extensions(
            &engine,
            &["textplot".into()],
            &pins,
            Some(&version),
            false,
            |e| events.push(e),
        )
        .expect("online heals mismatched query_farm repo");
        assert_eq!(outcomes[0].status, ExtensionEnsureStatus::Installed);
        assert_eq!(pinned.len(), 1);
        assert!(events.iter().any(|e| matches!(
            e,
            EnsureEvent::Installing {
                extension,
                source: ExtensionSource::QueryFarm
            } if extension == "textplot"
        )));
    }

    #[test]
    fn declared_extensions_preload_cmd_args_and_catalog_parser() {
        assert_eq!(preload_cmd_args(&[]).unwrap(), Vec::<String>::new());
        assert_eq!(
            preload_cmd_args(&["fts".into(), "webbed".into(), "textplot".into()]).unwrap(),
            vec![
                "-cmd".to_string(),
                "LOAD fts;\nLOAD webbed;\nLOAD textplot FROM query_farm;".to_string(),
            ]
        );
        assert!(preload_cmd_args(&["fts; DROP TABLE x".into()]).is_err());
        let dir = tempfile::tempdir().unwrap();
        let sql_path = dir.path().join("s.sql");
        std::fs::write(&sql_path, "SELECT 1;\n").unwrap();
        let bad_preload = vec!["fts; DROP TABLE x".to_string()];
        let mut loaded = None;
        let err = DuckDbEngine
            .execute_sql(
                &dir.path().join("db.duckdb"),
                &sql_path,
                &HashMap::new(),
                None,
                &mut loaded,
                SqlExecutionExtra {
                    preload_extensions: &bad_preload,
                    ..SqlExecutionExtra::none()
                },
            )
            .unwrap_err();
        assert!(matches!(err, Error::EngineQuery { .. }), "{err:?}");

        let answers = vec![
            "ext\tjson\ttrue\tSTATICALLY_LINKED\t\t(BUILT-IN)\t".to_string(),
            "ext\tsqlite_scanner\tfalse\tNOT_INSTALLED\t\t\tsqlite,sqlite3".to_string(),
            format!(
                "repo\t{QUERY_FARM_ALIAS}\t{QUERY_FARM_PREFIX}\t{},{}",
                QUERY_FARM_KEY_FINGERPRINTS[0], QUERY_FARM_KEY_FINGERPRINTS[1]
            ),
            "version\tv2.0.1".to_string(),
            "platform\tlinux_amd64".to_string(),
            "home_dir\t/tmp/fake-home".to_string(),
        ];
        let catalog = parse_extension_catalog(&answers);
        assert!(catalog.is_statically_linked("json"));
        assert!(!catalog.is_statically_linked("sqlite"));
        assert_eq!(
            catalog.find_extension("sqlite").map(|e| e.name.as_str()),
            Some("sqlite_scanner")
        );
        assert!(catalog.query_farm_repo_valid());
        assert_eq!(
            catalog.repo_paths.as_ref().map(|p| p.roots.clone()),
            Some(vec![PathBuf::from("/tmp/fake-home/.duckdb/extensions")])
        );
    }

    #[test]
    fn extension_roots_need_a_directory_or_a_home_to_derive_one() {
        let answers = |extra: &[&str]| -> Vec<String> {
            ["version\tv2.0.1", "platform\tlinux_amd64"]
                .iter()
                .chain(extra)
                .map(|s| s.to_string())
                .collect()
        };
        assert!(parse_repo_paths(&answers(&[])).is_none());
        assert_eq!(
            parse_repo_paths(&answers(&["env_home\t/tmp/env-home"])).map(|p| p.roots),
            Some(vec![PathBuf::from("/tmp/env-home/.duckdb/extensions")])
        );
        assert_eq!(
            parse_repo_paths(&answers(&["ext_dir_legacy\t/opt/ext"])).map(|p| p.roots),
            Some(vec![PathBuf::from("/opt/ext")])
        );
    }
}

#[cfg(test)]
mod extension_tests {
    use super::*;
    use crate::duckdb_tokens::recorded::{self, record_program};
    use crate::duckdb_tokens::tokenize_file;

    /// [`super::scan_extension_sql`] on the tokens DuckDB v2.0.1 gives for `file`, as
    /// [`recorded`] holds them.
    fn scan_extension_sql(file: &[u8]) -> Vec<(ExtensionSql, usize)> {
        super::scan_extension_sql(&recorded::tokenize(file).expect("tokens"))
    }

    /// [`super::check_extension_installs`], with the tokens DuckDB v2.0.1 gives for each
    /// file, as [`recorded`] holds them.
    fn check_extension_installs(
        sql: &[ProtocolSql],
        engine_version: Option<&semver::Version>,
    ) -> Result<ExtensionInstalls> {
        super::check_extension_installs(sql, engine_version, &mock::MockEngine::new())
    }

    /// The findings of `sql`, without their lines.
    fn scan(sql: &str) -> Vec<ExtensionSql> {
        scan_extension_sql(sql.as_bytes())
            .into_iter()
            .map(|(f, _)| f)
            .collect()
    }

    fn install(name: &str, from: InstallFrom) -> ExtensionSql {
        ExtensionSql::Install {
            name: name.to_string(),
            from,
        }
    }

    // ---- what the scan finds ----

    #[test]
    fn scan_reads_where_each_install_fetches_from() {
        assert_eq!(
            scan("INSTALL zipfs FROM community;"),
            vec![install("zipfs", InstallFrom::Community)]
        );
        assert_eq!(
            scan("INSTALL spatial FROM core; INSTALL excel; INSTALL x VERSION 'v1';"),
            vec![
                install("spatial", InstallFrom::Core),
                install("excel", InstallFrom::Core),
                install("x", InstallFrom::Core)
            ]
        );
        assert_eq!(
            scan("INSTALL zipfs FROM core_nightly;"),
            vec![install("zipfs", InstallFrom::Alias("core_nightly".into()))]
        );
        assert_eq!(
            scan("INSTALL zipfs FROM 'https://example.org/ext';"),
            vec![install(
                "zipfs",
                InstallFrom::Address("https://example.org/ext".into())
            )]
        );
    }

    #[test]
    fn scan_compares_a_repository_as_written() {
        assert_eq!(
            scan("INSTALL zipfs FROM Community;"),
            vec![install("zipfs", InstallFrom::Alias("Community".into()))]
        );
        assert_eq!(
            scan(r#"INSTALL zipfs FROM "community";"#),
            vec![install("zipfs", InstallFrom::Community)]
        );
        assert_eq!(
            scan("INSTALL zipfs FROM 'community';"),
            vec![install("zipfs", InstallFrom::Address("community".into()))]
        );
    }

    #[test]
    fn scan_lowercases_a_name_and_reads_force_and_any_case() {
        assert_eq!(
            scan("force install ANOFOX_forecast from community;"),
            vec![install("anofox_forecast", InstallFrom::Community)]
        );
        assert_eq!(
            scan(r#"INSTALL "ZIPFS" FROM community; INSTALL 'Rapidfuzz' FROM community;"#),
            vec![
                install("zipfs", InstallFrom::Community),
                install("rapidfuzz", InstallFrom::Community)
            ]
        );
        assert_eq!(
            scan(r#"INSTALL "from" FROM community;"#),
            vec![install("from", InstallFrom::Community)]
        );
    }

    #[test]
    fn scan_finds_an_install_after_explain_analyze() {
        assert_eq!(
            scan("EXPLAIN ANALYZE INSTALL anofox_forecast FROM community;"),
            vec![install("anofox_forecast", InstallFrom::Community)]
        );
    }

    #[test]
    fn scan_reads_a_name_holding_a_path_character_as_a_path() {
        assert_eq!(
            scan("INSTALL '/tmp/ext/zipfs.duckdb_extension';"),
            vec![ExtensionSql::InstallPath(
                "/tmp/ext/zipfs.duckdb_extension".into()
            )]
        );
        assert_eq!(
            scan(r#"INSTALL 'a.b'; INSTALL 'c\d'; INSTALL "e/f" FROM community;"#),
            vec![
                ExtensionSql::InstallPath("a.b".into()),
                ExtensionSql::InstallPath(r"c\d".into()),
                ExtensionSql::InstallPath("e/f".into())
            ]
        );
    }

    #[test]
    fn scan_reads_a_load_of_a_name_holding_a_path_character_as_a_path() {
        assert_eq!(
            scan(r#"LOAD mlpack; LOAD '/tmp/x.duckdb_extension'; LOAD 'a.b'; LOAD "c\d";"#),
            vec![
                ExtensionSql::LoadPath("/tmp/x.duckdb_extension".into()),
                ExtensionSql::LoadPath("a.b".into()),
                ExtensionSql::LoadPath(r"c\d".into()),
            ]
        );
    }

    #[test]
    fn scan_skips_what_is_not_an_install_statement() {
        assert_eq!(scan("SELECT t.install FROM community;"), vec![]);
        assert_eq!(scan("SELECT t.install x FROM community;"), vec![]);
        assert_eq!(scan("SELECT install FROM community;"), vec![]);
        assert_eq!(scan(r#"SELECT "install" x FROM community;"#), vec![]);
        assert_eq!(scan("INSTALL x FROM; INSTALL; INSTALL"), vec![]);
        assert_eq!(scan("LOAD zipfs; LOAD 'httpfs';"), vec![]);
        assert_eq!(
            scan(
                "-- INSTALL a FROM community;\n/* INSTALL b FROM community; */ SELECT 'INSTALL c FROM community';"
            ),
            vec![]
        );
    }

    #[test]
    fn scan_finds_a_repository_setting_in_any_form() {
        assert_eq!(
            scan("SET custom_extension_repository = '/tmp/ext'; INSTALL zipfs;"),
            vec![
                ExtensionSql::Setting("custom_extension_repository".into()),
                install("zipfs", InstallFrom::Core)
            ]
        );
        assert_eq!(
            scan(
                r#"PRAGMA Autoinstall_Extension_Repository='x'; SET GLOBAL "custom_extension_repository" TO 'y';"#
            ),
            vec![
                ExtensionSql::Setting("autoinstall_extension_repository".into()),
                ExtensionSql::Setting("custom_extension_repository".into())
            ]
        );
        assert_eq!(
            scan("SELECT current_setting('custom_extension_repository');"),
            vec![]
        );
    }

    // DuckDB reads `core.example.com` after FROM as one repository name, one registered for
    // that host, and not as the `core` it starts with.
    #[test]
    fn scan_reads_a_host_name_after_from_whole() {
        for (written, name) in [
            ("core.example.com", "core.example.com"),
            ("community.example.com", "community.example.com"),
            ("query_farm.example.com", "query_farm.example.com"),
            ("core-x.example.com", "core-x.example.com"),
        ] {
            assert_eq!(
                scan(&format!("INSTALL zipfs FROM {written};")),
                vec![install("zipfs", InstallFrom::Alias(name.into()))]
            );
            assert_eq!(
                scan(&format!("LOAD zipfs FROM {written};")),
                vec![ExtensionSql::Load {
                    name: "zipfs".into(),
                    from: InstallFrom::Alias(name.into()),
                }]
            );
        }
    }

    // A label can open with a digit, which DuckDB's tokenizer does not read as a word.
    #[test]
    fn scan_reads_a_host_name_with_a_digit_label() {
        for written in [
            "1.example.com",
            "3m.com",
            "core.3m.com",
            "a.1.com",
            "1-a.example.com",
            "core-1.example.com",
            "core.a-1b.com",
        ] {
            assert_eq!(
                scan(&format!("INSTALL zipfs FROM {written};")),
                vec![install("zipfs", InstallFrom::Alias(written.into()))]
            );
            assert_eq!(
                scan(&format!("LOAD zipfs FROM {written};")),
                vec![ExtensionSql::Load {
                    name: "zipfs".into(),
                    from: InstallFrom::Alias(written.into()),
                }]
            );
            assert_eq!(
                scan(&format!("CREATE EXTENSION REPOSITORY {written};")),
                vec![ExtensionSql::ExtensionRepository(RepoStatement::Refused(
                    format!(
                        "creates the extension repository {written}; only query_farm is vetted"
                    )
                ))]
            );
        }
    }

    #[test]
    fn scan_refuses_a_repository_named_by_its_host() {
        for written in [
            "example.com",
            "query_farm.example.com",
            "my-host.example.com",
        ] {
            assert_eq!(
                scan(&format!("CREATE EXTENSION REPOSITORY {written};")),
                vec![ExtensionSql::ExtensionRepository(RepoStatement::Refused(
                    format!(
                        "creates the extension repository {written}; only query_farm is vetted"
                    )
                ))]
            );
        }
    }

    #[test]
    fn scan_admits_only_a_setting_of_allow_extension_repositories_that_adds_no_host() {
        for sql in [
            "SET allow_extension_repositories = 'allowed';",
            "SET GLOBAL allow_extension_repositories TO 'hosts_only';",
            "SET allow_extension_repositories = forbidden",
            "SELECT current_setting('allow_extension_repositories');",
        ] {
            assert_eq!(scan(sql), vec![], "{sql}");
        }
        for sql in [
            "SET allow_extension_repositories = 'hosts';",
            "RESET allow_extension_repositories;",
            "SET allow_extension_repositories = getvariable('v');",
            "SET allow_extension_repositories = 'allowed' || '';",
            "PRAGMA \"Allow_Extension_Repositories\"='hosts';",
        ] {
            assert_eq!(
                scan(sql),
                vec![ExtensionSql::Setting("allow_extension_repositories".into())],
                "{sql}"
            );
        }
    }

    #[test]
    fn scan_finds_the_extension_directory_setting_in_any_form() {
        assert_eq!(
            scan(
                r#"SET extension_directory = 'ext'; SET GLOBAL "Extension_Directory" TO 'x'; PRAGMA extension_directory='y';"#
            ),
            vec![ExtensionSql::Setting("extension_directory".into()); 3]
        );
        assert_eq!(
            scan("SELECT current_setting('extension_directory');"),
            vec![]
        );
    }

    #[test]
    fn check_refuses_the_extension_directory_setting_saying_what_it_moves() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[("step 'a'", "SELECT 1;\nSET extension_directory = 'ext';")],
        );
        assert_eq!(
            refusals(check_extension_installs(&sql, Some(&v("2.0.0")))),
            vec![
                "step 'a' (s0.sql, line 2) names the setting extension_directory, which moves where DuckDB keeps the extensions it installs"
            ]
        );
    }

    #[test]
    fn check_lists_each_vetted_community_install_once_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[
                ("step 'a'", "INSTALL webbed FROM community; INSTALL excel;"),
                (
                    "step 'b'",
                    "FORCE INSTALL zipfs FROM community; INSTALL webbed FROM community;",
                ),
                (
                    "hook on_exit 'h'",
                    "LOAD finetype; INSTALL spatial FROM core;",
                ),
            ],
        );
        assert_eq!(
            check_extension_installs(&sql, Some(&v("2.0.0")))
                .unwrap()
                .installed,
            vec!["webbed".to_string(), "zipfs".to_string()]
        );
    }

    // ---- the pins ----

    const PIN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// `extensions:` holding each `(name, version, platform, pin)`.
    fn pins(entries: &[(&str, &str, &str, &str)]) -> ExtensionPins {
        let mut pins = ExtensionPins::new();
        for (name, version, platform, pin) in entries {
            pins.entry(name.to_string())
                .or_default()
                .entry(version.to_string())
                .or_default()
                .insert(platform.to_string(), pin.to_string());
        }
        pins
    }

    /// A file holding `bytes`, and its SHA-256.
    fn installed_file(dir: &Path, name: &str, bytes: &[u8]) -> (PathBuf, String) {
        let path = dir.join(format!("{name}.duckdb_extension"));
        std::fs::write(&path, bytes).unwrap();
        let hash = crate::fetch_cache::hash_file(&path).unwrap();
        (path, hash)
    }

    fn calls(engine: &mock::MockEngine) -> Vec<String> {
        engine
            .calls
            .borrow()
            .iter()
            .map(|c| match c {
                mock::MockCall::Platform => "platform".to_string(),
                mock::MockCall::Install { name } => format!("install {name}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn pin_refusals(result: Result<(Vec<PinnedExtension>, Vec<String>)>) -> Vec<String> {
        match result {
            Err(Error::ExtensionPinRefused { refusals }) => refusals,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_pin_equal_to_the_installed_file_passes_and_is_kept_for_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let (path, hash) = installed_file(dir.path(), "zipfs", b"build one");
        let engine = mock::MockEngine::new();
        engine.set_install("zipfs", Ok(Some(path.clone())));
        let (pinned, warnings) = check_extension_pins(
            &engine,
            &["zipfs".into()],
            &pins(&[("zipfs", "v2.0.0", "linux_amd64", &hash)]),
            Some(&v("2.0.0")),
        )
        .unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(
            pinned,
            vec![PinnedExtension {
                name: "zipfs".into(),
                version: "v2.0.0".into(),
                platform: "linux_amd64".into(),
                pin: hash,
                path,
            }]
        );
        assert_eq!(calls(&engine), vec!["platform", "install zipfs"]);
    }

    #[test]
    fn a_pin_that_differs_is_refused_naming_each_part() {
        let dir = tempfile::tempdir().unwrap();
        let (path, hash) = installed_file(dir.path(), "zipfs", b"build two");
        let engine = mock::MockEngine::new();
        engine.set_install("zipfs", Ok(Some(path.clone())));
        let refused = pin_refusals(check_extension_pins(
            &engine,
            &["zipfs".into()],
            &pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
            Some(&v("2.0.0")),
        ));
        assert_eq!(
            refused,
            vec![format!(
                "zipfs on DuckDB v2.0.0, linux_amd64: pinned {PIN_A}, and the installed file {} hashes to {hash}; `arc upgrade zipfs` installs the build the community registry serves and pins it",
                path.display()
            )]
        );
    }

    #[test]
    fn an_install_that_fails_or_names_no_file_is_refused_and_not_warned() {
        let pinned = pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]);
        let engine = mock::MockEngine::new();
        engine.set_install("zipfs", Err("HTTP 404".into()));
        let failed = pin_refusals(check_extension_pins(
            &engine,
            &["zipfs".into()],
            &pinned,
            Some(&v("2.0.0")),
        ));
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0]
                .starts_with("zipfs on DuckDB v2.0.0, linux_amd64: arc could not install zipfs")
                && failed[0].contains("HTTP 404"),
            "{failed:?}"
        );

        let engine = mock::MockEngine::new();
        engine.set_install("zipfs", Ok(None));
        let no_file = pin_refusals(check_extension_pins(
            &engine,
            &["zipfs".into()],
            &pinned,
            Some(&v("2.0.0")),
        ));
        assert_eq!(
            no_file,
            vec![
                "zipfs on DuckDB v2.0.0, linux_amd64: DuckDB named no installed file for zipfs after installing it"
            ]
        );

        let engine = mock::MockEngine::new();
        engine.set_install(
            "zipfs",
            Ok(Some(PathBuf::from("/nonexistent/zipfs.duckdb_extension"))),
        );
        let unreadable = pin_refusals(check_extension_pins(
            &engine,
            &["zipfs".into()],
            &pinned,
            Some(&v("2.0.0")),
        ));
        assert!(
            unreadable[0]
                .contains("could not read the installed file /nonexistent/zipfs.duckdb_extension"),
            "{unreadable:?}"
        );
    }

    #[test]
    fn a_platform_duckdb_cannot_report_refuses_each_extension_with_a_pin() {
        let engine = mock::MockEngine::new();
        *engine.platform.borrow_mut() = None;
        let refused = pin_refusals(check_extension_pins(
            &engine,
            &["zipfs".into(), "webbed".into()],
            &pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
            Some(&v("2.0.0")),
        ));
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0]
                .starts_with("zipfs has a pin for DuckDB v2.0.0, and arc could not choose it"),
            "{refused:?}"
        );
        assert_eq!(calls(&engine), vec!["platform"]);
    }

    #[test]
    fn an_extension_with_no_pin_for_this_version_and_platform_warns_once_and_asks_only_what_it_needs()
     {
        let tail = format!(
            ", so arc runs whichever build DuckDB installs; `arc upgrade zipfs` pins the build the community registry serves ({VETTED_EXTENSIONS_DOC})"
        );
        // (label, pins, version, the warning's place, the calls DuckDB receives)
        type Case = (
            &'static str,
            ExtensionPins,
            Option<semver::Version>,
            &'static str,
            Vec<&'static str>,
        );
        let cases: [Case; 4] = [
            (
                "no key",
                pins(&[]),
                Some(v("2.0.0")),
                "for DuckDB v2.0.0",
                vec![],
            ),
            (
                "another version",
                pins(&[("zipfs", "v2.0.1", "linux_amd64", PIN_A)]),
                Some(v("2.0.0")),
                "for DuckDB v2.0.0",
                vec![],
            ),
            (
                "another platform",
                pins(&[("zipfs", "v2.0.0", "osx_arm64", PIN_A)]),
                Some(v("2.0.0")),
                "for DuckDB v2.0.0 on linux_amd64",
                vec!["platform"],
            ),
            (
                "no version",
                pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
                None,
                "arc could not read this engine's DuckDB version to choose one",
                vec![],
            ),
        ];
        for (label, pins, version, place, asked) in cases {
            let engine = mock::MockEngine::new();
            let (pinned, warnings) =
                check_extension_pins(&engine, &["zipfs".into()], &pins, version.as_ref()).unwrap();
            assert!(pinned.is_empty(), "[{label}]");
            assert_eq!(
                warnings,
                vec![format!(
                    "zipfs has no pin under the extensions: key of arcform.yaml ({place}){tail}"
                )],
                "[{label}]"
            );
            assert_eq!(calls(&engine), asked, "[{label}]");
        }
    }

    #[test]
    fn a_pin_for_an_extension_the_sql_does_not_install_is_neither_installed_nor_compared() {
        let engine = mock::MockEngine::new();
        let (pinned, warnings) = check_extension_pins(
            &engine,
            &[],
            &pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
            Some(&v("2.0.0")),
        )
        .unwrap();
        assert!(pinned.is_empty() && warnings.is_empty());
        assert_eq!(calls(&engine), Vec::<String>::new());
    }

    #[test]
    fn the_end_of_the_run_fails_on_a_file_that_changed_and_passes_one_that_did_not() {
        let dir = tempfile::tempdir().unwrap();
        let (path, hash) = installed_file(dir.path(), "zipfs", b"build one");
        let (other, other_hash) = installed_file(dir.path(), "webbed", b"build one");
        let pinned = vec![
            PinnedExtension {
                name: "zipfs".into(),
                version: "v2.0.0".into(),
                platform: "linux_amd64".into(),
                pin: hash.clone(),
                path: path.clone(),
            },
            PinnedExtension {
                name: "webbed".into(),
                version: "v2.0.0".into(),
                platform: "linux_amd64".into(),
                pin: other_hash,
                path: other,
            },
        ];
        recheck_extension_pins(&pinned).unwrap();
        std::fs::write(&path, b"build one!").unwrap();
        let found = crate::fetch_cache::hash_file(&path).unwrap();
        match recheck_extension_pins(&pinned) {
            Err(Error::ExtensionChanged { changes }) => assert_eq!(
                changes,
                vec![format!(
                    "zipfs on DuckDB v2.0.0, linux_amd64: pinned {hash}, and when the run ended {} hashed to {found}",
                    path.display()
                )]
            ),
            other => panic!("expected the run to fail, got {other:?}"),
        }
    }

    /// DuckDB 2.0 has no `enable_peg_parser()`: its PEG parser is the only one, and
    /// `CALL enable_peg_parser();` is a catalog error. Naming it switches nothing.
    #[test]
    fn naming_enable_peg_parser_is_no_longer_refused() {
        for sql in [
            "SELECT 'enable_peg_parser';",
            "CALL enable_peg_parser();",
            "FROM query('FROM ENABLE_PEG_PARSER()');",
        ] {
            assert_eq!(scan(sql), vec![], "{sql}");
        }
    }

    /// Serialized SQL reaches no parser switch on the DuckDB arc links. Of two `function_name`
    /// keys DuckDB runs the first, so a repeated key can hide a `query()` call (which
    /// [`serialized_calls`] warns of), but `query()` and `json_execute_serialized_sql()` each
    /// run a single `SELECT` alone, so neither can run a `SET`, however its name is escaped.
    #[test]
    fn serialized_sql_reaches_no_parser_switch_on_the_linked_duckdb() {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let first = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0));
        let serialized = first("SELECT json_serialize_sql('FROM query(''SELECT 42 AS a'')')")
            .unwrap()
            .replace(
                r#""function_name":"query""#,
                r#""function_name":"query","function_name":"range""#,
            );
        assert!(
            serialized.contains(r#""function_name":"query","function_name":"range""#),
            "{serialized}"
        );
        let run = |json: &str| {
            conn.query_row(
                "SELECT a::VARCHAR FROM json_execute_serialized_sql(?)",
                [json],
                |r| r.get::<_, String>(0),
            )
        };
        assert_eq!(
            run(&serialized).unwrap(),
            "42",
            "DuckDB runs the first key's query()"
        );
        let set = serialized.replace(
            "SELECT 42 AS a",
            r"SET allow_parser_override_extension = 'fallback'",
        );
        let err = run(&set).unwrap_err().to_string();
        assert!(err.contains("Expected a single SELECT statement"), "{err}");
        let err = first("FROM query('SET allow_parser_override_extension = ''fallback''')")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Expected a single SELECT statement"), "{err}");
        let refused =
            first("SELECT json_serialize_sql('SET allow_parser_override_extension = 1')").unwrap();
        assert!(
            refused.contains("Only SELECT statements can be serialized"),
            "{refused}"
        );
    }

    #[test]
    fn setting_allow_parser_override_extension_is_still_refused() {
        let switch = |name: &str| ExtensionSql::ParserSwitch(name.into());
        assert_eq!(
            scan(
                r#"SET allow_parser_override_extension = 'fallback'; PRAGMA ALLOW_PARSER_OVERRIDE_EXTENSION='strict'; SET GLOBAL "allow_parser_override_extension" TO 'default';"#
            ),
            vec![switch("allow_parser_override_extension"); 3]
        );
        // A string, with its escapes read.
        assert_eq!(
            scan(
                r"SELECT 'ALLOW_PARSER_OVERRIDE_EXTENSION', E'allow\x5fparser_override_extension';"
            ),
            vec![switch("allow_parser_override_extension"); 2]
        );
        // In a comment, and inside a longer name.
        assert_eq!(
            scan(
                "-- SET allow_parser_override_extension = 'strict';\n/* SET current_dialect = 'x'; */ SELECT my_allow_parser_override_extension;"
            ),
            vec![]
        );
    }

    /// DuckDB 2.0's `current_dialect` hands the parser to a dialect an extension registers,
    /// with a tokenizer of the dialect's own, so it is refused as the parser override is.
    #[test]
    fn setting_current_dialect_is_refused() {
        let switch = |name: &str| ExtensionSql::ParserSwitch(name.into());
        assert_eq!(
            scan(
                "SET current_dialect = 'x'; RESET Current_Dialect; SET LOCAL \"current_dialect\" TO 'y';"
            ),
            vec![switch("current_dialect"); 3]
        );
    }

    /// Every byte of a batch the CLI holds, after the parser's unicode-space pass, is found
    /// in the file where the batch's origin says, except the `\n` between lines and a unicode
    /// space the pass replaced (which comes from the space's first byte).
    #[test]
    fn a_batch_byte_is_found_in_the_file_where_its_origin_says() {
        let files: [&[u8]; 6] = [
            b"SELECT 1;\nSELECT 2;\n",
            b".mode list\n# note\nSELECT 1;\n\x03junk\nSELECT 2;\n",
            b"SELECT 1;\r\nSELECT\r\n 2;\r\n",
            "\u{feff}SELECT 1;\nSELECT\u{a0}2;\n".as_bytes(),
            // A NUL ends what the line keeps of its chunk, and the next line joins it.
            b"SELECT 1;\0 dropped\nSELECT 2;\n",
            b"-- a comment only\n\nSELECT 1\n;\n.print x\nSELECT 2",
        ];
        for file in files {
            for batch in cli_batches_mapped(file) {
                let (stripped, copies) = strip_unicode_spaces_copies(&batch.text);
                let origin = batch.origin.through(&copies, stripped.len());
                for (i, byte) in stripped.iter().enumerate() {
                    if *byte == b'\n' || *byte == b' ' {
                        continue;
                    }
                    let found = origin.at(i).map(|f| file[f]);
                    assert_eq!(
                        found,
                        Some(*byte),
                        "byte {i} of {:?} in {:?}",
                        String::from_utf8_lossy(&stripped),
                        String::from_utf8_lossy(file)
                    );
                }
            }
        }
    }

    #[test]
    fn a_nul_joins_the_next_line_and_the_origin_skips_what_it_dropped() {
        let file = b"SELECT 1;\0 dropped\nSELECT 2;\n";
        let batches = cli_batches_mapped(file);
        let first = &batches[0];
        assert_eq!(first.text, b"SELECT 1;SELECT 2;");
        // The second `SELECT` starts at text byte 9, after the NUL and what it dropped.
        assert_eq!(first.origin.at(9), Some(19));
        assert_eq!(file[19], b'S');
    }

    /// DuckDB 2.0's CLI reads a backtick as it reads a `"` when it decides whether the lines it
    /// holds end in a `;`, so a `.` or `#` line after an open backtick is SQL.
    #[test]
    fn a_backtick_holds_a_batch_open_across_lines_on_2_0() {
        let file = b"SELECT 1 AS `x;\n# `; INSTALL h3x FROM community;\n";
        let first = &cli_batches_mapped(file)[0];
        assert_eq!(
            (first.text.clone(), first.lines.clone()),
            (
                b"SELECT 1 AS `x;\n# `; INSTALL h3x FROM community;".to_vec(),
                vec![1, 2]
            )
        );
        assert_eq!(
            scan_extension_sql(file),
            vec![(install("h3x", InstallFrom::Community), 2)]
        );
        assert_eq!(
            scan_extension_sql(b"SELECT 1 AS `;\n.print`; INSTALL h3x FROM community;"),
            vec![(install("h3x", InstallFrom::Community), 2)]
        );
        // Inside a string a backtick opens nothing, and the `#` line after is not SQL.
        assert_eq!(
            scan_extension_sql(b"SELECT '`';\n# INSTALL h3x FROM community;"),
            vec![]
        );
    }

    #[test]
    fn scan_gives_each_finding_its_line() {
        assert_eq!(
            scan_extension_sql(
                b"SELECT 1;\n\nINSTALL a FROM community;\nSET custom_extension_repository = 'x';"
            ),
            vec![
                (install("a", InstallFrom::Community), 3),
                (
                    ExtensionSql::Setting("custom_extension_repository".into()),
                    4
                )
            ]
        );
    }

    #[test]
    fn scan_gives_a_finding_the_file_line_of_its_batch_line() {
        assert_eq!(
            scan_extension_sql(
                b"SELECT 1;\n\nINSTALL a\nFROM community; INSTALL\nb FROM community;"
            ),
            vec![
                (install("a", InstallFrom::Community), 3),
                (install("b", InstallFrom::Community), 4)
            ]
        );
    }

    // ---- SQL a step builds or writes while it runs ----

    /// The places in `sql` where it runs or writes SQL that is not in the file, with their
    /// lines.
    fn run_time(sql: &str) -> Vec<(RunTimeSql, usize)> {
        scan_extension_sql(sql.as_bytes())
            .into_iter()
            .filter_map(|(found, line)| match found {
                ExtensionSql::RunTime(shape) => Some((shape, line)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn run_time_reads_a_call_on_anything_but_one_string() {
        let call = |name| vec![(RunTimeSql::Call(name), 1)];
        for sql in [
            "FROM query(getvariable('q'));",
            "FROM query('SELECT ' || '42');",
            "FROM query();",
            "FROM query('SELECT 1', 'x');",
            "FROM main.query(getvariable('q'));",
            "FROM system.main.query(getvariable('q'));",
            "FROM \"query\"(getvariable('q'));",
            "FROM Query ( getvariable('q') );",
            "FROM t, main.query(getvariable('q'));",
        ] {
            assert_eq!(run_time(sql), call("query"), "{sql}");
        }
        assert_eq!(
            run_time("FROM json_execute_serialized_sql(json_serialize_sql('SELECT 1'));"),
            call("json_execute_serialized_sql")
        );
        for sql in [
            "FROM query('SELECT 42');",
            "FROM query(E'SELECT 42');",
            "FROM query($t$SELECT 42$t$);",
            "FROM query('SELECT '\n'42');",
            "SELECT query FROM log;",
            "SELECT count(query) FROM log;",
        ] {
            assert_eq!(run_time(sql), vec![], "{sql}");
        }
    }

    #[test]
    fn run_time_reads_the_calls_a_literal_query_runs_as_calls_in_the_file() {
        for sql in [
            "FROM query('FROM query(getvariable(''q''))');",
            "FROM query($$FROM query(getvariable('q'))$$);",
            "FROM query('FROM query(''FROM query(getvariable(''''q''''))'')');",
            // DuckDB reads a zero-width space in the literal as a space, as in a file.
            "FROM query('FROM\u{200b}query(getvariable(''q''))');",
        ] {
            assert_eq!(run_time(sql), vec![(RunTimeSql::Call("query"), 1)], "{sql}");
        }
        // The line is the call's in the file, not the line inside the literal.
        assert_eq!(
            run_time(
                "SELECT 1;\nFROM query('SELECT 1\n\nUNION ALL FROM query(getvariable(''q''))');"
            ),
            vec![(RunTimeSql::Call("query"), 2)]
        );
        assert_eq!(run_time("FROM query('FROM query(''SELECT 42'')');"), vec![]);
    }

    #[test]
    fn run_time_reads_the_calls_serialized_sql_makes() {
        let json = |name: &str| {
            format!(
                r#"{{"statements":[{{"node":{{"from_table":{{"function":{{"class":"FUNCTION","function_name":"{name}","children":[]}}}}}}}}]}}"#
            )
        };
        // A serialized call to either function, in any letter case and escaped, and text that
        // is not JSON.
        for literal in [
            json("query"),
            json("QUERY"),
            json("json_execute_serialized_sql"),
            json(r"query"),
            "not json".to_string(),
            // An object whose key cannot be read: a bad escape, a number, a trailing comma.
            r#"{"\q}"#.to_string(),
            "{1:2}".to_string(),
            r#"{"a":1,}"#.to_string(),
            // And one inside an array or another object's value.
            r#"[{"\q]"#.to_string(),
            r#"{"a":{"\q}}"#.to_string(),
            // DuckDB reads the first of two keys, serde_json the last, and a key's name is
            // compared once its escapes are read.
            json(r#"query","function_name":"abs"#),
            json(r#"abs","function\u005fname":"abs"#),
        ] {
            let sql = format!("FROM json_execute_serialized_sql('{literal}');");
            assert_eq!(
                run_time(&sql),
                vec![(RunTimeSql::Call("json_execute_serialized_sql"), 1)],
                "{sql}"
            );
        }
        // Serialized SQL that calls another function, or none, and a name that is not a
        // function's.
        for literal in [
            json("abs"),
            r#"{"statements":[]}"#.to_string(),
            r#"{"alias":"query"}"#.to_string(),
        ] {
            let sql = format!("FROM json_execute_serialized_sql('{literal}');");
            assert_eq!(run_time(&sql), vec![], "{sql}");
        }
        // `query()` runs its literal as SQL, not JSON.
        assert_eq!(
            run_time(&format!("FROM query('{}');", json("query"))),
            vec![]
        );
    }

    #[test]
    fn run_time_reads_a_name_a_column_list_follows_as_no_call() {
        for sql in [
            "CREATE TABLE query (a INT);",
            "CREATE TABLE main.query (a INT);",
            "CREATE TABLE IF NOT EXISTS query (a INT);",
            "INSERT INTO query (a) VALUES (1);",
            "CREATE VIEW query (a) AS SELECT 1;",
            "WITH query (a) AS (SELECT 1) FROM query;",
            "WITH RECURSIVE query (a) AS (SELECT 1) FROM query;",
            "CREATE TABLE json_execute_serialized_sql (a INT);",
        ] {
            assert_eq!(run_time(sql), vec![], "{sql}");
        }
    }

    #[test]
    fn run_time_reads_importing_a_database_and_naming_duckdbrc() {
        for sql in [
            "IMPORT DATABASE 'imp';",
            "import Database 'imp';",
            "PRAGMA import_database('imp');",
            "PRAGMA IMPORT_DATABASE('imp');",
            "PRAGMA \"import_database\"('imp');",
        ] {
            assert_eq!(
                run_time(sql),
                vec![(RunTimeSql::ImportDatabase, 1)],
                "{sql}"
            );
        }
        for sql in [
            "COPY t TO '~/.duckdbrc';",
            "COPY t TO \"~/.duckdbrc\";",
            "SELECT '/Users/me/.DuckDBrc';",
            "SELECT $$.duckdbrc$$;",
        ] {
            assert_eq!(run_time(sql), vec![(RunTimeSql::Duckdbrc, 1)], "{sql}");
        }
        for sql in [
            "EXPORT DATABASE 'imp';",
            "DETACH DATABASE lib;",
            "SELECT 'IMPORT DATABASE imp';",
            "-- IMPORT DATABASE 'imp';",
            "SELECT '~/.duck' || 'dbrc';",
            "SELECT duckdbrc FROM t;",
        ] {
            assert_eq!(run_time(sql), vec![], "{sql}");
        }
    }

    // ---- the check a run makes ----

    #[test]
    fn check_warns_once_per_file_naming_each_line_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[
                (
                    "step 'a'",
                    "IMPORT DATABASE 'imp';\nFROM query(getvariable('q')) UNION ALL FROM query(getvariable('r'));\nCOPY (SELECT 1) TO '~/.duckdbrc';",
                ),
                ("step 'b'", "SELECT 1;"),
                // One batch: the scan gives its call first, and its `.duckdbrc` on an earlier
                // line after it.
                (
                    "step 'c'",
                    "SELECT '~/.duckdbrc'\nUNION ALL FROM query(getvariable('q'));",
                ),
                // One line holding a shape twice with another between.
                (
                    "step 'd'",
                    "IMPORT DATABASE 'a'; SELECT '.duckdbrc'; IMPORT DATABASE 'b';",
                ),
                (
                    "hook on_exit 'h'",
                    "INSTALL zipfs FROM community;\nPRAGMA import_database('imp');",
                ),
            ],
        );
        let tail = format!(
            ". arc does not read the SQL a step builds or writes while it runs, for an extension that SQL installs; running it anyway ({VETTED_EXTENSIONS_DOC})"
        );
        assert_eq!(
            check_extension_installs(&sql, Some(&v("2.0.2")))
                .unwrap()
                .warnings,
            vec![
                format!(
                    "zipfs is vetted on DuckDB v2.0.0, v2.0.1, and this engine is DuckDB v2.0.2; running it anyway ({VETTED_EXTENSIONS_DOC})"
                ),
                format!(
                    "step 'a' (s0.sql) can run or write SQL that is not in its file: IMPORT DATABASE on line 1, query() on line 2, .duckdbrc on line 3{tail}"
                ),
                format!(
                    "step 'c' (s2.sql) can run or write SQL that is not in its file: .duckdbrc on line 1, query() on line 2{tail}"
                ),
                format!(
                    "step 'd' (s3.sql) can run or write SQL that is not in its file: IMPORT DATABASE on line 1, .duckdbrc on line 1{tail}"
                ),
                format!(
                    "hook on_exit 'h' (s4.sql) can run or write SQL that is not in its file: IMPORT DATABASE on line 2{tail}"
                ),
            ]
        );
    }

    #[test]
    fn check_refuses_a_protocol_whatever_it_builds_at_run_time() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[
                ("step 'a'", "IMPORT DATABASE 'imp';"),
                ("step 'b'", "INSTALL anofox_forecast FROM community;"),
            ],
        );
        assert_eq!(
            refusals(check_extension_installs(&sql, Some(&v("2.0.0")))),
            vec![
                "step 'b' (s1.sql, line 1) installs anofox_forecast from the community registry, and anofox_forecast is not on the vetted list"
            ]
        );
    }

    /// Each `(place, sql)` written to a file of its own in `dir`.
    fn sources(dir: &Path, files: &[(&str, &str)]) -> Vec<ProtocolSql> {
        files
            .iter()
            .enumerate()
            .map(|(i, (place, sql))| {
                let file = format!("s{i}.sql");
                std::fs::write(dir.join(&file), sql).unwrap();
                ProtocolSql {
                    place: place.to_string(),
                    step: None,
                    path: dir.join(&file),
                    file,
                }
            })
            .collect()
    }

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    fn refusals(result: Result<ExtensionInstalls>) -> Vec<String> {
        match result {
            Err(Error::ExtensionRefused { refusals }) => refusals,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_plain_extension_name_is_letters_digits_and_underscores() {
        for name in ["zipfs", "splink_udfs", "h3", "us_address_standardizer"] {
            assert!(is_plain_extension_name(name), "{name}");
        }
        for name in ["", "x'y", "a.b", "a b", "a;b", "a-b", "ä"] {
            assert!(!is_plain_extension_name(name), "{name:?}");
        }
        for entry in vetted_extensions() {
            assert!(
                is_plain_extension_name(entry.name),
                "{} on the vetted list is not a plain name",
                entry.name
            );
        }
    }

    #[test]
    fn duckdb_is_not_started_to_install_a_name_that_is_not_plain() {
        for source in [
            ExtensionSource::Core,
            ExtensionSource::Community,
            ExtensionSource::QueryFarm,
        ] {
            match DuckDbEngine.install_vetted_extension("x'; SELECT 1; --", source) {
                Err(Error::EngineQuery { what, reason }) => {
                    assert!(what.contains("x'; SELECT 1; --"), "{what}");
                    assert_eq!(reason, "arc installs an extension by a plain name alone");
                }
                other => panic!("expected the name to be refused ({source:?}), got {other:?}"),
            }
        }
    }

    #[test]
    fn the_list_arc_holds_names_each_extension_once() {
        let names: Vec<&str> = vetted_extensions().iter().map(|e| e.name).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "a name appears twice: {names:?}");
        assert!(names.contains(&"zipfs"), "{names:?}");
        assert!(!names.contains(&"anofox_forecast"), "{names:?}");
        assert!(
            vetted_extensions()
                .iter()
                .all(|e| !e.duckdb_versions.is_empty()),
            "every entry names a DuckDB version"
        );
    }

    #[test]
    fn check_refuses_each_unvetted_install_with_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[
                ("step 'a'", "INSTALL anofox_forecast FROM community;"),
                (
                    "hook on_init 'h'",
                    "SELECT 1;\nINSTALL zipfs FROM core_nightly;\nINSTALL zipfs FROM 'https://x.org/e';",
                ),
                (
                    "step 'b'",
                    "INSTALL '/tmp/m.duckdb_extension';\nSET custom_extension_repository = '/tmp';\nSET allow_parser_override_extension = 'strict';",
                ),
            ],
        );
        assert_eq!(
            refusals(check_extension_installs(&sql, Some(&v("2.0.0")))),
            vec![
                "step 'a' (s0.sql, line 1) installs anofox_forecast from the community registry, and anofox_forecast is not on the vetted list",
                "hook on_init 'h' (s1.sql, line 2) installs zipfs from the repository core_nightly; a vetted extension is installed FROM community or FROM query_farm",
                "hook on_init 'h' (s1.sql, line 3) installs zipfs from the address 'https://x.org/e'",
                "step 'b' (s2.sql, line 1) installs the extension at '/tmp/m.duckdb_extension'",
                "step 'b' (s2.sql, line 2) names the setting custom_extension_repository, which moves where DuckDB installs an extension from",
                "step 'b' (s2.sql, line 3) names allow_parser_override_extension, which switches DuckDB to a second parser whose comments and strings arc does not read",
            ]
        );
    }

    #[test]
    fn check_refuses_whatever_else_the_protocol_installs() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[
                ("step 'a'", "INSTALL zipfs FROM community;"),
                ("step 'b'", "INSTALL anofox_forecast FROM community;"),
            ],
        );
        assert_eq!(
            refusals(check_extension_installs(&sql, Some(&v("2.0.2")))).len(),
            1
        );
    }

    #[test]
    fn check_passes_core_installs_and_a_missing_file_without_a_word() {
        let dir = tempfile::tempdir().unwrap();
        let mut sql = sources(
            dir.path(),
            &[(
                "step 'a'",
                "INSTALL spatial FROM core; INSTALL excel; LOAD zipfs;",
            )],
        );
        sql.push(ProtocolSql {
            place: "step 'later'".into(),
            step: Some("later".into()),
            file: "later.sql".into(),
            path: dir.path().join("later.sql"),
        });
        assert_eq!(
            check_extension_installs(&sql, Some(&v("2.0.2")))
                .unwrap()
                .warnings,
            Vec::<String>::new()
        );
    }

    #[test]
    fn check_warns_once_per_vetted_extension_on_a_version_its_entry_does_not_name() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[
                ("step 'a'", "INSTALL zipfs FROM community; LOAD zipfs;"),
                ("step 'b'", "FORCE INSTALL zipfs FROM community;"),
                ("step 'c'", "INSTALL h3 FROM community;"),
            ],
        );
        assert_eq!(
            check_extension_installs(&sql, Some(&v("2.0.2")))
                .unwrap()
                .warnings,
            vec![
                format!(
                    "zipfs is vetted on DuckDB v2.0.0, v2.0.1, and this engine is DuckDB v2.0.2; running it anyway ({VETTED_EXTENSIONS_DOC})"
                ),
                format!(
                    "h3 is vetted on DuckDB v2.0.0, v2.0.1, and this engine is DuckDB v2.0.2; running it anyway ({VETTED_EXTENSIONS_DOC})"
                ),
            ]
        );
        assert_eq!(
            check_extension_installs(&sql, Some(&v("2.0.0")))
                .unwrap()
                .warnings,
            Vec::<String>::new(),
            "an engine the entry names draws no warning"
        );
        assert_eq!(
            check_extension_installs(&sql[..1], None).unwrap().warnings,
            vec![format!(
                "zipfs is vetted on DuckDB v2.0.0, v2.0.1, and arc could not read this engine's version; running it anyway ({VETTED_EXTENSIONS_DOC})"
            )]
        );
    }

    #[test]
    fn the_refusal_lists_each_line_and_names_the_page() {
        let message = Error::ExtensionRefused {
            refusals: vec!["step 'a' one".into(), "step 'b' two".into()],
        }
        .to_string();
        assert!(
            message.contains("\n  step 'a' one\n  step 'b' two\n"),
            "{message}"
        );
        assert!(message.contains("docs/VETTED_EXTENSIONS.md"), "{message}");
        assert!(message.contains("no step was run"), "{message}");
    }

    #[test]
    fn protocol_sql_lists_the_sql_steps_then_the_sql_hooks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: p\nsteps:\n  - name: one\n    sql: a.sql\n  - name: two\n    command: echo\n  - name: three\n    sql: c.sql\nhooks:\n  on_init:\n    name: i\n    sql: i.sql\n  on_success:\n    name: s\n    command: echo\n  on_failure:\n    name: f\n    sql: f.sql\n  on_exit:\n    name: x\n    sql: x.sql\n",
        )
        .unwrap();
        let manifest = Manifest::load(dir.path()).unwrap();
        let listed: Vec<(String, String, PathBuf)> = protocol_sql(&manifest, dir.path())
            .into_iter()
            .map(|s| (s.place, s.file, s.path))
            .collect();
        let at = |f: &str| dir.path().join(f);
        assert_eq!(
            listed,
            vec![
                ("step 'one'".into(), "a.sql".into(), at("a.sql")),
                ("step 'three'".into(), "c.sql".into(), at("c.sql")),
                ("hook on_init 'i'".into(), "i.sql".into(), at("i.sql")),
                ("hook on_failure 'f'".into(), "f.sql".into(), at("f.sql")),
                ("hook on_exit 'x'".into(), "x.sql".into(), at("x.sql")),
            ]
        );
    }

    // ---- what the run log names ----

    #[test]
    fn the_report_reads_each_tagged_answer_and_skips_the_rest() {
        let answers: Vec<String> = [
            "version\tv2.0.1",
            "platform\tlinux_amd64",
            "extension\tzipfs\tcommunity\tv2.0.0\t/x/zipfs.duckdb_extension",
            // DuckDB gives no repository and no version for a file with no `.info` beside it,
            // and a tab in the path stays in it.
            "extension\thttpfs\t\t\t/x/a\tb/httpfs.duckdb_extension",
            "extension\tjson\tcore\tv2.0.1\t",
            // Too few fields, an answer to another question, and a tag arc does not ask for.
            "extension\tshort\tcore",
            "linux_amd64",
            "other\tvalue",
        ]
        .map(String::from)
        .to_vec();
        let report = read_report(&answers);
        assert_eq!(report.version.as_deref(), Some("v2.0.1"));
        assert_eq!(report.platform.as_deref(), Some("linux_amd64"));
        let expected: HashMap<String, ReportedExtension> = [
            (
                "zipfs",
                ReportedExtension {
                    path: Some("/x/zipfs.duckdb_extension".into()),
                    repository: Some("community".into()),
                    version: Some("v2.0.0".into()),
                },
            ),
            (
                "httpfs",
                ReportedExtension {
                    path: Some("/x/a\tb/httpfs.duckdb_extension".into()),
                    repository: None,
                    version: None,
                },
            ),
            (
                "json",
                ReportedExtension {
                    path: None,
                    repository: Some("core".into()),
                    version: Some("v2.0.1".into()),
                },
            ),
        ]
        .into_iter()
        .map(|(name, ext)| (name.to_string(), ext))
        .collect();
        assert_eq!(report.extensions, expected);

        let empty = ["version\t", "platform\t"].map(String::from).to_vec();
        assert_eq!(read_report(&empty), EngineReport::default());
    }

    #[test]
    fn the_scan_records_each_install_by_name_once_in_the_order_the_protocol_first_installs_it() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[
                (
                    "step 'a'",
                    "INSTALL httpfs; INSTALL zipfs FROM community; INSTALL httpfs FROM core;",
                ),
                (
                    "step 'b'",
                    "FORCE INSTALL zipfs FROM community; INSTALL spatial; LOAD json;",
                ),
            ],
        );
        let installs = check_extension_installs(&sql, Some(&v("2.0.0"))).unwrap();
        assert_eq!(installs.recorded, vec!["httpfs", "zipfs", "spatial"]);
        assert_eq!(installs.installed, vec!["zipfs"]);
    }

    #[test]
    fn the_check_before_a_file_runs_records_what_it_installs_that_no_check_found() {
        let dir = tempfile::tempdir().unwrap();
        let before = sources(dir.path(), &[("step 'a'", "INSTALL httpfs;")]);
        let installs = check_extension_installs(&before, Some(&v("2.0.0"))).unwrap();
        let mut recheck = ExtensionRecheck::new(
            installs,
            Vec::new(),
            Vec::new(),
            &ExtensionPins::new(),
            Some(&v("2.0.0")),
        );
        assert_eq!(recheck.recorded(), ["httpfs"]);
        let engine = mock::MockEngine::new();

        // A file the check refuses ran nothing, and adds nothing.
        let refused = sources(
            dir.path(),
            &[("step 'b'", "INSTALL excel; INSTALL nope FROM community;")],
        );
        assert!(recheck.check(&engine, &refused[0]).is_err());
        assert_eq!(recheck.recorded(), ["httpfs"]);

        let passed = sources(
            dir.path(),
            &[(
                "step 'c'",
                "INSTALL httpfs; INSTALL excel; INSTALL zipfs FROM community;",
            )],
        );
        recheck.check(&engine, &passed[0]).unwrap();
        assert_eq!(recheck.recorded(), ["httpfs", "excel", "zipfs"]);
    }

    // ---- Which extensions a SQL step's own process loaded ----

    fn reported(repository: &str, version: &str, path: &str) -> ReportedExtension {
        ReportedExtension {
            path: given(path).map(PathBuf::from),
            repository: given(repository),
            version: given(version),
        }
    }

    #[test]
    fn the_extensions_a_run_loaded_are_each_named_once_with_what_the_first_report_gave() {
        let mut loaded = LoadedExtensions::default();
        loaded.add(vec![
            ("fts".into(), reported("core", "v2.0.0", "/a/fts")),
            ("json".into(), reported("", "", BUILT_IN)),
        ]);
        loaded.add(vec![
            ("httpfs".into(), reported("core", "v2.0.0", "/a/httpfs")),
            ("fts".into(), reported("community", "0000000", "/b/fts")),
        ]);
        assert_eq!(
            loaded.iter().cloned().collect::<Vec<_>>(),
            vec![
                ("fts".to_string(), reported("core", "v2.0.0", "/a/fts")),
                ("json".to_string(), reported("", "", BUILT_IN)),
                (
                    "httpfs".to_string(),
                    reported("core", "v2.0.0", "/a/httpfs")
                ),
            ]
        );
    }

    #[test]
    fn the_answer_a_steps_process_writes_is_read_in_order_and_nothing_else_is() {
        let answer = "arc-answer:extension\tfts\tcore\tv2.0.0\t/x/fts.duckdb_extension\n\
                      arc-answer:extension\tparquet\t\t\t(BUILT-IN)\n\
                      extension\tunmarked\tcore\tv1\t/x/unmarked\n\
                      arc-answer:version\tv2.0.0\n\
                      arc-answer:extension\tshort\tcore\n\
                      arc-answer:extension\thttpfs\t\t\t/x/a\tb\n\
                      arc-answer:done\n";
        assert_eq!(
            read_loaded(answer),
            Some(vec![
                (
                    "fts".to_string(),
                    reported("core", "v2.0.0", "/x/fts.duckdb_extension")
                ),
                ("parquet".to_string(), reported("", "", BUILT_IN)),
                ("httpfs".to_string(), reported("", "", "/x/a\tb")),
            ])
        );
        // A completion sentinel with no extensions means DuckDB answered and loaded nothing.
        assert_eq!(read_loaded("arc-answer:done\n"), Some(Vec::new()));
        // Without the completion sentinel (empty file, echoed SQL, or truncated output),
        // DuckDB gave no answer.
        assert_eq!(read_loaded(""), None);
        assert_eq!(
            read_loaded("SELECT 'arc-answer:' || 'done' WHERE false;\n"),
            None
        );
        assert_eq!(
            read_loaded("arc-answer:extension\tfts\tcore\tv2.0.0\t/x/fts.duckdb_extension\n"),
            None
        );
    }

    #[test]
    fn loaded_extensions_records_unreported_steps_once_in_order() {
        let mut loaded = LoadedExtensions::default();
        let step_a = ProtocolSql {
            place: "step 'a'".into(),
            step: Some("a".into()),
            file: "models/a.sql".into(),
            path: PathBuf::from("models/a.sql"),
        };
        let hook = ProtocolSql {
            place: "hook on_exit 'bye'".into(),
            step: None,
            file: "models/bye.sql".into(),
            path: PathBuf::from("models/bye.sql"),
        };
        loaded.record(&step_a, Some(Vec::new()));
        assert!(loaded.unreported().is_empty());

        // Errors where DuckDB never started do not mark the step unreported.
        let spawn_err: Result<StepOutput> = Err(Error::StepExecution {
            step: "a".into(),
            source: std::io::Error::other("not started"),
        });
        loaded.record_result(&step_a, &spawn_err, None);
        let read_err: Result<StepOutput> = Err(Error::FileRead {
            path: PathBuf::from("models/a.sql"),
            source: std::io::Error::other("missing"),
        });
        loaded.record_result(&step_a, &read_err, None);
        assert!(loaded.unreported().is_empty());

        loaded.record(&step_a, None);
        loaded.record(&step_a, None);
        loaded.record(&hook, None);
        assert_eq!(
            loaded.unreported(),
            &[
                UnreportedExtensions {
                    place: "step 'a'".into(),
                    step: Some("a".into()),
                    file: "models/a.sql".into(),
                },
                UnreportedExtensions {
                    place: "hook on_exit 'bye'".into(),
                    step: None,
                    file: "models/bye.sql".into(),
                },
            ]
        );
    }

    #[test]
    fn the_question_turns_bail_off_and_writes_its_answer_to_the_file_it_is_given() {
        let args = loaded_question(Path::new("/tmp/arc-loaded-1-0/loaded")).unwrap();
        let commands: Vec<&str> = args
            .chunks(2)
            .map(|pair| {
                assert_eq!(pair[0], "-c", "{args:?}");
                pair[1].as_str()
            })
            .collect();
        assert_eq!(commands.first(), Some(&".bail off"));
        assert_eq!(commands[4], ".once '/tmp/arc-loaded-1-0/loaded'");
        assert!(
            commands[5].starts_with(&format!("SELECT '{ANSWER_MARK}extension'")),
            "{}",
            commands[5]
        );
        assert!(
            commands[5].contains(&format!("'{ANSWER_MARK}' || 'done'")),
            "{}",
            commands[5]
        );
        assert_eq!(commands.len(), 6, "{commands:?}");
        // A path a dot command cannot be given in quotes is not asked about.
        assert_eq!(loaded_question(Path::new("/tmp/it's/loaded")), None);
    }

    // ---- a connection prelude on the DuckDB command line ----

    // The catalogue arc names the Protocol's own database by is the one the DuckDB on PATH
    // attaches the file as: read back with `current_database()` for names DuckDB cuts or
    // reserves.
    #[test]
    #[ignore = "starts the duckdb on PATH; ci.yml's build job runs it"]
    fn the_local_catalogue_name_is_the_one_duckdb_attaches_the_file_as() {
        let tmp = tempfile::tempdir().unwrap();
        for file in [
            "main.duckdb",
            "MAIN.duckdb",
            ".local.duckdb",
            "data.v2.duckdb",
            "temp.duckdb",
            "System.db",
        ] {
            let db = tmp.path().join(file);
            let out = duckdb_program()
                .unwrap()
                .command()
                .arg(&db)
                .args(["-noheader", "-list", "-c", "SELECT current_database();"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{file}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                crate::runner::duckdb_catalog_name(&db),
                "{file}"
            );
        }
    }

    /// Run `sql` through [`DuckDbEngine`] on `db` with `prelude` first, as a step would.
    #[allow(clippy::too_many_arguments)]
    fn run_with_prelude(
        dir: &Path,
        db: &Path,
        sql: &str,
        prelude: Option<&str>,
        vars: &BTreeMap<String, String>,
        temp_files: &[crate::connection::PreludeTempFile],
        secrets: &[String],
        loaded: &mut Option<Vec<(String, ReportedExtension)>>,
    ) -> Result<StepOutput> {
        let file = dir.join("step.sql");
        std::fs::write(&file, sql).unwrap();
        let no_strip = BTreeSet::new();
        DuckDbEngine.execute_sql(
            db,
            &file,
            &HashMap::new(),
            None,
            loaded,
            SqlExecutionExtra {
                prelude_sql: prelude,
                env_vars: vars,
                temp_files,
                secrets_to_scrub: secrets,
                preload_extensions: &[],
                strip_env_vars: &no_strip,
                scrubber: None,
            },
        )
    }

    #[test]
    #[ignore = "starts the duckdb on PATH; ci.yml's build job runs it"]
    fn a_prelude_runs_before_the_step_and_a_failing_one_stops_it_with_its_secret_scrubbed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let crm = dir.join("crm.duckdb");
        let db = dir.join("local.duckdb");
        let none = BTreeMap::new();
        let secrets = vec!["sup3rs3cretvalue".to_string()];
        run_with_prelude(
            dir,
            &crm,
            "CREATE TABLE customers AS SELECT 1 AS id UNION ALL SELECT 2;",
            None,
            &none,
            &[],
            &[],
            &mut None,
        )
        .unwrap();
        let attach = format!("ATTACH '{}' AS \"crm\" (READ_ONLY);", crm.display());

        // The step reads the attached catalogue, and the loaded extensions are still asked.
        let mut loaded = None;
        run_with_prelude(
            dir,
            &db,
            "CREATE TABLE local_c AS SELECT * FROM crm.customers;",
            Some(&attach),
            &none,
            &[],
            &secrets,
            &mut loaded,
        )
        .unwrap();
        assert!(loaded.is_some(), "the step still answers what it loaded");

        // A prelude statement DuckDB cannot parse is quoted back with its secret: the run
        // stops before the step, and the secret is scrubbed from what arc keeps.
        let bad = format!(
            "CREATE TEMP SECRET __arc_conn_x (TYPE postgres, PASSWORD 'sup3rs3cretvalue' BOGUS);\n{attach}"
        );
        match run_with_prelude(
            dir,
            &db,
            "CREATE TABLE never AS SELECT 1;",
            Some(&bad),
            &none,
            &[],
            &secrets,
            &mut None,
        ) {
            Err(Error::StepFailed { stderr, .. }) => {
                assert!(!stderr.contains("sup3rs3cretvalue"), "{stderr}");
                assert!(stderr.contains("[redacted]"), "{stderr}");
            }
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }

        // A password holding `'` and `\` is in the prelude escaped, as a SQL literal and as
        // a connection string inside one; DuckDB quotes either back, and neither survives.
        let quoted = vec![r"pa'ss\w0rd9".to_string()];
        for bad in [
            r"CREATE TEMP SECRET __arc_conn_x (TYPE postgres, PASSWORD 'pa''ss\w0rd9' BOGUS);",
            r"ATTACH 'host=nowhere password=''pa\''ss\\w0rd9''' BOGUS AS x (TYPE postgres);",
        ] {
            match run_with_prelude(
                dir,
                &db,
                "CREATE TABLE never AS SELECT 1;",
                Some(bad),
                &none,
                &[],
                &quoted,
                &mut None,
            ) {
                Err(Error::StepFailed { stderr, .. }) => {
                    assert!(!stderr.contains("w0rd9"), "{stderr}");
                    assert!(stderr.contains("[redacted]"), "{stderr}");
                }
                other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
            }
        }
        // A failing ATTACH stops it too.
        let missing = format!(
            "ATTACH '{}' AS \"gone\" (READ_ONLY);",
            dir.join("missing.duckdb").display()
        );
        assert!(matches!(
            run_with_prelude(
                dir,
                &db,
                "CREATE TABLE never AS SELECT 1;",
                Some(&missing),
                &none,
                &[],
                &secrets,
                &mut None,
            ),
            Err(Error::StepFailed { .. })
        ));
        // Neither failing prelude let the step run.
        assert!(matches!(
            run_with_prelude(
                dir,
                &db,
                "SELECT * FROM never;",
                None,
                &none,
                &[],
                &[],
                &mut None
            ),
            Err(Error::StepFailed { .. })
        ));
    }

    #[test]
    #[ignore = "starts the duckdb on PATH; ci.yml's build job runs it"]
    fn a_failing_step_after_a_prelude_names_its_own_line_and_the_files_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let db = dir.join("local.duckdb");
        let out = dir.join("seen.csv");
        let mut vars = BTreeMap::new();
        vars.insert(
            "ARC_PRELUDE_TEST_VAR".to_string(),
            "from-the-prelude".to_string(),
        );
        let files = vec![crate::connection::PreludeTempFile {
            env_var: "ARC_PRELUDE_TEST_FILE".into(),
            contents: "{}".into(),
        }];
        run_with_prelude(
            dir,
            &db,
            &format!(
                "COPY (SELECT getenv('ARC_PRELUDE_TEST_VAR') AS v, getenv('ARC_PRELUDE_TEST_FILE') AS f) TO '{}' (HEADER false);",
                out.display()
            ),
            Some("SELECT 1;"),
            &vars,
            &files,
            &[],
            &mut None,
        )
        .unwrap();
        let seen = std::fs::read_to_string(&out).unwrap();
        let (value, file) = seen.trim().split_once(',').unwrap();
        assert_eq!(value, "from-the-prelude");
        assert!(
            !Path::new(file).exists(),
            "{file} is removed when the step exits"
        );

        match run_with_prelude(
            dir,
            &db,
            "SELECT 1;\nSELECT *\nFROM nonexistent_tbl;\n",
            Some("SELECT 1;\nSELECT 2;\nSELECT 3;"),
            &vars,
            &files,
            &[],
            &mut None,
        ) {
            Err(Error::StepFailed { stderr, .. }) => {
                assert!(stderr.contains("LINE 2:"), "{stderr}")
            }
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }
    }

    // ---- read from DuckDB 2.0's own tokens ----

    /// The findings in `file`, with their lines, read from the tokens the DuckDB
    /// `ARC_DUCKDB_RECORD_BIN` names gives for it.
    fn live(file: &[u8]) -> Vec<(ExtensionSql, usize)> {
        super::scan_extension_sql(
            &tokenize_file(&record_program(), file).expect("DuckDB gives the file's tokens"),
        )
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build \
                job runs it"]
    fn an_install_in_sql_duckdb_cannot_parse_is_still_refused() {
        assert_eq!(
            live(b"selec 1 frm ;; INSTALL h3x FROM community;"),
            vec![(install("h3x", InstallFrom::Community), 1)]
        );
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build \
                job runs it"]
    fn an_install_inside_a_nested_comment_is_not_refused() {
        assert_eq!(
            live(b"/* a /* INSTALL h3x FROM community; */ still */ SELECT 1;"),
            vec![]
        );
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build \
                job runs it"]
    fn a_switch_name_in_an_e_string_with_an_escaped_quote_is_refused() {
        assert_eq!(
            live(br"SELECT E'it\'s allow_parser_override_extension';"),
            vec![(
                ExtensionSql::ParserSwitch("allow_parser_override_extension".into()),
                1
            )]
        );
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build \
                job runs it"]
    fn crlf_bom_and_zero_width_space_files_are_read_as_lf() {
        let lf = "SELECT 1;\n\nINSTALL h3x FROM community;\n";
        let refused = vec![(install("h3x", InstallFrom::Community), 3)];
        assert_eq!(live(lf.as_bytes()), refused);
        let zero_width = lf.replace("INSTALL", "\u{200b}INSTALL");
        for file in [
            lf.replace('\n', "\r\n"),
            format!("\u{feff}{lf}"),
            zero_width.clone(),
            format!("\u{feff}{}", zero_width.replace('\n', "\r\n")),
        ] {
            assert_eq!(live(file.as_bytes()), refused, "{file:?}");
        }
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build \
                job runs it"]
    fn a_five_megabyte_values_list_is_tokenised_within_thirty_seconds() {
        let mut sql = String::from("INSERT INTO t VALUES ");
        let mut i = 0;
        while sql.len() < 5_000_000 {
            sql.push_str(&format!("({i}, 'name {i}', 'it''s'),"));
            i += 1;
        }
        sql.push_str("(0, 'last', '');\nINSTALL h3x FROM community;\n");
        let started = Instant::now();
        let found = live(sql.as_bytes());
        let took = started.elapsed();
        assert_eq!(found, vec![(install("h3x", InstallFrom::Community), 2)]);
        assert!(took < Duration::from_secs(30), "tokenising took {took:?}");
    }

    /// DuckDB 2.0 reads a backticked name as it reads a double-quoted one, and runs
    /// `` INSTALL `h3x` FROM community ``.
    #[test]
    fn a_backticked_name_is_read_as_a_quoted_one() {
        assert_eq!(
            scan("INSTALL `h3x` FROM community;"),
            vec![install("h3x", InstallFrom::Community)]
        );
        assert_eq!(
            scan("SET `custom_extension_repository` = '/tmp/ext';"),
            vec![ExtensionSql::Setting("custom_extension_repository".into())]
        );
    }

    /// DuckDB 2.0 installs an `E'…'` name as it is written, escapes and all, so one holding
    /// a backslash is a path: `INSTALL E'h3\x78'` installs a file called `h3\x78`.
    #[test]
    fn an_install_of_an_e_string_holding_a_backslash_is_a_path() {
        assert_eq!(
            scan(r"INSTALL E'h3\x78' FROM community;"),
            vec![ExtensionSql::InstallPath(r"h3\x78".into())]
        );
        assert_eq!(
            scan(r"INSTALL E'h3\x78';"),
            vec![ExtensionSql::InstallPath(r"h3\x78".into())]
        );
        assert_eq!(
            scan("INSTALL E'h3x' FROM community;"),
            vec![install("h3x", InstallFrom::Community)]
        );
    }

    /// A name split over two lines is one to DuckDB, so a vetted prefix does not pass it.
    #[test]
    fn a_name_continued_on_the_next_line_is_read_whole() {
        assert_eq!(
            scan("INSTALL 'h3'\n'x' FROM community;"),
            vec![install("h3x", InstallFrom::Community)]
        );
        assert_eq!(
            scan("INSTALL 'h3' -- note\r'x' FROM community;"),
            vec![install("h3x", InstallFrom::Community)]
        );
    }

    #[test]
    fn a_file_duckdb_gives_no_tokens_for_is_refused_naming_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(dir.path(), &[("step 'load'", "SELECT 1;")]);
        let engine = mock::MockEngine::new();
        *engine.tokens_failure.borrow_mut() = Some("it printed nothing".into());
        let refused =
            super::check_extension_installs(&sql, Some(&v("2.0.0")), &engine).unwrap_err();
        assert!(matches!(refused, Error::SqlNotRead { .. }), "{refused:?}");
        assert_eq!(refused.exit_code(), 2);
        let message = refused.to_string();
        for needle in ["step 'load' (s0.sql)", "tokens", "it printed nothing"] {
            assert!(message.contains(needle), "{needle:?} in {message}");
        }
        // The check just before the file runs refuses it too, as a step refused before it ran.
        let mut recheck = ExtensionRecheck::default();
        let refused = recheck.check(&engine, &sql[0]).unwrap_err();
        assert!(refused.refused_before_it_ran(), "{refused:?}");
    }

    #[test]
    fn a_file_with_no_sql_is_not_refused_when_duckdb_gives_no_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[("step 'a'", ""), ("step 'b'", ".mode list\n# x\n")],
        );
        let engine = mock::MockEngine::new();
        *engine.tokens_failure.borrow_mut() = Some("it would not start".into());
        assert!(super::check_extension_installs(&sql, Some(&v("2.0.0")), &engine).is_ok());
    }

    #[test]
    fn the_check_before_each_file_runs_asks_again_only_for_a_file_that_changed() {
        let dir = tempfile::tempdir().unwrap();
        let sql = sources(
            dir.path(),
            &[("step 'a'", "SELECT 1;"), ("step 'b'", "SELECT 2;")],
        );
        let engine = mock::MockEngine::new();
        let installs = super::check_extension_installs(&sql, Some(&v("2.0.0")), &engine).unwrap();
        assert_eq!(*engine.tokenized.borrow(), 2);
        let mut recheck = ExtensionRecheck::new(
            installs,
            Vec::new(),
            Vec::new(),
            &ExtensionPins::new(),
            Some(&v("2.0.0")),
        );
        recheck.check(&engine, &sql[0]).unwrap();
        recheck.check(&engine, &sql[1]).unwrap();
        assert_eq!(*engine.tokenized.borrow(), 2, "neither file changed");
        std::fs::write(&sql[1].path, "SELECT 3;").unwrap();
        recheck.check(&engine, &sql[1]).unwrap();
        assert_eq!(
            *engine.tokenized.borrow(),
            3,
            "the file that changed is asked again"
        );
    }

    #[test]
    fn each_answer_directory_is_new_and_is_removed_with_what_is_in_it() {
        let first = AnswerDir::new().unwrap();
        let second = AnswerDir::new().unwrap();
        assert_ne!(first.file(), second.file());
        std::fs::write(first.file(), "an answer").unwrap();
        let dir = first.0.clone();
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        drop(first);
        assert!(!dir.exists(), "{} is removed", dir.display());
        assert!(second.0.is_dir());
    }

    #[test]
    fn answer_dir_skips_stale_directories_and_handles_creation_errors() {
        let parent = tempfile::tempdir().unwrap();
        // Pre-create stale directories matching the first two candidate names.
        std::fs::create_dir(parent.path().join("stale-0")).unwrap();
        std::fs::create_dir(parent.path().join("stale-1")).unwrap();
        let mut attempt = 0usize;
        let created = AnswerDir::create_unique(parent.path(), |_| {
            let name = match attempt {
                0 => "stale-0".to_string(),
                1 => "stale-1".to_string(),
                _ => "fresh-2".to_string(),
            };
            attempt += 1;
            name
        })
        .expect("retries past stale directories");
        assert_eq!(attempt, 3);
        assert_eq!(created.path(), parent.path().join("fresh-2"));
        assert!(created.path().is_dir());
        drop(created);
        assert!(!parent.path().join("fresh-2").exists());
        // Stale directories left by another process are untouched.
        assert!(parent.path().join("stale-0").is_dir());

        // `new_in` includes a random nonce alongside the pid and counter so stale
        // `arc-loaded-<pid>-<n>` directories cannot collide with it.
        let pid = std::process::id();
        for n in 0..8 {
            std::fs::create_dir(parent.path().join(format!("arc-loaded-{pid}-{n}"))).unwrap();
        }
        let fresh = AnswerDir::new_in(parent.path()).expect("nonce avoids stale pid directories");
        let second = AnswerDir::new_in(parent.path()).expect("second dir gets its own nonce");
        let nonce_of = |dir: &AnswerDir| {
            let name = dir.path().file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with(&format!("arc-loaded-{pid}-")), "{name}");
            let parts: Vec<&str> = name.split('-').collect();
            assert_eq!(
                parts.len(),
                5,
                "expected arc-loaded-<pid>-<n>-<nonce>: {name}"
            );
            assert_eq!(parts[4].len(), 16, "16-hex-digit nonce: {name}");
            parts[4].to_string()
        };
        let nonce_a = nonce_of(&fresh);
        let nonce_b = nonce_of(&second);
        assert_ne!(
            nonce_a, nonce_b,
            "each directory carries a fresh random nonce"
        );

        // Exhausting all attempts on colliding paths returns None cleanly.
        let mut tries = 0usize;
        let exhausted = AnswerDir::create_unique(parent.path(), |_| {
            tries += 1;
            "stale-0".to_string()
        });
        assert!(exhausted.is_none());
        assert_eq!(tries, MAX_ANSWER_DIR_ATTEMPTS);

        // A non-AlreadyExists error (missing parent) returns None on the first try.
        let missing = parent.path().join("does-not-exist");
        let mut missing_tries = 0usize;
        let failed = AnswerDir::create_unique(&missing, |_| {
            missing_tries += 1;
            "candidate".to_string()
        });
        assert!(failed.is_none());
        assert_eq!(missing_tries, 1);
    }

    #[test]
    fn skips_core_installs_of_statically_linked_extensions_and_preserves_lines() {
        let dir = tempfile::tempdir().unwrap();
        let engine = mock::MockEngine::new();
        engine
            .statically_linked
            .borrow_mut()
            .insert("spatial".into());
        engine
            .statically_linked
            .borrow_mut()
            .insert("sqlite".into());

        let cases = [
            (
                "same line",
                "INSTALL spatial; LOAD spatial; SELECT ST_Point(1, 2);\n",
                "                 LOAD spatial; SELECT ST_Point(1, 2);\n",
                vec![("spatial", "INSTALL spatial;", 1usize, [0usize, 16usize])],
            ),
            (
                "from core and comments",
                "-- setup\nINSTALL /* ext */ SPATIAL FROM core; -- ok\nLOAD spatial;\n",
                "-- setup\n                                     -- ok\nLOAD spatial;\n",
                vec![(
                    "spatial",
                    "INSTALL /* ext */ SPATIAL FROM core;",
                    2,
                    [9, 45],
                )],
            ),
            (
                "quoted and single-quoted names",
                "INSTALL \"spatial\";\nINSTALL `sqlite`;\nINSTALL 'spatial' FROM core;\nSELECT 1;\n",
                "                  \n                 \n                            \nSELECT 1;\n",
                vec![
                    ("spatial", "INSTALL \"spatial\";", 1, [0, 18]),
                    ("sqlite", "INSTALL `sqlite`;", 2, [19, 36]),
                    ("spatial", "INSTALL 'spatial' FROM core;", 3, [37, 65]),
                ],
            ),
            (
                "mixed statically linked and external",
                "INSTALL spatial;\nINSTALL excel;\nLOAD spatial;\n",
                "                \nINSTALL excel;\nLOAD spatial;\n",
                vec![("spatial", "INSTALL spatial;", 1, [0, 16])],
            ),
            (
                "unterminated last statement",
                "SELECT 1;\nINSTALL spatial",
                "SELECT 1;\n               ",
                vec![("spatial", "INSTALL spatial", 2, [10, 25])],
            ),
        ];

        for (i, (label, sql, expected_sql, expected_skips)) in cases.into_iter().enumerate() {
            let file = format!("s{i}.sql");
            let path = dir.path().join(&file);
            std::fs::write(&path, sql).unwrap();
            let source = ProtocolSql {
                place: format!("step 's{i}'"),
                step: Some(format!("s{i}")),
                file: file.clone(),
                path: path.clone(),
            };
            let mut recheck = ExtensionRecheck::default();
            let (warnings, prepared) = recheck.check_and_prepare(&engine, &source).unwrap();
            assert!(warnings.is_empty(), "[{label}] {warnings:?}");
            assert!(prepared.is_copy(), "[{label}] should run a copy");
            assert_eq!(
                std::fs::read_to_string(prepared.path()).unwrap(),
                expected_sql,
                "[{label}] rewritten SQL"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                sql,
                "[{label}] Protocol file stays unchanged"
            );
            let actual: Vec<(&str, &str, usize, [usize; 2])> = recheck
                .skipped_installs()
                .iter()
                .map(|s| {
                    (
                        s.extension.as_str(),
                        s.statement.as_str(),
                        s.line,
                        s.byte_range,
                    )
                })
                .collect();
            assert_eq!(actual, expected_skips, "[{label}] recorded skips");
            for skip in recheck.skipped_installs() {
                assert_eq!(skip.place, source.place, "[{label}]");
                assert_eq!(skip.step, source.step, "[{label}]");
                assert_eq!(skip.file, source.file, "[{label}]");
            }
            let copy_path = prepared.path().to_path_buf();
            drop(prepared);
            assert!(!copy_path.exists(), "[{label}] temp copy removed on drop");
        }
    }

    #[test]
    fn does_not_skip_force_other_repo_version_non_builtin_or_runtime_installs() {
        let dir = tempfile::tempdir().unwrap();
        let engine = mock::MockEngine::new();
        engine
            .statically_linked
            .borrow_mut()
            .insert("spatial".into());
        engine.statically_linked.borrow_mut().insert("zipfs".into());

        // Statements that pass check_extension_installs and must NOT be skipped.
        let kept = [
            ("force install", "FORCE INSTALL spatial;\n"),
            (
                "force install from core",
                "FORCE INSTALL spatial FROM core;\n",
            ),
            ("from community", "INSTALL zipfs FROM community;\n"),
            ("versioned install", "INSTALL spatial VERSION 'v1.0.0';\n"),
            (
                "versioned install from core",
                "INSTALL spatial FROM core VERSION 'v1.0.0';\n",
            ),
            ("not statically linked", "INSTALL excel;\n"),
            ("inside comment", "-- INSTALL spatial;\nSELECT 1;\n"),
            ("inside string", "SELECT 'INSTALL spatial;';\n"),
            ("inside query()", "FROM query('INSTALL spatial');\n"),
            ("after explain", "EXPLAIN INSTALL spatial;\n"),
        ];

        for (i, (label, sql)) in kept.into_iter().enumerate() {
            let file = format!("k{i}.sql");
            let path = dir.path().join(&file);
            std::fs::write(&path, sql).unwrap();
            let source = ProtocolSql {
                place: format!("step 'k{i}'"),
                step: Some(format!("k{i}")),
                file,
                path: path.clone(),
            };
            let mut recheck = ExtensionRecheck::default();
            let (_, prepared) = recheck.check_and_prepare(&engine, &source).unwrap();
            assert!(!prepared.is_copy(), "[{label}] must not skip");
            assert_eq!(prepared.path(), path.as_path(), "[{label}]");
            assert!(recheck.skipped_installs().is_empty(), "[{label}]");
        }

        // Statements that check_extension_installs refuses must also never match as candidates.
        for (label, sql) in [
            ("unvetted community", "INSTALL spatial FROM community;\n"),
            ("other repo alias", "INSTALL spatial FROM core_nightly;\n"),
            (
                "address",
                "INSTALL spatial FROM 'https://example.org/ext';\n",
            ),
            ("path", "INSTALL '/tmp/spatial.duckdb_extension';\n"),
        ] {
            let tokens = engine.tokenize(sql.as_bytes()).unwrap();
            assert!(
                core_install_candidates(sql.as_bytes(), &tokens).is_empty(),
                "[{label}] must not be a candidate"
            );
        }
    }

    #[test]
    fn statically_linked_extensions_is_asked_lazily_and_cached_across_steps_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let engine = mock::MockEngine::new();
        engine
            .statically_linked
            .borrow_mut()
            .insert("spatial".into());

        let sql = sources(
            dir.path(),
            &[
                ("step 'plain'", "SELECT 1;"),
                ("step 'a'", "INSTALL spatial; LOAD spatial;"),
                ("step 'b'", "INSTALL spatial FROM core; LOAD spatial;"),
            ],
        );
        let mut recheck = ExtensionRecheck::default();

        // A step with no INSTALL asks nothing.
        let (_, prepared) = recheck.check_and_prepare(&engine, &sql[0]).unwrap();
        assert!(!prepared.is_copy());
        assert_eq!(*engine.statically_linked_asks.borrow(), 0);

        // First step with a candidate INSTALL asks once; second step reuses the cached answer.
        let (_, prepared_a) = recheck.check_and_prepare(&engine, &sql[1]).unwrap();
        assert!(prepared_a.is_copy());
        assert_eq!(*engine.statically_linked_asks.borrow(), 1);
        let (_, prepared_b) = recheck.check_and_prepare(&engine, &sql[2]).unwrap();
        assert!(prepared_b.is_copy());
        assert_eq!(*engine.statically_linked_asks.borrow(), 1);
        assert_eq!(recheck.skipped_installs().len(), 2);

        // Retrying step 'a' replaces its skip entry rather than duplicating it.
        let (_, prepared_a2) = recheck.check_and_prepare(&engine, &sql[1]).unwrap();
        assert!(prepared_a2.is_copy());
        assert_eq!(*engine.statically_linked_asks.borrow(), 1);
        assert_eq!(recheck.skipped_installs().len(), 2);
    }

    #[test]
    fn query_farm_keys_and_setup_sql_pass_the_guard() {
        assert_eq!(ExtensionSource::Community.alias(), "community");
        assert_eq!(
            ExtensionSource::Community.description(),
            "the community registry"
        );
        assert_eq!(ExtensionSource::QueryFarm.alias(), "query_farm");
        assert_eq!(
            ExtensionSource::QueryFarm.description(),
            "Query.Farm's repository"
        );
        assert_eq!(
            vetted_entry("zipfs").map(|e| e.source),
            Some(ExtensionSource::Community)
        );
        for name in [
            "json_schema",
            "minijinja",
            "rapidfuzz",
            "stochastic",
            "textplot",
        ] {
            assert_eq!(
                vetted_entry(name).map(|e| e.source),
                Some(ExtensionSource::QueryFarm),
                "{name}"
            );
        }
        assert!(vetted_entry("shellfs").is_none());
        assert!(vetted_entry("http_client").is_none());

        // Normalisation handles bare base64, PEM headers, and ASCII whitespace.
        let pem = format!(
            "  -----BEGIN PUBLIC KEY-----\r\n{}\n-----END PUBLIC KEY-----  ",
            QUERY_FARM_PUBLIC_KEYS[0]
        );
        assert_eq!(normalize_public_key(&pem), QUERY_FARM_PUBLIC_KEYS[0]);
        assert_eq!(
            normalize_public_key(QUERY_FARM_PUBLIC_KEYS[1]),
            QUERY_FARM_PUBLIC_KEYS[1]
        );

        let setup = query_farm_setup_sql();
        assert!(setup.contains("SET allow_extension_repositories = 'allowed';"));
        assert!(setup.contains(QUERY_FARM_PREFIX));
        assert!(setup.contains(QUERY_FARM_PUBLIC_KEYS[0]));
        assert!(setup.contains(QUERY_FARM_PUBLIC_KEYS[1]));
    }

    #[test]
    fn scan_validates_create_extension_repository_statements() {
        let k1 = QUERY_FARM_PUBLIC_KEYS[0];
        let k2 = QUERY_FARM_PUBLIC_KEYS[1];
        let pem1 = format!("-----BEGIN PUBLIC KEY-----\n{k1}\n-----END PUBLIC KEY-----");
        let pem2 = format!("-----BEGIN PUBLIC KEY-----\n{k2}\n-----END PUBLIC KEY-----");

        // Admitted forms: OR REPLACE, IF NOT EXISTS, swapped keys, KEYS plural, PEM format, EXPLAIN ANALYZE.
        for sql in [
            format!(
                "CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
            ),
            format!(
                "CREATE EXTENSION REPOSITORY IF NOT EXISTS query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEYS '{k2}', '{k1}';"
            ),
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{pem1}', '{pem2}';"
            ),
            format!(
                "EXPLAIN ANALYZE CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
            ),
        ] {
            let findings = scan_tokens_direct(&sql);
            assert_eq!(
                findings,
                vec![ExtensionSql::ExtensionRepository(RepoStatement::Admitted)],
                "[{sql}]"
            );
        }

        // Non-repository CREATE statements and DROP EXTENSION REPOSITORY are not flagged.
        assert_eq!(scan_tokens_direct("CREATE TABLE t (x INT);"), vec![]);
        assert_eq!(
            scan_tokens_direct("DROP EXTENSION REPOSITORY query_farm;"),
            vec![]
        );

        // Refused forms: wrong repo, unreadable name, missing/wrong prefix, missing/partial/duplicate/extra/invalid keys, trailing tokens.
        for (label, sql, needle) in [
            (
                "other repo",
                format!(
                    "CREATE EXTENSION REPOSITORY evil WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
                ),
                "only query_farm is vetted",
            ),
            (
                "unreadable name",
                format!(
                    "CREATE EXTENSION REPOSITORY 'query_farm' WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
                ),
                "unreadable name",
            ),
            (
                "missing prefix clause",
                "CREATE EXTENSION REPOSITORY query_farm;".to_string(),
                "without WITH PREFIX",
            ),
            (
                "non-string prefix",
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX 123;".to_string(),
                "without WITH PREFIX",
            ),
            (
                "wrong prefix",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX 'https://evil.example' USING PUBLIC KEY '{k1}', '{k2}';"
                ),
                "with prefix 'https://evil.example'",
            ),
            (
                "trailing slash prefix",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}/' USING PUBLIC KEY '{k1}', '{k2}';"
                ),
                "must use",
            ),
            (
                "missing USING PUBLIC KEY",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}';"
                ),
                "without pinning both Query.Farm public keys with USING PUBLIC KEY",
            ),
            (
                "only one key",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}';"
                ),
                "without pinning both Query.Farm public keys",
            ),
            (
                "duplicate single key",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k1}';"
                ),
                "without pinning both Query.Farm public keys",
            ),
            (
                "extra foreign key",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}', 'EVILKEY';"
                ),
                "without pinning both Query.Farm public keys",
            ),
            (
                "non-string key argument",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY 42;"
                ),
                "invalid USING PUBLIC KEY arguments",
            ),
            (
                "trailing tokens after keys",
                format!(
                    "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}' EXTRA;"
                ),
                "unexpected tokens after USING PUBLIC KEY",
            ),
            (
                "temp modifier on evil repo",
                format!("CREATE TEMP EXTENSION REPOSITORY evil WITH PREFIX '{QUERY_FARM_PREFIX}';"),
                "only query_farm is vetted",
            ),
            (
                "explain option before create repo",
                format!(
                    "EXPLAIN (ANALYZE, FORMAT TEXT) CREATE EXTENSION REPOSITORY evil WITH PREFIX '{QUERY_FARM_PREFIX}';"
                ),
                "only query_farm is vetted",
            ),
        ] {
            let findings = scan_tokens_direct(&sql);
            match findings.as_slice() {
                [ExtensionSql::ExtensionRepository(RepoStatement::Refused(msg))] => {
                    assert!(
                        msg.contains(needle),
                        "[{label}] expected {needle:?} in {msg:?}"
                    );
                }
                other => panic!("[{label}] expected Refused, got {other:?}"),
            }
        }
    }

    /// Tokenise simple single-line test SQL directly into `Tok`s (for pure unit tests of
    /// `scan_tokens` that do not depend on the recorded DuckDB token fixture).
    fn scan_tokens_direct(sql: &str) -> Vec<ExtensionSql> {
        let mut toks = Vec::new();
        let bytes = sql.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b' ' | b'\t' | b'\r' | b'\n' => i += 1,
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    i += 2;
                    while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                }
                b'\'' => {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'\'' {
                        i += 1;
                    }
                    let s = sql[start..i].to_string();
                    toks.push((
                        Tok::Str {
                            text: s.clone(),
                            raw: s,
                        },
                        1,
                    ));
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b'"' => {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'"' {
                        i += 1;
                    }
                    toks.push((
                        Tok::Word {
                            text: sql[start..i].to_string(),
                            quoted: true,
                        },
                        1,
                    ));
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b if b.is_ascii_alphanumeric() || b == b'_' => {
                    let start = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    toks.push((
                        Tok::Word {
                            text: sql[start..i].to_string(),
                            quoted: false,
                        },
                        1,
                    ));
                }
                b => {
                    toks.push((Tok::Other(b as char), 1));
                    i += 1;
                }
            }
        }
        scan_tokens(&toks).into_iter().map(|(f, _)| f).collect()
    }

    #[test]
    fn scan_reads_load_from_at_statement_start_without_false_positives() {
        assert_eq!(
            scan_tokens_direct("LOAD textplot FROM query_farm;"),
            vec![ExtensionSql::Load {
                name: "textplot".into(),
                from: InstallFrom::QueryFarm,
            }]
        );
        assert_eq!(
            scan_tokens_direct("SELECT 1; LOAD shellfs FROM query_farm;"),
            vec![ExtensionSql::Load {
                name: "shellfs".into(),
                from: InstallFrom::QueryFarm,
            }]
        );
        assert_eq!(
            scan_tokens_direct("EXPLAIN (FORMAT TEXT) ANALYZE LOAD http_client FROM query_farm;"),
            vec![ExtensionSql::Load {
                name: "http_client".into(),
                from: InstallFrom::QueryFarm,
            }]
        );
        assert_eq!(
            scan_tokens_direct("LOAD '/tmp/a.duckdb_extension' FROM query_farm;"),
            vec![ExtensionSql::LoadPath("/tmp/a.duckdb_extension".into())]
        );
        assert_eq!(
            scan_tokens_direct("LOAD zipfs FROM community; LOAD httpfs FROM core;"),
            vec![
                ExtensionSql::Load {
                    name: "zipfs".into(),
                    from: InstallFrom::Community,
                },
                ExtensionSql::Load {
                    name: "httpfs".into(),
                    from: InstallFrom::Core,
                },
            ]
        );
        assert_eq!(
            scan_tokens_direct("LOAD textplot FROM other_repo; LOAD textplot FROM 'https://x';"),
            vec![
                ExtensionSql::Load {
                    name: "textplot".into(),
                    from: InstallFrom::Alias("other_repo".into()),
                },
                ExtensionSql::Load {
                    name: "textplot".into(),
                    from: InstallFrom::Address("https://x".into()),
                },
            ]
        );
        // Bare LOAD, column alias `SELECT load x FROM t`, and `EXPLAIN SELECT load x FROM t`
        // are not `LOAD ... FROM`.
        assert_eq!(scan_tokens_direct("LOAD zipfs;"), vec![]);
        assert_eq!(scan_tokens_direct("SELECT load x FROM my_table;"), vec![]);
        assert_eq!(
            scan_tokens_direct("EXPLAIN SELECT load x FROM my_table;"),
            vec![]
        );
        assert_eq!(
            scan_tokens_direct("SET extension_repository_directory = '/tmp/repos';"),
            vec![ExtensionSql::Setting(
                "extension_repository_directory".into()
            )]
        );
    }

    #[test]
    fn scan_reads_install_and_load_variants_without_bypass() {
        assert_eq!(
            scan_tokens_direct("INSTALL AND LOAD anofox_forecast FROM community;"),
            vec![ExtensionSql::Install {
                name: "anofox_forecast".into(),
                from: InstallFrom::Community,
            }]
        );
        assert_eq!(
            scan_tokens_direct("INSTALL /* c */ AND LOAD shellfs FROM query_farm;"),
            vec![ExtensionSql::Install {
                name: "shellfs".into(),
                from: InstallFrom::QueryFarm,
            }]
        );
        assert_eq!(
            scan_tokens_direct("FORCE INSTALL AND LOAD anofox_forecast FROM community;"),
            vec![ExtensionSql::Install {
                name: "anofox_forecast".into(),
                from: InstallFrom::Community,
            }]
        );
        assert_eq!(
            scan_tokens_direct("INSTALL AND LOAD '/tmp/x.duckdb_extension';"),
            vec![ExtensionSql::InstallPath("/tmp/x.duckdb_extension".into())]
        );
        assert_eq!(
            scan_tokens_direct("INSTALL AND LOAD webbed FROM community;"),
            vec![ExtensionSql::Install {
                name: "webbed".into(),
                from: InstallFrom::Community,
            }]
        );
        assert_eq!(
            scan_tokens_direct("INSTALL AND LOAD textplot FROM query_farm;"),
            vec![ExtensionSql::Install {
                name: "textplot".into(),
                from: InstallFrom::QueryFarm,
            }]
        );
    }

    #[test]
    fn resolve_repo_extension_path_follows_duckdb_directory_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let make_ext = |root: &Path| {
            let file = root
                .join("v2.0.0")
                .join("osx_arm64")
                .join("repositories")
                .join("query_farm")
                .join("textplot.duckdb_extension");
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, b"ext").unwrap();
            file
        };

        // 1. A main-directory file beside repositories/query_farm/ is ignored; only the
        //    `repositories/query_farm/` file is returned.
        let home = dir.path().join("home");
        let missing = dir.path().join("missing");
        let stale_main = home
            .join("custom_ext")
            .join("v2.0.0")
            .join("osx_arm64")
            .join("textplot.duckdb_extension");
        std::fs::create_dir_all(stale_main.parent().unwrap()).unwrap();
        std::fs::write(&stale_main, b"stale community stub").unwrap();
        let second = make_ext(&home.join("custom_ext"));
        let answers = vec![
            "version\tv2.0.0".to_string(),
            "platform\tosx_arm64".to_string(),
            format!("ext_dir\t{}", missing.display()),
            "ext_dir\t~/custom_ext".to_string(),
            format!("env_home\t{}", home.display()),
        ];
        assert_eq!(
            resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
            Some(second)
        );

        // 3. Deprecated `extension_directory` when `extension_directories` is empty.
        let legacy_root = dir.path().join("legacy");
        let legacy_file = make_ext(&legacy_root);
        let answers = vec![
            "version\tv2.0.0".to_string(),
            "platform\tosx_arm64".to_string(),
            format!("ext_dir_legacy\t{}", legacy_root.display()),
        ];
        assert_eq!(
            resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
            Some(legacy_file)
        );

        // 4. `home_directory` setting -> `<home_directory>/.duckdb/extensions`.
        let home_setting = dir.path().join("home_setting");
        let home_file = make_ext(&home_setting.join(".duckdb/extensions"));
        let answers = vec![
            "version\tv2.0.0".to_string(),
            "platform\tosx_arm64".to_string(),
            format!("home_dir\t{}", home_setting.display()),
        ];
        assert_eq!(
            resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
            Some(home_file)
        );

        // 5. `env_home` fallback -> `<HOME>/.duckdb/extensions`, and bare `~` expansion.
        let env_home = dir.path().join("env_home");
        let env_file = make_ext(&env_home.join(".duckdb/extensions"));
        let answers = vec![
            "version\tv2.0.0".to_string(),
            "platform\tosx_arm64".to_string(),
            format!("env_home\t{}", env_home.display()),
        ];
        assert_eq!(
            resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
            Some(env_file)
        );
        assert_eq!(expand_home_dir("~", Some("/h")), PathBuf::from("/h"));

        // 6. Missing version, platform, home, or file returns None.
        assert_eq!(
            resolve_repo_extension_path(&["version\tv2.0.0".into()], QUERY_FARM_ALIAS, "textplot"),
            None
        );
        assert_eq!(
            resolve_repo_extension_path(
                &["version\tv2.0.0".into(), "platform\tosx_arm64".into()],
                QUERY_FARM_ALIAS,
                "textplot"
            ),
            None
        );
        assert_eq!(
            resolve_repo_extension_path(
                &[
                    "version\tv2.0.0".into(),
                    "platform\tosx_arm64".into(),
                    format!("env_home\t{}", dir.path().join("empty").display()),
                ],
                QUERY_FARM_ALIAS,
                "textplot"
            ),
            None
        );
    }

    #[test]
    fn check_extension_pins_uses_query_farm_source_wording_and_verifies_hash() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("textplot.duckdb_extension");
        std::fs::write(&file, b"textplot binary").unwrap();
        let hash = crate::fetch_cache::hash_file(&file).unwrap();

        // Unpinned Query.Farm extension names Query.Farm's repository.
        let engine = mock::MockEngine::new();
        let (pinned, warnings) = check_extension_pins(
            &engine,
            &["textplot".into()],
            &ExtensionPins::new(),
            Some(&v("2.0.0")),
        )
        .unwrap();
        assert!(pinned.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("Query.Farm's repository")
                && warnings[0].contains("arc upgrade textplot"),
            "{}",
            warnings[0]
        );

        // Pinned Query.Farm extension passes on match and refuses on mismatch.
        engine.set_install("textplot", Ok(Some(file.clone())));
        let mut pins = ExtensionPins::new();
        pins.entry("textplot".into())
            .or_default()
            .entry("v2.0.0".into())
            .or_default()
            .insert("linux_amd64".into(), hash.clone());
        let (pinned, warnings) =
            check_extension_pins(&engine, &["textplot".into()], &pins, Some(&v("2.0.0"))).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].path, file);

        let mut bad_pins = ExtensionPins::new();
        bad_pins
            .entry("textplot".into())
            .or_default()
            .entry("v2.0.0".into())
            .or_default()
            .insert("linux_amd64".into(), "0".repeat(64));
        let refused = pin_refusals(check_extension_pins(
            &engine,
            &["textplot".into()],
            &bad_pins,
            Some(&v("2.0.0")),
        ));
        assert_eq!(refused.len(), 1);
        assert!(
            refused[0].contains("Query.Farm's repository")
                && refused[0].contains("arc upgrade textplot"),
            "{}",
            refused[0]
        );
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build job runs it"]
    fn real_duckdb_reports_statically_linked_extensions() {
        let set = statically_linked_extensions_of(&record_program());
        for built_in in ["autocomplete", "core_functions", "icu", "json", "parquet"] {
            assert!(set.contains(built_in), "{built_in} in {set:?}");
        }
        assert!(
            !set.contains("spatial"),
            "spatial is not statically linked on release: {set:?}"
        );
        assert!(
            !set.contains("httpfs"),
            "httpfs is not statically linked on release: {set:?}"
        );
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build job runs it"]
    fn real_duckdb_extension_catalog_and_classifier() {
        let catalog = extension_catalog_of(&record_program()).expect("read DuckDB catalog");
        assert_eq!(
            classify_extension("fts", &catalog),
            Ok(ExtensionSource::Core)
        );
        assert_eq!(
            classify_extension("json", &catalog),
            Ok(ExtensionSource::Core)
        );
        assert_eq!(
            classify_extension("sqlite", &catalog),
            Ok(ExtensionSource::Core)
        );
        assert_eq!(
            classify_extension("webbed", &catalog),
            Ok(ExtensionSource::Community)
        );
        assert_eq!(
            classify_extension("textplot", &catalog),
            Ok(ExtensionSource::QueryFarm)
        );
        assert!(
            classify_extension("anofox_forecast", &catalog).is_err(),
            "anofox_forecast must be refused even if installed locally"
        );
        assert!(
            classify_extension("shellfs", &catalog).is_err(),
            "shellfs must be refused"
        );
    }

    #[test]
    fn query_farm_is_the_first_pinned_repository_and_its_setup_is_unchanged() {
        let first = &PINNED_REPOSITORIES[0];
        assert_eq!(first.alias, QUERY_FARM_ALIAS);
        assert_eq!(first.prefix, QUERY_FARM_PREFIX);
        assert_eq!(first.public_keys, &QUERY_FARM_PUBLIC_KEYS[..]);
        // Each entry is registered by alias and prefix, never by a host name, and holds
        // full keys as `USING PUBLIC KEY` takes them.
        for repo in PINNED_REPOSITORIES {
            assert!(!repo.alias.contains('.'), "{}", repo.alias);
            assert!(repo.prefix.starts_with("https://"), "{}", repo.prefix);
            assert!(!repo.public_keys.is_empty());
            for key in repo.public_keys {
                assert_eq!(normalize_public_key(key), *key);
                assert!(!key.starts_with("sha256:") && key.len() > 64, "{key}");
            }
            assert!(semver::Version::parse(repo.min_duckdb).is_ok());
        }
        // No key for the AWS extension repository is pinned yet.
        assert!(PINNED_REPOSITORIES.iter().all(|repo| repo.alias != "aws"));
        assert_eq!(
            query_farm_setup_sql(),
            format!(
                "SET allow_extension_repositories = 'allowed'; \
                 CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX \
                 'https://duckdb-extensions.query.farm' USING PUBLIC KEY '{}', '{}';",
                QUERY_FARM_PUBLIC_KEYS[0], QUERY_FARM_PUBLIC_KEYS[1]
            )
        );
    }

    fn required(name: &str, repository: &str, min_duckdb: Option<&str>) -> RequiredExtension {
        RequiredExtension {
            name: name.into(),
            repository: repository.into(),
            min_duckdb: min_duckdb.map(str::to_string),
            connection: format!("{name}_conn"),
        }
    }

    fn guard_refusals(
        required: &[RequiredExtension],
        version: Option<&semver::Version>,
    ) -> Vec<String> {
        let engine = mock::MockEngine::new();
        match check_connection_extensions(required, version, &ExtensionPins::new(), &engine) {
            Err(Error::ExtensionRefused { refusals }) => refusals,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn connection_extension_guard_gates_community_and_vendor_repos() {
        // Core extensions pass on the oldest DuckDB arc accepts, and ask the engine nothing.
        let engine = mock::MockEngine::new();
        let core = [
            required("postgres", "core", None),
            required("mysql", "core", None),
            required("sqlite", "core", None),
            required("aws", "core", None),
            required("httpfs", "core", None),
        ];
        let (pinned, warnings) =
            check_connection_extensions(&core, Some(&v("2.0.0")), &ExtensionPins::new(), &engine)
                .unwrap();
        assert!(pinned.is_empty() && warnings.is_empty(), "{warnings:?}");
        assert!(engine.calls.borrow().is_empty());

        // Community extensions off the vetted list are refused, naming the connection.
        for name in ["bigquery", "snowflake"] {
            let refused = guard_refusals(&[required(name, "community", None)], Some(&v("2.0.1")));
            assert_eq!(refused.len(), 1);
            assert!(
                refused[0].contains(&format!("connection '{name}_conn'"))
                    && refused[0].contains(&format!("{name} is not on the vetted list")),
                "{}",
                refused[0]
            );
        }

        // A vetted community extension goes through the pin check: with no pin it is
        // let through with the pin check's warning.
        let engine = mock::MockEngine::new();
        let (pinned, warnings) = check_connection_extensions(
            &[required("h3", "community", None)],
            Some(&v("2.0.0")),
            &ExtensionPins::new(),
            &engine,
        )
        .unwrap();
        assert!(pinned.is_empty());
        assert!(
            warnings.iter().any(|w| w.contains("h3 has no pin")),
            "{warnings:?}"
        );

        // The AWS repository's extensions are refused on every version: below 2.0.1 for
        // the version, from 2.0.1 on for the key arc has not pinned.
        for name in ["athena", "redshift"] {
            let ext = [required(name, "aws", Some("2.0.1"))];
            let old = guard_refusals(&ext, Some(&v("2.0.0")));
            assert!(
                old[0].contains(&format!("connection '{name}_conn'"))
                    && old[0].contains(">=2.0.1")
                    && old[0].contains("2.0.0"),
                "{}",
                old[0]
            );
            let unknown = guard_refusals(&ext, None);
            assert!(unknown[0].contains(">=2.0.1"), "{}", unknown[0]);
            for version in ["2.0.1", "2.1.0"] {
                let new = guard_refusals(&ext, Some(&v(version)));
                assert!(
                    new[0].contains(
                        "arc has pinned no public key for the AWS extension repository yet"
                    ),
                    "{}",
                    new[0]
                );
            }
        }

        // A version floor arc cannot read refuses rather than being dropped.
        let refused = guard_refusals(
            &[required("athena", "aws", Some("two point one"))],
            Some(&v("9.0.0")),
        );
        assert!(
            refused[0].contains(">=two point one") && refused[0].contains("cannot read"),
            "{}",
            refused[0]
        );

        // Any repository with no entry in the pinned table is refused.
        let refused = guard_refusals(&[required("x", "nightly", None)], Some(&v("2.0.1")));
        assert!(
            refused[0].contains("pinned no public key") && refused[0].contains("nightly"),
            "{}",
            refused[0]
        );

        // Every refusal is reported at once, one line each.
        let refused = guard_refusals(
            &[
                required("bigquery", "community", None),
                required("athena", "aws", Some("2.0.1")),
                required("postgres", "core", None),
            ],
            Some(&v("2.0.1")),
        );
        assert_eq!(refused.len(), 2, "{refused:?}");
    }

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build job runs it"]
    fn real_duckdb_install_and_load_guard_and_static_skip() {
        let program = record_program();
        let source = ProtocolSql {
            place: "step 's'".into(),
            step: Some("s".into()),
            file: "models/s.sql".into(),
            path: PathBuf::from("models/s.sql"),
        };

        for (label, sql, needle) in [
            (
                "unvetted community",
                "INSTALL AND LOAD anofox_forecast FROM community;",
                "anofox_forecast",
            ),
            (
                "comment between INSTALL and AND",
                "INSTALL /* c */ AND LOAD shellfs FROM query_farm;",
                "shellfs",
            ),
            (
                "force install and load",
                "FORCE INSTALL AND LOAD anofox_forecast FROM community;",
                "anofox_forecast",
            ),
            (
                "path install and load",
                "INSTALL AND LOAD '/tmp/x.duckdb_extension';",
                "/tmp/x.duckdb_extension",
            ),
        ] {
            let tokens = tokenize_file(&program, sql.as_bytes()).expect("DuckDB tokenizes SQL");
            let check = check_file(&source, &tokens);
            assert!(
                check.refusals.iter().any(|r| r.contains(needle)),
                "[{label}] expected {needle:?} in {:?}",
                check.refusals
            );
        }

        let sql = "INSTALL AND LOAD json FROM core;\nSELECT 1;\n";
        let tokens = tokenize_file(&program, sql.as_bytes()).expect("DuckDB tokenizes SQL");
        let candidates = core_install_candidates(sql.as_bytes(), &tokens);
        let static_set = statically_linked_extensions_of(&program);
        let (rewritten, skipped) =
            strip_statically_linked_installs(&source, sql.as_bytes(), candidates, &static_set)
                .expect("json is statically linked in DuckDB v2.0.1");
        assert_eq!(
            String::from_utf8(rewritten).unwrap(),
            "            LOAD json FROM core;\nSELECT 1;\n"
        );
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].extension, "json");
        assert_eq!(skipped[0].statement, "INSTALL AND LOAD json FROM core;");
    }

    #[test]
    fn secret_extensions_refuse_unvetted_community_and_admit_core_and_vetted() {
        use crate::secrets::RequiredSecretExtension;

        let engine = mock::MockEngine::new();

        // Unvetted community extension (`ai`) is refused before step 1.
        let unvetted = vec![RequiredSecretExtension {
            name: "ai".to_string(),
            repository: "community".to_string(),
            secrets: vec!["openai".to_string()],
        }];
        let err = check_extension_installs_with_secrets(&[], &unvetted, Some(&v("2.0.1")), &engine)
            .expect_err("unvetted community secret extension must be refused");
        match err {
            Error::ExtensionRefused { refusals } => {
                assert_eq!(refusals.len(), 1);
                assert!(
                    refusals[0].contains("secrets.openai")
                        && refusals[0].contains("not on the vetted list"),
                    "{}",
                    refusals[0]
                );
            }
            other => panic!("expected ExtensionRefused, got {other:?}"),
        }

        // Core extensions (`httpfs`, `azure`) are admitted without requiring a community pin
        // and without pre-recording extensions that no SQL step has installed or loaded yet.
        let core = vec![
            RequiredSecretExtension {
                name: "httpfs".to_string(),
                repository: "core".to_string(),
                secrets: vec!["private_lake".to_string()],
            },
            RequiredSecretExtension {
                name: "azure".to_string(),
                repository: "core".to_string(),
                secrets: vec!["az_store".to_string()],
            },
        ];
        let installs =
            check_extension_installs_with_secrets(&[], &core, Some(&v("2.0.1")), &engine)
                .expect("core secret extensions are allowed");
        assert!(installs.installed.is_empty());
        assert!(installs.recorded.is_empty());

        // A vetted community extension flows into `installed` so `check_extension_pins` verifies it.
        let vetted_comm = vec![RequiredSecretExtension {
            name: "zipfs".to_string(),
            repository: "community".to_string(),
            secrets: vec!["zip_secret".to_string()],
        }];
        let installs =
            check_extension_installs_with_secrets(&[], &vetted_comm, Some(&v("2.0.1")), &engine)
                .expect("vetted community extension admitted");
        assert_eq!(installs.installed, vec!["zipfs"]);
        assert_eq!(installs.recorded, vec!["zipfs"]);
    }

    #[test]
    fn answer_dir_write_private_file_sets_modes_and_refuses_overwrite_or_missing_dir() {
        let dir = AnswerDir::new().unwrap();
        let path = dir
            .write_private_file("auth.json", b"{\"ok\":true}")
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"ok\":true}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        // Refuses overwriting an existing file (`create_new`).
        assert!(dir.write_private_file("auth.json", b"second").is_err());

        // Refuses when the directory has been removed (`set_permissions` error propagates).
        let gone = AnswerDir::new().unwrap();
        std::fs::remove_dir_all(gone.path()).unwrap();
        assert!(gone.write_private_file("auth.json", b"nope").is_err());
    }
}
