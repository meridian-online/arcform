use std::path::PathBuf;

/// What a fetch's source said when it did not send the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Answer {
    /// An HTTP status, and how long a `Retry-After` header asked to be left alone.
    Status {
        code: u16,
        retry_after: Option<std::time::Duration>,
    },
    /// A store's answer that it holds no such object.
    Missing,
}

impl Answer {
    /// How long the source asked to be left alone, when it said.
    pub(crate) fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            Answer::Status { retry_after, .. } => *retry_after,
            Answer::Missing => None,
        }
    }
}

/// Every failure `arc` reports, from spec loading through to the registry client.
///
/// Published as part of the spec contract, so it is `#[non_exhaustive]`: a caller
/// matching on it must carry a `_` arm, and adding a variant is therefore not a
/// breaking change for them. Only the manifest variants can be raised by the loading
/// and validation surface — the rest belong to the private engine and are reachable
/// through this type only because they share it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("arcform.yaml not found in current directory")]
    ManifestNotFound,

    #[error("failed to read {path}: {source}")]
    FileRead {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse arcform.yaml: {0}")]
    ManifestParse(#[from] serde_yaml::Error),

    #[error("invalid manifest: {0}")]
    ManifestValidation(String),

    /// A block failed because its condition gave no clear yes or no, or two conditional
    /// blocks both said yes and made the same asset, or a list could not be read or checked.
    /// Exits 1.
    #[error("{reason}")]
    BlockFailed { step: String, reason: String },

    /// One or more items of a `for_each` block failed while running. Exits 2, as a failed
    /// step does.
    #[error("block '{block}': {failed} of {total} items failed: {first}")]
    ItemsFailed {
        block: String,
        failed: usize,
        total: usize,
        first: String,
    },

    /// A bound report could not be parsed.
    #[error("report parse error at line {line}: {detail}")]
    ReportParse { line: usize, detail: String },

    /// The latest Protocol run did not succeed, so a bound report cannot resolve.
    #[error("report: latest run did not succeed (outcome: {outcome}){detail}")]
    ReportRunNotGreen { outcome: String, detail: String },

    /// A manifest or SQL step file changed after the latest run started.
    #[error("report: '{file}' was modified after the latest run ({detail})")]
    ReportStale { file: String, detail: String },

    /// One or more bound report references could not be resolved.
    #[error(
        "report: could not resolve {}:\n{}",
        if errors.len() == 1 { "binding" } else { "bindings" },
        indented(errors)
    )]
    ReportResolve { errors: Vec<String> },

    /// A Protocol's `tests.yaml` is missing, unreadable or refused. `reason` is the
    /// whole message and starts with `tests.yaml`.
    #[error("{reason}")]
    TestFile { path: PathBuf, reason: String },

    // The spec write path's refusal for an edit that cannot be applied: the
    // route did not resolve, the fragment was missing or ambiguous, or the op
    // does not fit the shape it found. Distinct from `ManifestValidation`,
    // which is the refusal for an edit that applied but produced a spec that
    // will not load.
    #[error("edit: {path}: {detail}")]
    EditTarget { path: String, detail: String },

    #[error("a spec already exists at {0} — edit it rather than re-creating it")]
    SpecExists(PathBuf),

    // The record path's create-mode collision: a generated SQL file is only
    // ever written where no file exists, because an existing file may carry
    // authorship this tool must not destroy.
    #[error("a sql file already exists at {0} — a recorded step never overwrites a model")]
    GeneratedSqlExists(PathBuf),

    // The record path's ownership refusal: the file lacks the generated
    // marker, so its bytes were not machine-authored and are never machine-
    // rewritten. The remedy is offered in the message because the caller is
    // expected to surface it to a person.
    #[error(
        "step '{step}': {path} is hand-authored (no generated marker) and will not be \
         rewritten — record a new step downstream of it instead"
    )]
    HandAuthoredSql { step: String, path: PathBuf },

    #[error("step '{step}': sql file not found: {path}")]
    SqlFileNotFound { step: String, path: PathBuf },

    // Local history cannot resolve a store root: no $ARCFORM_HISTORY_DIR and
    // no home directory. The remedy is the env var, so the message names it.
    #[error(
        "history: no store root (set ARCFORM_HISTORY_DIR to a writable directory, \
         or ensure a home directory exists)"
    )]
    HistoryRootMissing,

    // A Protocol that names no `db:` keeps its database in arc's data folder, and that
    // cannot be resolved: no $ARCFORM_DB_DIR and no home directory. The remedy is the
    // env var, or a `db:` line, so the message names both.
    #[error(
        "database: no data folder for a Protocol that names no db: (set ARCFORM_DB_DIR \
         to a writable directory, ensure a home directory exists, or name a db: in arcform.yaml)"
    )]
    DbRootMissing,

    // A Protocol that names no `db:` keeps `<name>.duckdb` in a directory keyed to it in
    // arc's data folder; a name that is not a plain file name would put the database
    // outside that directory, where another Protocol could reach it.
    #[error(
        "database: name '{name}' is not a plain file name, so arc cannot keep its database \
         in the data folder (give the Protocol a name with no '/', or name a db: in arcform.yaml)"
    )]
    DbNameNotAFileName { name: String },

    // Writing in arc's data folder failed: the directory keyed to a Protocol, or the
    // `protocol-path` file that names the Protocol in it.
    #[error("database: could not write {path} in arc's data folder: {source}")]
    DbFolderWrite {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("history: no entry '{id}' for this spec (see `arc history list`)")]
    HistoryEntryNotFound { id: String },

    // A word that cannot be the way arc was reached: not one word arc can keep
    // in an entry's file name, or one of arc's own ways spelt by a caller.
    #[error("history: {way:?} cannot name the way arc was reached: {detail}")]
    HistoryWay { way: String, detail: String },

    // A name that cannot be a version's author: empty, too long, or holding a
    // control character.
    #[error("history: {author:?} cannot name a version's author: {detail}")]
    HistoryAuthor { author: String, detail: String },

    // arc's configuration file could not be read or written as settings.
    #[error("config: {}: {detail}", path.display())]
    Config { path: PathBuf, detail: String },

    #[error("engine '{engine}' not found on PATH or not executable")]
    EngineNotFound { engine: String },

    #[error("engine version mismatch: requires {required}, found {found}")]
    VersionMismatch { required: String, found: String },

    // The engine arc was told to run is unusable. The search path is deliberately not
    // tried instead: a told engine that silently becomes whichever `duckdb` sorts first
    // on PATH is two installs deciding which one writes your data.
    #[error(
        "{var} names '{}', which is not a usable DuckDB executable ({reason}); \
         point it at one, or unset it to use the `duckdb` on PATH",
        path.display()
    )]
    EngineBinInvalid {
        var: &'static str,
        path: PathBuf,
        reason: String,
    },

    // The name a program running arc gave for its requests cannot go in a header.
    #[error(
        "{var} cannot name the program running arc in a User-Agent: {reason}; \
         set it to a product token such as `MyApp/1.0`, or unset it"
    )]
    UserAgentInvalid { var: &'static str, reason: String },

    #[error(
        "engine DuckDB {found} is outside the versions arc is tested on ({range}); \
         use a DuckDB in that range, or set {override_var}=1 to run on {found} at your own risk"
    )]
    UntestedEngine {
        found: String,
        range: &'static str,
        override_var: &'static str,
    },

    // Older than the oldest DuckDB arc accepts. Said apart from `UntestedEngine`, because
    // what is wrong with an older engine is known rather than untested, and no override
    // lifts it.
    #[error(
        "engine DuckDB {found} is older than {oldest}, the oldest DuckDB arc accepts ({range}): \
         arc links DuckDB 2.0, and a database it creates cannot be opened by DuckDB 1.x; \
         use DuckDB {oldest} or later, or install arc 0.2.1, the release for DuckDB 1.5 (`cargo install arcform \
         --version 0.2.1`)"
    )]
    EngineTooOld {
        found: String,
        oldest: &'static str,
        range: &'static str,
    },

    // A Protocol's SQL installs a DuckDB extension from somewhere arc has not vetted. One
    // line per statement found, so a Protocol with three is put right in one pass.
    #[error(
        "this Protocol's SQL installs a DuckDB extension arc has not vetted, so no step was run:\n{}\n\
         A step or hook may install a vetted extension from its listed repository (FROM community, or FROM query_farm with pinned public keys). \
         The list, and what this check does not read, are at {}",
        indented(refusals),
        crate::engine::VETTED_EXTENSIONS_DOC
    )]
    ExtensionRefused { refusals: Vec<String> },

    // A community extension the Protocol's SQL installs is not the build `arcform.yaml`
    // pins for this DuckDB and platform, or arc could not install it to compare. Checked
    // before any step or hook runs, so nothing ran; one line per extension, and each line
    // says which of the two it was, so the first line claims neither.
    #[error(
        "arc could not confirm that each extension this Protocol installs is the build its arcform.yaml pins, so no step or hook was run:\n{}\n\
         A pin sits under the extensions: key of arcform.yaml. See {}",
        indented(refusals),
        crate::engine::VETTED_EXTENSIONS_DOC
    )]
    ExtensionPinRefused { refusals: Vec<String> },

    // A declared DuckDB extension could not be prepared before any step ran: it was missing
    // locally while running offline (`--offline` or `ARCFORM_OFFLINE=1`), or DuckDB could not
    // install it from its repository. Nothing ran; exits 1.
    #[error(
        "arc could not prepare each DuckDB extension this Protocol declares, so no step or hook was run:\n{}",
        indented(refusals)
    )]
    ExtensionEnsureFailed { refusals: Vec<String> },

    // A step's or hook's SQL file, read again just before it ran, installs a DuckDB extension
    // from somewhere arc has not vetted: a step earlier in the run wrote over the file after
    // the check before the run read it, or wrote it where there was none. A step refused here
    // is a step that fails, so the message does not say that no step ran: the steps before it
    // ran and their tables stay, and it and the steps after it do not run. `step` is `None`
    // for a hook.
    #[error(
        "{place} was refused and did not run: its SQL file, read again just before it ran, installs a DuckDB extension arc has not vetted:\n{}\n\
         A step or hook may install a vetted extension from its listed repository (FROM community, or FROM query_farm with pinned public keys). \
         The list, and what this check does not read, are at {}",
        indented(refusals),
        crate::engine::VETTED_EXTENSIONS_DOC
    )]
    ExtensionRefusedBeforeItRan {
        place: String,
        step: Option<String>,
        refusals: Vec<String>,
    },

    // A step's or hook's SQL file, read again just before it ran, names an internal
    // `__arc_conn_` connection secret outside `snowflake_query(...)`: refused before
    // execution just as `ExtensionRefusedBeforeItRan` is. `step` is `None` for a hook.
    #[error(
        "{place} was refused and did not run: its SQL file, read again just before it ran, \
         names an internal connection secret:\n{}",
        indented(refusals)
    )]
    ConnectionSecretRefusedBeforeItRan {
        place: String,
        step: Option<String>,
        refusals: Vec<String>,
    },

    // The DuckDB the steps run on gave no tokens for a step's or hook's SQL file, or tokens
    // arc cannot read, before the run or just before the step or hook ran. The refusals read
    // a file from those tokens alone, so the file is refused rather than read some other
    // way; nothing in it ran. `step` is `None` for a hook.
    #[error(
        "{place} ({file}) was refused and did not run: arc could not read the tokens of its SQL from DuckDB: {reason}\n\
         arc reads each SQL file's tokens from the DuckDB that runs it, to check what the file installs, and runs no file it could not read. See {}",
        crate::engine::VETTED_EXTENSIONS_DOC
    )]
    SqlNotRead {
        place: String,
        step: Option<String>,
        file: String,
        reason: String,
    },

    // The DuckDB the steps run on gives no tokens at all, not even for `SELECT 1`: it was
    // built without DuckDB's autocomplete extension, where `sql_tokenize` lives. Refused
    // before any step runs, in place of the refusal of the first file it gave none for, so
    // the message names the cause and the fix. `which` names the DuckDB and its version, and
    // `error` is what it said.
    #[error(
        "{} No step was run. {}",
        crate::engine::no_tokenizer_cause(which, error),
        crate::engine::release_install_fix()
    )]
    NoTokenizer { which: String, error: String },

    // A community extension that a step's or hook's SQL file installs, first found when the
    // file was read again just before it ran, is not the build `arcform.yaml` pins for this
    // DuckDB and platform, or arc could not install it to compare. Refused as
    // `ExtensionRefusedBeforeItRan` is.
    #[error(
        "{place} was refused and did not run: arc could not confirm that each extension its SQL file, read again just before it ran, installs is the build its arcform.yaml pins:\n{}\n\
         A pin sits under the extensions: key of arcform.yaml. See {}",
        indented(refusals),
        crate::engine::VETTED_EXTENSIONS_DOC
    )]
    ExtensionPinRefusedBeforeItRan {
        place: String,
        step: Option<String>,
        refusals: Vec<String>,
    },

    // `arc upgrade` was asked to pin an extension that is not on the vetted list. Refused
    // before DuckDB is asked anything.
    #[error(
        "arc upgrade pins an extension on the vetted list, and {name} is not on it, so arcform.yaml was not changed. The list is at {}",
        crate::engine::VETTED_EXTENSIONS_DOC
    )]
    ExtensionNotVetted { name: String },

    // `arc upgrade` could not find the build to pin: DuckDB's version or platform, the
    // install, the load, or the installed file. Nothing was written.
    #[error("arc could not pin {name}, so arcform.yaml was not changed: {reason}")]
    ExtensionUpgradeFailed { name: String, reason: String },

    // A pinned extension's file differs from its pin when the run ends: a step replaced
    // it, and steps after that one may have loaded it.
    #[error(
        "an extension this Protocol installs changed during the run, so the run failed:\n{}\n\
         A step that runs FORCE INSTALL, UPDATE EXTENSIONS or a command can replace an installed extension, \
         and steps after it may have loaded the file. See {}",
        indented(changes),
        crate::engine::VETTED_EXTENSIONS_DOC
    )]
    ExtensionChanged { changes: Vec<String> },

    // DuckDB, asked by arc itself rather than by a step, did not answer.
    #[error("DuckDB could not {what}: {reason}")]
    EngineQuery { what: String, reason: String },

    // A `command:` line, or a tool precondition's `version:`, that arc's shell cannot
    // parse. Found before the first step runs; each entry names the line's place in
    // arcform.yaml and the parser's reason.
    #[error(
        "arc's shell cannot parse {} in arcform.yaml, so nothing ran:\n{}\n\
         `arc shell -c '<line>'` runs a line on the same shell",
        if refusals.len() == 1 { "a command line" } else { "these command lines" },
        indented(refusals)
    )]
    CommandNotParsed { refusals: Vec<String> },

    // A `command:` line (step, hook, command precondition or tool version) that calls a
    // program or construct outside its allowed set. Checked before the first step runs;
    // each entry names the line's place in arcform.yaml and the offending call.
    #[error(
        "{} in arcform.yaml {} outside the allowed set, so nothing ran:\n{}\n\
         Declare external programs in the step's `preconditions:` with a `tool:` entry \
         (note: a `tool:` precondition lets the step skip when unchanged; pair with \
         `- command: \"false\"`, `modified_after:` or `fresh:` if it must run every time), \
         or move the work to a `sql:` or `op:` step. Hooks may call only shell builtins, \
         `arc run` and the core file utilities.",
        if refusals.len() == 1 { "a command line" } else { "these command lines" },
        if refusals.len() == 1 { "calls a program" } else { "call programs" },
        indented(refusals)
    )]
    CommandNotAllowed { refusals: Vec<String> },

    // DuckDB's answer for a SQL step could not be read, so `arc run` cannot take what the
    // step reads and produces from DuckDB's parse. The message names each such step and why.
    #[error("{0}")]
    SqlReader(String),

    // A path the manifest's `outputs:` declares is not there after the last step, or is
    // something arc does not record as an output. Fails the run with a failed step's code.
    #[error("declared output '{path}' cannot be recorded: {why}")]
    OutputMissing { path: String, why: String },

    #[error("step '{step}' failed (exit code {code}):\n{stderr}")]
    StepFailed {
        step: String,
        code: i32,
        stderr: String,
    },

    // A fetch step whose source answered with a refusal. It reads, exits and sets
    // `ARC_EXIT_CODE` as a `StepFailed` with code 1 does; `answer` is what sets it apart.
    #[error("step '{step}' failed (exit code 1):\n{message}")]
    SourceAnswered {
        step: String,
        answer: Answer,
        message: String,
    },

    #[error("step '{step}' failed: {message}")]
    ChildRunFailed {
        step: String,
        code: i32,
        message: String,
        child_run: Option<Box<crate::contract::ChildRunInfo>>,
        retryable: bool,
    },

    // An `error` check's query returned rows. Not retried: the same data gives the same rows.
    #[error(
        "check '{step}' failed: {} ({} rows returned)",
        check.risk,
        check.rows_returned
    )]
    CheckFailed {
        step: String,
        check: Box<crate::contract::CheckSection>,
    },

    #[error("step '{step}' failed: {source}")]
    StepExecution {
        step: String,
        source: std::io::Error,
    },

    #[error("project directory already exists: {0}")]
    ProjectExists(PathBuf),

    #[error(
        "dependency order violation: step '{reader}' reads asset '{asset}' but '{asset}' is produced by step '{producer}' which runs after it"
    )]
    DependencyOrder {
        reader: String,
        asset: String,
        producer: String,
    },

    #[error(
        "precondition error for step '{step}': command '{command}' failed to execute: {detail}"
    )]
    Precondition {
        step: String,
        command: String,
        detail: String,
    },

    /// A `tool:` precondition could not establish what the tool it names currently is.
    /// Carries the step, the declaration as written, and where the lookup got to — the
    /// resolved path when there was one, otherwise what was searched.
    #[error("precondition error for step '{step}': tool {tool} could not be identified: {detail}")]
    ToolPrecondition {
        step: String,
        tool: String,
        detail: String,
    },

    #[error("missing required parameter '{name}' (no default, not in dotenv or CLI)")]
    MissingParam { name: String },

    /// A connection under `connections:`, or the one a top-level `engine:` stands for,
    /// cannot be attached: a declared credential is unset, its extension is not
    /// installed, or a setting it needs is missing. Names the connection and the
    /// environment variable or extension at fault; never carries a secret value.
    #[error("connection '{connection}' cannot be attached: {reason}")]
    ConnectionUnavailable { connection: String, reason: String },

    /// An operator asked `OpContext::pack` for a local asset pack that was not resolved
    /// into the step's execution context.
    #[error("local asset pack '{pack_id}' is not available in this run context")]
    LocalAssetNotResolved { pack_id: String },

    #[error("missing required secret environment variable '{env_var}'")]
    MissingSecret { env_var: String },

    /// One or more required secret environment variables are missing before step 1
    /// (or reported missing by `arc secrets check`). Exits 1.
    #[error(
        "missing required {}:\n{}",
        if missing.len() == 1 { "secret" } else { "secrets" },
        indented(missing)
    )]
    MissingSecrets { missing: Vec<String> },

    /// `--secrets-stdin` or `--secrets-file` input could not be read, had unsafe
    /// permissions, or could not be parsed. Never echoes secret values. Exits 1.
    #[error("invalid secrets input: {0}")]
    InvalidSecretsInput(String),

    #[error(
        "local assets: no store root (set ARCFORM_ASSETS_DIR to a writable directory, \
         or ensure a home directory exists)"
    )]
    LocalAssetRootMissing,

    #[error("local assets: invalid pack id '{pack_id}': {reason}")]
    LocalAssetInvalidId { pack_id: String, reason: String },

    #[error(
        "local assets: unknown pack '{pack_id}' (run `arc assets list` to see available packs)"
    )]
    LocalAssetUnknownPack { pack_id: String },

    #[error(
        "local assets: pack '{pack_id}' has no revision '{rev}' in this arc catalogue \
         (upgrade arc or Brightfield to a release that includes it)"
    )]
    LocalAssetUnknownRevision { pack_id: String, rev: String },

    #[error(
        "local assets: pack '{pack_id}' is not installed (run `arc assets pull {pack_id}` first)"
    )]
    LocalAssetNotInstalled { pack_id: String },

    #[error(
        "local assets: insufficient disk space for '{pack_id}' \
         (needs {needed_bytes} bytes, {available_bytes} bytes available)"
    )]
    LocalAssetInsufficientSpace {
        pack_id: String,
        needed_bytes: u64,
        available_bytes: u64,
    },

    #[error("local assets: failed to download '{pack_id}': {detail}")]
    LocalAssetDownload { pack_id: String, detail: String },

    #[error(
        "local assets: SHA-256 mismatch for '{pack_id}' ({target}): \
         expected {expected}, got {actual}"
    )]
    LocalAssetDigestMismatch {
        pack_id: String,
        target: String,
        expected: String,
        actual: String,
    },

    #[error("local assets: failed to extract '{pack_id}': {detail}")]
    LocalAssetExtract { pack_id: String, detail: String },

    #[error(
        "local assets: pack '{pack_id}' is missing or corrupted ({detail}); \
         run `arc assets pull --force {pack_id}` to re-download"
    )]
    LocalAssetCorrupt { pack_id: String, detail: String },

    #[error(
        "local assets: this run may not download packs, and it needs {pack_ids}, which \
         {is_are} not installed; run {pull} first, or run without --offline, \
         --no-download-assets and ARCFORM_OFFLINE"
    )]
    LocalAssetDownloadRefused {
        pack_ids: String,
        is_are: &'static str,
        pull: String,
    },

    #[error("local assets: {var} is '{value}', which is not a whole number of bytes")]
    LocalAssetThresholdInvalid { var: &'static str, value: String },

    #[error(
        "local assets: the download of pack '{pack_id}' was declined; run \
         `arc assets pull {pull}` or pass --download-assets to install it"
    )]
    LocalAssetDownloadDeclined { pack_id: String, pull: String },

    #[error("local assets: store I/O at {path}: {source}")]
    LocalAssetStoreIo {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error(
        "could not upload the run log to `{key}`: {reason}; the lake's snapshot \
         {snapshot_id} or the manifest names that record"
    )]
    RunLogUpload {
        key: String,
        snapshot_id: i64,
        reason: String,
    },

    #[error("step '{step}' timed out")]
    StepTimeout { step: String },

    #[error("pipeline timeout after {elapsed_sec:.1}s — step '{step}' was running")]
    PipelineTimeout { step: String, elapsed_sec: f64 },

    #[error("state backend error: {0}")]
    StateBackend(String),

    // Constructed by FixtureTransport (cfg(test)) and by the production transport's
    // sister-work fetch path. Allowed because non-test builds today only see the
    // cfg(test) construction site.
    #[allow(dead_code)]
    #[error("registry: failed to fetch index from {url}: {detail}")]
    RegistryIndexFetch { url: String, detail: String },

    #[error("registry: failed to parse index: {detail}")]
    RegistryIndexParse { detail: String },

    #[error("registry: unknown entry '{query}' (try `arc registry list`)")]
    RegistryUnknownEntry { query: String },

    #[error("registry: malformed query '{query}' (expected `<name>` or `<owner>/<name>`)")]
    RegistryAmbiguousQuery { query: String },

    #[error("registry: transport error: {detail}")]
    RegistryTransport { detail: String },

    #[error("registry: cache I/O at {path}: {source}")]
    RegistryCacheIo {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error(
        "registry: cache root unavailable (set ARCFORM_REGISTRY_CACHE to a writable directory)"
    )]
    RegistryCacheRootMissing,

    #[error("registry: '{feature}' is not implemented in v1")]
    RegistryUnimplemented { feature: String },

    // The CSV `arc test` hands a run as its `measure_history` cannot be read.
    #[error("the measure history {path} (from {var}) cannot be read: {reason}")]
    MeasureHistoryFile {
        var: &'static str,
        path: PathBuf,
        reason: String,
    },

    /// `arc test` ran its tests and some failed. Each failure was printed as it came.
    #[error("{failed} of {total} tests failed")]
    TestsFailed { failed: usize, total: usize },

    /// `arc run --fail-on-warn` finished a run whose checks warned. The run itself
    /// succeeded, and its record says so; the warnings were listed as it ended.
    #[error(
        "{warned} {} warned, and --fail-on-warn makes a warning fail the run",
        if *warned == 1 { "check" } else { "checks" }
    )]
    ChecksWarned { warned: u32 },

    /// A tree check (`arc protocol check` or `arc protocol readme`) ran and found a
    /// manifest refusal or README disagreement. Exits 1.
    #[error("{0}")]
    ProtocolCheckFailed(String),

    /// A tree check (`arc protocol check` or `arc protocol readme`) could not complete
    /// because the walk was refused or an input could not be checked. Exits 2.
    #[error("{0}")]
    ProtocolCheckFault(String),

    /// `arc object` read a published object and found it is not what was declared or
    /// published: a finding about the object. Exits 1.
    #[error("{0}")]
    ObjectCheckFailed(String),

    /// `arc object` could not make its check: an address unreachable or redirected, a
    /// download cut short, a descriptor or lake that cannot be read. Exits 2.
    #[error("{0}")]
    ObjectCheckFault(String),

    /// `arc lake check`, `arc lake row-counts` or `arc lake edge-check` found drift,
    /// a stale edge, or an invalid `Cache-Control` header. Exits 1.
    #[error("{0}")]
    LakeCheckDrift(String),

    /// `arc lake check`, `arc lake row-counts` or `arc lake edge-check` could not run:
    /// no catalogue, no git history, a README with no catalogue table, or a failed
    /// request. Exits 2.
    #[error("{0}")]
    LakeCheckFault(String),

    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    /// The process exit code `cli_main` reports for this error — two buckets, not one:
    ///
    /// - **1, "cannot run"**: `arc` (or this step) never got to attempt the substantive
    ///   work — a manifest that will not load or validate, a config or input that is
    ///   missing or malformed, infrastructure (the state backend, the registry
    ///   transport) that is unavailable. Nothing was tried; nothing to distinguish.
    /// - **2, "found a problem"**: `arc` attempted the work, and the attempt itself is
    ///   what failed — a step's command or SQL, a precondition check, a timeout. This
    ///   is the bucket a step forced to re-run by a corrected staleness decision lands
    ///   in if that re-run then fails for a real reason.
    ///
    /// Two refusals made before any step runs are 2 all the same, by design. `SqlNotRead` is
    /// shared by the check before the run and the check just before a step or hook (where 2
    /// is plain), so a file DuckDB gives no readable tokens for exits 2 whichever check found
    /// it. `NoTokenizer`, a DuckDB that gives no tokens for any file, is said in place of the
    /// first `SqlNotRead` it would otherwise be, and keeps that code. Other refusals before
    /// the run, such as `ExtensionRefused`, are 1. `docs/ARCHITECTURE.md` states both.
    ///
    /// Kept distinguishable on purpose: a mutation test on the staleness gate that
    /// reverts the fix and finds the run still exits 1 either way would prove nothing —
    /// see [`crate::runner`]'s `is_hash_stale`, the gate this distinction exists for.
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            Error::StepFailed { .. }
            | Error::SourceAnswered { .. }
            | Error::ItemsFailed { .. }
            | Error::ChildRunFailed { .. }
            | Error::CheckFailed { .. }
            | Error::ChecksWarned { .. }
            | Error::OutputMissing { .. }
            | Error::StepExecution { .. }
            | Error::Precondition { .. }
            | Error::ToolPrecondition { .. }
            | Error::StepTimeout { .. }
            | Error::PipelineTimeout { .. }
            | Error::ExtensionChanged { .. }
            | Error::ExtensionRefusedBeforeItRan { .. }
            | Error::ConnectionSecretRefusedBeforeItRan { .. }
            | Error::ExtensionPinRefusedBeforeItRan { .. }
            | Error::SqlNotRead { .. }
            | Error::NoTokenizer { .. }
            | Error::CommandNotParsed { .. }
            | Error::CommandNotAllowed { .. }
            | Error::ProtocolCheckFault(_)
            | Error::ObjectCheckFault(_)
            | Error::LakeCheckFault(_) => 2,
            _ => 1,
        }
    }

    /// Whether the check just before a step or hook runs refused it.
    pub(crate) fn refused_before_it_ran(&self) -> bool {
        matches!(
            self,
            Error::ExtensionRefusedBeforeItRan { .. }
                | Error::ConnectionSecretRefusedBeforeItRan { .. }
                | Error::ExtensionPinRefusedBeforeItRan { .. }
                | Error::SqlNotRead { .. }
        )
    }

    /// Break this error into a terminal diagnostic: a concise headline, an indented chain
    /// of underlying causes, and an actionable hint wherever `arc` knows the fix.
    ///
    /// Kept separate from [`std::fmt::Display`] so library callers, `arc mcp`, and
    /// `arc test`'s `ERROR_FILE_ENV` channel keep their single-string contract while CLI
    /// users see structured `error:` / `cause:` / `hint:` output on stderr.
    pub(crate) fn diagnostic(&self) -> crate::terminal::Diagnostic {
        use crate::terminal::Diagnostic;

        match self {
            Error::ManifestNotFound => Diagnostic::new("arcform.yaml not found in current directory")
                .with_hint(
                    "Run `arc init <name>` to scaffold a new protocol, or change into a protocol directory.",
                ),
            Error::FileRead { path, source } => {
                Diagnostic::new(format!("failed to read {}", path.display()))
                    .with_causes(std_error_chain(source))
            }
            Error::ManifestParse(err) => {
                Diagnostic::new("failed to parse arcform.yaml").with_causes(std_error_chain(err))
            }
            Error::ManifestValidation(msg) => {
                Diagnostic::new("invalid manifest").with_cause(msg.clone())
            }
            Error::BlockFailed { reason, .. } => Diagnostic::new(reason.clone()),
            Error::ItemsFailed { .. } => Diagnostic::new(self.to_string()),
            Error::ReportParse { line, detail } => {
                Diagnostic::new(format!("report parse error at line {line}"))
                    .with_cause(detail.clone())
            }
            Error::ReportRunNotGreen { outcome, detail } => {
                let mut diag = Diagnostic::new(format!(
                    "report: latest run did not succeed (outcome: {outcome})"
                ));
                let trimmed = detail.trim_start_matches(": ").trim();
                if !trimmed.is_empty() {
                    diag = diag.with_cause(trimmed);
                }
                diag.with_hint("Run the Protocol cleanly (`arc run`) before rendering its report.")
            }
            Error::ReportStale { file, detail } => Diagnostic::new(format!(
                "report: '{file}' was modified after the latest run"
            ))
            .with_cause(detail.clone())
            .with_hint("Re-run the Protocol (`arc run`) so the report reads fresh tables."),
            Error::ReportResolve { errors } => Diagnostic::new(format!(
                "report: could not resolve {}",
                if errors.len() == 1 {
                    "binding"
                } else {
                    "bindings"
                }
            ))
            .with_causes(errors.iter().cloned()),
            Error::EditTarget { path, detail } => {
                Diagnostic::new(format!("edit: {path}")).with_cause(detail.clone())
            }
            Error::SpecExists(path) => {
                Diagnostic::new(format!("a spec already exists at {}", path.display()))
                    .with_hint("Edit it with `arc edit-protocol` rather than re-creating it.")
            }
            Error::GeneratedSqlExists(path) => {
                Diagnostic::new(format!("a sql file already exists at {}", path.display()))
                    .with_cause("a recorded step never overwrites an existing model")
            }
            Error::HandAuthoredSql { step, path } => Diagnostic::new(format!(
                "step '{step}': {} is hand-authored and will not be rewritten",
                path.display()
            ))
            .with_cause("the file has no generated marker")
            .with_hint("Record a new step downstream of it instead."),
            Error::SqlFileNotFound { step, path } => {
                Diagnostic::new(format!("step '{step}': sql file not found"))
                    .with_cause(path.display().to_string())
                    .with_hint(format!(
                        "Check the `sql:` path for step '{step}' in arcform.yaml."
                    ))
            }
            Error::HistoryRootMissing => Diagnostic::new("history: no store root").with_hint(
                "Set ARCFORM_HISTORY_DIR to a writable directory, or ensure a home directory exists.",
            ),
            Error::DbRootMissing => {
                Diagnostic::new("database: no data folder for a Protocol that names no `db:`")
                    .with_hint(
                        "Set ARCFORM_DB_DIR to a writable directory, ensure a home directory exists, or set `db:` in arcform.yaml.",
                    )
            }
            Error::DbNameNotAFileName { name } => Diagnostic::new(format!(
                "database: name '{name}' is not a plain file name"
            ))
            .with_cause("arc cannot keep its database in the data folder")
            .with_hint("Give the Protocol a name with no '/', or set `db:` in arcform.yaml."),
            Error::DbFolderWrite { path, source } => Diagnostic::new(format!(
                "database: could not write {} in arc's data folder",
                path.display()
            ))
            .with_causes(std_error_chain(source)),
            Error::HistoryEntryNotFound { id } => {
                Diagnostic::new(format!("history: no entry '{id}' for this spec"))
                    .with_hint("Run `arc history list` to see available entries.")
            }
            Error::HistoryWay { way, detail } => Diagnostic::new(format!(
                "history: {way:?} cannot name the way arc was reached"
            ))
            .with_cause(detail.clone()),
            Error::HistoryAuthor { author, detail } => Diagnostic::new(format!(
                "history: {author:?} cannot name a version's author"
            ))
            .with_cause(detail.clone()),
            Error::Config { path, detail } => {
                Diagnostic::new(format!("config: could not use {}", path.display()))
                    .with_cause(detail.clone())
                    .with_hint(format!(
                        "Fix the file, or set {} to another one.",
                        crate::author::CONFIG_ENV
                    ))
            }
            Error::EngineNotFound { engine } => {
                let hint = if engine == "duckdb" {
                    crate::engine::release_install_fix()
                } else {
                    format!("Ensure '{engine}' is installed and executable on PATH.")
                };
                Diagnostic::new(format!(
                    "engine '{engine}' not found on PATH or not executable"
                ))
                .with_hint(hint)
            }
            Error::VersionMismatch { required, found } => Diagnostic::new(format!(
                "engine version mismatch: requires {required}, found {found}"
            ))
            .with_hint(format!("Install a DuckDB release matching {required}.")),
            Error::EngineBinInvalid { var, path, reason } => Diagnostic::new(format!(
                "{var} names '{}', which is not a usable DuckDB executable",
                path.display()
            ))
            .with_cause(reason.clone())
            .with_hint(format!(
                "Point {var} at a DuckDB executable, or unset it to use `duckdb` on PATH."
            )),
            Error::UserAgentInvalid { var, reason } => Diagnostic::new(format!(
                "{var} cannot name the program running arc in a User-Agent"
            ))
            .with_cause(reason.clone())
            .with_hint(format!(
                "Set {var} to a product token such as `MyApp/1.0`, or unset it."
            )),
            Error::UntestedEngine {
                found,
                range,
                override_var,
            } => Diagnostic::new(format!(
                "engine DuckDB {found} is outside the versions arc is tested on ({range})"
            ))
            .with_hint(format!(
                "Use a DuckDB in {range}, or set {override_var}=1 to run on {found} at your own risk."
            )),
            Error::EngineTooOld {
                found,
                oldest,
                range,
            } => Diagnostic::new(format!(
                "engine DuckDB {found} is older than {oldest}, the oldest DuckDB arc accepts ({range})"
            ))
            .with_cause(
                "arc links DuckDB 2.0, and a database it creates cannot be opened by DuckDB 1.x",
            )
            .with_hint(format!(
                "Use DuckDB {oldest} or later, or install arc 0.2.1 (`cargo install arcform --version 0.2.1`) for DuckDB 1.5."
            )),
            Error::ExtensionRefused { refusals } => Diagnostic::new(
                "this Protocol's SQL installs a DuckDB extension arc has not vetted, so no step was run",
            )
            .with_causes(refusals.iter().cloned())
            .with_hint(format!(
                "A step or hook may install a vetted extension from its listed repository (FROM community, or FROM query_farm with pinned public keys). The list, and what this check does not read, are at {}",
                crate::engine::VETTED_EXTENSIONS_DOC
            )),
            Error::ExtensionPinRefused { refusals } => Diagnostic::new(
                "arc could not confirm that each extension this Protocol installs is the build its arcform.yaml pins, so no step or hook was run",
            )
            .with_causes(refusals.iter().cloned())
            .with_hint(format!(
                "A pin sits under the extensions: key of arcform.yaml (or run `arc upgrade <name>`). See {}",
                crate::engine::VETTED_EXTENSIONS_DOC
            )),
            Error::ExtensionEnsureFailed { refusals } => Diagnostic::new(
                "arc could not prepare each DuckDB extension this Protocol declares, so no step or hook was run",
            )
            .with_causes(refusals.iter().cloned()),
            Error::ExtensionRefusedBeforeItRan {
                place, refusals, ..
            } => Diagnostic::new(format!(
                "{place} was refused and did not run: its SQL file, read again just before it ran, installs a DuckDB extension arc has not vetted"
            ))
            .with_causes(refusals.iter().cloned())
            .with_hint(format!(
                "A step or hook may install a vetted extension from its listed repository (FROM community, or FROM query_farm with pinned public keys). The list, and what this check does not read, are at {}",
                crate::engine::VETTED_EXTENSIONS_DOC
            )),
            Error::ConnectionSecretRefusedBeforeItRan {
                place, refusals, ..
            } => Diagnostic::new(format!(
                "{place} was refused and did not run: its SQL file, read again just before it ran, names an internal connection secret"
            ))
            .with_causes(refusals.iter().cloned()),
            Error::ExtensionPinRefusedBeforeItRan {
                place, refusals, ..
            } => Diagnostic::new(format!(
                "{place} was refused and did not run: arc could not confirm that each extension its SQL file installs is the build its arcform.yaml pins"
            ))
            .with_causes(refusals.iter().cloned())
            .with_hint(format!(
                "A pin sits under the extensions: key of arcform.yaml. See {}",
                crate::engine::VETTED_EXTENSIONS_DOC
            )),
            Error::SqlNotRead {
                place,
                file,
                reason,
                ..
            } => Diagnostic::new(format!("{place} ({file}) was refused and did not run"))
                .with_cause(format!(
                    "arc could not read the tokens of its SQL from DuckDB: {reason}"
                ))
                .with_hint(format!(
                    "arc reads each SQL file's tokens from the DuckDB that runs it, to check what the file installs, and runs no file it could not read. See {}",
                    crate::engine::VETTED_EXTENSIONS_DOC
                )),
            Error::NoTokenizer { which, error } => {
                Diagnostic::new("DuckDB cannot tokenize SQL. No step was run.")
                    .with_cause(crate::engine::no_tokenizer_cause(which, error))
                    .with_hint(crate::engine::release_install_fix())
            }
            Error::ExtensionNotVetted { name } => Diagnostic::new(format!(
                "arc upgrade pins an extension on the vetted list, and {name} is not on it, so arcform.yaml was not changed"
            ))
            .with_hint(format!(
                "The vetted list is at {}",
                crate::engine::VETTED_EXTENSIONS_DOC
            )),
            Error::ExtensionUpgradeFailed { name, reason } => Diagnostic::new(format!(
                "arc could not pin {name}, so arcform.yaml was not changed"
            ))
            .with_cause(reason.clone()),
            Error::ExtensionChanged { changes } => Diagnostic::new(
                "an extension this Protocol installs changed during the run, so the run failed",
            )
            .with_causes(changes.iter().cloned())
            .with_hint(format!(
                "A step that runs FORCE INSTALL, UPDATE EXTENSIONS or a command can replace an installed extension, and steps after it may have loaded the file. See {}",
                crate::engine::VETTED_EXTENSIONS_DOC
            )),
            Error::EngineQuery { what, reason } => {
                Diagnostic::new(format!("DuckDB could not {what}")).with_cause(reason.clone())
            }
            Error::CommandNotParsed { refusals } => Diagnostic::new(format!(
                "arc's shell cannot parse {} in arcform.yaml, so nothing ran",
                if refusals.len() == 1 {
                    "a command line"
                } else {
                    "these command lines"
                }
            ))
            .with_causes(refusals.iter().cloned())
            .with_hint("Run `arc shell -c '<line>'` to test a line on the same shell."),
            Error::CommandNotAllowed { refusals } => Diagnostic::new(format!(
                "{} in arcform.yaml {} outside the allowed set, so nothing ran",
                if refusals.len() == 1 {
                    "a command line"
                } else {
                    "these command lines"
                },
                if refusals.len() == 1 {
                    "calls a program"
                } else {
                    "call programs"
                }
            ))
            .with_causes(refusals.iter().cloned())
            .with_hint(
                "Declare external programs in the step's `preconditions:` with a `tool:` entry \
                 (a `tool:` precondition lets the step skip when unchanged; pair with \
                 `- command: \"false\"`, `modified_after:` or `fresh:` if it must run every time), \
                 or move the work to a `sql:` or `op:` step. Hooks may call only shell builtins, \
                 `arc run` and the core file utilities.",
            ),
            Error::OutputMissing { path, why } => {
                Diagnostic::new(format!("declared output '{path}' cannot be recorded"))
                    .with_cause(why.clone())
            }
            Error::StepFailed { step, code, stderr } => {
                let mut diag = Diagnostic::new(format!("step '{step}' failed (exit code {code})"));
                let trimmed = stderr.trim();
                if !trimmed.is_empty() {
                    diag = diag.with_cause(trimmed);
                }
                if trimmed.contains("INSTALL icu") {
                    diag = diag.with_hint(
                        "Install DuckDB's `icu` extension (`INSTALL icu;`) before running this query.",
                    );
                }
                diag
            }
            Error::SourceAnswered { step, message, .. } => {
                Diagnostic::new(format!("step '{step}' failed (exit code 1)"))
                    .with_cause(message.trim())
            }
            Error::ChildRunFailed {
                step,
                code,
                message,
                child_run,
                retryable: _,
            } => {
                let mut diag = Diagnostic::new(format!("step '{step}' failed (exit code {code})"))
                    .with_cause(message.clone());
                if let Some(cr) = child_run {
                    diag = diag.with_hint(format!(
                        "Inspect the child run log at {}.",
                        cr.log_path
                    ));
                }
                diag
            }
            Error::CheckFailed { step, check } => {
                let noun = if check.rows_returned == 1 {
                    "row"
                } else {
                    "rows"
                };
                let mut diag = Diagnostic::new(format!(
                    "check '{step}' failed ({} {noun} returned)",
                    check.rows_returned
                ))
                .with_cause(format!("risk: {}", check.risk));
                if let Some(err) = &check.error {
                    diag = diag.with_cause(err.clone());
                }
                diag.with_hint("Run `arc runs show --checks` to inspect the flagged rows.")
            }
            Error::ChecksWarned { warned } => Diagnostic::new(format!(
                "{warned} {} warned, and --fail-on-warn makes a warning fail the run",
                if *warned == 1 { "check" } else { "checks" }
            ))
            .with_hint(
                "Run `arc runs show --checks` to inspect the warnings, or omit `--fail-on-warn` to allow warning checks.",
            ),
            Error::StepExecution { step, source } => {
                Diagnostic::new(format!("step '{step}' failed")).with_causes(std_error_chain(source))
            }
            Error::ProjectExists(path) => {
                Diagnostic::new(format!("project directory already exists: {}", path.display()))
                    .with_hint("Choose a different project name or remove the existing directory.")
            }
            Error::DependencyOrder {
                reader,
                asset,
                producer,
            } => Diagnostic::new("dependency order violation")
                .with_cause(format!(
                    "step '{reader}' reads asset '{asset}' but '{asset}' is produced by step '{producer}' which runs after it"
                ))
                .with_hint(format!(
                    "Move step '{producer}' before step '{reader}' in arcform.yaml."
                )),
            Error::Precondition {
                step,
                command,
                detail,
            } => Diagnostic::new(format!("precondition error for step '{step}'"))
                .with_cause(format!("command '{command}' failed to execute: {detail}")),
            Error::ToolPrecondition { step, tool, detail } => {
                Diagnostic::new(format!("precondition error for step '{step}'"))
                    .with_cause(format!("tool {tool} could not be identified: {detail}"))
            }
            Error::MissingParam { name } => {
                Diagnostic::new(format!("missing required parameter '{name}'"))
                    .with_cause("no default in arcform.yaml, and not set in dotenv or CLI")
                    .with_hint(format!(
                        "Pass `--param {name}=<value>` on the command line or add `{name}` to your dotenv file."
                    ))
            }
            Error::ConnectionUnavailable { connection, reason } => {
                Diagnostic::new(format!("connection '{connection}' cannot be attached"))
                    .with_cause(reason.clone())
            }
            Error::LocalAssetNotResolved { pack_id } => Diagnostic::new(format!(
                "local asset pack '{pack_id}' is not available in this run context"
            )),
            Error::MissingSecret { env_var } => Diagnostic::new(format!(
                "missing required secret environment variable '{env_var}'"
            ))
            .with_hint(
                "Set it in the environment or a declared dotenv file before running.",
            ),
            Error::MissingSecrets { missing } => Diagnostic::new(format!(
                "missing required {}",
                if missing.len() == 1 {
                    "secret"
                } else {
                    "secrets"
                }
            ))
            .with_causes(missing.iter().cloned())
            .with_hint(
                "Set in environment, .env, or pass via `arc run --secrets-file` / Brightfield Credentials (`arc secrets check` checks environment and declared dotenv files).",
            ),
            Error::InvalidSecretsInput(detail) => {
                Diagnostic::new("invalid secrets input").with_cause(detail.clone())
            }
            Error::LocalAssetRootMissing => Diagnostic::new("local assets: no store root")
                .with_hint(
                    "Set ARCFORM_ASSETS_DIR to a writable directory, or ensure a home directory exists.",
                ),
            Error::LocalAssetInvalidId { pack_id, reason } => {
                Diagnostic::new(format!("local assets: invalid pack id '{pack_id}'"))
                    .with_cause(reason.clone())
            }
            Error::LocalAssetUnknownPack { pack_id } => {
                Diagnostic::new(format!("local assets: unknown pack '{pack_id}'"))
                    .with_hint("Run `arc assets list` to see available packs.")
            }
            Error::LocalAssetUnknownRevision { pack_id, rev } => Diagnostic::new(format!(
                "local assets: pack '{pack_id}' has no revision '{rev}' in this arc catalogue"
            ))
            .with_hint("Upgrade arc or Brightfield to a release that includes this revision."),
            Error::LocalAssetNotInstalled { pack_id } => {
                Diagnostic::new(format!("local assets: pack '{pack_id}' is not installed"))
                    .with_hint(format!("Run `arc assets pull {pack_id}` first."))
            }
            Error::LocalAssetInsufficientSpace {
                pack_id,
                needed_bytes,
                available_bytes,
            } => Diagnostic::new(format!(
                "local assets: insufficient disk space for '{pack_id}'"
            ))
            .with_cause(format!(
                "needs {} ({needed_bytes} bytes), {} ({available_bytes} bytes) available",
                crate::terminal::format_bytes(*needed_bytes),
                crate::terminal::format_bytes(*available_bytes)
            )),
            Error::LocalAssetDownload { pack_id, detail } => {
                Diagnostic::new(format!("local assets: failed to download '{pack_id}'"))
                    .with_cause(detail.clone())
            }
            Error::LocalAssetDigestMismatch {
                pack_id,
                target,
                expected,
                actual,
            } => Diagnostic::new(format!(
                "local assets: SHA-256 mismatch for '{pack_id}' ({target})"
            ))
            .with_cause(format!("expected {expected}, got {actual}"))
            .with_hint(format!(
                "Run `arc assets pull --force {pack_id}` to re-download."
            )),
            Error::LocalAssetExtract { pack_id, detail } => {
                Diagnostic::new(format!("local assets: failed to extract '{pack_id}'"))
                    .with_cause(detail.clone())
            }
            Error::LocalAssetCorrupt { pack_id, detail } => {
                Diagnostic::new(format!("local assets: pack '{pack_id}' is missing or corrupted"))
                    .with_cause(detail.clone())
                    .with_hint(format!(
                        "Run `arc assets pull --force {pack_id}` to re-download."
                    ))
            }
            Error::LocalAssetDownloadRefused {
                pack_ids,
                is_are,
                pull,
            } => Diagnostic::new("local assets: this run may not download packs")
                .with_cause(format!("needs {pack_ids}, which {is_are} not installed"))
                .with_hint(format!(
                    "Run {pull} first, or run without --offline, --no-download-assets and ARCFORM_OFFLINE."
                )),
            Error::LocalAssetThresholdInvalid { var, value } => Diagnostic::new(format!(
                "local assets: {var} is '{value}', which is not a whole number of bytes"
            ))
            .with_hint(format!("Set {var} to a whole number of bytes or unset it.")),
            Error::LocalAssetDownloadDeclined { pack_id, pull } => Diagnostic::new(format!(
                "local assets: the download of pack '{pack_id}' was declined"
            ))
            .with_hint(format!(
                "Run `arc assets pull {pull}` or pass --download-assets to install it."
            )),
            Error::LocalAssetStoreIo { path, source } => Diagnostic::new(format!(
                "local assets: store I/O at {}",
                path.display()
            ))
            .with_causes(std_error_chain(source)),
            Error::RunLogUpload {
                key,
                snapshot_id,
                reason,
            } => Diagnostic::new(format!("could not upload the run log to `{key}`"))
                .with_cause(reason.clone())
                .with_cause(format!(
                    "the lake's snapshot {snapshot_id} or the manifest names that record"
                )),
            Error::StepTimeout { step } => Diagnostic::new(format!("step '{step}' timed out"))
                .with_hint(format!(
                    "Raise `timeout_sec` on step '{step}', or the top-level `timeout_sec` if the pipeline limit cut it short, in arcform.yaml."
                )),
            Error::PipelineTimeout { step, elapsed_sec } => Diagnostic::new(format!(
                "pipeline timeout after {elapsed_sec:.1}s — step '{step}' was running"
            ))
            .with_hint("Raise top-level `timeout_sec` in arcform.yaml."),
            Error::StateBackend(detail) => {
                Diagnostic::new("state backend error").with_cause(detail.clone())
            }
            Error::RegistryIndexFetch { url, detail } => {
                Diagnostic::new(format!("registry: failed to fetch index from {url}"))
                    .with_cause(detail.clone())
            }
            Error::RegistryIndexParse { detail } => {
                Diagnostic::new("registry: failed to parse index").with_cause(detail.clone())
            }
            Error::RegistryUnknownEntry { query } => {
                Diagnostic::new(format!("registry: unknown entry '{query}'"))
                    .with_hint("Run `arc registry list` to see available entries.")
            }
            Error::RegistryAmbiguousQuery { query } => {
                Diagnostic::new(format!("registry: malformed query '{query}'"))
                    .with_hint("Expected `<name>` or `<owner>/<name>`.")
            }
            Error::RegistryTransport { detail } => {
                Diagnostic::new("registry: transport error").with_cause(detail.clone())
            }
            Error::RegistryCacheIo { path, source } => {
                Diagnostic::new(format!("registry: cache I/O at {}", path.display()))
                    .with_causes(std_error_chain(source))
            }
            Error::RegistryCacheRootMissing => Diagnostic::new("registry: cache root unavailable")
                .with_hint("Set ARCFORM_REGISTRY_CACHE to a writable directory."),
            Error::RegistryUnimplemented { feature } => {
                Diagnostic::new(format!("registry: '{feature}' is not implemented in v1"))
            }
            Error::MeasureHistoryFile { var, path, reason } => Diagnostic::new(format!(
                "the measure history {} (from {var}) cannot be read",
                path.display()
            ))
            .with_cause(reason.clone()),
            Error::Io(err) => {
                let mut diag = Diagnostic::new(err.to_string());
                if let Some(src) = std::error::Error::source(err) {
                    diag = diag.with_causes(std_error_chain(src));
                }
                diag
            }
            Error::TestFile { .. }
            | Error::SqlReader(_)
            | Error::TestsFailed { .. }
            | Error::ProtocolCheckFailed(_)
            | Error::ProtocolCheckFault(_)
            | Error::ObjectCheckFailed(_)
            | Error::ObjectCheckFault(_)
            | Error::LakeCheckDrift(_)
            | Error::LakeCheckFault(_) => {
                let mut diag = Diagnostic::new(self.to_string());
                if let Some(src) = std::error::Error::source(self) {
                    diag = diag.with_causes(std_error_chain(src));
                }
                diag
            }
        }
    }
}

