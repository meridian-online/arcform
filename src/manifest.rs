use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::precondition::Precondition;
use crate::secrets::ServiceSecret;

/// The manifest filename `arc` looks for in a protocol directory.
///
/// Published so a tool that writes a spec addresses the same file the loader reads,
/// rather than hardcoding the string a second time.
pub const MANIFEST_FILENAME: &str = "arcform.yaml";

/// A declared pipeline parameter with an optional default value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Param {
    /// Default value. If None, the parameter is required (must be provided via CLI or dotenv).
    #[serde(default)]
    pub default: Option<String>,
    /// The value the selected target's `params:` gives it, set when a run selects a
    /// target (`Manifest::select_target`); never read from or written to `arcform.yaml` here.
    /// It ranks below `--param` and above the dotenv files and the default.
    #[serde(skip)]
    pub target_value: Option<String>,
}

/// Retry policy for a step — retry on failure with exponential backoff.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Maximum number of attempts (including the first). Must be >= 1.
    pub max_attempts: u32,

    /// Base backoff in seconds. Actual delay: backoff_sec * 2^(attempt-1).
    /// Defaults to 1.0.
    #[serde(default = "default_backoff")]
    pub backoff_sec: f64,

    /// The longest a single backoff may be, in seconds, after jitter. Unset: no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_backoff_sec: Option<f64>,

    /// How far each backoff may move at random either way, as a fraction of it between 0
    /// and 1: `0.2` waits between 80% and 120% of the computed backoff, so Protocols that
    /// failed on one source together do not retry it together. Defaults to 0, no jitter.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub jitter: f64,

    /// The failures worth another attempt. Empty (the default): every failure a step can
    /// retry, as before `on:` existed. Otherwise an attempt that fails is retried only when
    /// the failure matches one entry, and the step fails at once when it matches none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<RetryOn>,
}

fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

/// One entry of `retry.on`: an exit code, or a kind of failure by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RetryOn {
    /// The exit code a command step, or an operator's process, ended with.
    ExitCode(i32),
    /// A kind of failure by name.
    Class(RetryClass),
}

/// The kinds of failure `retry.on` names. `timeout` is a step that ran out of time, and
/// `http` is also a fetch its source refused; those and the others are otherwise DuckDB's error type, the first `<Type> Error:` header on a line of the
/// failure's message, at the line's start or after the `<context>: ` prefixes an operator
/// adds (see `duckdb_error_is`). A SQL step's failure always carries one, and an
/// operator's carries one when DuckDB raised the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryClass {
    Timeout,
    Io,
    Http,
    Network,
    Connection,
    Transaction,
    OutOfMemory,
    Interrupt,
}

impl RetryClass {
    /// The error type DuckDB prints for this class, as in `<type> Error: ...`; `None` for
    /// `timeout`, which arc decides itself.
    pub(crate) fn duckdb_error_type(self) -> Option<&'static str> {
        match self {
            RetryClass::Timeout => None,
            RetryClass::Io => Some("IO"),
            RetryClass::Http => Some("HTTP"),
            RetryClass::Network => Some("Network"),
            RetryClass::Connection => Some("Connection"),
            RetryClass::Transaction => Some("TransactionContext"),
            RetryClass::OutOfMemory => Some("Out of Memory"),
            RetryClass::Interrupt => Some("INTERRUPT"),
        }
    }
}

/// Whether DuckDB's message `message` names `error_type` as its error type. On each line,
/// the first DuckDB error header (`<Type> Error:`) decides: one at the line's start, or
/// after the `<context>: ` prefixes an operator puts before DuckDB's message
/// (`ducklake_write: attach the catalog: IO Error: ...`). A header after a quote, or after
/// another header, is part of that error's text (`Binder Error: column "IO Error:"`).
pub(crate) fn duckdb_error_is(message: &str, error_type: &str) -> bool {
    message
        .lines()
        .any(|line| first_duckdb_error_type(line.trim_start()) == Some(error_type))
}

/// The type of the first DuckDB error header on `line`, as [`duckdb_error_is`] reads it.
fn first_duckdb_error_type(line: &str) -> Option<&str> {
    let mut rest = line;
    loop {
        if let Some((head, _)) = rest.split_once(" Error:")
            && !head.is_empty()
            && head.chars().all(|c| c.is_ascii_alphabetic() || c == ' ')
        {
            return Some(head);
        }
        // `Error: IO Error: ...` and `<context>: ...`: look past the prefix, never past an
        // opening quote, where a header would be text inside the message. An apostrophe
        // inside a word (`the catalogue's snapshots`) is not a quote.
        let (prefix, after) = rest.split_once(": ")?;
        if prefix.contains('"') || prefix.starts_with('\'') || prefix.contains(" '") {
            return None;
        }
        rest = after;
    }
}

impl RetryPolicy {
    /// Whether a failed attempt is worth another under this policy: `exit_code` is the
    /// failure's exit code and `message` its text, or `None` and `""` for a timeout.
    pub(crate) fn retries(&self, exit_code: Option<i32>, message: &str) -> bool {
        if self.on.is_empty() {
            return true;
        }
        self.on.iter().any(|entry| match (entry, exit_code) {
            (RetryOn::ExitCode(code), Some(failed)) => *code == failed,
            (RetryOn::ExitCode(_), None) => false,
            (RetryOn::Class(RetryClass::Timeout), code) => code.is_none(),
            (RetryOn::Class(_), None) => false,
            (RetryOn::Class(class), Some(_)) => class
                .duckdb_error_type()
                .is_some_and(|error_type| duckdb_error_is(message, error_type)),
        })
    }

    /// Whether a fetch its source refused is worth another attempt: `on:` is empty, or
    /// holds `http` or the exit code 1 such a failure has.
    pub(crate) fn retries_answer(&self) -> bool {
        self.on.is_empty()
            || self.on.contains(&RetryOn::Class(RetryClass::Http))
            || self.on.contains(&RetryOn::ExitCode(1))
    }
}

fn default_backoff() -> f64 {
    1.0
}

/// Manifest-level defaults inheritable by steps.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Defaults {
    /// Default retry policy applied to steps that don't declare their own.
    #[serde(default)]
    pub retry: Option<RetryPolicy>,
}

/// The top-level ArcForm project manifest (arcform.yaml).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// Project name.
    pub name: String,

    /// Target SQL engine CLI identifier (default: "duckdb").
    #[serde(default = "default_engine")]
    pub engine: String,

    /// Semver version constraint for the engine CLI (e.g. ">=1.5").
    /// Optional — omitting skips version check. Uses Cargo-style syntax.
    #[serde(default)]
    pub engine_version: Option<String>,

    /// The build of each community extension the Protocol's SQL installs: extension name,
    /// then the DuckDB version as DuckDB prints it (`v1.5.5`), then the platform as
    /// `PRAGMA platform` prints it (`linux_amd64`), then the SHA-256 of the installed file
    /// as 64 lower-case hex digits. `arc run` installs each one the SQL installs and has a
    /// pin for, before any step or hook runs, and refuses a run on which the file differs.
    /// `arc run` never writes this key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>,

    /// Pinned local asset pack revisions required by operator steps: pack ID to
    /// revision identifier and canonical `pack_sha256` (64 lower-case hex digits).
    /// Required for `pinned`-policy packs; optional for `rolling`-policy packs. Left
    /// out of a manifest serialised from this struct when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub packs: BTreeMap<String, PackPin>,

    /// Path to the database file, relative to the manifest directory. When unset the
    /// database is `<name>.duckdb` in arc's data folder, `$ARCFORM_DB_DIR` or
    /// `~/.arcform/db`, under a key made from the Protocol directory's canonical path,
    /// so the directory carries no database. An unset value is left out of a
    /// manifest arc writes: `arc create-protocol` writes this key only when `--db`
    /// names a path, and `arc init` and `arc init --from-descriptor` write none. A
    /// manifest carrying `db: null` still loads with it unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<String>,

    /// Named service credential declarations for DuckDB `CREATE TEMP SECRET` prelude
    /// generation (`arcform::spec::build_secret_prelude`). Holds only logical
    /// environment-variable names and non-secret metadata, never secret values. Insertion
    /// order is preserved for deterministic prelude generation.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub secrets: IndexMap<String, ServiceSecret>,

    /// Named runtime parameters with optional defaults.
    /// Insertion order is preserved for deterministic merge semantics.
    #[serde(default)]
    pub params: IndexMap<String, Param>,

    /// Named input files or directories supplied to the Protocol from outside, keyed by
    /// slot name (`[a-z][a-z0-9_]*`). Left out of a manifest serialised from this struct
    /// when empty.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inputs: IndexMap<String, InputSpec>,

    /// Paths to dotenv files, loaded in declared order (later overrides earlier).
    /// Missing files are silently skipped.
    #[serde(default)]
    pub dotenv: Vec<String>,

    /// Pipeline-level timeout in seconds. If total execution exceeds this,
    /// the pipeline halts with a PipelineTimeout error.
    #[serde(default)]
    pub timeout_sec: Option<f64>,

    /// Manifest-level defaults inheritable by steps.
    #[serde(default)]
    pub defaults: Option<Defaults>,

    /// Lifecycle hooks (on_init, on_success, on_failure, on_exit).
    #[serde(default)]
    pub hooks: Hooks,

    /// The Protocol's `steps:`, in the order written. An entry may be a block holding
    /// steps of its own, so the field is private to this module: a reader says which
    /// steps it means with [`Manifest::leaves`], [`Manifest::in_run_order`] or
    /// [`Manifest::top_level_steps`].
    #[serde(default)]
    steps: Vec<Step>,

    /// Optional asset overrides. Keys are asset names; values specify
    /// which step produces the asset and its dependencies.
    #[serde(default)]
    pub assets: std::collections::HashMap<String, AssetOverride>,

    /// The finished files and folders a run leaves for publishing, as paths relative to
    /// the manifest directory. Load refuses an absolute path, a `..` or `.` component, a
    /// duplicate and a path inside `build/.arcform/`. After the last step of a run that
    /// would otherwise succeed, `arc run` fails the run when one is missing, and records
    /// each one's files with their sizes and SHA-256 in the run log, which is what the
    /// runner image uploads. Left out of a manifest serialised from this struct when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,

    /// How far back `measure_history` reads: the last `runs: N` runs (default 30) or the
    /// runs `since: <duration>` ago (`90d`, `12h`). Exactly one of the two.
    #[serde(default, skip_serializing_if = "MeasureHistory::is_default")]
    pub measure_history: MeasureHistory,

    /// Whether a failing check records a sample of the rows it returned (default true).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub check_samples: bool,

    /// A webhook arc posts to when a run ends: the environment variables holding its URL
    /// and its signing secret, and which outcomes it is sent for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<Notify>,

    /// Named environments a run can be pointed at with `arc run --target <name>` (or
    /// `ARC_TARGET`), such as `dev`, `staging` and `prod`: each names its own dotenv files,
    /// parameter values, database and whether publishing is required. A run given no
    /// target runs on the top-level settings, as a manifest without `targets:` does. Left
    /// out of a manifest serialised from this struct when empty.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub targets: IndexMap<String, TargetConfig>,

    /// Path to the Protocol's bound Markdown report, relative to the manifest directory.
    /// When unset, [`crate::spec::report_path`] looks for `report.md` in that directory.
    /// Left out of a manifest serialised from this struct when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,

    /// The target `Manifest::select_target` applied, if any. Never read from or written
    /// to `arcform.yaml`.
    #[serde(skip)]
    pub selected_target: Option<String>,

    /// Named connections to databases other than the Protocol's own, by name, in
    /// declaration order. A step names one with `connection:`; a SQL step can also read an
    /// attached connection as `<name>.<table>`. A connection holds no secret, only the
    /// names of the environment variables that do. Left out of a manifest serialised from
    /// this struct when empty.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub connections: IndexMap<String, crate::connection::Connection>,
}

/// One entry of `targets:`: dotenv files, values for declared parameters, a database
/// path and a publish mode. It holds no secret: a secret stays in a variable a
/// `credential:` or `notify:` names, or in a dotenv file the target lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    /// Dotenv files for runs on this target, in place of the top-level `dotenv:` list.
    /// Unset: the top-level list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dotenv: Option<Vec<String>>,
    /// Values for declared parameters. Each ranks below `--param` and above the dotenv
    /// files and the parameter's default, so the value that picks, say, a publish
    /// destination is read in the manifest and reviewed with it.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub params: IndexMap<String, String>,
    /// The working database for runs on this target, relative to the manifest directory.
    /// Unset: the top-level `db:` when there is one, else `<name>.<target>.duckdb` in arc's
    /// data folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<String>,
    /// `required` makes every run on this target publish live, as `arc run --publish`
    /// does; `optional` (the default) leaves it to the flag.
    #[serde(default, skip_serializing_if = "PublishMode::is_optional")]
    pub publish: PublishMode,
}

/// Whether a target's runs must publish live.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PublishMode {
    /// As the run's `--publish` says.
    #[default]
    Optional,
    /// Always, as under `--publish`.
    Required,
}

impl PublishMode {
    fn is_optional(&self) -> bool {
        *self == PublishMode::Optional
    }
}

/// The variable `arc run` reads a target's name from when `--target` is not given, and
/// that every step and hook of a run on a target reads it from.
pub(crate) const TARGET_ENV: &str = "ARC_TARGET";

/// The target a command was given: `flag`, else `ARC_TARGET` when set and not empty, else
/// none. `arc run` and every reader of a Protocol's database or run logs choose one so.
pub(crate) fn chosen_target(flag: Option<String>) -> Option<String> {
    flag.or_else(|| std::env::var(TARGET_ENV).ok().filter(|v| !v.is_empty()))
}

/// Whether `name` can name a target: a lower-case letter, then lower-case letters,
/// digits, `-` and `_`. It becomes part of a database's file name, so nothing else.
fn is_target_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `path` with every symbolic link in the part of it that exists resolved, and the rest
/// appended with `.` dropped and `..` applied, so two spellings of one file, one of them
/// through a link, compare equal before the file exists.
fn canonical_beyond_existing(path: &Path) -> PathBuf {
    for existing in path.ancestors() {
        let Ok(mut out) = existing.canonicalize() else {
            continue;
        };
        let Ok(rest) = path.strip_prefix(existing) else {
            continue;
        };
        for part in rest.components() {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        return out;
    }
    path.to_path_buf()
}

/// `notify:`: where and when `arc run` posts its end-of-run webhook. `webhook` and `secret`
/// name environment variables (read from the process or the manifest's dotenv files), never
/// the values themselves, since the URL is a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notify {
    /// The variable holding the webhook's URL.
    pub webhook: String,
    /// The variable holding the Standard Webhooks signing secret; unsigned when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// The run statuses the webhook is sent for; `[warn, fail]` by default.
    #[serde(default = "default_notify_on")]
    pub on: Vec<NotifyOn>,
}

/// A run's status as `notify.on` and `ARC_CHECKS_STATUS` name it: `pass` for a run that
/// succeeded with no warnings, `warn` for one that succeeded with a warning, `fail` for one
/// that did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyOn {
    Pass,
    Warn,
    Fail,
}

fn default_notify_on() -> Vec<NotifyOn> {
    vec![NotifyOn::Warn, NotifyOn::Fail]
}

/// Whether `name` can be an environment variable's name: a letter or `_`, then letters,
/// digits and `_`.
fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl Notify {
    /// Refuse a `webhook` or `secret` that is not a variable's name. The refusal never
    /// repeats the value, which may be the URL or secret itself written inline.
    fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("webhook", Some(&self.webhook)),
            ("secret", self.secret.as_ref()),
        ] {
            let Some(value) = value else { continue };
            if !is_env_var_name(value) {
                return Err(Error::ManifestValidation(format!(
                    "notify.{field} must name the environment variable that holds it, such as \
                     ARC_NOTIFY_{}, not the value itself: the value is a credential and stays \
                     out of arcform.yaml",
                    if field == "webhook" { "URL" } else { "SECRET" }
                )));
            }
        }
        if self.on.is_empty() {
            return Err(Error::ManifestValidation(
                "notify.on is empty: list pass, warn or fail, or leave it out for [warn, fail]"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// What `measure_history` reads: how far back (`window`), and which parameters do not keep
/// runs apart (`ignore_params`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MeasureHistory {
    /// The runs to read: the newest N, or those within a span of now.
    pub window: HistoryWindow,
    /// Declared parameters whose values an earlier run need not share with this one to be
    /// read, such as an `as_of` that takes a new value on every run. Every other parameter
    /// still has to match.
    pub ignore_params: Vec<String>,
}

/// The window `measure_history` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryWindow {
    /// The most recent N runs; N is at least 1.
    Runs(u32),
    /// The runs within this long of now.
    Since(std::time::Duration),
}

impl MeasureHistory {
    fn is_default(&self) -> bool {
        *self == MeasureHistory::default()
    }
}

impl Default for HistoryWindow {
    fn default() -> Self {
        HistoryWindow::Runs(30)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MeasureHistoryRaw {
    runs: Option<u32>,
    since: Option<String>,
    #[serde(default)]
    ignore_params: Vec<String>,
}

fn invalid<E: serde::de::Error>(message: impl std::fmt::Display) -> E {
    E::custom(message)
}

impl<'de> Deserialize<'de> for MeasureHistory {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = MeasureHistoryRaw::deserialize(d)?;
        let window = match (raw.runs, raw.since) {
            (Some(0), _) => {
                return Err(invalid::<D::Error>(
                    "measure_history.runs must be at least 1: say how many runs to read",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(invalid::<D::Error>(
                    "measure_history takes runs: or since:, not both",
                ));
            }
            (Some(n), None) => HistoryWindow::Runs(n),
            (None, Some(since)) => match humantime::parse_duration(&since) {
                Ok(d) if d.is_zero() => {
                    return Err(invalid::<D::Error>(
                        "measure_history.since must be longer than zero: write one such as 90d or 12h",
                    ));
                }
                Ok(d) => HistoryWindow::Since(d),
                Err(e) => {
                    return Err(invalid::<D::Error>(format!(
                        "measure_history.since '{since}' is not a duration ({e}): write one such as 90d or 12h"
                    )));
                }
            },
            // `ignore_params:` alone keeps the default window.
            (None, None) if !raw.ignore_params.is_empty() => HistoryWindow::default(),
            (None, None) => {
                return Err(invalid::<D::Error>(
                    "measure_history needs runs:, since: or ignore_params:",
                ));
            }
        };
        Ok(MeasureHistory {
            window,
            ignore_params: raw.ignore_params,
        })
    }
}

impl Serialize for MeasureHistory {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        match &self.window {
            HistoryWindow::Runs(n) => map.serialize_entry("runs", n)?,
            HistoryWindow::Since(d) => {
                // Whole days or hours as a manifest author writes them (`90d`, `12h`);
                // anything finer in humantime's own words, which read back the same.
                let secs = d.as_secs();
                let text = if d.subsec_nanos() == 0 && secs > 0 && secs % 86_400 == 0 {
                    format!("{}d", secs / 86_400)
                } else if d.subsec_nanos() == 0 && secs > 0 && secs % 3_600 == 0 {
                    format!("{}h", secs / 3_600)
                } else {
                    humantime::format_duration(*d).to_string()
                };
                map.serialize_entry("since", &text)?
            }
        }
        if !self.ignore_params.is_empty() {
            map.serialize_entry("ignore_params", &self.ignore_params)?;
        }
        map.end()
    }
}

/// How seriously a failing check is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// A failure fails the run and stops publishing.
    Error,
    /// A failure is recorded and reported; the run carries on.
    Warn,
}

impl Severity {
    /// The word the manifest, the record and the output use for it.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warn => "warn",
        }
    }
}

fn default_engine() -> String {
    "duckdb".to_string()
}

/// Deserialises a sequence field that may be written as YAML null (for example `depends_on:`
/// with no value) as an empty list.
fn null_as_empty<'de, D>(d: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(d)?.unwrap_or_default())
}

/// Deserialises a step's `tags:` as [`null_as_empty`] does, keeping each tag once, in
/// the order first given.
fn distinct_tags<'de, D>(d: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut seen = std::collections::HashSet::new();
    Ok(null_as_empty(d)?
        .into_iter()
        .filter(|tag| seen.insert(tag.clone()))
        .collect())
}

/// The five analytical stages a step's `stage:` names by default, in their order.
pub(crate) const CANONICAL_STAGES: [&str; 5] = ["acquire", "shape", "join", "model", "publish"];

/// Why `value` cannot be a step's `stage:`, `group:` or one of its `tags:`, or `None`
/// when it can: it is one line of text, not blank, holding no line break (which YAML
/// also reads in `\u{85}`, `\u{2028}` and `\u{2029}`) and no other control character.
/// The manifest's validation and the record path both ask here, so the two refuse
/// the same values.
pub(crate) fn step_label_fault(value: &str) -> Option<&'static str> {
    if value.trim().is_empty() {
        Some("is empty")
    } else if value
        .chars()
        .any(|c| matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'))
    {
        Some("spans lines")
    } else if value.chars().any(char::is_control) {
        Some("contains a control character")
    } else {
        None
    }
}

/// Refuse a step or hook whose `stage:`, `group:` or one of whose `tags:` is not one
/// line (see [`step_label_fault`]), naming it by `context` (`step 'load'`,
/// `hooks.on_init`).
fn check_step_labels(context: &str, step: &Step) -> Result<()> {
    let labels = step
        .stage
        .iter()
        .map(|stage| ("stage:", stage))
        .chain(step.group.iter().map(|group| ("group:", group)))
        .chain(step.tags.iter().map(|tag| ("a tag in tags:", tag)));
    for (field, value) in labels {
        if let Some(fault) = step_label_fault(value) {
            return Err(Error::ManifestValidation(format!(
                "{context}: {field} {value:?} {fault}; it must be one non-empty line"
            )));
        }
    }
    Ok(())
}

/// The checks on an entry's name, alike for a block, a step outside one and a step inside:
/// it is not empty, holds no `:`, and is no other entry's, and the entry's `stage:`,
/// `group:` and `tags:` are each one line. `position` names an entry with no name to quote.
fn check_step_name<'a>(
    position: &str,
    step: &'a Step,
    seen_names: &mut std::collections::HashSet<&'a String>,
) -> Result<()> {
    if step.name.trim().is_empty() {
        return Err(Error::ManifestValidation(format!(
            "{position} has an empty name"
        )));
    }
    if step.name.contains(':') {
        return Err(Error::ManifestValidation(format!(
            "step '{}': a step name cannot contain ':', which names a table or file in a check; rename the step",
            step.name
        )));
    }
    if !seen_names.insert(&step.name) {
        return Err(Error::ManifestValidation(format!(
            "duplicate step name: '{}'",
            step.name
        )));
    }
    check_step_labels(&format!("step '{}'", step.name), step)
}

impl Step {
    /// The step's stage as a reader groups it, and whether its author wrote it: the
    /// `stage:` it carries, one of the five stages lower-cased and any other trimmed,
    /// else for an `op:` step its operator's default stage, else none.
    pub(crate) fn resolved_stage(&self) -> (Option<String>, bool) {
        if let Some(stage) = &self.stage {
            let stage = stage.trim();
            let canonical = CANONICAL_STAGES
                .iter()
                .find(|canonical| canonical.eq_ignore_ascii_case(stage));
            return (
                Some(canonical.map_or_else(|| stage.to_string(), |c| (*c).to_string())),
                true,
            );
        }
        let default = self
            .op
            .as_deref()
            .and_then(crate::operator::default_stage)
            .map(str::to_string);
        (default, false)
    }
}

/// A single step in the pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    /// Unique name for this step.
    pub name: String,

    /// Relative path to a SQL file. Mutually exclusive with `command`.
    #[serde(default)]
    pub sql: Option<String>,

    /// What the step does and why, in one line of its author's or its agent's
    /// words, for whoever reads the Protocol next. It is read and written and
    /// never run: a step runs the same with or without one. `arc operation
    /// record --description` and `arc mcp`'s `operation_record` write it, and
    /// refuse one that is empty or spans lines. Left out of a manifest
    /// serialised from this struct when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// The analytical stage the step belongs to, for a reader that groups steps
    /// by stage. The five stages are `acquire`, `shape`, `join`, `model` and
    /// `publish`, read case-insensitively; any other one-line name is kept as
    /// written, so a Protocol of an unusual shape names its own. Unset, an `op:`
    /// step takes its operator's stage (see
    /// [`default_stage_for_operator`](crate::spec::default_stage_for_operator))
    /// and any other step has none. Read and written, never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,

    /// A name bundling related steps inside a stage, such as `sec_entities` or
    /// `ingest/countries`, for a reader that folds them together. One line.
    /// Read and written, never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,

    /// Short labels on the step, such as `plumbing`, each one line. A tag given
    /// twice is read once, in the order first given. Read and written, never run.
    #[serde(
        default,
        deserialize_with = "distinct_tags",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub tags: Vec<String>,

    /// Raw shell command string. Mutually exclusive with `sql`/`op`.
    #[serde(default)]
    pub command: Option<String>,

    /// First-class operator reference: `op: <name>@<semver>`. Mutually exclusive with
    /// `sql`/`command`. Configured via the typed `with:` block; resolved from the
    /// operator catalog. `command:` is the flagged escape hatch — prefer `op:`.
    #[serde(default)]
    pub op: Option<String>,

    /// Typed config for an `op:` step, validated against the operator's schema at load.
    #[serde(default)]
    pub with: Option<serde_yaml::Value>,

    /// Assets this step produces (primarily for command steps).
    /// SQL steps auto-discover their outputs via sqlparser-rs.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub produces: Vec<String>,

    /// Assets this step depends on (primarily for command steps).
    /// SQL steps auto-discover their inputs via sqlparser-rs.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub depends_on: Vec<String>,

    /// Typed preconditions for freshness checks.
    /// If all preconditions pass, the step is considered fresh and may be skipped.
    /// Empty = no preconditions (command steps always re-run, SQL steps use hash).
    #[serde(default)]
    pub preconditions: Vec<Precondition>,

    /// Output capture name. When set on a command step, stdout is piped and captured,
    /// then injected as ARC_PARAM_{OUTPUT_UPPERCASED} for downstream steps.
    /// Mutually exclusive with SQL steps (validated at manifest load).
    #[serde(default)]
    pub output: Option<String>,

    /// Retry policy for this step. Overrides manifest defaults.retry wholesale.
    #[serde(default)]
    pub retry: Option<RetryPolicy>,

    /// Step-level timeout in seconds. Clamped to remaining pipeline time.
    #[serde(default)]
    pub timeout_sec: Option<f64>,

    /// Relative path to a SQL file that selects the rows that break a rule. A check
    /// passes when it returns none. Needs `risk:`. Mutually exclusive with the other
    /// step arms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,

    /// Relative path to a SQL file that selects one row of numbers to record each run.
    /// Mutually exclusive with the other step arms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure: Option<String>,

    /// What goes wrong for the explorer if a check fails, in one line. Required on a
    /// check, refused elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<String>,

    /// `error` (the default) or `warn`. Only a check takes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<Severity>,

    /// The connection a `sql:`, `check:` or `measure:` step runs its query on, in that
    /// connection's own SQL, by the name it has under `connections:`. Unset: the step
    /// runs on the Protocol's own DuckDB database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,

    /// DuckDB extensions declared for this SQL step or SQL hook (plain lowercase names, e.g.
    /// `fts`, `webbed`, `textplot`). Valid only on SQL steps (`sql:`, `check:`, `measure:`)
    /// and SQL hooks; refused on `command:` and `op:` steps. Omitted when serialised if empty.
    ///
    /// Manifest loading validates shape, identifier syntax (`[a-z][a-z0-9_]*`), and per-step
    /// uniqueness offline without querying DuckDB or the vetted extension list; callers that
    /// install or load declared extensions must check each name against
    /// [`crate::spec::vetted_extensions`] and their DuckDB engine catalog.
    #[serde(
        default,
        deserialize_with = "null_as_empty",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub extensions: Vec<String>,

    /// Secrets declared for this step: top-level `secrets:` keys for `sql:`/`check:`/`measure:`
    /// steps, or logical environment-variable names for `command:`, `uv@1`, `bun@1` and `uvr@1` steps.
    /// Refused on other `op:` steps (which declare secrets in `with:`). Validated at load and
    /// discovered by `arcform::spec::required_secrets`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_empty"
    )]
    pub secrets: Vec<String>,

    /// The steps a block holds, run in the order written. An entry of `steps:` that has
    /// this is a block: it runs nothing itself, and takes at least one of `for_each`,
    /// `only_if` and `retry`. `None` for an ordinary step, so `steps: []` is told from no
    /// `steps:` and refused. Left out of a manifest serialised from this struct when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<Step>>,

    /// On a block: the list whose items its steps run for, one after another. Refused on
    /// an ordinary step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub for_each: Option<crate::block::ForEach>,

    /// On a block: one read-only query that answers yes or no, asked when the run reaches
    /// the block. The block's steps run only on a yes. Refused on an ordinary step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only_if: Option<String>,

    /// What the step waits for: a file, an address, a query or a time. A step with `wait`
    /// runs nothing else. Mutually exclusive with the other step arms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<crate::block::Wait>,
}

/// Lifecycle hooks for pipeline setup, teardown, and notification.
///
/// Each hook is an optional Step. Execution order:
/// on_init → steps[0..n] → (on_success | on_failure) → on_exit
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Hooks {
    /// Runs before any pipeline step. Fatal on failure.
    #[serde(default)]
    pub on_init: Option<Step>,

    /// Runs after all steps succeed.
    #[serde(default)]
    pub on_success: Option<Step>,

    /// Runs when a step fails. Receives ARC_FAILED_STEP, ARC_EXIT_CODE.
    #[serde(default)]
    pub on_failure: Option<Step>,

    /// Always runs if on_init was attempted. Receives ARC_PIPELINE_STATUS.
    #[serde(default)]
    pub on_exit: Option<Step>,
}

/// An asset override entry in the top-level `assets:` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetOverride {
    /// Name of the step that produces this asset.
    pub produced_by: String,

    /// Asset names this asset depends on.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub depends_on: Vec<String>,
}

/// A pinned local asset pack revision in the top-level `packs:` map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackPin {
    /// Revision identifier (for example `"2026-01"`).
    pub rev: String,

    /// Expected canonical `pack_sha256` digest as 64 lower-case hex digits.
    pub sha256: String,
}

/// What kind of filesystem entry a declared `inputs:` slot expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputKind {
    #[default]
    File,
    Directory,
}

/// One declared input slot in top-level `inputs:` of `arcform.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputSpec {
    /// Path relative to the Protocol directory where the input is expected or staged.
    pub path: String,
    /// Whether a run fails if no input is supplied and nothing exists at `path` (default true).
    #[serde(default = "default_true")]
    pub required: bool,
    /// Expected entry kind (`file` by default, or `directory`).
    #[serde(default)]
    pub kind: InputKind,
}

impl Step {
    /// A bare step with just a name — every other field at its empty default.
    /// Callers set `sql`/`command`/`op` and any deps they need. Used by the
    /// descriptor bridge to build generated steps.
    pub(crate) fn new(name: &str) -> Self {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            stage: None,
            group: None,
            tags: Vec::new(),
            command: None,
            op: None,
            with: None,
            produces: Vec::new(),
            depends_on: Vec::new(),
            preconditions: Vec::new(),
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
            connection: None,
            extensions: Vec::new(),
            secrets: Vec::new(),
            steps: None,
            for_each: None,
            only_if: None,
            wait: None,
        }
    }

    /// Whether this entry of `steps:` is a block: it holds steps of its own.
    pub fn is_block(&self) -> bool {
        self.steps.is_some()
    }

    /// The SQL file this step runs: its `sql`, `check` or `measure` path, whichever is set.
    pub(crate) fn sql_file(&self) -> Option<&str> {
        self.sql
            .as_deref()
            .or(self.check.as_deref())
            .or(self.measure.as_deref())
    }

    /// True for a `check:` step.
    pub(crate) fn is_check(&self) -> bool {
        self.check.is_some()
    }

    /// True for a `measure:` step.
    pub(crate) fn is_measure(&self) -> bool {
        self.measure.is_some()
    }

    /// The step's severity, `error` when it names none.
    pub(crate) fn severity_or_default(&self) -> Severity {
        self.severity.unwrap_or(Severity::Error)
    }
}

/// Refuse a relative path list (`outputs:`, `inputs:`, `with.inputs`, or `with.outputs`) that
/// could name something outside the Protocol, that names arc's own run state, that nests one path
/// inside another, or that repeats another entry once a trailing `/` is dropped.
pub(crate) fn validate_relative_output_paths(paths: &[String], label: &str) -> Result<()> {
    use std::path::Component;
    let (noun, declared_noun) = if label == "inputs" || label.ends_with(".inputs") {
        ("an input", "input")
    } else {
        ("an output", "output")
    };
    let mut seen = std::collections::BTreeSet::new();
    for raw in paths {
        let refuse = |why: &str| Err(Error::ManifestValidation(format!("{label}: '{raw}' {why}")));
        if raw.trim() != raw {
            return refuse("has leading or trailing whitespace: write the path plainly");
        }
        let trimmed = raw.trim_end_matches('/');
        if trimmed.is_empty() {
            return refuse(&format!(
                "is empty: {noun} is a path relative to the Protocol's folder"
            ));
        }
        let path = Path::new(trimmed);
        let mut parts = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
                Component::ParentDir => {
                    return refuse(&format!(
                        "has a '..' component: {noun} stays inside the Protocol's folder"
                    ));
                }
                Component::CurDir => {
                    return refuse("has a '.' or empty component: write the path plainly");
                }
                Component::RootDir | Component::Prefix(_) => {
                    return refuse(&format!(
                        "is absolute: {noun} is a path relative to the Protocol's folder"
                    ));
                }
            }
        }
        // `Path::components` drops `.` components and repeated separators, so check the
        // raw segments for those as written.
        if trimmed.split('/').any(|seg| seg == "." || seg.is_empty()) {
            return refuse("has a '.' or empty component: write the path plainly");
        }
        if parts.len() >= 2 && parts[0] == "build" && parts[1] == ".arcform" || parts == ["build"] {
            return refuse(&format!(
                "is or holds arc's run state under build/.arcform/, which is not {noun}"
            ));
        }
        let joined = parts.join("/");
        // An entry inside another would collide or have its files recorded twice.
        if let Some(other) = seen.iter().find(|other: &&String| {
            joined.starts_with(&format!("{other}/")) || other.starts_with(&format!("{joined}/"))
        }) {
            return refuse(&format!(
                "is inside, or holds, the declared {declared_noun} '{other}': declare one of them"
            ));
        }
        if !seen.insert(joined) {
            return refuse("is declared twice");
        }
    }
    Ok(())
}

/// Refuse an `outputs:` entry that could name something outside the Protocol, that names
/// arc's own run state, or that repeats another entry once a trailing `/` is dropped.
fn validate_outputs(outputs: &[String]) -> Result<()> {
    validate_relative_output_paths(outputs, "outputs")
}