/// Collect `err` and its transitive [`std::error::Error::source`] messages in chain order.
fn std_error_chain(err: &dyn std::error::Error) -> Vec<String> {
    std::iter::successors(Some(err), |e| e.source())
        .map(|e| e.to_string())
        .collect()
}

pub type Result<T> = std::result::Result<T, Error>;

/// Each line on its own line, indented, for a message that lists several.
fn indented(lines: &[String]) -> String {
    lines
        .iter()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod format_tests {
    //! format each new registry variant; assert single-line default
    //! and that the message carries the `registry:` prefix so callers can
    //! distinguish registry surface errors from other arcform error families.
    //!
    //! These tests are deliberately narrow — they check Display output, not
    //! the runtime construction sites (those are exercised by the registry
    //! module's own unit tests).
    use super::*;
    use std::io;
    use std::path::PathBuf;

    fn assert_single_line_registry(err: &Error) {
        let s = err.to_string();
        assert!(!s.contains('\n'), "Display must be single-line: {:?}", s);
        assert!(
            s.starts_with("registry:"),
            "expected `registry:` prefix, got: {:?}",
            s
        );
    }

    #[test]
    fn registry_index_fetch() {
        let e = Error::RegistryIndexFetch {
            url: "https://example/index.yaml".into(),
            detail: "boom".into(),
        };
        assert_single_line_registry(&e);
    }

    #[test]
    fn registry_index_parse() {
        let e = Error::RegistryIndexParse {
            detail: "bad yaml".into(),
        };
        assert_single_line_registry(&e);
    }

    #[test]
    fn registry_unknown_entry() {
        let e = Error::RegistryUnknownEntry {
            query: "nope".into(),
        };
        assert_single_line_registry(&e);
        assert!(e.to_string().contains("nope"));
    }

    #[test]
    fn registry_ambiguous_query() {
        let e = Error::RegistryAmbiguousQuery {
            query: "//bad".into(),
        };
        assert_single_line_registry(&e);
    }

    #[test]
    fn registry_transport() {
        let e = Error::RegistryTransport {
            detail: "tarball walked outside <dest>".into(),
        };
        assert_single_line_registry(&e);
    }

    #[test]
    fn registry_cache_io() {
        let e = Error::RegistryCacheIo {
            path: PathBuf::from("/tmp/cache/index.yaml"),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
        };
        assert_single_line_registry(&e);
    }

    #[test]
    fn registry_cache_root_missing() {
        let e = Error::RegistryCacheRootMissing;
        assert_single_line_registry(&e);
        // The remediation hint must surface in the default Display.
        assert!(
            e.to_string().contains("ARCFORM_REGISTRY_CACHE"),
            "remediation env var must appear: {:?}",
            e.to_string()
        );
    }

    // The history variants follow the same discipline: single-line Display,
    // a `history:` family prefix, and the remediation in the message.
    #[test]
    fn history_root_missing_names_the_env_var() {
        let e = Error::HistoryRootMissing;
        let s = e.to_string();
        assert!(!s.contains('\n'), "Display must be single-line: {:?}", s);
        assert!(s.starts_with("history:"), "family prefix: {:?}", s);
        assert!(
            s.contains("ARCFORM_HISTORY_DIR"),
            "remediation env var must appear: {:?}",
            s
        );
    }

    #[test]
    fn db_name_not_a_file_name_names_the_name_and_both_remedies() {
        let s = Error::DbNameNotAFileName {
            name: "../shared".into(),
        }
        .to_string();
        assert!(!s.contains('\n'), "Display must be single-line: {:?}", s);
        assert!(s.starts_with("database:"), "family prefix: {:?}", s);
        assert!(s.contains("'../shared'"), "the name: {:?}", s);
        assert!(s.contains("db:"), "the db: remedy: {:?}", s);
    }

    #[test]
    fn db_folder_write_names_the_path_and_the_cause() {
        let s = Error::DbFolderWrite {
            path: PathBuf::from("/data/k/protocol-path"),
            source: std::io::Error::other("Is a directory"),
        }
        .to_string();
        assert!(!s.contains('\n'), "Display must be single-line: {:?}", s);
        assert!(s.starts_with("database:"), "family prefix: {:?}", s);
        assert!(s.contains("/data/k/protocol-path"), "the path: {:?}", s);
        assert!(s.contains("Is a directory"), "the cause: {:?}", s);
    }

    #[test]
    fn db_root_missing_names_the_env_var_and_the_db_line() {
        let s = Error::DbRootMissing.to_string();
        assert!(!s.contains('\n'), "Display must be single-line: {:?}", s);
        assert!(s.starts_with("database:"), "family prefix: {:?}", s);
        assert!(s.contains("ARCFORM_DB_DIR"), "remediation env var: {:?}", s);
        assert!(s.contains("db:"), "the other remedy, a db: line: {:?}", s);
    }

    #[test]
    fn history_entry_not_found_names_the_entry_and_the_listing() {
        let e = Error::HistoryEntryNotFound {
            id: "1700000000000-000-save".into(),
        };
        let s = e.to_string();
        assert!(!s.contains('\n'), "Display must be single-line: {:?}", s);
        assert!(s.starts_with("history:"), "family prefix: {:?}", s);
        assert!(s.contains("1700000000000-000-save"));
        assert!(s.contains("arc history list"));
    }

    #[test]
    fn history_way_names_the_word_and_why_on_one_line() {
        let e = Error::HistoryWay {
            way: "a\nb".into(),
            detail: "'\\n' is not an ASCII letter, a digit, `-` or `_`".into(),
        };
        let s = e.to_string();
        assert!(!s.contains('\n'), "Display must be single-line: {:?}", s);
        assert!(s.starts_with("history:"), "family prefix: {:?}", s);
        assert!(s.contains(r#""a\nb""#), "the word, escaped: {:?}", s);
        assert!(s.contains("is not an ASCII letter"), "why: {:?}", s);
    }

    #[test]
    fn registry_unimplemented() {
        let e = Error::RegistryUnimplemented {
            feature: "--latest rolling resolution".into(),
        };
        assert_single_line_registry(&e);
        assert!(e.to_string().contains("--latest rolling resolution"));
    }

    #[test]
    fn local_asset_errors_are_single_line_prefixed_and_name_remedies() {
        let root_missing = Error::LocalAssetRootMissing;
        let s = root_missing.to_string();
        assert!(!s.contains('\n'), "{s:?}");
        assert!(s.starts_with("local assets:"), "{s:?}");
        assert!(s.contains("ARCFORM_ASSETS_DIR"), "{s:?}");
        assert_eq!(root_missing.exit_code(), 1);

        let corrupt = Error::LocalAssetCorrupt {
            pack_id: "libpostal".into(),
            detail: "truncated".into(),
        };
        let cs = corrupt.to_string();
        assert!(!cs.contains('\n'), "{cs:?}");
        assert!(cs.starts_with("local assets:"), "{cs:?}");
        assert!(cs.contains("arc assets pull --force libpostal"), "{cs:?}");
        assert_eq!(corrupt.exit_code(), 1);

        let unknown = Error::LocalAssetUnknownPack {
            pack_id: "ghost".into(),
        };
        let us = unknown.to_string();
        assert!(!us.contains('\n'), "{us:?}");
        assert!(us.starts_with("local assets:"), "{us:?}");
        assert!(us.contains("arc assets list"), "{us:?}");

        let unknown_rev = Error::LocalAssetUnknownRevision {
            pack_id: "libpostal".into(),
            rev: "2099-01".into(),
        };
        let rs = unknown_rev.to_string();
        assert!(!rs.contains('\n'), "{rs:?}");
        assert!(rs.starts_with("local assets:"), "{rs:?}");
        assert!(rs.contains("upgrade"), "{rs:?}");

        let not_inst = Error::LocalAssetNotInstalled {
            pack_id: "libpostal".into(),
        };
        let ns = not_inst.to_string();
        assert!(!ns.contains('\n'), "{ns:?}");
        assert!(ns.starts_with("local assets:"), "{ns:?}");
        assert!(ns.contains("arc assets pull libpostal"), "{ns:?}");
    }
}

#[cfg(test)]
mod exit_code_tests {
    //! `cannot run` (1) and `found a problem` (2) must stay two different numbers, or
    //! a mutation test on whichever check raises one of these variants cannot tell "the
    //! gate did not fire" from "something unrelated stopped the run before it could."
    use super::*;

    #[test]
    fn manifest_and_config_problems_cannot_run() {
        for e in [
            Error::ManifestNotFound,
            Error::ManifestValidation("bad".into()),
            Error::SqlFileNotFound {
                step: "s".into(),
                path: PathBuf::from("missing.sql"),
            },
            Error::MissingParam { name: "p".into() },
            Error::ConnectionUnavailable {
                connection: "app_db".into(),
                reason: "credentials.password names PG_PASSWORD, which is unset".into(),
            },
            Error::EngineNotFound {
                engine: "duckdb".into(),
            },
            Error::EngineBinInvalid {
                var: "ARC_DUCKDB_BIN",
                path: PathBuf::from("/nope/duckdb"),
                reason: "no such file".into(),
            },
            Error::UserAgentInvalid {
                var: "ARC_USER_AGENT",
                reason: "it holds a line break".into(),
            },
            Error::UntestedEngine {
                found: "3.0.0".into(),
                range: crate::engine::SUPPORTED_ENGINE_RANGE,
                override_var: "ARC_ALLOW_UNTESTED_ENGINE",
            },
            Error::EngineTooOld {
                found: "1.5.6".into(),
                oldest: crate::engine::OLDEST_ENGINE,
                range: crate::engine::SUPPORTED_ENGINE_RANGE,
            },
            Error::StateBackend("locked".into()),
            Error::ExtensionPinRefused {
                refusals: vec!["mlpack".into()],
            },
            Error::ExtensionEnsureFailed {
                refusals: vec!["fts is missing offline".into()],
            },
            Error::BlockFailed {
                step: "gate".into(),
                reason: "block 'gate': only_if must answer yes or no in one row; it gave no row"
                    .into(),
            },
        ] {
            assert_eq!(e.exit_code(), 1, "expected 'cannot run' (1) for {e:?}");
        }
    }

    #[test]
    fn execution_failures_found_a_problem() {
        for e in [
            Error::CheckFailed {
                step: "c".into(),
                check: Box::new(crate::contract::CheckSection {
                    name: "c".into(),
                    risk: "a wrong table".into(),
                    severity: "error".into(),
                    success: false,
                    rows_returned: 3,
                    sample: Vec::new(),
                    sample_columns: Vec::new(),
                    error: None,
                    item: None,
                }),
            },
            Error::StepFailed {
                step: "s".into(),
                code: 1,
                stderr: "boom".into(),
            },
            Error::SourceAnswered {
                step: "s".into(),
                answer: Answer::Missing,
                message: "no such object".into(),
            },
            Error::ItemsFailed {
                block: "b".into(),
                failed: 1,
                total: 3,
                first: "APEX (fetch: boom)".into(),
            },
            Error::ChildRunFailed {
                step: "sub".into(),
                code: 2,
                message: "child protocol 'p' failed".into(),
                child_run: None,
                retryable: false,
            },
            Error::Precondition {
                step: "s".into(),
                command: "test -f x".into(),
                detail: "exit 1".into(),
            },
            Error::ToolPrecondition {
                step: "s".into(),
                tool: "duckdb".into(),
                detail: "not found".into(),
            },
            Error::StepTimeout { step: "s".into() },
            Error::PipelineTimeout {
                step: "s".into(),
                elapsed_sec: 3.0,
            },
            Error::ExtensionChanged {
                changes: vec!["mlpack".into()],
            },
            Error::ExtensionRefusedBeforeItRan {
                place: "step 's'".into(),
                step: Some("s".into()),
                refusals: vec!["anofox_forecast".into()],
            },
            Error::ConnectionSecretRefusedBeforeItRan {
                place: "hook on_success 'h'".into(),
                step: None,
                refusals: vec!["__arc_conn_down".into()],
            },
            Error::SqlNotRead {
                place: "step 's'".into(),
                step: Some("s".into()),
                file: "models/s.sql".into(),
                reason: "it printed nothing".into(),
            },
            Error::ExtensionPinRefusedBeforeItRan {
                place: "hook on_success 'h'".into(),
                step: None,
                refusals: vec!["mlpack".into()],
            },
            Error::CommandNotAllowed {
                refusals: vec![
                    "step 's', command: program 'curl' is not in the allowed set".into(),
                ],
            },
        ] {
            assert_eq!(e.exit_code(), 2, "expected 'found a problem' (2) for {e:?}");
        }
    }

    #[test]
    fn warnings_under_fail_on_warn_exit_2_as_a_failed_check_does() {
        let e = Error::ChecksWarned { warned: 1 };
        assert_eq!(e.exit_code(), 2);
        assert_eq!(
            e.to_string(),
            "1 check warned, and --fail-on-warn makes a warning fail the run"
        );
    }

    #[test]
    fn failed_tests_exit_1_and_say_how_many() {
        let e = Error::TestsFailed {
            failed: 2,
            total: 5,
        };
        assert_eq!(e.exit_code(), 1);
        assert_eq!(e.to_string(), "2 of 5 tests failed");
    }

    #[test]
    fn the_two_codes_are_actually_different() {
        // A test with no non-trivial assertion (`1 != 1`) would pass whichever integer
        // the two buckets happened to share — this pins that they are not the same.
        assert_ne!(
            Error::ManifestNotFound.exit_code(),
            Error::StepTimeout { step: "s".into() }.exit_code()
        );
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    use crate::terminal::{Style, write_diagnostic};
    use owo_colors::AnsiColors;

    fn render(err: &Error) -> String {
        let mut out = Vec::new();
        write_diagnostic(
            &mut out,
            Style::plain(),
            "error",
            AnsiColors::Red,
            &err.diagnostic(),
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn manifest_not_found_offers_init_hint() {
        let rendered = render(&Error::ManifestNotFound);
        assert!(
            rendered.starts_with("error: arcform.yaml not found"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\nhint: Run `arc init <name>`"),
            "{rendered}"
        );
    }

    #[test]
    fn step_failed_indents_multiline_stderr_as_cause() {
        let err = Error::StepFailed {
            step: "transform".into(),
            code: 1,
            stderr: "Binder Error: bad col\nLINE 2: SELECT nope;".into(),
        };
        let rendered = render(&err);
        assert_eq!(
            rendered,
            "error: step 'transform' failed (exit code 1)\n\
             \x20\x20cause: Binder Error: bad col\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20LINE 2: SELECT nope;\n"
        );
    }

    #[test]
    fn a_sources_refusal_reads_as_any_failed_step_does() {
        let said = "http_fetch: GET http://x/a.csv: http://x/a.csv: status code 404";
        let answered = Error::SourceAnswered {
            step: "fetch".into(),
            answer: Answer::Status {
                code: 404,
                retry_after: None,
            },
            message: said.into(),
        };
        let failed = Error::StepFailed {
            step: "fetch".into(),
            code: 1,
            stderr: said.into(),
        };
        assert_eq!(answered.to_string(), failed.to_string());
        assert_eq!(render(&answered), render(&failed));
    }

    #[test]
    fn missing_param_and_dependency_order_provide_cause_and_hint() {
        let missing = render(&Error::MissingParam {
            name: "release".into(),
        });
        assert!(
            missing.contains("error: missing required parameter 'release'"),
            "{missing}"
        );
        assert!(missing.contains("  cause: "), "{missing}");
        assert!(
            missing.contains("\nhint: Pass `--param release=<value>`"),
            "{missing}"
        );

        let dep = render(&Error::DependencyOrder {
            reader: "a".into(),
            asset: "t".into(),
            producer: "b".into(),
        });
        assert!(dep.contains("error: dependency order violation"), "{dep}");
        assert!(dep.contains("  cause: step 'a' reads asset 't'"), "{dep}");
        assert!(
            dep.contains("\nhint: Move step 'b' before step 'a'"),
            "{dep}"
        );
    }

    #[test]
    fn extension_refused_lists_each_refusal_as_a_cause_with_doc_hint() {
        let err = Error::ExtensionRefused {
            refusals: vec![
                "step 'a': INSTALL foo".into(),
                "step 'b': INSTALL bar".into(),
            ],
        };
        let rendered = render(&err);
        assert!(
            rendered.contains("  cause: step 'a': INSTALL foo\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  cause: step 'b': INSTALL bar\n"),
            "{rendered}"
        );
        assert!(rendered.contains("\nhint: "), "{rendered}");
    }

    #[test]
    fn local_asset_and_registry_errors_preserve_remedies_as_hints() {
        let pack = render(&Error::LocalAssetNotInstalled {
            pack_id: "addr".into(),
        });
        assert!(
            pack.contains("error: local assets: pack 'addr' is not installed"),
            "{pack}"
        );
        assert!(
            pack.contains("\nhint: Run `arc assets pull addr` first."),
            "{pack}"
        );

        let reg = render(&Error::RegistryUnknownEntry {
            query: "ghost".into(),
        });
        assert!(
            reg.contains("error: registry: unknown entry 'ghost'"),
            "{reg}"
        );
        assert!(reg.contains("\nhint: Run `arc registry list`"), "{reg}");
    }

    #[test]
    fn io_error_does_not_duplicate_itself_as_cause() {
        let rendered = render(&Error::Io(std::io::Error::other("plain message")));
        assert_eq!(rendered, "error: plain message\n");
    }

    #[test]
    fn file_read_diagnostic_includes_underlying_io_cause() {
        let err = Error::FileRead {
            path: std::path::PathBuf::from("models/missing.sql"),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied"),
        };
        let rendered = render(&err);
        assert!(
            rendered.contains("error: failed to read models/missing.sql\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  cause: permission denied\n"),
            "{rendered}"
        );
    }

    #[test]
    fn step_timeout_hint_names_step_and_pipeline_timeout_sec() {
        let rendered = render(&Error::StepTimeout {
            step: "slow".into(),
        });
        assert!(
            rendered.contains("error: step 'slow' timed out\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("`timeout_sec` on step 'slow'"),
            "{rendered}"
        );
        assert!(rendered.contains("top-level `timeout_sec`"), "{rendered}");
        assert!(
            !rendered.contains("defaults:"),
            "Manifest Defaults has no timeout_sec field: {rendered}"
        );
    }

    #[test]
    fn child_run_failed_diagnostic_includes_message_and_log_hint() {
        let cr = crate::contract::ChildRunInfo {
            protocol: "../child".into(),
            protocol_name: "child".into(),
            revision: None,
            source_hash: "a".repeat(64),
            run_id: "r1".into(),
            log_path: "build/.arcform/subflows/sub/work/build/.arcform/runs/r1.json".into(),
            outcome: "error".into(),
            checks: crate::contract::ChecksSummary {
                passed: 0,
                warned: 0,
                failed: 1,
                not_run: 0,
            },
            flagged_checks: Vec::new(),
            failed_step: Some("c".into()),
        };
        let err = Error::ChildRunFailed {
            step: "run_child".into(),
            code: 2,
            message: "child protocol 'child' failed at check 'c'".into(),
            child_run: Some(Box::new(cr)),
            retryable: false,
        };
        let rendered = render(&err);
        assert!(
            rendered.contains("error: step 'run_child' failed (exit code 2)\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  cause: child protocol 'child' failed at check 'c'\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "\nhint: Inspect the child run log at build/.arcform/subflows/sub/work/build/.arcform/runs/r1.json."
            ),
            "{rendered}"
        );
    }

    #[test]
    fn command_not_allowed_lists_causes_and_tool_hint() {
        let one = Error::CommandNotAllowed {
            refusals: vec![
                "step 'fetch', command: program 'curl' is not in the allowed set".into(),
            ],
        };
        let rendered_one = render(&one);
        assert!(
            rendered_one.contains("error: a command line in arcform.yaml calls a program outside the allowed set, so nothing ran\n"),
            "{rendered_one}"
        );
        assert!(
            rendered_one.contains(
                "  cause: step 'fetch', command: program 'curl' is not in the allowed set\n"
            ),
            "{rendered_one}"
        );
        assert!(rendered_one.contains("\nhint: "), "{rendered_one}");
        assert!(rendered_one.contains("tool:"), "{rendered_one}");
        assert!(
            rendered_one.contains("command: \"false\""),
            "hint should explain how to keep a tool-gated step always running: {rendered_one}"
        );
        assert!(
            one.to_string().starts_with(
                "a command line in arcform.yaml calls a program outside the allowed set"
            ),
            "{one}"
        );
        assert!(
            one.to_string().contains("command: \"false\""),
            "display text should note the always-run opt-out: {one}"
        );

        let many = Error::CommandNotAllowed {
            refusals: vec![
                "step 'fetch', command: program 'curl' is not in the allowed set".into(),
                "hook on_exit, command: program 'python3' is not in the allowed set".into(),
            ],
        };
        let rendered_many = render(&many);
        assert!(
            rendered_many.contains("error: these command lines in arcform.yaml call programs outside the allowed set, so nothing ran\n"),
            "{rendered_many}"
        );
        assert!(
            many.to_string().starts_with(
                "these command lines in arcform.yaml call programs outside the allowed set"
            ),
            "{many}"
        );
    }

    #[test]
    fn extension_ensure_failed_diagnostic_lists_each_refusal_as_a_cause() {
        let rendered = render(&Error::ExtensionEnsureFailed {
            refusals: vec!["fts is not installed locally and this run is offline".into()],
        });
        assert!(
            rendered.contains(
                "error: arc could not prepare each DuckDB extension this Protocol declares, so no step or hook was run\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("  cause: fts is not installed locally and this run is offline\n"),
            "{rendered}"
        );
    }

    #[test]
    fn report_errors_format_display_and_diagnostics() {
        let parse = Error::ReportParse {
            line: 7,
            detail: "unclosed '{{'".into(),
        };
        assert_eq!(
            parse.to_string(),
            "report parse error at line 7: unclosed '{{'"
        );
        let rendered_parse = render(&parse);
        assert!(
            rendered_parse.contains("error: report parse error at line 7\n"),
            "{rendered_parse}"
        );
        assert!(
            rendered_parse.contains("  cause: unclosed '{{'\n"),
            "{rendered_parse}"
        );

        let not_green = Error::ReportRunNotGreen {
            outcome: "error".into(),
            detail: ": step 'load' failed".into(),
        };
        assert_eq!(
            not_green.to_string(),
            "report: latest run did not succeed (outcome: error): step 'load' failed"
        );
        let rendered_not_green = render(&not_green);
        assert!(
            rendered_not_green
                .contains("error: report: latest run did not succeed (outcome: error)\n"),
            "{rendered_not_green}"
        );
        assert!(
            rendered_not_green.contains("  cause: step 'load' failed\n"),
            "{rendered_not_green}"
        );
        assert!(
            rendered_not_green.contains("\nhint: Run the Protocol cleanly (`arc run`)"),
            "{rendered_not_green}"
        );

        let not_green_bare = Error::ReportRunNotGreen {
            outcome: "partial".into(),
            detail: String::new(),
        };
        let rendered_bare = render(&not_green_bare);
        assert!(
            rendered_bare
                .contains("error: report: latest run did not succeed (outcome: partial)\n"),
            "{rendered_bare}"
        );
        assert!(!rendered_bare.contains("  cause:"), "{rendered_bare}");

        let stale = Error::ReportStale {
            file: "models/summary.sql".into(),
            detail: "modified after run".into(),
        };
        assert_eq!(
            stale.to_string(),
            "report: 'models/summary.sql' was modified after the latest run (modified after run)"
        );
        let rendered_stale = render(&stale);
        assert!(
            rendered_stale.contains(
                "error: report: 'models/summary.sql' was modified after the latest run\n"
            ),
            "{rendered_stale}"
        );
        assert!(
            rendered_stale.contains("  cause: modified after run\n"),
            "{rendered_stale}"
        );
        assert!(
            rendered_stale.contains("\nhint: Re-run the Protocol (`arc run`)"),
            "{rendered_stale}"
        );

        let single = Error::ReportResolve {
            errors: vec!["line 3: missing table 't'".into()],
        };
        assert_eq!(
            single.to_string(),
            "report: could not resolve binding:\n  line 3: missing table 't'"
        );
        let rendered_single = render(&single);
        assert!(
            rendered_single.contains("error: report: could not resolve binding\n"),
            "{rendered_single}"
        );
        assert!(
            rendered_single.contains("  cause: line 3: missing table 't'\n"),
            "{rendered_single}"
        );

        let plural = Error::ReportResolve {
            errors: vec![
                "line 3: missing table 't'".into(),
                "line 5: missing column 'c'".into(),
            ],
        };
        assert_eq!(
            plural.to_string(),
            "report: could not resolve bindings:\n  line 3: missing table 't'\n  line 5: missing column 'c'"
        );
        let rendered_plural = render(&plural);
        assert!(
            rendered_plural.contains("error: report: could not resolve bindings\n"),
            "{rendered_plural}"
        );
        assert!(
            rendered_plural.contains("  cause: line 5: missing column 'c'\n"),
            "{rendered_plural}"
        );
    }

    #[test]
    fn missing_secrets_and_invalid_secrets_input_display_and_diagnostics() {
        let single = Error::MissingSecrets {
            missing: vec!["API_KEY (needed by step 'fetch')".into()],
        };
        assert_eq!(single.exit_code(), 1);
        assert_eq!(
            single.to_string(),
            "missing required secret:\n  API_KEY (needed by step 'fetch')"
        );
        let rendered_single = render(&single);
        assert!(
            rendered_single.contains("error: missing required secret\n"),
            "{rendered_single}"
        );
        assert!(
            rendered_single.contains("  cause: API_KEY (needed by step 'fetch')\n"),
            "{rendered_single}"
        );
        assert!(
            rendered_single.contains("\nhint: Set in environment"),
            "{rendered_single}"
        );

        let plural = Error::MissingSecrets {
            missing: vec![
                "KEY_A (needed by step 'a')".into(),
                "KEY_B (needed by step 'b')".into(),
            ],
        };
        assert_eq!(plural.exit_code(), 1);
        assert_eq!(
            plural.to_string(),
            "missing required secrets:\n  KEY_A (needed by step 'a')\n  KEY_B (needed by step 'b')"
        );
        let rendered_plural = render(&plural);
        assert!(
            rendered_plural.contains("error: missing required secrets\n"),
            "{rendered_plural}"
        );
        assert!(
            rendered_plural.contains("  cause: KEY_B (needed by step 'b')\n"),
            "{rendered_plural}"
        );

        let invalid = Error::InvalidSecretsInput("mode 0644 refused".into());
        assert_eq!(invalid.exit_code(), 1);
        assert_eq!(
            invalid.to_string(),
            "invalid secrets input: mode 0644 refused"
        );
        let rendered_invalid = render(&invalid);
        assert!(
            rendered_invalid.contains("error: invalid secrets input\n"),
            "{rendered_invalid}"
        );
        assert!(
            rendered_invalid.contains("  cause: mode 0644 refused\n"),
            "{rendered_invalid}"
        );
    }
}