/// Lexically normalise a manifest-declared file or directory path so equivalent
/// spellings (`build/x.parquet`, `./build/x.parquet`, `build//x.parquet`,
/// `build/sub/../x.parquet`, `build/dir/`) compare equal without touching the filesystem.
pub(crate) fn normalize_declared_path(raw: &str) -> String {
    use std::path::Component;

    let trimmed = raw.trim();
    let mut rooted = false;
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::CurDir => {}
            Component::RootDir => rooted = true,
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().into_owned())
            }
            Component::ParentDir => {
                if parts.last().is_some_and(|p| p != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..".to_string());
                }
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
        }
    }
    let joined = parts.join("/");
    if rooted {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// Whether two lexically normalised relative paths name the same path or one nests
/// inside the other.
pub(crate) fn normalized_paths_overlap(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

/// Whether a `produces:` entry on a `sql:` step is a bare table name (no path
/// separator and no `.`) rather than a file or directory path.
///
/// `Manifest::validate` does not open SQL files, so it cannot tell from SQL
/// introspection whether a bare `sql:` `produces:` name is a DuckDB table
/// (such as `produces: [edgar_out]`, which `AssetGraph` classifies as `Table`)
/// or a separator-free file name. Two SQL steps writing to the same table
/// (`CREATE` then `INSERT`) are valid, so bare names on `sql:` steps are left
/// to the asset graph; paths carrying a separator or `.` (such as
/// `build/x.parquet` or `datapackage.json`) are always checked as files.
fn is_bare_sql_table_name(step: &Step, raw: &str) -> bool {
    step.sql.is_some() && !raw.contains(['/', '\\', '.'])
}

/// Whether `name` is a valid plain DuckDB extension identifier (`[a-z][a-z0-9_]*`).
fn is_valid_extension_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Validate a step's or hook's `extensions:` list: allowed only on SQL steps/hooks,
/// plain lowercase identifiers matching `[a-z][a-z0-9_]*`, and free of duplicates.
pub(crate) fn validate_step_extensions(
    context: &str,
    is_sql: bool,
    extensions: &[String],
) -> Result<()> {
    if extensions.is_empty() {
        return Ok(());
    }
    if !is_sql {
        return Err(Error::ManifestValidation(format!(
            "{context}: extensions: applies only to SQL steps and SQL hooks"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for ext in extensions {
        if !is_valid_extension_name(ext) {
            return Err(Error::ManifestValidation(format!(
                "{context}: invalid extension name '{ext}': use a plain lowercase identifier matching [a-z][a-z0-9_]*"
            )));
        }
        if !seen.insert(ext.as_str()) {
            return Err(Error::ManifestValidation(format!(
                "{context}: duplicate extension '{ext}' in extensions:"
            )));
        }
    }
    Ok(())
}

/// Every DuckDB extension declared on a Protocol's steps and hooks, deduplicated in
/// first-seen order (steps in manifest order, then `on_init`, `on_success`, `on_failure`,
/// `on_exit`).
///
/// This helper returns raw manifest declarations only; manifest validation does not check
/// names against the vetted extension list or DuckDB's core extensions, so callers must
/// verify each name against [`crate::spec::vetted_extensions`] and their DuckDB catalog
/// before installing or loading it.
pub fn protocol_declared_extensions(manifest: &Manifest) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let hooks = [
        manifest.hooks.on_init.as_ref(),
        manifest.hooks.on_success.as_ref(),
        manifest.hooks.on_failure.as_ref(),
        manifest.hooks.on_exit.as_ref(),
    ];
    for step in manifest
        .leaves()
        .into_iter()
        .chain(hooks.into_iter().flatten())
    {
        for ext in &step.extensions {
            if seen.insert(ext.as_str()) {
                out.push(ext.clone());
            }
        }
    }
    out
}

/// Refuse a `timeout_sec` a run cannot count down from: a negative number, one that is not
/// finite, or one so long that its end is past what the clock can hold.
fn validate_timeout(timeout_sec: Option<f64>, setting: &str) -> Result<()> {
    let Some(secs) = timeout_sec else {
        return Ok(());
    };
    let counted = std::time::Duration::try_from_secs_f64(secs)
        .ok()
        .and_then(|limit| std::time::Instant::now().checked_add(limit));
    if counted.is_none() {
        return Err(Error::ManifestValidation(format!(
            "{setting} must be a number of seconds, 0 or more, that a run can last, got {secs}"
        )));
    }
    Ok(())
}

/// Validate a retry policy's fields.
fn validate_retry_policy(policy: &RetryPolicy, context: &str) -> Result<()> {
    if let Some(max) = policy.max_backoff_sec
        && !(max >= 0.0 && max.is_finite())
    {
        return Err(Error::ManifestValidation(format!(
            "{context}: retry max_backoff_sec must be a number >= 0, got {max}"
        )));
    }
    if !(0.0..=1.0).contains(&policy.jitter) {
        return Err(Error::ManifestValidation(format!(
            "{context}: retry jitter must be between 0 and 1, got {}",
            policy.jitter
        )));
    }
    if policy.on.contains(&RetryOn::ExitCode(0)) {
        return Err(Error::ManifestValidation(format!(
            "{context}: retry on: 0 can never match, since exit code 0 is success"
        )));
    }
    if policy.max_attempts < 1 {
        return Err(Error::ManifestValidation(format!(
            "{}: retry max_attempts must be >= 1, got {}",
            context, policy.max_attempts
        )));
    }
    if policy.backoff_sec < 0.0 {
        return Err(Error::ManifestValidation(format!(
            "{}: retry backoff_sec must be >= 0, got {}",
            context, policy.backoff_sec
        )));
    }
    Ok(())
}

/// Validate and lexically normalise a manifest `report:` path so it stays a
/// non-empty relative file path inside the Protocol directory (no leading `/`, `\`,
/// `..`, empty-file `.`, or trailing `/`).
pub(crate) fn normalise_report_path(raw: &str) -> Result<PathBuf> {
    use std::path::Component;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::ManifestValidation(
            "report: path cannot be empty".to_string(),
        ));
    }
    if raw != trimmed {
        return Err(Error::ManifestValidation(format!(
            "report: '{raw}' cannot have leading or trailing whitespace"
        )));
    }
    if raw.ends_with('/') || raw.ends_with('\\') {
        return Err(Error::ManifestValidation(format!(
            "report: '{raw}' must name a file, not a directory"
        )));
    }
    if raw.contains('\\') || raw.contains('\0') {
        return Err(Error::ManifestValidation(format!(
            "report: '{raw}' is not a valid relative file path"
        )));
    }
    let mut out = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(Error::ManifestValidation(format!(
                    "report: '{raw}' has a '..' component: a report stays inside the Protocol's folder"
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(Error::ManifestValidation(format!(
                    "report: '{raw}' is absolute: a report is a path relative to the Protocol's folder"
                )));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(Error::ManifestValidation(format!(
            "report: '{raw}' does not name a file inside the Protocol's folder"
        )));
    }
    Ok(out)
}

/// Whether `rel` (already lexically normalised inside `dir`) stays inside `dir` on disk,
/// catching both escaping ancestor/target symlinks and dangling symlinks pointing outside.
pub(crate) fn report_resolves_inside(dir: &Path, rel: &Path) -> Result<bool> {
    let target = dir.join(rel);
    if !crate::protocol_files::resolves_inside(dir, &target)? {
        return Ok(false);
    }
    let root = std::fs::canonicalize(dir)?;
    let mut probe = root.join(rel);
    for _ in 0..32 {
        let Ok(meta) = std::fs::symlink_metadata(&probe) else {
            return Ok(true);
        };
        if !meta.file_type().is_symlink() {
            return Ok(true);
        }
        let dest = std::fs::read_link(&probe)?;
        probe = if dest.is_absolute() {
            dest
        } else {
            let parent_canon = probe
                .parent()
                .map(canonical_beyond_existing)
                .unwrap_or_else(|| root.clone());
            parent_canon.join(dest)
        };
        if !canonical_beyond_existing(&probe).starts_with(&root) {
            return Ok(false);
        }
    }
    // Fail closed if the symlink chain exceeds 32 hops (including symlink loops).
    Ok(false)
}

impl Manifest {
    /// Load and validate `arcform.yaml` from the given directory.
    ///
    /// Runs [`Manifest::from_yaml_str`] and, when `report:` is set, checks on disk that
    /// the configured path resolves inside the Protocol folder (rejecting escaping or
    /// looping symbolic links).
    ///
    /// Errors: [`Error::ManifestNotFound`] if the file is absent, [`Error::FileRead`]
    /// if it cannot be read, [`Error::ManifestParse`] if it is not YAML in the shape of
    /// a manifest, [`Error::ManifestValidation`] if the shape is right but the content
    /// is not — see [`Manifest::from_yaml_str`] for what that covers.
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(MANIFEST_FILENAME);
        if !path.exists() {
            return Err(Error::ManifestNotFound);
        }
        let contents = std::fs::read_to_string(&path).map_err(|e| Error::FileRead {
            path: path.clone(),
            source: e,
        })?;
        let manifest = Self::from_yaml_str(&contents)?;
        if let Some(ref report) = manifest.report {
            let rel = normalise_report_path(report)?;
            if !report_resolves_inside(dir, &rel)? {
                return Err(Error::ManifestValidation(format!(
                    "report: '{report}' resolves outside the Protocol's folder"
                )));
            }
        }
        Ok(manifest)
    }

    /// [`Manifest::load`], pointed at `target` by [`Manifest::select_target`] when one is
    /// given: the manifest a reader of the target's database or run state works from.
    /// With no target it is the loaded manifest as it stands, so a reader of the database
    /// a run on no target uses is not refused for targets that would share a database,
    /// which only a run needs to refuse.
    pub(crate) fn load_on_target(dir: &Path, target: Option<&str>) -> Result<Self> {
        let mut manifest = Self::load(dir)?;
        if target.is_some() {
            manifest.select_target(dir, target)?;
        }
        Ok(manifest)
    }

    /// Parse and validate manifest YAML that is not (yet) on disk.
    ///
    /// Runs the same parse and in-memory validation as [`Manifest::load`] — minus reading
    /// `arcform.yaml` and checking on disk that a configured `report:` path resolves
    /// inside the Protocol folder (this method validates `report:` lexically only) — so a
    /// caller holding candidate bytes can ask whether `arc` would accept them before those
    /// bytes become a file. Parsing here is a gate: the returned [`Manifest`] is a
    /// by-product, and a caller that only wants the verdict should discard it and write
    /// the bytes it already has. Nothing here re-serialises, so the comments, key order
    /// and formatting in those bytes survive untouched.
    ///
    /// Checks the manifest in isolation: names non-empty, unique and free of `:`, a
    /// `report:` path lexically relative and inside the Protocol folder, exactly one of
    /// `sql`/`command`/`op`/`check`/`measure`/`wait` per step, or none of them on an
    /// entry that holds `steps:` of its own (a block, checked against the rules on what
    /// a block may hold, as each step inside it is checked), a `risk:` on each check and none
    /// on any other step, no `produces:`/`output:`/`preconditions:` on a check or measure,
    /// `op:` steps resolvable against the operator catalog with a `with:` block that
    /// deserialises, `extensions:` only on SQL steps and SQL hooks with valid lowercase
    /// unique names, well-formed preconditions, retry policies and `engine_version`
    /// constraint, and the hook restrictions. It does not touch the filesystem —
    /// referenced SQL files, dotenv files, fetched artifacts, and `report:` symlink
    /// targets on disk are checked on load or preflight, not here.
    pub fn from_yaml_str(yaml: &str) -> Result<Self> {
        let manifest: Manifest = serde_yaml::from_str(yaml)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// The entries of `steps:` as written, a block as one entry. The steps a block holds
    /// are not among them: a reader that must see every step that runs wants
    /// [`leaves`](Self::leaves) or [`in_run_order`](Self::in_run_order).
    pub fn top_level_steps(&self) -> &[Step] {
        &self.steps
    }

    /// The entries of `steps:`, to add to, remove from or change.
    pub fn top_level_steps_mut(&mut self) -> &mut Vec<Step> {
        &mut self.steps
    }

    /// Each step that runs something, in run order: the steps inside blocks and the
    /// steps outside them. A block itself is not among them.
    pub fn leaves(&self) -> Vec<&Step> {
        self.in_run_order()
            .into_iter()
            .filter(|step| !step.is_block())
            .collect()
    }

    /// [`leaves`](Self::leaves) for a reader that hands a step's settings to its operator
    /// before a list's items are known: a step inside a list comes with each `{{column}}`
    /// stood in for (see [`crate::block::stand_in`]), since the operator would refuse the
    /// braces. Every other step is as written.
    pub(crate) fn leaves_to_read(&self) -> Vec<std::borrow::Cow<'_, Step>> {
        use std::borrow::Cow;
        let mut out = Vec::new();
        for entry in &self.steps {
            let Some(inner) = &entry.steps else {
                out.push(Cow::Borrowed(entry));
                continue;
            };
            for step in inner {
                let stood = entry
                    .for_each
                    .is_some()
                    .then(|| crate::block::stand_in(step).ok())
                    .flatten();
                out.push(stood.map_or(Cow::Borrowed(step), Cow::Owned));
            }
        }
        out
    }

    /// Each entry in run order, a block just before the steps it holds.
    pub fn in_run_order(&self) -> Vec<&Step> {
        fn walk<'a>(steps: &'a [Step], out: &mut Vec<&'a Step>) {
            for step in steps {
                out.push(step);
                if let Some(inner) = &step.steps {
                    walk(inner, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.steps, &mut out);
        out
    }

    /// The Protocol's blocks, in the order written.
    pub fn blocks(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|step| step.is_block())
    }

    /// The block that holds the step named `step`, or `None` for a step outside every
    /// block, a block's own name and a name the Protocol does not have.
    pub fn block_of(&self, step: &str) -> Option<&Step> {
        self.blocks()
            .find(|block| block.steps.iter().flatten().any(|inner| inner.name == step))
    }

    /// Whether the step named `step` is inside a block with a list (`for_each`).
    pub(crate) fn in_a_list(&self, step: &str) -> bool {
        self.block_of(step)
            .is_some_and(|block| block.for_each.is_some())
    }

    /// Where this Protocol's working database is: `db:` relative to the manifest
    /// directory when the manifest names one, else `<name>.duckdb` in arc's data folder
    /// under a key made from the directory's canonical path (see [`crate::working_db`]).
    /// Refused when the directory cannot be canonicalised or the data folder cannot be
    /// resolved. It reads the filesystem and writes nothing.
    pub fn db_path(&self, manifest_dir: &Path) -> Result<PathBuf> {
        Self::db_path_for(
            &self.name,
            self.db.as_deref(),
            self.selected_target.as_deref(),
            manifest_dir,
        )
    }

    /// Where a run's database is given its `db:` and target: `db:` relative to the
    /// manifest directory when set, else `<name>.duckdb` (or `<name>.<target>.duckdb` on a
    /// target) in arc's data folder.
    fn db_path_for(
        name: &str,
        db: Option<&str>,
        target: Option<&str>,
        manifest_dir: &Path,
    ) -> Result<PathBuf> {
        match (db, target) {
            (Some(db), _) => Ok(manifest_dir.join(db)),
            (None, target) => {
                crate::working_db::locate(&Self::data_folder_name(name, target), manifest_dir)
                    .map(|db| db.path)
            }
        }
    }

    /// The name a database in arc's data folder takes for the Protocol `name` on
    /// `target`: `<name>`, or `<name>.<target>` on a target.
    fn data_folder_name(name: &str, target: Option<&str>) -> String {
        match target {
            Some(target) => format!("{name}.{target}"),
            None => name.to_string(),
        }
    }

    /// The name this manifest's database takes in arc's data folder when no `db:` applies,
    /// for the selected target: the one rule [`Manifest::db_path`] and the state backend
    /// both locate by.
    pub(crate) fn working_db_name(&self) -> String {
        Self::data_folder_name(&self.name, self.selected_target.as_deref())
    }

    /// The database a run on each target would use, and the one a run on no target would,
    /// labelled `(no target)`, in declared order.
    fn target_databases(&self, manifest_dir: &Path) -> Result<Vec<(String, PathBuf)>> {
        let mut out = vec![(
            "(no target)".to_string(),
            Self::db_path_for(&self.name, self.db.as_deref(), None, manifest_dir)?,
        )];
        for (name, target) in &self.targets {
            let db = target.db.as_deref().or(self.db.as_deref());
            out.push((
                name.clone(),
                Self::db_path_for(&self.name, db, Some(name), manifest_dir)?,
            ));
        }
        Ok(out)
    }

    /// Point this manifest at the target named `target`, or at none: the run then reads
    /// the target's dotenv files, its parameter values and its database, and
    /// [`Manifest::publish_required`] says whether it must publish. A manifest that
    /// declares targets has its targets' databases checked first, whichever is chosen:
    /// two targets, or a target and a run on no target, that would share one database
    /// file are refused, after each path's existing part is canonicalised so a symbolic
    /// link cannot hide a match. Refused too: a target the manifest does not declare.
    pub(crate) fn select_target(
        &mut self,
        manifest_dir: &Path,
        target: Option<&str>,
    ) -> Result<()> {
        if !self.targets.is_empty() {
            let databases = self.target_databases(manifest_dir)?;
            let mut seen: Vec<(&str, PathBuf)> = Vec::new();
            for (name, path) in &databases {
                let canonical = canonical_beyond_existing(path);
                if let Some((other, _)) = seen.iter().find(|(_, p)| *p == canonical) {
                    return Err(Error::ManifestValidation(format!(
                        "targets: {other} and {name} would share the database {}; give \
                         each target its own db:",
                        path.display()
                    )));
                }
                seen.push((name, canonical));
            }
        }
        let Some(name) = target else {
            self.selected_target = None;
            return Ok(());
        };
        let Some(chosen) = self.targets.get(name).cloned() else {
            let known: Vec<&str> = self.targets.keys().map(String::as_str).collect();
            return Err(Error::ManifestValidation(if known.is_empty() {
                format!("target '{name}' was asked for, and arcform.yaml declares no targets:")
            } else {
                format!(
                    "target '{name}' is not declared; arcform.yaml declares {}",
                    known.join(", ")
                )
            }));
        };
        if let Some(dotenv) = chosen.dotenv {
            self.dotenv = dotenv;
        }
        if chosen.db.is_some() {
            self.db = chosen.db;
        }
        for (key, value) in chosen.params {
            if let Some(param) = self.params.get_mut(&key) {
                param.target_value = Some(value);
            }
        }
        self.selected_target = Some(name.to_string());
        Ok(())
    }

    /// Whether the selected target requires every run on it to publish live.
    pub(crate) fn publish_required(&self) -> bool {
        self.selected_target
            .as_ref()
            .and_then(|name| self.targets.get(name))
            .is_some_and(|target| target.publish == PublishMode::Required)
    }

    /// Validate manifest constraints. A refusal that quotes a path from a list's step
    /// names its `{{column}}` as the author wrote it, whichever check raised it.
    fn validate(&self) -> Result<()> {
        self.validate_as_stood_in()
            .map_err(crate::block::restore_error)
    }

    /// [`validate`](Self::validate), in the words of the checks themselves: a list's
    /// steps are read with a stand-in for each `{{column}}`.
    fn validate_as_stood_in(&self) -> Result<()> {
        check_protocol_name(&self.name)?;

        for slot in self.inputs.keys() {
            check_protocol_name(slot).map_err(|e| match e {
                Error::ManifestValidation(msg) => {
                    Error::ManifestValidation(format!("inputs.{slot}: {msg}"))
                }
                other => other,
            })?;
        }
        let input_paths: Vec<String> = self.inputs.values().map(|s| s.path.clone()).collect();
        validate_relative_output_paths(&input_paths, "inputs")?;

        if let Some(ref report) = self.report {
            normalise_report_path(report)?;
        }

        for (name, target) in &self.targets {
            if !is_target_name(name) {
                return Err(Error::ManifestValidation(format!(
                    "targets.{name}: a target's name is a lower-case letter, then lower-case \
                     letters, digits, '-' and '_'"
                )));
            }
            for key in target.params.keys() {
                if !self.params.contains_key(key) {
                    return Err(Error::ManifestValidation(format!(
                        "targets.{name}.params.{key}: '{key}' is not a declared parameter; \
                         declare it under params: first"
                    )));
                }
            }
            if target.db.as_deref().is_some_and(|db| db.trim().is_empty()) {
                return Err(Error::ManifestValidation(format!(
                    "targets.{name}.db cannot be empty"
                )));
            }
        }

        // A misspelt name would ignore nothing, and the history would stay empty unseen.
        for key in &self.measure_history.ignore_params {
            if !self.params.contains_key(key) {
                return Err(Error::ManifestValidation(format!(
                    "measure_history.ignore_params: '{key}' is not a declared parameter; \
                     declare it under params: first"
                )));
            }
        }

        for (name, secret) in &self.secrets {
            crate::secrets::validate_service_secret(name, secret)?;
            if let Some(conn_name) = self
                .connections
                .keys()
                .find(|conn| conn.eq_ignore_ascii_case(name))
            {
                return Err(Error::ManifestValidation(format!(
                    "secrets.{name}: collides with connections.{conn_name}; give each top-level \
                     secret and connection a distinct name"
                )));
            }
        }

        if let Some(notify) = &self.notify {
            notify.validate()?;
        }

        crate::connection::validate_connections(self)?;

        validate_timeout(self.timeout_sec, "timeout_sec")?;

        // Validate defaults.retry if present.
        if let Some(ref defaults) = self.defaults
            && let Some(ref retry) = defaults.retry
        {
            validate_retry_policy(retry, "defaults")?;
        }

        // Validate engine_version is parseable semver constraint.
        if let Some(ref ev) = self.engine_version
            && semver::VersionReq::parse(ev).is_err()
        {
            return Err(Error::ManifestValidation(format!(
                "invalid engine_version '{}': must be a valid semver constraint (e.g. '>=1.5')",
                ev
            )));
        }

        // A pin is compared with a file's SHA-256, so one that cannot be a SHA-256 is refused
        // here rather than read as a changed build on every run.
        for (name, versions) in &self.extensions {
            for (version, platforms) in versions {
                for (platform, pin) in platforms {
                    if pin.len() != 64
                        || !pin.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        return Err(Error::ManifestValidation(format!(
                            "extensions.{name}.{version}.{platform} is '{pin}', which is not a SHA-256: \
                             a pin is 64 lower-case hex digits"
                        )));
                    }
                }
            }
        }

        // Validate top-level `packs:` pin syntax (pack id, non-empty rev, 64-hex sha256).
        for (pack_id, pin) in &self.packs {
            if !is_valid_pack_id(pack_id) {
                return Err(Error::ManifestValidation(format!(
                    "packs.{pack_id}: {PACK_ID_RULE}"
                )));
            }
            if pin.rev.trim().is_empty() {
                return Err(Error::ManifestValidation(format!(
                    "packs.{pack_id}.rev cannot be empty"
                )));
            }
            if !crate::local_assets::catalogue::is_valid_sha256_hex(&pin.sha256) {
                return Err(Error::ManifestValidation(format!(
                    "packs.{pack_id}.sha256 is '{}', which is not a SHA-256: \
                     a pin is 64 lower-case hex digits",
                    pin.sha256
                )));
            }
        }

        // The pack catalogue a run resolves against: the built-in one, or the local file
        // `$ARCFORM_ASSETS_CATALOGUE` names. Read once, and only for a step needing a pack.
        let mut pack_catalogue: Option<crate::local_assets::catalogue::PackCatalogue> = None;

        let mut seen_names = std::collections::HashSet::new();
        // Normalised written path -> steps that declare they write it, in manifest order.
        let mut declared_writers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (i, entry) in self.steps.iter().enumerate() {
            check_step_name(&format!("step {}", i + 1), entry, &mut seen_names)?;
            let Some(inner_steps) = &entry.steps else {
                self.validate_leaf(entry, &mut declared_writers, &mut pack_catalogue)?;
                continue;
            };
            crate::block::validate_block(entry)?;
            if let Some(retry) = &entry.retry {
                validate_retry_policy(retry, &format!("block '{}'", entry.name))?;
            }
            // A list's steps are read before its items are known, each `{{column}}`
            // stood in for, and a refusal names the column as its author wrote it.
            let in_a_list = entry.for_each.is_some();
            for (j, inner) in inner_steps.iter().enumerate() {
                check_step_name(
                    &format!("step {} of block '{}'", j + 1, entry.name),
                    inner,
                    &mut seen_names,
                )?;
                if in_a_list {
                    let stood = crate::block::stand_in(inner)?;
                    self.validate_leaf(&stood, &mut declared_writers, &mut pack_catalogue)
                        .map_err(crate::block::restore_error)?;
                } else {
                    self.validate_leaf(inner, &mut declared_writers, &mut pack_catalogue)?;
                }
            }
        }

        // Top-level `assets:` overrides can also declare which step produces a path.
        // Skip overrides naming a step absent from `self.steps` so an unknown step
        // stays an asset-graph warning rather than a misleading two-writer refusal.
        let mut sorted_assets: Vec<(&String, &AssetOverride)> = self.assets.iter().collect();
        sorted_assets.sort_by_key(|(name, _)| *name);
        for (raw, override_entry) in sorted_assets {
            let trimmed = raw.trim();
            if trimmed.is_empty() || !seen_names.contains(&override_entry.produced_by) {
                continue;
            }
            let kind = crate::asset_kind::default_kind_for_declared_name(trimmed);
            if matches!(
                kind,
                crate::asset_kind::AssetKind::File | crate::asset_kind::AssetKind::Directory
            ) {
                let writers = declared_writers
                    .entry(normalize_declared_path(trimmed))
                    .or_default();
                if !writers.contains(&override_entry.produced_by) {
                    writers.push(override_entry.produced_by.clone());
                }
            }
        }

        // Two blocks with conditions may write the same file (if both say yes in one run,
        // the second fails before its steps start). Two steps outside such blocks, or two
        // inside the same block, are still refused at load.
        let all_in_distinct_conditional_blocks = |writers: &[String]| {
            let mut blocks = std::collections::HashSet::new();
            writers.iter().all(|name| {
                self.block_of(name)
                    .filter(|b| b.only_if.is_some())
                    .is_some_and(|b| blocks.insert(b.name.as_str()))
            })
        };
        let shared_writers: Vec<(&str, &[String])> = declared_writers
            .iter()
            .filter(|(_, writers)| {
                writers.len() > 1 && !all_in_distinct_conditional_blocks(writers)
            })
            .map(|(path, writers)| (path.as_str(), writers.as_slice()))
            .collect();
        if !shared_writers.is_empty() {
            if let [(path, writers)] = shared_writers.as_slice() {
                return Err(Error::ManifestValidation(format!(
                    "file '{path}' is declared as written by more than one step ({}): \
                     give each written file one writer so the earlier step does not go stale on every run",
                    writers.join(", ")
                )));
            }
            let lines: Vec<String> = shared_writers
                .iter()
                .map(|(path, writers)| format!("  '{path}' ({})", writers.join(", ")))
                .collect();
            return Err(Error::ManifestValidation(format!(
                "files declared as written by more than one step (give each written file one writer \
                 so the earlier step does not go stale on every run):\n{}",
                lines.join("\n")
            )));
        }

        for (slot, spec) in &self.inputs {
            let norm = normalize_declared_path(&spec.path);
            for (writer_path, writers) in &declared_writers {
                if normalized_paths_overlap(&norm, writer_path) {
                    return Err(Error::ManifestValidation(format!(
                        "inputs.{slot}: path '{norm}' conflicts with written path \
                         '{writer_path}' declared by step {} (an input comes from outside \
                         the Protocol)",
                        writers.join(", ")
                    )));
                }
            }
        }

        validate_outputs(&self.outputs)?;

        // Validate lifecycle hooks.
        let hook_entries: [(&str, &Option<Step>); 4] = [
            ("hooks.on_init", &self.hooks.on_init),
            ("hooks.on_success", &self.hooks.on_success),
            ("hooks.on_failure", &self.hooks.on_failure),
            ("hooks.on_exit", &self.hooks.on_exit),
        ];

        for (label, hook_opt) in &hook_entries {
            if let Some(hook) = hook_opt {
                check_step_labels(label, hook)?;

                // A hook is one step: it holds none, and takes no list, condition or wait.
                let hook_name = label.trim_start_matches("hooks.");
                for (set, what) in [
                    (hook.is_block(), "be a block"),
                    (hook.wait.is_some(), "be a wait"),
                    (hook.for_each.is_some(), "have for_each"),
                    (hook.only_if.is_some(), "have only_if"),
                ] {
                    if set {
                        return Err(Error::ManifestValidation(format!(
                            "hook {hook_name} can't {what}"
                        )));
                    }
                }

                // Hook must have sql xor command.
                match (&hook.sql, &hook.command) {
                    (Some(_), Some(_)) => {
                        return Err(Error::ManifestValidation(format!(
                            "{}: must have either 'sql' or 'command', not both",
                            label
                        )));
                    }
                    (None, None) => {
                        return Err(Error::ManifestValidation(format!(
                            "{}: must have either 'sql' or 'command'",
                            label
                        )));
                    }
                    _ => {}
                }

                // Hook name must not be empty.
                if hook.name.trim().is_empty() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hook has an empty name",
                        label
                    )));
                }

                // Hook name must not collide with pipeline step names.
                if seen_names.contains(&hook.name) {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hook name '{}' collides with a pipeline step name",
                        label, hook.name
                    )));
                }

                // Hooks must not have preconditions.
                if !hook.preconditions.is_empty() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot have preconditions",
                        label
                    )));
                }

                // Hooks must not have produces.
                if !hook.produces.is_empty() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot have produces",
                        label
                    )));
                }

                // Hooks must not have depends_on.
                if !hook.depends_on.is_empty() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot have depends_on",
                        label
                    )));
                }

                // Hooks cannot be checks or measures, and take neither risk nor severity.
                if hook.check.is_some() || hook.measure.is_some() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot be a check or measure",
                        label
                    )));
                }
                if hook.risk.is_some() || hook.severity.is_some() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot have risk or severity: only a check step takes them",
                        label
                    )));
                }

                // Hooks must not have retry.
                if hook.retry.is_some() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot have retry",
                        label
                    )));
                }

                // Hooks must not have timeout_sec.
                if hook.timeout_sec.is_some() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot have timeout_sec",
                        label
                    )));
                }

                // Hooks must not have output.
                if hook.output.is_some() {
                    return Err(Error::ManifestValidation(format!(
                        "{}: hooks cannot have output",
                        label
                    )));
                }

                // Hook extensions: SQL hooks only, valid names, no duplicates.
                validate_step_extensions(label, hook.sql.is_some(), &hook.extensions)?;

                // Validate hook-level secrets (service secret names for SQL hooks,
                // environment-variable names for command hooks).
                crate::secrets::validate_step_secrets(label, hook, &self.secrets)?;
            }
        }

        Ok(())
    }

    /// The checks on one step that runs something: a step outside a block, or one inside.
    /// `declared_writers` gathers the files each step says it writes, and `pack_catalogue`
    /// is read once, for the first step that needs a pack.
    fn validate_leaf(
        &self,
        step: &Step,
        declared_writers: &mut BTreeMap<String, Vec<String>>,
        pack_catalogue: &mut Option<crate::local_assets::catalogue::PackCatalogue>,
    ) -> Result<()> {
        // A list or a condition belongs to a block, never to one step.
        for (set, setting) in [
            (step.only_if.is_some(), "only_if"),
            (step.for_each.is_some(), "for_each"),
        ] {
            if set {
                return Err(Error::ManifestValidation(format!(
                    "step '{}': {setting} goes on a block: give the block a name and put this step under its steps:",
                    step.name
                )));
            }
        }

        // Validate preconditions.
        for precondition in &step.preconditions {
            precondition
                .validate()
                .map_err(|e| Error::ManifestValidation(format!("step '{}': {}", step.name, e)))?;
        }

        // Each step must have exactly one of sql, command, op, check, measure or wait.
        let arms = [
            step.sql.is_some(),
            step.command.is_some(),
            step.op.is_some(),
            step.check.is_some(),
            step.measure.is_some(),
            step.wait.is_some(),
        ];
        match arms.iter().filter(|present| **present).count() {
            0 => {
                return Err(Error::ManifestValidation(format!(
                    "step '{}': must have one of 'sql', 'command', 'op', 'check', 'measure' or 'wait', or hold steps of its own",
                    step.name
                )));
            }
            1 => {}
            _ => {
                return Err(Error::ManifestValidation(format!(
                    "step '{}': must have exactly one of 'sql', 'command', 'op', 'check', 'measure' or 'wait', not several",
                    step.name
                )));
            }
        }
        crate::block::validate_wait(step)?;
        validate_timeout(
            step.timeout_sec,
            &format!("step '{}': timeout_sec", step.name),
        )?;

        if step.is_check() || step.is_measure() {
            let kind = if step.is_check() { "check" } else { "measure" };
            for (set, field) in [
                (!step.produces.is_empty(), "produces"),
                (step.output.is_some(), "output"),
                (!step.preconditions.is_empty(), "preconditions"),
            ] {
                if set {
                    return Err(Error::ManifestValidation(format!(
                        "step '{}': a {kind} step cannot declare {field}: it produces nothing and always runs; remove it",
                        step.name
                    )));
                }
            }
        }
        if step.is_check() {
            match step.risk.as_deref() {
                None => {
                    return Err(Error::ManifestValidation(format!(
                        "step '{}': a check needs risk: one line on what goes wrong for the explorer if it fails",
                        step.name
                    )));
                }
                Some(risk) if risk.trim().is_empty() || risk.contains(['\n', '\r']) => {
                    return Err(Error::ManifestValidation(format!(
                        "step '{}': risk: must be one non-empty line",
                        step.name
                    )));
                }
                Some(_) => {}
            }
        } else {
            for (set, field) in [
                (step.risk.is_some(), "risk:"),
                (step.severity.is_some(), "severity:"),
            ] {
                if set {
                    return Err(Error::ManifestValidation(format!(
                        "step '{}': only a check step takes {field}; remove it or make the step a check",
                        step.name
                    )));
                }
            }
        }

        let mut step_written_files = std::collections::BTreeSet::new();
        for raw in &step.produces {
            let trimmed = raw.trim();
            if trimmed.is_empty() || is_bare_sql_table_name(step, trimmed) {
                continue;
            }
            let kind = crate::asset_kind::default_kind_for_declared_name(trimmed);
            if matches!(
                kind,
                crate::asset_kind::AssetKind::File | crate::asset_kind::AssetKind::Directory
            ) {
                step_written_files.insert(normalize_declared_path(trimmed));
            }
        }

        // Validate op steps at load: the operator must exist, its version must be
        // satisfied, and its `with:` config must deserialize (fail fast, not at run).
        if let Some(ref op_ref) = step.op {
            let op_assets = crate::operator::assets_for(op_ref, step.with.as_ref())
                .map_err(|e| Error::ManifestValidation(format!("step '{}': {}", step.name, e)))?;
            for raw in &op_assets.produces {
                let kind = op_assets
                    .kinds
                    .get(raw)
                    .copied()
                    .unwrap_or_else(|| crate::asset_kind::default_kind_for_declared_name(raw));
                if matches!(
                    kind,
                    crate::asset_kind::AssetKind::File | crate::asset_kind::AssetKind::Directory
                ) {
                    step_written_files.insert(normalize_declared_path(raw));
                }
            }
            let reqs = crate::operator::required_packs_for(op_ref, step.with.as_ref())
                .map_err(|e| Error::ManifestValidation(format!("step '{}': {}", step.name, e)))?;
            if !reqs.is_empty() {
                if pack_catalogue.is_none() {
                    *pack_catalogue =
                        Some(crate::local_assets::catalogue::PackCatalogue::from_env()?);
                }
                let catalogue = pack_catalogue.as_ref().expect("loaded above");
                self.validate_step_packs(&step.name, &reqs, catalogue)?;
            }
        }

        for path in step_written_files {
            declared_writers
                .entry(path)
                .or_default()
                .push(step.name.clone());
        }

        // SQL steps cannot declare an output field.
        if step.sql.is_some() && step.output.is_some() {
            return Err(Error::ManifestValidation(format!(
                "step '{}': SQL steps cannot declare an output field",
                step.name
            )));
        }

        // Validate step-level extensions (SQL steps only, valid names, no duplicates).
        validate_step_extensions(
            &format!("step '{}'", step.name),
            step.sql_file().is_some(),
            &step.extensions,
        )?;

        // Validate step-level retry policy if present.
        if let Some(ref retry) = step.retry {
            validate_retry_policy(retry, &format!("step '{}'", step.name))?;
        }

        // Validate step-level secret opt-in after op resolution.
        crate::secrets::validate_step_secrets(
            &format!("step '{}'", step.name),
            step,
            &self.secrets,
        )?;
        Ok(())
    }

    /// Cross-check a step's required local asset packs against `self.packs` and `catalogue`.
    ///
    /// - A `PackPolicy::Pinned` pack must have a matching entry in `self.packs`; omitting it
    ///   fails with the exact `packs:` block for the latest compiled-in revision.
    /// - A `PackPolicy::Rolling` pack needs no `packs:` entry, and accepts an optional pin.
    /// - When a pin names a revision present in `catalogue`, its `sha256` must match that
    ///   revision's `pack_sha256`. An unknown revision is allowed through manifest load so
    ///   preflight can classify it under `unknown_pins` and instruct an upgrade.
    pub(crate) fn validate_step_packs(
        &self,
        step_name: &str,
        reqs: &[crate::operator::PackRequirement],
        catalogue: &crate::local_assets::catalogue::PackCatalogue,
    ) -> Result<()> {
        use crate::local_assets::catalogue::PackPolicy;

        for req in reqs {
            let Some(def) = catalogue.get(&req.pack_id) else {
                return Err(Error::ManifestValidation(format!(
                    "step '{step_name}': operator requires unknown local asset pack '{}'",
                    req.pack_id
                )));
            };

            match self.packs.get(&req.pack_id) {
                None if def.policy == PackPolicy::Pinned => {
                    let hint = match def.latest_revision() {
                        Some(latest) => format!(
                            " Add:\npacks:\n  {}:\n    rev: \"{}\"\n    sha256: \"{}\"",
                            def.id, latest.rev, latest.pack_sha256
                        ),
                        None => String::new(),
                    };
                    return Err(Error::ManifestValidation(format!(
                        "step '{step_name}': operator requires pinned pack '{}' ({}), \
                         which is not pinned under top-level `packs:`.{hint}",
                        def.id, req.reason
                    )));
                }
                None => {}
                Some(pin) => {
                    if let Some(known) = def.find_revision(&pin.rev)
                        && known.pack_sha256 != pin.sha256
                    {
                        return Err(Error::ManifestValidation(format!(
                            "packs.{}.sha256 is '{}', which does not match revision '{}' \
                             in the built-in pack catalogue (expected '{}')",
                            def.id, pin.sha256, pin.rev, known.pack_sha256
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Generate a default manifest for a new project. It names no database: `db` is
    /// unset, so the manifest is written without the key and its database is
    /// `<name>.duckdb` in arc's data folder; a caller with a path sets `db` after.
    pub(crate) fn new_project(name: &str) -> Self {
        Manifest {
            name: name.to_string(),
            engine: "duckdb".to_string(),
            engine_version: Some(">=1.0".to_string()),
            extensions: BTreeMap::new(),
            packs: BTreeMap::new(),
            db: None,
            secrets: IndexMap::new(),
            params: IndexMap::new(),
            inputs: IndexMap::new(),
            dotenv: Vec::new(),
            timeout_sec: None,
            defaults: None,
            hooks: Hooks::default(),
            steps: Vec::new(),
            assets: std::collections::HashMap::new(),
            outputs: Vec::new(),
            measure_history: Default::default(),
            check_samples: true,
            notify: None,
            targets: Default::default(),
            report: None,
            selected_target: None,
            connections: Default::default(),
        }
    }

    /// Whether the engine has SQL of this Protocol's to run: a step's or a hook's file, a
    /// block's condition, the table a list is read from, or a wait's query. A connection is
    /// planned for any of them.
    pub(crate) fn has_sql_to_run(&self) -> bool {
        self.has_sql_steps()
            || self.blocks().any(|block| {
                block.only_if.is_some()
                    || block.for_each.as_ref().is_some_and(|l| l.table.is_some())
            })
            || self
                .leaves()
                .iter()
                .any(|step| step.wait.as_ref().is_some_and(|w| w.r#for.query.is_some()))
    }

    /// Check if any steps or hooks use the SQL engine.
    pub(crate) fn has_sql_steps(&self) -> bool {
        let hook_has_sql = [
            &self.hooks.on_init,
            &self.hooks.on_success,
            &self.hooks.on_failure,
            &self.hooks.on_exit,
        ]
        .iter()
        .any(|h| h.as_ref().is_some_and(|s| s.sql_file().is_some()));
        self.leaves().iter().any(|s| s.sql_file().is_some()) || hook_has_sql
    }

    /// Whether any step is an operator that reaches a declared connection, so the run
    /// attaches connections though it may hold no SQL step.
    pub(crate) fn has_connection_operators(&self) -> bool {
        self.leaves()
            .iter()
            .any(|s| crate::operator::step_connection(s).is_some())
    }
}

/// Shared refusal wording for an invalid pack slug, used by both manifest validation
/// and `SpecEdit::SetPackPin`.
pub(crate) const PACK_ID_RULE: &str = "pack id must start with an ASCII letter or digit, \
     contain only ASCII letters, digits, '-', '_' or '.', and contain no '..'";

/// Whether `id` is a valid pack slug: starts with an ASCII letter or digit, holds only
/// ASCII letters, digits, `-`, `_`, or `.`, and contains no `..` (never path separators,
/// traversal segments, whitespace, or YAML syntax).
pub(crate) fn is_valid_pack_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    let starts_ok = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric());
    starts_ok
        && !id.contains("..")
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Refuse a Protocol name outside `[a-z][a-z0-9_]*`.
///
/// One name serves as a URL segment, a SQL identifier, a file name and a forge
/// account or repository name, so it starts with a lowercase letter and holds only
/// lowercase letters, digits and underscores. An empty or blank name is refused as
/// empty; any other name outside the pattern is refused with the rule spelt out.
pub(crate) fn check_protocol_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Error::ManifestValidation(
            "project name cannot be empty".to_string(),
        ));
    }
    let mut chars = name.chars();
    let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_lowercase());
    let rest_allowed = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if starts_with_letter && rest_allowed {
        return Ok(());
    }
    Err(Error::ManifestValidation(format!(
        "protocol name '{name}' must match [a-z][a-z0-9_]*: a lowercase letter, then \
         lowercase letters, digits or underscores (for example '{}')",
        suggested_name(name)
    )))
}

/// A name close to `name` that follows the Protocol name rule, offered in the refusal:
/// lowercased, with each run of other characters made one underscore, and a `p_`
/// prefix when what is left does not start with a letter.
fn suggested_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    match out.chars().next() {
        Some(c) if c.is_ascii_lowercase() => out,
        Some(_) => format!("p_{out}"),
        None => "protocol".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // A Protocol name follows [a-z][a-z0-9_]*; anything else is refused with the rule
    // and a nearby name that follows it.
    #[test]
    fn protocol_names_follow_the_rule() {
        for ok in [
            "p",
            "palmer_penguins",
            "earthquakes_2025",
            "naics_2022",
            "a_",
        ] {
            check_protocol_name(ok).unwrap_or_else(|e| panic!("{ok} refused: {e}"));
        }
        for (bad, suggested) in [
            ("palmer-penguins", "palmer_penguins"),
            ("Penguins", "penguins"),
            ("2025_quakes", "p_2025_quakes"),
            ("_hidden", "hidden"),
            ("my project", "my_project"),
            ("nyc.yellow--taxi", "nyc_yellow_taxi"),
            ("é", "protocol"),
        ] {
            let err = check_protocol_name(bad).unwrap_err().to_string();
            assert!(err.contains("[a-z][a-z0-9_]*"), "{bad}: {err}");
            assert!(err.contains(&format!("'{suggested}'")), "{bad}: {err}");
        }
        for blank in ["", "   "] {
            let err = check_protocol_name(blank).unwrap_err().to_string();
            assert!(err.contains("cannot be empty"), "{blank:?}: {err}");
        }
    }

    /// Helper: create a SQL step with no asset declarations.
    fn sql_step(name: &str, sql: &str) -> Step {
        Step {
            name: name.to_string(),
            sql: Some(sql.to_string()),
            description: None,
            stage: None,
            group: None,
            tags: Vec::new(),
            command: None,
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
            connection: None,
            extensions: vec![],
            secrets: vec![],
            steps: None,
            for_each: None,
            only_if: None,
            wait: None,
        }
    }

    /// Helper: create a command step with no asset declarations.
    fn cmd_step(name: &str, command: &str) -> Step {
        Step {
            name: name.to_string(),
            sql: None,
            description: None,
            stage: None,
            group: None,
            tags: Vec::new(),
            command: Some(command.to_string()),
            produces: vec![],
            depends_on: vec![],
            preconditions: vec![],
            op: None,
            with: None,
            output: None,
            retry: None,
            timeout_sec: None,
            check: None,
            measure: None,
            risk: None,
            severity: None,
            connection: None,
            extensions: vec![],
            secrets: vec![],
            steps: None,
            for_each: None,
            only_if: None,
            wait: None,
        }
    }

    /// Helper: create a test manifest with given steps and no asset overrides.
    fn test_manifest(name: &str, steps: Vec<Step>) -> Manifest {
        Manifest {
            name: name.to_string(),
            engine: "duckdb".to_string(),
            engine_version: None,
            extensions: BTreeMap::new(),
            packs: BTreeMap::new(),
            db: None,
            secrets: IndexMap::new(),
            params: IndexMap::new(),
            inputs: IndexMap::new(),
            dotenv: Vec::new(),
            timeout_sec: None,
            defaults: None,
            hooks: Hooks::default(),
            steps,
            assets: std::collections::HashMap::new(),
            outputs: Vec::new(),
            measure_history: Default::default(),
            check_samples: true,
            notify: None,
            targets: Default::default(),
            report: None,
            selected_target: None,
            connections: Default::default(),
        }
    }

    // Manifest::new_project generates correct defaults.
    #[test]
    fn test_new_project_defaults() {
        let m = Manifest::new_project("test-pipeline");
        assert_eq!(m.name, "test-pipeline");
        assert_eq!(m.engine, "duckdb");
        assert_eq!(m.db, None, "a new project names no database");
        let dir = tempfile::tempdir().unwrap();
        let path = m.db_path(dir.path()).unwrap();
        assert!(
            !path.starts_with(dir.path().canonicalize().unwrap()),
            "and its database is not beside the manifest: {}",
            path.display()
        );
        assert!(path.ends_with("test-pipeline.duckdb"), "{}", path.display());
        assert!(m.steps.is_empty());
        assert!(m.assets.is_empty());
    }

    // With no db: the database is <name>.duckdb in arc's data folder, keyed to the
    // directory — the resolution `working_db` makes, not a path beside the manifest.
    #[test]
    fn test_db_path_default() {
        let m = test_manifest("my-proj", vec![]);
        let dir = tempfile::tempdir().unwrap();
        let path = m.db_path(dir.path()).unwrap();
        assert_eq!(
            path,
            crate::working_db::locate("my-proj", dir.path())
                .unwrap()
                .path
        );
        assert!(
            !path.starts_with(dir.path().canonicalize().unwrap()),
            "{}",
            path.display()
        );
    }

    // Explicit db field overrides the default path.
    #[test]
    fn test_db_path_explicit() {
        let mut m = test_manifest("my-proj", vec![]);
        m.db = Some("custom.duckdb".to_string());
        let path = m.db_path(Path::new("/tmp/project")).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/project/custom.duckdb"));
    }

    // Duplicate step names are rejected during validation.
    #[test]
    fn test_validate_duplicate_step_names() {
        let m = test_manifest("test", vec![sql_step("a", "a.sql"), sql_step("a", "b.sql")]);
        let err = m.validate().unwrap_err();
        assert!(err.to_string().contains("duplicate step name"));
    }

    // Step with both sql and command is rejected.
    #[test]
    fn test_validate_step_both_fields() {
        let m = test_manifest(
            "test",
            vec![Step {
                name: "bad".to_string(),
                sql: Some("a.sql".to_string()),
                description: None,
                stage: None,
                group: None,
                tags: Vec::new(),
                command: Some("echo hi".to_string()),
                produces: vec![],
                depends_on: vec![],
                preconditions: vec![],
                op: None,
                with: None,
                output: None,
                retry: None,
                timeout_sec: None,
                check: None,
                measure: None,
                risk: None,
                severity: None,
                connection: None,
                extensions: vec![],
                secrets: vec![],
                steps: None,
                for_each: None,
                only_if: None,
                wait: None,
            }],
        );
        let err = m.validate().unwrap_err();
        assert!(err.to_string().contains("not several"));
    }

    // Step with neither sql nor command is rejected.
    #[test]
    fn test_validate_step_neither_field() {
        let m = test_manifest(
            "test",
            vec![Step {
                name: "bad".to_string(),
                sql: None,
                description: None,
                stage: None,
                group: None,
                tags: Vec::new(),
                command: None,
                produces: vec![],
                depends_on: vec![],
                preconditions: vec![],
                op: None,
                with: None,
                output: None,
                retry: None,
                timeout_sec: None,
                check: None,
                measure: None,
                risk: None,
                severity: None,
                connection: None,
                extensions: vec![],
                secrets: vec![],
                steps: None,
                for_each: None,
                only_if: None,
                wait: None,
            }],
        );
        let err = m.validate().unwrap_err();
        assert!(err.to_string().contains("must have one of"));
    }

    // Missing arcform.yaml produces a clear error.
    #[test]
    fn test_load_missing_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let err = Manifest::load(dir.path()).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    // Valid manifest loads and parses correctly.
    #[test]
    fn test_load_valid_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nengine: duckdb\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        let m = Manifest::load(dir.path()).unwrap();
        assert_eq!(m.name, "test");
        assert_eq!(m.steps.len(), 1);
    }

    // Malformed YAML produces a parse error.
    #[test]
    fn test_load_malformed_yaml() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("arcform.yaml"), "{{{{invalid").unwrap();
        let err = Manifest::load(dir.path()).unwrap_err();
        assert!(err.to_string().contains("parse"));
    }

    // has_sql_steps gates whether preflight is called.
    #[test]
    fn test_has_sql_steps() {
        let m = test_manifest("test", vec![cmd_step("cmd", "echo hi")]);
        assert!(!m.has_sql_steps());
    }

    // Steps maintain declaration order (Vec, not HashMap).
    #[test]
    fn test_sequential_order_preserved() {
        let m = test_manifest(
            "test",
            vec![
                sql_step("c", "c.sql"),
                sql_step("a", "a.sql"),
                sql_step("b", "b.sql"),
            ],
        );
        let names: Vec<&str> = m.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["c", "a", "b"]);
    }

    // Command steps parse produces and depends_on from YAML.
    #[test]
    fn test_command_step_with_asset_fields() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: export
    command: "duckdb db.duckdb -c \"COPY customers TO 'out.csv'\""
    produces:
      - customers_csv
    depends_on:
      - customers
"#;
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        let m = Manifest::load(dir.path()).unwrap();
        assert_eq!(m.steps[0].produces, vec!["customers_csv"]);
        assert_eq!(m.steps[0].depends_on, vec!["customers"]);
    }

    // Top-level assets section parses correctly.
    #[test]
    fn test_assets_override_section() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
name: test
steps:
  - name: load
    sql: models/load.sql
assets:
  customers:
    produced_by: load
    depends_on:
      - raw_data
      - lookups
"#;
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        let m = Manifest::load(dir.path()).unwrap();
        let asset = m.assets.get("customers").expect("asset should exist");
        assert_eq!(asset.produced_by, "load");
        assert_eq!(asset.depends_on, vec!["raw_data", "lookups"]);
    }

    // Manifest without asset fields works identically to v0.1.
    #[test]
    fn test_v1_manifest_backwards_compatible() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        let m = Manifest::load(dir.path()).unwrap();
        assert!(m.steps[0].produces.is_empty());
        assert!(m.steps[0].depends_on.is_empty());
        assert!(m.assets.is_empty());
    }

    // Manifest with engine_version parses correctly.
    #[test]
    fn test_lrp_manifest_with_engine_version() {
        let dir = tempfile::tempdir().unwrap();
        let yaml =
            "name: test\nengine_version: '>=1.5'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        let m = Manifest::load(dir.path()).unwrap();
        assert_eq!(m.engine_version, Some(">=1.5".to_string()));
    }

    // Manifest without engine_version is backwards compatible.
    #[test]
    fn test_lrp_manifest_without_engine_version() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        let m = Manifest::load(dir.path()).unwrap();
        assert!(m.engine_version.is_none());
    }

    // Invalid engine_version syntax is rejected.
    #[test]
    fn test_lrp_invalid_engine_version_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let yaml =
            "name: test\nengine_version: 'banana'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        let err = Manifest::load(dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("engine_version"),
            "error should mention engine_version: {msg}"
        );
        assert!(
            msg.contains("banana"),
            "error should show the invalid value: {msg}"
        );
    }

    // arc init scaffolds engine_version.
    #[test]
    fn test_lrp_init_scaffolds_engine_version() {
        let m = Manifest::new_project("test-pipeline");
        assert!(
            m.engine_version.is_some(),
            "new_project should include engine_version"
        );
        let ev = m.engine_version.unwrap();
        assert!(!ev.is_empty(), "engine_version should not be empty");
        // Should be a valid semver constraint.
        assert!(
            semver::VersionReq::parse(&ev).is_ok(),
            "engine_version '{}' should be valid semver",
            ev
        );
    }

    #[test]
    fn a_time_limit_no_clock_can_hold_is_refused() {
        let step_limit = |limit: &str| {
            format!("name: p\nsteps:\n  - name: s\n    command: echo\n    timeout_sec: {limit}\n")
        };
        let run_limit = |limit: &str| {
            format!("name: p\ntimeout_sec: {limit}\nsteps:\n  - name: s\n    command: echo\n")
        };
        for limit in ["-1", "-0.5", ".nan", ".inf", "-.inf", "1e30", "1.8e19"] {
            for (yaml, place) in [
                (step_limit(limit), "step 's': timeout_sec"),
                (run_limit(limit), "invalid manifest: timeout_sec"),
            ] {
                let err = Manifest::from_yaml_str(&yaml).unwrap_err().to_string();
                assert!(err.contains(place), "{limit}: {err}");
            }
        }
        for limit in ["0", "0.5", "86400"] {
            Manifest::from_yaml_str(&step_limit(limit)).unwrap();
            Manifest::from_yaml_str(&run_limit(limit)).unwrap();
        }
    }

    const PIN: &str = "e097b5dfe9ba6de62b87791857cf7f173049f3dc3ec4ad5b32deeca0d3fddacc";

    #[test]
    fn extensions_reads_a_pin_per_extension_version_and_platform() {
        let manifest = Manifest::from_yaml_str(&format!(
            "name: p\nengine_version: \">=1.5\"\nextensions:\n  mlpack:\n    v1.5.5:\n      linux_amd64: {PIN}\n"
        ))
        .unwrap();
        assert_eq!(
            manifest.extensions["mlpack"]["v1.5.5"]["linux_amd64"], PIN,
            "{:?}",
            manifest.extensions
        );
    }

    #[test]
    fn a_pin_that_is_not_a_sha256_is_refused_naming_its_path() {
        for bad in [
            &PIN[1..],
            &PIN.to_uppercase(),
            &format!("{}g", &PIN[1..]),
            "sha256:e097",
        ] {
            let err = Manifest::from_yaml_str(&format!(
                "name: p\nextensions:\n  mlpack:\n    v1.5.5:\n      linux_amd64: '{bad}'\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("extensions.mlpack.v1.5.5.linux_amd64")
                    && err.contains("not a SHA-256"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn a_manifest_with_no_pin_writes_no_extensions_key() {
        let yaml = serde_yaml::to_string(&Manifest::new_project("p")).unwrap();
        assert!(!yaml.contains("extensions"), "{yaml}");
    }

    /// The lines of `yaml` that begin `db`, the way an author reading the file sees them.
    fn db_lines(yaml: &str) -> Vec<&str> {
        yaml.lines().filter(|l| l.starts_with("db")).collect()
    }

    #[test]
    fn a_manifest_with_no_db_is_written_without_the_key() {
        let mut m = Manifest::new_project("p");
        assert_eq!(m.db, None);
        let yaml = serde_yaml::to_string(&m).unwrap();
        assert_eq!(db_lines(&yaml), Vec::<&str>::new(), "no db line: {yaml}");

        // Every other unset optional key is written as it was: this change is one key.
        assert!(yaml.contains("timeout_sec: null\n"), "{yaml}");
        assert!(yaml.contains("defaults: null\n"), "{yaml}");

        m.db = Some("work.duckdb".to_string());
        let yaml = serde_yaml::to_string(&m).unwrap();
        assert_eq!(db_lines(&yaml), vec!["db: work.duckdb"], "{yaml}");
    }

    #[test]
    fn a_manifest_written_with_db_null_or_a_path_loads_as_written() {
        let head = "name: p\nengine: duckdb\nengine_version: '>=1.0'\n";
        let tail = "params: {}\ndotenv: []\nsteps: []\nassets: {}\n";

        // Written by an arc before the key was left out, or by hand: `db: null` is unset.
        let unset = Manifest::from_yaml_str(&format!("{head}db: null\n{tail}")).unwrap();
        assert_eq!(unset.db, None);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            unset.db_path(dir.path()).unwrap(),
            crate::working_db::locate("p", dir.path()).unwrap().path
        );

        // No key at all reads the same way.
        let absent = Manifest::from_yaml_str(&format!("{head}{tail}")).unwrap();
        assert_eq!(absent.db, None);

        // An explicit path is that path, and its resolution follows it.
        let named = Manifest::from_yaml_str(&format!("{head}db: state/p.db\n{tail}")).unwrap();
        assert_eq!(named.db.as_deref(), Some("state/p.db"));
        assert_eq!(
            named.db_path(Path::new("/tmp/project")).unwrap(),
            PathBuf::from("/tmp/project/state/p.db")
        );
    }

    fn outputs_error(outputs: &str) -> String {
        Manifest::from_yaml_str(&format!("name: p\noutputs:\n{outputs}"))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn outputs_parse() {
        let manifest = Manifest::from_yaml_str(
            "name: p\noutputs:\n  - build/out.parquet\n  - datapackage.json\n",
        )
        .unwrap();
        assert_eq!(manifest.outputs, ["build/out.parquet", "datapackage.json"]);
        let none = Manifest::from_yaml_str("name: p\n").unwrap();
        assert!(none.outputs.is_empty());
        assert!(
            !serde_yaml::to_string(&none).unwrap().contains("outputs"),
            "an empty list is left out of a written manifest"
        );
    }

    #[test]
    fn outputs_refuse_absolute() {
        let err = outputs_error("  - /etc/passwd\n");
        assert!(
            err.contains("'/etc/passwd'") && err.contains("absolute"),
            "{err}"
        );
    }

    #[test]
    fn outputs_refuse_parent_and_dot() {
        for (bad, why) in [
            ("../secret", "'..'"),
            ("build/../../x", "'..'"),
            ("./build/out.csv", "'.'"),
            ("build/./out.csv", "'.'"),
            ("build//out.csv", "empty"),
            ("/", "empty"),
        ] {
            let err = outputs_error(&format!("  - '{bad}'\n"));
            assert!(
                err.contains(&format!("'{bad}'")) && err.contains(why),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn outputs_refuse_duplicates() {
        let err = outputs_error("  - build/parts\n  - build/parts/\n");
        assert!(
            err.contains("'build/parts/'") && err.contains("twice"),
            "{err}"
        );
    }

    #[test]
    fn outputs_refuse_nesting() {
        for (first, second) in [
            ("build/parts", "build/parts/a.txt"),
            ("build/parts/a.txt", "build/parts/"),
        ] {
            let err = outputs_error(&format!("  - {first}\n  - {second}\n"));
            assert!(
                err.contains(&format!("'{second}'"))
                    && err.contains(&format!("'{}'", first.trim_end_matches('/')))
                    && err.contains("inside"),
                "{err}"
            );
        }
        let ok = Manifest::from_yaml_str("name: p\noutputs:\n  - build/parts\n  - build/parts2\n");
        assert!(ok.is_ok(), "siblings load: {ok:?}");
    }

    #[test]
    fn outputs_refuse_run_state() {
        for bad in [
            "build/.arcform",
            "build/.arcform/runs/x.json",
            "build",
            "build/",
        ] {
            let err = outputs_error(&format!("  - '{bad}'\n"));
            assert!(
                err.contains(&format!("'{bad}'")) && err.contains("run state"),
                "{bad}: {err}"
            );
        }
    }

    fn load_err(yaml: &str) -> String {
        Manifest::from_yaml_str(yaml).unwrap_err().to_string()
    }

    fn check_yaml(extra: &str) -> String {
        format!("name: p\nsteps:\n  - name: a\n    check: checks/a.sql\n{extra}")
    }

    #[test]
    fn a_check_step_loads_with_risk_and_default_severity() {
        let m = Manifest::from_yaml_str(&check_yaml("    risk: x\n")).unwrap();
        let step = &m.steps[0];
        assert!(step.is_check() && !step.is_measure());
        assert_eq!(step.severity_or_default(), Severity::Error);
        assert_eq!(step.sql_file(), Some("checks/a.sql"));
    }

    #[test]
    fn a_check_without_risk_is_refused() {
        assert!(load_err(&check_yaml("")).contains("step 'a': a check needs risk:"));
    }

    #[test]
    fn an_empty_or_multiline_risk_is_refused() {
        assert!(
            load_err(&check_yaml("    risk: \"\"\n")).contains("risk: must be one non-empty line")
        );
        assert!(
            load_err(&check_yaml("    risk: \"a\\nb\"\n"))
                .contains("risk: must be one non-empty line")
        );
    }

    #[test]
    fn severity_warn_loads_and_other_values_are_refused() {
        let m = Manifest::from_yaml_str(&check_yaml("    risk: x\n    severity: warn\n")).unwrap();
        assert_eq!(m.steps[0].severity_or_default(), Severity::Warn);
        assert_eq!(Severity::Warn.as_str(), "warn");
        assert!(matches!(
            Manifest::from_yaml_str(&check_yaml("    risk: x\n    severity: info\n")),
            Err(Error::ManifestParse(_))
        ));
    }

    #[test]
    fn risk_or_severity_on_a_non_check_is_refused() {
        for arm in ["sql: a.sql", "measure: m.sql"] {
            let risk = format!("name: p\nsteps:\n  - name: a\n    {arm}\n    risk: x\n");
            assert!(load_err(&risk).contains("only a check step takes risk:"));
            let sev = format!("name: p\nsteps:\n  - name: a\n    {arm}\n    severity: warn\n");
            assert!(load_err(&sev).contains("only a check step takes severity:"));
        }
    }

    #[test]
    fn check_and_measure_count_as_step_arms() {
        let both = "name: p\nsteps:\n  - name: a\n    sql: a.sql\n    check: c.sql\n    risk: x\n";
        assert!(
            load_err(both)
                .contains("must have exactly one of 'sql', 'command', 'op', 'check', 'measure' or 'wait', not several")
        );
        let none = "name: p\nsteps:\n  - name: a\n";
        assert!(
            load_err(none)
                .contains("must have one of 'sql', 'command', 'op', 'check', 'measure' or 'wait', or hold steps of its own")
        );
    }

    #[test]
    fn check_and_measure_refuse_produces_output_and_preconditions() {
        let cases = [
            ("check: c.sql\n    risk: x", "produces: [t]", "produces"),
            ("check: c.sql\n    risk: x", "output: o", "output"),
            ("measure: m.sql", "produces: [t]", "produces"),
            ("measure: m.sql", "output: o", "output"),
            (
                "measure: m.sql",
                "preconditions:\n      - command: 'true'",
                "preconditions",
            ),
        ];
        for (arm, extra, field) in cases {
            let yaml = format!("name: p\nsteps:\n  - name: a\n    {arm}\n    {extra}\n");
            let err = load_err(&yaml);
            assert!(err.contains(&format!("cannot declare {field}")), "{err}");
        }
    }

    #[test]
    fn a_step_name_with_a_colon_is_refused() {
        let yaml = "name: p\nsteps:\n  - name: 'table:x'\n    sql: a.sql\n";
        assert!(load_err(yaml).contains("cannot contain ':'"));
    }

    #[test]
    fn measure_history_defaults_to_30_runs_and_reads_runs_or_since() {
        let load = |extra: &str| Manifest::from_yaml_str(&format!("name: p\n{extra}"));
        let window = |extra: &str| load(extra).unwrap().measure_history.window;
        assert_eq!(window(""), HistoryWindow::Runs(30));
        assert!(load("").unwrap().measure_history.ignore_params.is_empty());
        assert_eq!(
            window("measure_history: { runs: 5 }\n"),
            HistoryWindow::Runs(5)
        );
        assert_eq!(
            window("measure_history: { since: 90d }\n"),
            HistoryWindow::Since(std::time::Duration::from_secs(90 * 86_400))
        );
        for bad in [
            "measure_history: { runs: 0 }\n",
            "measure_history: { since: soon }\n",
            "measure_history: { since: 0s }\n",
            "measure_history: { runs: 5, since: 90d }\n",
            "measure_history: {}\n",
        ] {
            assert!(load(bad).is_err(), "{bad} should be refused");
        }
    }

    // `ignore_params:` names declared parameters, alone (keeping the default window) or
    // beside a window; a name no `params:` declares is refused, since it would ignore nothing.
    #[test]
    fn measure_history_ignore_params_names_declared_parameters() {
        let load = |extra: &str| {
            Manifest::from_yaml_str(&format!(
                "name: p\nparams:\n  as_of: {{}}\n  release: {{}}\n{extra}"
            ))
        };
        let alone = load("measure_history: { ignore_params: [as_of] }\n")
            .unwrap()
            .measure_history;
        assert_eq!(alone.window, HistoryWindow::Runs(30));
        assert_eq!(alone.ignore_params, ["as_of"]);
        let beside = load("measure_history: { since: 90d, ignore_params: [as_of, release] }\n")
            .unwrap()
            .measure_history;
        assert_eq!(
            beside.window,
            HistoryWindow::Since(std::time::Duration::from_secs(90 * 86_400))
        );
        assert_eq!(beside.ignore_params, ["as_of", "release"]);
        let err = load("measure_history: { ignore_params: [asof] }\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("measure_history.ignore_params: 'asof' is not a declared parameter"),
            "{err}"
        );
    }

    /// A manifest written back keeps the window as its author wrote it.
    #[test]
    fn measure_history_round_trips_as_written() {
        for (written, expected) in [
            ("measure_history: { since: 90d }\n", "since: 90d"),
            ("measure_history: { since: 12h }\n", "since: 12h"),
            ("measure_history: { since: 90m }\n", "since: 1h 30m"),
            ("measure_history: { runs: 5 }\n", "runs: 5"),
            (
                "params:\n  as_of: {}\nmeasure_history: { runs: 5, ignore_params: [as_of] }\n",
                "ignore_params:\n  - as_of",
            ),
        ] {
            let m = Manifest::from_yaml_str(&format!("name: p\n{written}")).unwrap();
            let yaml = serde_yaml::to_string(&m).unwrap();
            assert!(yaml.contains(expected), "{written} wrote {yaml}");
            let again = Manifest::from_yaml_str(&yaml).unwrap();
            assert_eq!(again.measure_history, m.measure_history, "{yaml}");
        }
    }

    #[test]
    fn notify_names_its_variables_and_sends_on_warn_and_fail_by_default() {
        let m = Manifest::from_yaml_str("name: p\nnotify:\n  webhook: ARC_NOTIFY_URL\n").unwrap();
        assert_eq!(
            m.notify,
            Some(Notify {
                webhook: "ARC_NOTIFY_URL".into(),
                secret: None,
                on: vec![NotifyOn::Warn, NotifyOn::Fail],
            })
        );
        let m = Manifest::from_yaml_str(
            "name: p\nnotify:\n  webhook: HOOK\n  secret: SIGN\n  on: [pass, fail]\n",
        )
        .unwrap();
        let notify = m.notify.unwrap();
        assert_eq!(notify.secret.as_deref(), Some("SIGN"));
        assert_eq!(notify.on, vec![NotifyOn::Pass, NotifyOn::Fail]);
    }

    #[test]
    fn notify_refuses_a_value_in_place_of_a_variable_without_repeating_it() {
        for (yaml, field) in [
            ("webhook: https://hooks.example/abc", "webhook"),
            ("webhook: HOOK\n  secret: whsec_c2VjcmV0+/=", "secret"),
        ] {
            let err = Manifest::from_yaml_str(&format!("name: p\nnotify:\n  {yaml}\n"))
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("notify.{field} must name")), "{err}");
            assert!(
                !err.contains("hooks.example") && !err.contains("whsec_"),
                "{err}"
            );
        }
    }

    #[test]
    fn notify_refuses_an_empty_on_and_an_unknown_status() {
        let err = Manifest::from_yaml_str("name: p\nnotify:\n  webhook: H\n  on: []\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("notify.on is empty"), "{err}");
        assert!(
            Manifest::from_yaml_str("name: p\nnotify:\n  webhook: H\n  on: [always]\n").is_err()
        );
        assert!(Manifest::from_yaml_str("name: p\nnotify:\n  webhook: H\n  url: x\n").is_err());
    }

    #[test]
    fn check_samples_defaults_to_true() {
        assert!(Manifest::from_yaml_str("name: p\n").unwrap().check_samples);
        let off = Manifest::from_yaml_str("name: p\ncheck_samples: false\n").unwrap();
        assert!(!off.check_samples);
    }

    #[test]
    fn a_hook_cannot_be_a_check() {
        let yaml = "name: p\nhooks:\n  on_exit:\n    name: h\n    check: c.sql\n    risk: x\n";
        assert!(load_err(yaml).contains("hooks.on_exit: must have either 'sql' or 'command'"));
        let with_sql = "name: p\nhooks:\n  on_exit:\n    name: h\n    sql: a.sql\n    check: c.sql\n    risk: x\n";
        assert!(load_err(with_sql).contains("hooks.on_exit: hooks cannot be a check or measure"));
        let measure =
            "name: p\nhooks:\n  on_exit:\n    name: h\n    sql: a.sql\n    measure: m.sql\n";
        assert!(load_err(measure).contains("hooks cannot be a check or measure"));
        let risk = "name: p\nhooks:\n  on_exit:\n    name: h\n    sql: a.sql\n    risk: x\n";
        assert!(load_err(risk).contains("hooks.on_exit: hooks cannot have risk or severity"));
    }

    #[test]
    fn null_declarations_load_as_empty() {
        let yaml = "\
name: p
steps:
  - name: s
    command: echo hi
    depends_on:
    produces: null
";
        let m = Manifest::from_yaml_str(yaml).unwrap();
        assert!(m.steps[0].depends_on.is_empty());
        assert!(m.steps[0].produces.is_empty());
    }

    const TARGETED: &str = "name: p\ndb: run.duckdb\nparams:\n  prefix:\n    default: local/\n  day: {}\ndotenv: [.env]\ntargets:\n  staging:\n    db: staging.duckdb\n    params:\n      prefix: staging/\n  prod:\n    db: prod.duckdb\n    dotenv: [.env.prod]\n    params:\n      prefix: \"\"\n    publish: required\n";

    // A target replaces the dotenv list and the database when it names them, gives its
    // parameters a value, and says whether its runs must publish.
    #[test]
    fn selecting_a_target_applies_its_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::from_yaml_str(TARGETED).unwrap();
        m.select_target(dir.path(), Some("prod")).unwrap();
        assert_eq!(m.selected_target.as_deref(), Some("prod"));
        assert_eq!(m.dotenv, vec![".env.prod".to_string()]);
        assert_eq!(
            m.db_path(dir.path()).unwrap(),
            dir.path().join("prod.duckdb")
        );
        assert_eq!(m.params["prefix"].target_value.as_deref(), Some(""));
        assert_eq!(m.params["day"].target_value, None);
        assert!(m.publish_required());

        let mut m = Manifest::from_yaml_str(TARGETED).unwrap();
        m.select_target(dir.path(), Some("staging")).unwrap();
        assert_eq!(
            m.dotenv,
            vec![".env".to_string()],
            "no dotenv: keeps the top-level list"
        );
        assert!(!m.publish_required());

        let mut m = Manifest::from_yaml_str(TARGETED).unwrap();
        m.select_target(dir.path(), None).unwrap();
        assert_eq!(m.selected_target, None);
        assert_eq!(
            m.db_path(dir.path()).unwrap(),
            dir.path().join("run.duckdb")
        );
        assert!(!m.publish_required());
    }

    // A reader on no target loads a manifest whose target shares the top-level database;
    // a reader on that target is refused, as a run on it is.
    #[test]
    fn loading_on_no_target_skips_the_shared_database_check() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: p\ndb: run.duckdb\ntargets:\n  prod: {}\nsteps: []\n",
        )
        .unwrap();
        let m = Manifest::load_on_target(dir.path(), None).unwrap();
        assert_eq!(
            m.db_path(dir.path()).unwrap(),
            dir.path().join("run.duckdb")
        );
        let err = Manifest::load_on_target(dir.path(), Some("prod"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("would share the database"), "{err}");
    }

    // A target the manifest does not declare is refused, naming the ones it does.
    #[test]
    fn an_undeclared_target_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::from_yaml_str(TARGETED).unwrap();
        let err = m
            .select_target(dir.path(), Some("qa"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'qa' is not declared") && err.contains("staging, prod"),
            "{err}"
        );
        let mut m = Manifest::from_yaml_str("name: p\ndb: a.duckdb\n").unwrap();
        let err = m
            .select_target(dir.path(), Some("prod"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("declares no targets"), "{err}");
    }

    // Load refuses a target name that cannot be part of a file name, a parameter no
    // `params:` declares, an empty db and an unknown key.
    #[test]
    fn target_shapes_are_checked_at_load() {
        for (yaml, expect) in [
            ("name: p\ntargets:\n  Prod: {}\n", "lower-case letter"),
            ("name: p\ntargets:\n  ../x: {}\n", "lower-case letter"),
            (
                "name: p\ntargets:\n  prod:\n    params:\n      nope: x\n",
                "not a declared parameter",
            ),
            (
                "name: p\ntargets:\n  prod:\n    db: \"\"\n",
                "cannot be empty",
            ),
        ] {
            let err = Manifest::from_yaml_str(yaml).unwrap_err().to_string();
            assert!(err.contains(expect), "{yaml}: {err}");
        }
        assert!(
            Manifest::from_yaml_str("name: p\ntargets:\n  prod:\n    schedule: daily\n").is_err()
        );
        assert!(
            Manifest::from_yaml_str("name: p\ntargets:\n  prod:\n    publish: always\n").is_err()
        );
    }

    // Two targets, or a target and a run on none, that resolve to one database file are
    // refused, whichever target is chosen, also when one path reaches it through a link.
    #[test]
    fn targets_never_share_a_database() {
        let dir = tempfile::tempdir().unwrap();
        // A top-level db: and a target that names none share it.
        let mut m =
            Manifest::from_yaml_str("name: p\ndb: run.duckdb\ntargets:\n  prod: {}\n").unwrap();
        let err = m.select_target(dir.path(), None).unwrap_err().to_string();
        assert!(err.contains("(no target) and prod would share"), "{err}");
        // Two targets naming one file by two spellings.
        let mut m = Manifest::from_yaml_str(
            "name: p\ndb: run.duckdb\ntargets:\n  a:\n    db: x.duckdb\n  b:\n    db: ./sub/../x.duckdb\n",
        )
        .unwrap();
        let err = m
            .select_target(dir.path(), Some("a"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("a and b would share"), "{err}");
        // Through a symbolic link to the directory.
        #[cfg(unix)]
        {
            std::fs::create_dir(dir.path().join("real")).unwrap();
            std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
            let mut m = Manifest::from_yaml_str(
                "name: p\ndb: run.duckdb\ntargets:\n  a:\n    db: real/x.duckdb\n  b:\n    db: link/x.duckdb\n",
            )
            .unwrap();
            let err = m.select_target(dir.path(), None).unwrap_err().to_string();
            assert!(err.contains("a and b would share"), "{err}");
        }
    }

    // With no db: anywhere, each target gets `<name>.<target>.duckdb` in arc's data
    // folder, apart from the untargeted `<name>.duckdb`. Locating writes nothing.
    #[test]
    fn a_target_without_db_gets_its_own_file_in_the_data_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Manifest::from_yaml_str("name: p\ntargets:\n  prod: {}\n").unwrap();
        let untargeted = m.db_path(dir.path()).unwrap();
        m.select_target(dir.path(), Some("prod")).unwrap();
        let prod = m.db_path(dir.path()).unwrap();
        assert!(untargeted.ends_with("p.duckdb"), "{}", untargeted.display());
        assert!(prod.ends_with("p.prod.duckdb"), "{}", prod.display());
        assert_eq!(untargeted.parent(), prod.parent());
    }

    // `retry.on` reads exit codes and named kinds of failure, and refuses exit code 0 and
    // out-of-range jitter and caps.
    #[test]
    fn retry_on_parses_and_is_checked() {
        let m = Manifest::from_yaml_str(
            "name: p\ndefaults:\n  retry:\n    max_attempts: 3\n    max_backoff_sec: 30\n    jitter: 0.2\n    on: [75, io, timeout]\n",
        )
        .unwrap();
        let retry = m.defaults.unwrap().retry.unwrap();
        assert_eq!(retry.max_backoff_sec, Some(30.0));
        assert_eq!(retry.jitter, 0.2);
        assert_eq!(
            retry.on,
            vec![
                RetryOn::ExitCode(75),
                RetryOn::Class(RetryClass::Io),
                RetryOn::Class(RetryClass::Timeout)
            ]
        );
        for (bad, expect) in [
            ("on: [0]", "exit code 0 is success"),
            ("jitter: 1.5", "between 0 and 1"),
            ("max_backoff_sec: -1", ">= 0"),
        ] {
            let yaml = format!("name: p\ndefaults:\n  retry:\n    max_attempts: 2\n    {bad}\n");
            let err = Manifest::from_yaml_str(&yaml).unwrap_err().to_string();
            assert!(err.contains(expect), "{bad}: {err}");
        }
        assert!(
            Manifest::from_yaml_str(
                "name: p\ndefaults:\n  retry:\n    max_attempts: 2\n    on: [sometimes]\n"
            )
            .is_err()
        );
    }

    // Without `on:` every retryable failure is retried; with it, only a matching exit
    // code, a timeout when `timeout` is named, or DuckDB's error type for a named kind.
    #[test]
    fn retry_on_decides_which_failures_retry() {
        let policy = |on: Vec<RetryOn>| RetryPolicy {
            max_attempts: 3,
            backoff_sec: 0.0,
            max_backoff_sec: None,
            jitter: 0.0,
            on,
        };
        let any = policy(vec![]);
        assert!(any.retries(Some(1), "Binder Error: no column"));
        assert!(any.retries(None, ""));

        let codes = policy(vec![RetryOn::ExitCode(75)]);
        assert!(codes.retries(Some(75), ""));
        assert!(!codes.retries(Some(1), ""));
        assert!(!codes.retries(None, ""), "a timeout is not an exit code");

        let io = policy(vec![
            RetryOn::Class(RetryClass::Io),
            RetryOn::Class(RetryClass::OutOfMemory),
        ]);
        assert!(io.retries(
            Some(1),
            "IO Error: Could not connect to server\n\nLINE 1: select"
        ));
        assert!(io.retries(Some(1), "Error: IO Error: No files found"));
        assert!(io.retries(Some(1), "Out of Memory Error: failed to allocate"));
        assert!(!io.retries(
            Some(1),
            "Binder Error: Referenced column \"IO Error:\" not found"
        ));
        // An operator puts its context before DuckDB's message on the same line.
        assert!(io.retries(
            Some(1),
            "ducklake_write: attach the catalog: IO Error: Could not connect"
        ));
        assert!(!io.retries(
            Some(1),
            "parquet_export: Binder Error: no column \"x\": IO Error: never"
        ));
        assert!(!io.retries(Some(1), "fetch failed: 'quoted: IO Error: text'"));
        assert!(!io.retries(Some(1), "fetch failed: got 'quoted: IO Error: text'"));
        for possessive in [
            "ducklake_write: read the catalogue's snapshots: IO Error: Could not connect",
            "ducklake_write: read the descriptors' changes: IO Error: Could not connect",
        ] {
            assert!(io.retries(Some(1), possessive), "{possessive}");
        }
        assert!(!io.retries(Some(1), "the step failed"));
        assert!(!io.retries(None, ""));

        let timeout = policy(vec![RetryOn::Class(RetryClass::Timeout)]);
        assert!(timeout.retries(None, ""));
        assert!(!timeout.retries(Some(1), "IO Error: x"));
    }

    #[test]
    fn inputs_validation_accepts_file_and_directory_and_defaults_required_true() {
        let yaml = "\
name: child
inputs:
  raw:
    path: build/raw.csv
  parts:
    path: build/parts
    required: false
    kind: directory
";
        let manifest = Manifest::from_yaml_str(yaml).expect("valid inputs must load");
        assert_eq!(manifest.inputs.len(), 2);
        let raw = &manifest.inputs["raw"];
        assert_eq!(raw.path, "build/raw.csv");
        assert!(raw.required, "required defaults to true");
        assert_eq!(raw.kind, InputKind::File, "kind defaults to file");

        let parts = &manifest.inputs["parts"];
        assert_eq!(parts.path, "build/parts");
        assert!(!parts.required);
        assert_eq!(parts.kind, InputKind::Directory);

        let empty = Manifest::from_yaml_str("name: plain\n").unwrap();
        assert!(empty.inputs.is_empty());
        assert!(
            !serde_yaml::to_string(&empty).unwrap().contains("inputs"),
            "empty inputs map must be omitted when serialising"
        );
    }

    #[test]
    fn inputs_validation_refuses_bad_slot_name_bad_path_duplicates_and_producer_collision() {
        for (bad_slot, yaml) in [
            (
                "BadName",
                "name: child\ninputs:\n  BadName:\n    path: build/raw.csv\n",
            ),
            (
                "1bad",
                "name: child\ninputs:\n  1bad:\n    path: build/raw.csv\n",
            ),
        ] {
            let err = Manifest::from_yaml_str(yaml)
                .expect_err(&format!("slot {bad_slot} must be refused"))
                .to_string();
            assert!(err.contains(bad_slot), "{err}");
        }

        for bad_path in [
            "",
            "../x",
            "/abs",
            "./build/x.csv",
            "build",
            "build/.arcform/x",
        ] {
            let yaml = format!("name: child\ninputs:\n  raw:\n    path: '{bad_path}'\n");
            assert!(
                Manifest::from_yaml_str(&yaml).is_err(),
                "path '{bad_path}' must be refused"
            );
        }

        let dup_paths = "\
name: child
inputs:
  first:
    path: build/raw.csv
  second:
    path: build/raw.csv/
";
        assert!(
            Manifest::from_yaml_str(dup_paths).is_err(),
            "duplicate input paths across slots must be refused"
        );

        let nested_paths = "\
name: child
inputs:
  dir_in:
    path: build/dir
    kind: directory
  file_in:
    path: build/dir/a.csv
";
        assert!(
            Manifest::from_yaml_str(nested_paths).is_err(),
            "nested input paths across slots must be refused"
        );

        let cmd_collision = "\
name: child
inputs:
  raw:
    path: build/raw.csv
steps:
  - name: fetch
    command: echo ok
    produces: [build/raw.csv]
";
        let err = Manifest::from_yaml_str(cmd_collision)
            .expect_err("input colliding with step produces: must be refused")
            .to_string();
        assert!(
            err.contains("build/raw.csv") && err.contains("fetch"),
            "{err}"
        );

        let op_collision = "\
name: child
inputs:
  raw:
    path: build/out.parquet
steps:
  - name: export
    op: parquet_export@1
    with:
      input: t
      dest: build/out.parquet
";
        let err = Manifest::from_yaml_str(op_collision)
            .expect_err("input colliding with op produces must be refused")
            .to_string();
        assert!(
            err.contains("build/out.parquet") && err.contains("export"),
            "{err}"
        );

        let assets_collision = "\
name: child
inputs:
  raw:
    path: build/override.csv
steps:
  - name: gen
    command: echo ok
assets:
  build/override.csv:
    produced_by: gen
";
        let err = Manifest::from_yaml_str(assets_collision)
            .expect_err("input colliding with assets: override must be refused")
            .to_string();
        assert!(
            err.contains("build/override.csv") && err.contains("gen"),
            "{err}"
        );
    }

    #[test]
    fn inputs_validation_refuses_nested_writer_collisions_and_allows_nested_reads() {
        // Step writing inside an input directory must be refused.
        let write_inside_input_dir = "\
name: child
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: summarise
    command: echo ok
    produces: [build/parts/summary.csv]
";
        let err = Manifest::from_yaml_str(write_inside_input_dir)
            .expect_err("step writing inside an input directory must be refused")
            .to_string();
        assert!(
            err.contains("build/parts")
                && err.contains("build/parts/summary.csv")
                && err.contains("summarise"),
            "{err}"
        );

        // Step owning a parent directory containing an input file must be refused.
        let write_parent_of_input_file = "\
name: child
inputs:
  part_a:
    path: build/parts/a.csv
steps:
  - name: unpack
    op: archive_extract@1
    with:
      archive: build/src.zip
      pattern: \".*\\\\.csv$\"
      dest: build/parts
";
        let err = Manifest::from_yaml_str(write_parent_of_input_file)
            .expect_err("step writing parent directory containing an input file must be refused")
            .to_string();
        assert!(
            err.contains("build/parts/a.csv")
                && err.contains("build/parts")
                && err.contains("unpack"),
            "{err}"
        );

        // Reading a file under an input directory stays allowed.
        let read_inside_input_dir = "\
name: child
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: process
    command: echo ok
    depends_on: [build/parts/a.csv]
    produces: [build/out.csv]
";
        Manifest::from_yaml_str(read_inside_input_dir)
            .expect("reading a file under a directory input must remain valid");
    }

    // ------------------------------------------------- stage, group and tags

    #[test]
    fn a_step_reads_its_stage_group_and_tags_and_a_step_without_them_loads_as_before() {
        let yaml = "\
name: p
steps:
  - name: fetch
    op: http_fetch@1
    with: { url: 'https://example.com/a.csv', out: data/a.csv }
  - name: tidy
    command: echo ok
    stage: Shape
    group: ingest/a
    tags: [plumbing, pre-join, plumbing]
  - name: plain
    command: echo ok
    tags:
";
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let [fetch, tidy, plain] = &manifest.steps[..] else {
            panic!("three steps");
        };
        assert_eq!((&fetch.stage, &fetch.group), (&None, &None));
        assert!(fetch.tags.is_empty());
        assert_eq!(tidy.stage.as_deref(), Some("Shape"));
        assert_eq!(tidy.group.as_deref(), Some("ingest/a"));
        assert_eq!(
            tidy.tags,
            ["plumbing", "pre-join"],
            "a repeated tag is read once"
        );
        assert!(plain.tags.is_empty(), "`tags:` with no value is no tags");

        // Serialised, a step with none of them carries none of their keys.
        let written = serde_yaml::to_string(fetch).unwrap();
        for key in ["stage", "group", "tags"] {
            assert!(!written.contains(&format!("{key}:")), "{written}");
        }
    }

    #[test]
    fn a_stage_reads_as_one_of_the_five_lower_cased_else_as_written_else_the_operators() {
        let step = |extra: &str| {
            let yaml = format!("name: p\nsteps:\n  - name: s\n{extra}");
            Manifest::from_yaml_str(&yaml).unwrap().steps.remove(0)
        };
        let fetch = "    op: http_fetch@1\n    with: { url: 'https://example.com/a', out: a }\n";
        assert_eq!(
            step(fetch).resolved_stage(),
            (Some("acquire".to_string()), false)
        );
        assert_eq!(
            step(&format!("{fetch}    stage: PUBLISH\n")).resolved_stage(),
            (Some("publish".to_string()), true),
            "an authored stage wins over the operator's, lower-cased when it is one of the five"
        );
        assert_eq!(
            step("    command: echo\n    stage: ' Validate '\n").resolved_stage(),
            (Some("Validate".to_string()), true),
            "another stage is kept as written, trimmed"
        );
        assert_eq!(
            step("    sql: a.sql\n").resolved_stage(),
            (None, false),
            "arc guesses no SQL step's stage"
        );
        assert_eq!(step("    command: echo\n").resolved_stage(), (None, false));
    }

    #[test]
    fn a_stage_group_or_tag_that_is_not_one_non_empty_line_is_refused() {
        for (what, extra, field) in [
            ("an empty stage", "stage: ''", "stage:"),
            ("a blank group", "group: '  '", "group:"),
            ("a stage of two lines", "stage: \"a\\nb\"", "stage:"),
            ("a group of two lines", "group: \"a\\u2028b\"", "group:"),
            ("an empty tag", "tags: [a, '']", "a tag in tags:"),
            (
                "a tag with a control character",
                "tags: [\"a\\tb\"]",
                "a tag in tags:",
            ),
        ] {
            let as_step = format!("name: p\nsteps:\n  - name: s\n    command: echo\n    {extra}\n");
            let as_hook = format!(
                "name: p\nsteps: []\nhooks:\n  on_init:\n    name: h\n    command: echo\n    {extra}\n"
            );
            for (yaml, named) in [(as_step, "step 's'"), (as_hook, "hooks.on_init")] {
                match Manifest::from_yaml_str(&yaml) {
                    Err(Error::ManifestValidation(msg)) => {
                        assert!(msg.contains(field), "{what}: {msg}");
                        assert!(msg.contains(named), "{what}: {msg}");
                    }
                    other => panic!("{what} on {named}: expected a refusal, got {other:?}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod packs {
    use super::*;
    use crate::edit::{SpecEdit, apply_edits};
    use crate::engine::StepOutput;
    use crate::local_assets::catalogue::{
        PackCatalogue, PackDef, PackFileSpec, PackPolicy, PackRevision, PackSource,
        compute_pack_sha256,
    };
    use crate::operator::{OpAssets, OpContext, Operator, PackRequirement};

    struct TestPinnedOp;
    impl Operator for TestPinnedOp {
        fn name(&self) -> &'static str {
            "test_pinned_op"
        }
        fn version(&self) -> semver::Version {
            semver::Version::new(1, 0, 0)
        }
        fn assets(&self, _with: &serde_yaml::Value) -> Result<OpAssets> {
            Ok(OpAssets::default())
        }
        fn run(&self, _with: &serde_yaml::Value, _ctx: &OpContext) -> Result<StepOutput> {
            unreachable!("not run in validation tests")
        }
        fn required_packs(&self, _with: &serde_yaml::Value) -> Result<Vec<PackRequirement>> {
            Ok(vec![PackRequirement {
                pack_id: "clip-vit-b32".to_string(),
                reason: "text embedding weights".to_string(),
            }])
        }
    }

    struct TestRollingOp;
    impl Operator for TestRollingOp {
        fn name(&self) -> &'static str {
            "test_rolling_op"
        }
        fn version(&self) -> semver::Version {
            semver::Version::new(1, 0, 0)
        }
        fn assets(&self, _with: &serde_yaml::Value) -> Result<OpAssets> {
            Ok(OpAssets::default())
        }
        fn run(&self, _with: &serde_yaml::Value, _ctx: &OpContext) -> Result<StepOutput> {
            unreachable!("not run in validation tests")
        }
        fn required_packs(&self, _with: &serde_yaml::Value) -> Result<Vec<PackRequirement>> {
            Ok(vec![PackRequirement {
                pack_id: "libpostal".to_string(),
                reason: "international address parsing data".to_string(),
            }])
        }
    }

    fn sample_catalogue() -> (PackCatalogue, String, String) {
        let clip_file_hash = "a".repeat(64);
        let clip_pack_sha =
            compute_pack_sha256(&[("model.onnx".to_string(), clip_file_hash.clone())]);
        let libpostal_file_hash = "b".repeat(64);
        let libpostal_pack_sha = compute_pack_sha256(&[(
            "address_parser.dat".to_string(),
            libpostal_file_hash.clone(),
        )]);

        let catalogue = PackCatalogue::from_defs(vec![
            PackDef {
                id: "clip-vit-b32".to_string(),
                name: "CLIP ViT-B/32".to_string(),
                description: "Text and image embeddings".to_string(),
                operators: vec!["test_pinned_op".to_string()],
                connections: Vec::new(),
                policy: PackPolicy::Pinned,
                revisions: vec![PackRevision {
                    rev: "2026-01".to_string(),
                    released_at: "2026-01-15".to_string(),
                    source: PackSource::Files(vec![PackFileSpec {
                        rel_path: "model.onnx".to_string(),
                        url: "https://example.invalid/clip.onnx".to_string(),
                        sha256: clip_file_hash,
                        download_bytes: 150_000_000,
                    }]),
                    pack_sha256: clip_pack_sha.clone(),
                    licence: "MIT".to_string(),
                    attribution_url: "https://example.invalid/clip".to_string(),
                }],
            },
            PackDef {
                id: "libpostal".to_string(),
                name: "International addresses (libpostal)".to_string(),
                description: "Address parsing data".to_string(),
                operators: vec!["test_rolling_op".to_string()],
                connections: Vec::new(),
                policy: PackPolicy::Rolling,
                revisions: vec![PackRevision {
                    rev: "2026-03".to_string(),
                    released_at: "2026-03-01".to_string(),
                    source: PackSource::Files(vec![PackFileSpec {
                        rel_path: "address_parser.dat".to_string(),
                        url: "https://example.invalid/libpostal.dat".to_string(),
                        sha256: libpostal_file_hash,
                        download_bytes: 1_800_000_000,
                    }]),
                    pack_sha256: libpostal_pack_sha.clone(),
                    licence: "MIT".to_string(),
                    attribution_url: "https://example.invalid/libpostal".to_string(),
                }],
            },
        ]);
        (catalogue, clip_pack_sha, libpostal_pack_sha)
    }

    #[test]
    fn manifest_parses_packs_and_rejects_non_hex_sha256() {
        let valid_sha = "a".repeat(64);
        let yaml = format!(
            "name: p\npacks:\n  clip-vit-b32:\n    rev: \"2026-01\"\n    sha256: \"{valid_sha}\"\n"
        );
        let m = Manifest::from_yaml_str(&yaml).expect("valid packs map must parse");
        assert_eq!(
            m.packs.get("clip-vit-b32"),
            Some(&PackPin {
                rev: "2026-01".to_string(),
                sha256: valid_sha,
            })
        );

        for bad_sha in ["not-hex", &"A".repeat(64), &"a".repeat(63), &"g".repeat(64)] {
            let bad_yaml = format!(
                "name: p\npacks:\n  clip-vit-b32:\n    rev: \"2026-01\"\n    sha256: \"{bad_sha}\"\n"
            );
            let err = Manifest::from_yaml_str(&bad_yaml)
                .expect_err("invalid sha256 must fail")
                .to_string();
            assert!(
                err.contains("packs.clip-vit-b32.sha256"),
                "error must name packs.clip-vit-b32.sha256, got: {err}"
            );
        }

        let empty_rev = format!(
            "name: p\npacks:\n  clip-vit-b32:\n    rev: \"   \"\n    sha256: \"{}\"\n",
            "a".repeat(64)
        );
        let err = Manifest::from_yaml_str(&empty_rev)
            .expect_err("blank rev must fail")
            .to_string();
        assert!(
            err.contains("packs.clip-vit-b32.rev"),
            "error must name packs.clip-vit-b32.rev, got: {err}"
        );

        let dotdot_id = format!(
            "name: p\npacks:\n  clip..v2:\n    rev: \"2026-01\"\n    sha256: \"{}\"\n",
            "a".repeat(64)
        );
        let err = Manifest::from_yaml_str(&dotdot_id)
            .expect_err("pack id containing '..' must fail")
            .to_string();
        assert!(
            err.contains("packs.clip..v2") && err.contains("no '..'"),
            "error must explain the '..' rule, got: {err}"
        );

        let no_packs = Manifest::from_yaml_str("name: p\n").unwrap();
        assert!(no_packs.packs.is_empty());
        let serialised = serde_yaml::to_string(&no_packs).unwrap();
        assert!(
            !serialised.contains("packs:"),
            "empty packs map must be omitted when serialising: {serialised}"
        );
    }

    #[test]
    fn manifest_validation_rejects_omitted_pin_for_pinned_policy_pack() {
        let (catalogue, clip_sha, libpostal_sha) = sample_catalogue();
        let pinned_op = TestPinnedOp;
        let rolling_op = TestRollingOp;

        let mut pinned_manifest = Manifest::new_project("p");
        let mut step = Step::new("embed");
        step.op = Some("test_pinned_op@1".to_string());
        pinned_manifest.steps.push(step);

        // Omitting packs: for a Pinned-policy pack must fail naming pack_id and the exact YAML block.
        let reqs = pinned_op.required_packs(&serde_yaml::Value::Null).unwrap();
        let err = pinned_manifest
            .validate_step_packs("embed", &reqs, &catalogue)
            .expect_err("omitted pin for pinned-policy pack must fail")
            .to_string();
        assert!(err.contains("clip-vit-b32"), "{err}");
        let expected_block =
            format!("packs:\n  clip-vit-b32:\n    rev: \"2026-01\"\n    sha256: \"{clip_sha}\"");
        assert!(
            err.contains(&expected_block),
            "error must include exact packs block:\nexpected:\n{expected_block}\ngot:\n{err}"
        );

        // Adding the matching pin passes.
        pinned_manifest.packs.insert(
            "clip-vit-b32".to_string(),
            PackPin {
                rev: "2026-01".to_string(),
                sha256: clip_sha,
            },
        );
        pinned_manifest
            .validate_step_packs("embed", &reqs, &catalogue)
            .expect("matching pin must pass");

        // Mismatched sha256 for a known revision fails naming packs.clip-vit-b32.sha256.
        pinned_manifest.packs.insert(
            "clip-vit-b32".to_string(),
            PackPin {
                rev: "2026-01".to_string(),
                sha256: "f".repeat(64),
            },
        );
        let mismatch_err = pinned_manifest
            .validate_step_packs("embed", &reqs, &catalogue)
            .expect_err("mismatched digest for known rev must fail")
            .to_string();
        assert!(
            mismatch_err.contains("packs.clip-vit-b32.sha256"),
            "{mismatch_err}"
        );

        // Unknown revision passes manifest load so preflight can classify it in unknown_pins.
        pinned_manifest.packs.insert(
            "clip-vit-b32".to_string(),
            PackPin {
                rev: "2027-01".to_string(),
                sha256: "e".repeat(64),
            },
        );
        pinned_manifest
            .validate_step_packs("embed", &reqs, &catalogue)
            .expect("unknown rev must defer to preflight");

        // Rolling-policy pack passes without any packs: entry.
        let mut rolling_manifest = Manifest::new_project("p");
        let mut rstep = Step::new("parse_addr");
        rstep.op = Some("test_rolling_op@1".to_string());
        rolling_manifest.steps.push(rstep);
        let rreqs = rolling_op.required_packs(&serde_yaml::Value::Null).unwrap();
        rolling_manifest
            .validate_step_packs("parse_addr", &rreqs, &catalogue)
            .expect("rolling pack passes without pin");

        // Rolling-policy pack also accepts an optional explicit pin.
        rolling_manifest.packs.insert(
            "libpostal".to_string(),
            PackPin {
                rev: "2026-03".to_string(),
                sha256: libpostal_sha,
            },
        );
        rolling_manifest
            .validate_step_packs("parse_addr", &rreqs, &catalogue)
            .expect("rolling pack accepts optional explicit pin");
    }

    #[test]
    fn edit_protocol_sets_and_removes_pack_pin_preserving_comments() {
        let sha1 = "a".repeat(64);
        let sha2 = "b".repeat(64);
        let sha3 = "c".repeat(64);

        let original = "\
# Protocol header comment
name: demo
engine: duckdb  # keep inline comment

steps:
  # Keep step comment
  - name: build
    command: echo ok
";

        // Insert into manifest with no `packs:` key.
        let inserted = apply_edits(
            original,
            &[SpecEdit::SetPackPin {
                pack_id: "clip-vit-b32".to_string(),
                rev: "2026-01".to_string(),
                sha256: sha1.clone(),
            }],
        )
        .expect("insert pack pin");
        assert!(
            inserted.text().starts_with(original),
            "existing lines and comments must survive byte-for-byte:\n{}",
            inserted.text()
        );
        assert_eq!(
            inserted.manifest().packs.get("clip-vit-b32"),
            Some(&PackPin {
                rev: "2026-01".to_string(),
                sha256: sha1,
            })
        );

        // Add a second pack pin.
        let two_packs = apply_edits(
            inserted.text(),
            &[SpecEdit::SetPackPin {
                pack_id: "libpostal".to_string(),
                rev: "2026-03".to_string(),
                sha256: sha2.clone(),
            }],
        )
        .expect("insert second pack pin");
        assert_eq!(two_packs.manifest().packs.len(), 2);

        // Update the first pack pin in place.
        let updated = apply_edits(
            two_packs.text(),
            &[SpecEdit::SetPackPin {
                pack_id: "clip-vit-b32".to_string(),
                rev: "2026-02".to_string(),
                sha256: sha3.clone(),
            }],
        )
        .expect("update pack pin");
        assert!(updated.text().contains("# Protocol header comment"));
        assert!(
            updated
                .text()
                .contains("engine: duckdb  # keep inline comment")
        );
        assert!(updated.text().contains("# Keep step comment"));
        assert_eq!(
            updated.manifest().packs.get("clip-vit-b32"),
            Some(&PackPin {
                rev: "2026-02".to_string(),
                sha256: sha3,
            })
        );
        assert_eq!(
            updated.manifest().packs.get("libpostal"),
            Some(&PackPin {
                rev: "2026-03".to_string(),
                sha256: sha2,
            })
        );

        // Remove one of the two packs — `packs:` and the other pack remain.
        let one_left = apply_edits(
            updated.text(),
            &[SpecEdit::RemovePackPin {
                pack_id: "clip-vit-b32".to_string(),
            }],
        )
        .expect("remove one pack pin");
        assert_eq!(one_left.manifest().packs.len(), 1);
        assert!(one_left.manifest().packs.contains_key("libpostal"));

        // Remove the last pack — `packs:` itself is removed cleanly.
        let empty = apply_edits(
            one_left.text(),
            &[SpecEdit::RemovePackPin {
                pack_id: "libpostal".to_string(),
            }],
        )
        .expect("remove last pack pin");
        assert!(empty.manifest().packs.is_empty());
        assert!(
            !empty.text().contains("packs:"),
            "removing the last pin should drop the empty packs: mapping:\n{}",
            empty.text()
        );
        assert_eq!(empty.text(), original);

        // Removing an absent pack pin fails cleanly with EditTarget.
        assert!(matches!(
            apply_edits(
                original,
                &[SpecEdit::RemovePackPin {
                    pack_id: "missing".to_string(),
                }]
            ),
            Err(Error::EditTarget { .. })
        ));

        // Setting an invalid sha256 is refused by the manifest gate.
        let bad = apply_edits(
            original,
            &[SpecEdit::SetPackPin {
                pack_id: "clip-vit-b32".to_string(),
                rev: "2026-01".to_string(),
                sha256: "not-hex".to_string(),
            }],
        )
        .expect_err("invalid sha256 must fail manifest gate")
        .to_string();
        assert!(bad.contains("packs.clip-vit-b32.sha256"), "{bad}");

        // Updating an existing pack pin preserves inline comments on rev/sha256.
        let with_inline = format!(
            "name: demo\npacks:\n  # pinned clip\n  clip-vit-b32:\n    rev: \"2026-01\"  # initial\n    sha256: \"{}\"\n",
            "1".repeat(64)
        );
        let updated_inline = apply_edits(
            &with_inline,
            &[SpecEdit::SetPackPin {
                pack_id: "clip-vit-b32".to_string(),
                rev: "2026-02".to_string(),
                sha256: "2".repeat(64),
            }],
        )
        .expect("update with inline comment");
        assert!(updated_inline.text().contains("# pinned clip"));
        assert!(
            updated_inline
                .text()
                .contains("rev: \"2026-02\"  # initial"),
            "{}",
            updated_inline.text()
        );
    }

    #[test]
    fn normalize_declared_path_collapses_equivalent_spellings() {
        assert_eq!(
            normalize_declared_path("build/x.parquet"),
            "build/x.parquet"
        );
        assert_eq!(
            normalize_declared_path("  ./build//sub/../x.parquet  "),
            "build/x.parquet"
        );
        assert_eq!(normalize_declared_path("build/parts/"), "build/parts");
        assert_eq!(
            normalize_declared_path("../shared/x.parquet"),
            "../shared/x.parquet"
        );
        assert_eq!(
            normalize_declared_path("../../shared/a/../x.parquet"),
            "../../shared/x.parquet"
        );
        assert_eq!(normalize_declared_path("/abs/../top/a.csv"), "/top/a.csv");
        assert_eq!(normalize_declared_path("/../a.csv"), "/a.csv");
        assert_eq!(normalize_declared_path("."), ".");
        assert_eq!(normalize_declared_path("./"), ".");
    }

    #[test]
    fn refuses_one_file_declared_by_two_steps() {
        let sha = "a".repeat(64);
        let yaml = format!(
            "\
name: demo
steps:
  - name: export
    op: parquet_export@1
    with:
      input: t
      dest: build/x.parquet
  - name: stamp
    op: uv@1
    with:
      script: stamp.py
      sha256: \"{sha}\"
      reads: [build/x.parquet]
      produces: [build/x.parquet]
"
        );
        let err = Manifest::from_yaml_str(&yaml)
            .expect_err("two steps writing the same file must be refused")
            .to_string();
        assert!(err.contains("build/x.parquet"), "{err}");
        assert!(err.contains("export, stamp"), "{err}");
    }

    #[test]
    fn refuses_normalised_path_collision_and_three_writers() {
        let yaml = "\
name: demo
steps:
  - name: describe
    op: datapackage_describe@1
    with:
      parquet: build/x.parquet
      overrides: overrides.json
      out: datapackage.json
  - name: derive
    command: echo a
    produces: [./datapackage.json]
  - name: stamp
    command: echo b
    produces: [sub/../datapackage.json]
";
        let err = Manifest::from_yaml_str(yaml)
            .expect_err("three writers must be refused")
            .to_string();
        assert!(err.contains("datapackage.json"), "{err}");
        assert!(err.contains("describe, derive, stamp"), "{err}");
    }

    #[test]
    fn refuses_multiple_shared_files_naming_every_one() {
        let yaml = "\
name: demo
steps:
  - name: export_data
    op: parquet_export@1
    with:
      input: t
      dest: build/data.parquet
  - name: describe
    op: datapackage_describe@1
    with:
      parquet: build/data.parquet
      overrides: overrides.json
      out: build/datapackage.json
  - name: stamp
    command: echo stamp
    produces: [build/data.parquet, build/datapackage.json]
";
        let err = Manifest::from_yaml_str(yaml)
            .expect_err("multiple shared files must all be named")
            .to_string();
        assert!(
            err.contains("'build/data.parquet' (export_data, stamp)"),
            "{err}"
        );
        assert!(
            err.contains("'build/datapackage.json' (describe, stamp)"),
            "{err}"
        );
    }

    #[test]
    fn refuses_shared_directory_and_assets_override_collision() {
        let dir_collision = "\
name: demo
steps:
  - name: extract
    op: archive_extract@1
    with:
      archive: build/a.zip
      pattern: \".*\\\\.csv$\"
      dest: build/out
  - name: tidy
    command: echo ok
    produces: [build/out/]
";
        let err = Manifest::from_yaml_str(dir_collision)
            .expect_err("shared directory must be refused")
            .to_string();
        assert!(err.contains("build/out"), "{err}");
        assert!(err.contains("extract, tidy"), "{err}");

        let assets_collision = "\
name: demo
steps:
  - name: first
    command: echo a
    produces: [build/a.csv]
  - name: second
    command: echo b
assets:
  build/a.csv:
    produced_by: second
";
        let err = Manifest::from_yaml_str(assets_collision)
            .expect_err("assets override naming a second writer must be refused")
            .to_string();
        assert!(err.contains("build/a.csv"), "{err}");
        assert!(err.contains("first, second"), "{err}");
    }

    #[test]
    fn allows_one_writer_per_file_comments_same_step_patterns_and_distinct_members() {
        let yaml = "\
name: demo
steps:
  - name: export
    op: parquet_export@1
    with:
      input: t
      dest: build/x.parquet
    produces: [build/x.parquet, \" \", \"build/*.tmp\", \"https://example.invalid/out.csv\"]
  # - name: ghost
  #   produces: [build/x.parquet]
  - name: extract_a
    op: archive_extract@1
    with:
      archive: build/a.zip
      members: [A.tsv]
      dest: build/ncen
  - name: extract_b
    op: archive_extract@1
    with:
      archive: build/b.zip
      members: [B.tsv]
      dest: build/ncen
  - name: other
    command: echo ok
    produces: [\"build/*.tmp\", \"https://example.invalid/out.csv\"]
assets:
  build/x.parquet:
    produced_by: export
  \" \":
    produced_by: other
  \"build/*.tmp\":
    produced_by: other
";
        Manifest::from_yaml_str(yaml).expect("valid single-writer manifest must load");
    }

    #[test]
    fn allows_bare_table_names_in_sql_produces_but_refuses_sql_file_collisions() {
        let two_sql_same_table = "\
name: demo
steps:
  - name: create_events
    sql: models/create.sql
    produces: [events]
  - name: append_events
    sql: models/append.sql
    produces: [events]
";
        Manifest::from_yaml_str(two_sql_same_table)
            .expect("bare table names in SQL produces: are left to the asset graph");

        let two_sql_same_file = "\
name: demo
steps:
  - name: first
    sql: models/first.sql
    produces: [datapackage.json]
  - name: second
    sql: models/second.sql
    produces: [datapackage.json]
";
        let err = Manifest::from_yaml_str(two_sql_same_file)
            .expect_err("SQL steps declaring the same file path must be refused")
            .to_string();
        assert!(err.contains("datapackage.json"), "{err}");
        assert!(err.contains("first, second"), "{err}");

        let unknown_override_producer = "\
name: demo
steps:
  - name: first
    command: echo a
    produces: [build/a.csv]
assets:
  build/a.csv:
    produced_by: ghost
";
        Manifest::from_yaml_str(unknown_override_producer).expect(
            "override referencing a nonexistent step must not masquerade as a second writer",
        );
    }

    #[test]
    fn extensions_accepted_on_sql_steps_and_hooks_and_omitted_when_empty() {
        let yaml = "\
name: demo
hooks:
  on_init:
    name: init_ext
    sql: hooks/init.sql
    extensions: [spatial]
steps:
  - name: parse_xml
    sql: models/01_parse.sql
    extensions: [fts, webbed]
  - name: plain
    sql: models/02_plain.sql
  - name: check_xml
    check: checks/xml.sql
    risk: xml rows are malformed
    extensions: [webbed]
  - name: measure_xml
    measure: measures/xml.sql
    extensions: [fts]
";
        let manifest = Manifest::from_yaml_str(yaml).expect("valid SQL extensions must load");
        assert_eq!(manifest.steps[0].extensions, vec!["fts", "webbed"]);
        assert!(manifest.steps[1].extensions.is_empty());
        assert_eq!(manifest.steps[2].extensions, vec!["webbed"]);
        assert_eq!(manifest.steps[3].extensions, vec!["fts"]);
        assert_eq!(
            manifest.hooks.on_init.as_ref().unwrap().extensions,
            vec!["spatial"]
        );

        let serialised_plain = serde_yaml::to_string(&manifest.steps[1]).unwrap();
        assert!(
            !serialised_plain.contains("extensions"),
            "empty step.extensions must be omitted when serialising: {serialised_plain}"
        );
        let serialised_ext = serde_yaml::to_string(&manifest.steps[0]).unwrap();
        assert!(
            serialised_ext.contains("extensions:"),
            "non-empty step.extensions must serialise: {serialised_ext}"
        );
    }

    #[test]
    fn extensions_refused_on_command_and_op_steps_and_command_hooks() {
        let cmd_step = "\
name: demo
steps:
  - name: fetch_data
    command: echo hi
    extensions: [fts]
";
        let err = Manifest::from_yaml_str(cmd_step)
            .expect_err("command step with extensions must be refused")
            .to_string();
        assert!(err.contains("fetch_data"), "{err}");
        assert!(err.contains("SQL"), "{err}");

        let op_step = "\
name: demo
steps:
  - name: export_rows
    op: parquet_export@1
    with:
      input: t
      dest: build/out.parquet
    extensions: [fts]
";
        let err = Manifest::from_yaml_str(op_step)
            .expect_err("op step with extensions must be refused")
            .to_string();
        assert!(err.contains("export_rows"), "{err}");
        assert!(err.contains("SQL"), "{err}");

        let cmd_hook = "\
name: demo
hooks:
  on_init:
    name: init_cmd
    command: echo hi
    extensions: [fts]
steps: []
";
        let err = Manifest::from_yaml_str(cmd_hook)
            .expect_err("command hook with extensions must be refused")
            .to_string();
        assert!(err.contains("hooks.on_init"), "{err}");
        assert!(err.contains("SQL"), "{err}");
    }

    #[test]
    fn extensions_refused_for_invalid_names_and_duplicates() {
        for bad in [
            "Webbed",
            "community:webbed",
            "/tmp/a.ext",
            "",
            "a-b",
            "1abc",
            "fts ",
        ] {
            let yaml = format!(
                "\
name: demo
steps:
  - name: bad_step
    sql: models/01.sql
    extensions: [{bad:?}]
"
            );
            let err = Manifest::from_yaml_str(&yaml)
                .expect_err(&format!("invalid extension {bad:?} must be refused"))
                .to_string();
            assert!(err.contains("bad_step"), "[{bad:?}] {err}");
            assert!(err.contains(bad), "[{bad:?}] {err}");
        }

        let dup_yaml = "\
name: demo
steps:
  - name: dup_step
    sql: models/01.sql
    extensions: [fts, webbed, fts]
";
        let err = Manifest::from_yaml_str(dup_yaml)
            .expect_err("duplicate extension in step must be refused")
            .to_string();
        assert!(err.contains("dup_step"), "{err}");
        assert!(err.contains("fts"), "{err}");

        let hook_dup_yaml = "\
name: demo
hooks:
  on_exit:
    name: cleanup
    sql: hooks/exit.sql
    extensions: [fts, fts]
steps: []
";
        let err = Manifest::from_yaml_str(hook_dup_yaml)
            .expect_err("duplicate extension in hook must be refused")
            .to_string();
        assert!(err.contains("hooks.on_exit"), "{err}");
        assert!(err.contains("fts"), "{err}");
    }

    #[test]
    fn extensions_protocol_declared_deduplicates_in_first_seen_order() {
        let yaml = "\
name: demo
hooks:
  on_init:
    name: h_init
    sql: hooks/init.sql
    extensions: [spatial, fts]
  on_success:
    name: h_ok
    sql: hooks/ok.sql
    extensions: [textplot]
  on_failure:
    name: h_fail
    sql: hooks/fail.sql
    extensions: [webbed, h3]
  on_exit:
    name: h_exit
    sql: hooks/exit.sql
    extensions: [zipfs, textplot]
steps:
  - name: s1
    sql: models/01.sql
    extensions: [fts, webbed]
  - name: s2
    sql: models/02.sql
    extensions: [webbed, rapidfuzz]
";
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        assert_eq!(
            protocol_declared_extensions(&manifest),
            vec![
                "fts",
                "webbed",
                "rapidfuzz",
                "spatial",
                "textplot",
                "h3",
                "zipfs"
            ]
        );
    }
}
