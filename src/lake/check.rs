//! `arc lake check`: a published lake held to itself, read as a reader reads it.
//!
//! The lake's catalogue stores each table's descriptor, and each publish records the
//! readable copy it served and the run that wrote it. This reads every table's readable
//! copy once, from its address and past any cache in front of it, and holds it to what
//! the lake says of it:
//!
//! - **verify**: its length and SHA-256 against the `bytes` and `hash` its publication
//!   declares, as `arc lake descriptor` completes them;
//! - **footer**: the descriptor stamped in its footer against the stored one, apart from
//!   what a file cannot state about itself (each resource's `bytes` and `hash`, the
//!   package's `created`);
//! - **data**: the stored descriptor against the rows, by the rules the describe step
//!   holds a descriptor to its data, a foreign key into another table read from that
//!   table's copy;
//! - **engine**: the DuckDB that wrote its footer against the DuckDB the run that
//!   published it wrote with, as that run's published log states it;
//! - **row counts**, with a README: each catalogue row's stated count against the rows
//!   of the copy it links, and each published table against having a row;
//! - **protocol checks**, with Protocols: the checks each Protocol runs before it
//!   publishes, run again over the tables the lake serves, with nothing fetched or
//!   published (see `crate::protocol_test::run_over_served`).
//!
//! Every finding is sorted into one of three kinds. **Drift** is the lake contradicting
//! itself, or a check that could not be made, and fails the check. A finding that
//! compares the lake with a file in the repository (a README row, a Protocol's
//! `engine_version`) is **awaiting publish** when that file changed in git after the
//! table was published, or the table is not published yet, and **main disagrees**
//! otherwise: the repository is behind the lake, or wrong on its own. A Protocol's check
//! that reads nothing but served tables of the lake and its own folder is drift otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::lake::descriptor::{Lake, Publication, Served, read_lake};
use crate::lake::row_counts;
use crate::protocol_test::{Judged, Placed, run_over_served};

/// The checks, in the order they run and are reported.
pub(crate) const CHECKS: &[&str] = &[
    "verify",
    "footer",
    "data",
    "engine",
    "row_counts",
    "protocol_checks",
];

const DRIFT: &str = "drift";
const MAIN: &str = "main_disagrees";
const AWAITING: &str = "awaiting_publish";

/// The most differences one footer comparison names before it counts the rest.
const MAX_DIFFERENCES: usize = 20;

/// GitHub refuses an issue body over 65,536 characters; a workflow adds its run's link.
const ISSUE_LIMIT: usize = 60_000;

fn fault(msg: impl Into<String>) -> Error {
    Error::LakeCheckFault(msg.into())
}

/// One thing the check found, and how it was sorted.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Finding {
    pub check: &'static str,
    pub detail: String,
    /// The tables it is about, as `schema.table`.
    pub tables: Vec<String>,
    /// The repository files it compares the lake with, relative to the repository.
    pub inputs: Vec<String>,
    /// A check that could not be made, which is drift: nothing then says the lake is sound.
    pub crash: bool,
    pub kind: &'static str,
    /// The publish of the table it was sorted on, ISO UTC.
    pub published_at: Option<String>,
    /// When its inputs last changed in git, ISO UTC; none when git has no commit for them.
    pub last_change_at: Option<String>,
    /// The lake against itself: drift, whatever git says.
    #[serde(skip)]
    lake_only: bool,
    /// What it is when no input changed after the publish.
    #[serde(skip)]
    settled: &'static str,
    /// When set, the finding is dated by these README lines (1-based) instead of by
    /// `inputs` whole.
    #[serde(skip)]
    lines: Vec<(String, usize)>,
    /// Lines of a file, 1-based and inclusive, that date it as well as its inputs do.
    #[serde(skip)]
    spans: Vec<(String, usize, usize)>,
    /// When set, dated by the last commit whose changed lines match the pattern.
    #[serde(skip)]
    mentions: Vec<(String, String)>,
}

impl Finding {
    fn lake(check: &'static str, table: &str, detail: String) -> Finding {
        Finding {
            check,
            detail,
            tables: vec![table.to_string()],
            inputs: Vec::new(),
            crash: false,
            kind: "",
            published_at: None,
            last_change_at: None,
            lake_only: true,
            settled: MAIN,
            lines: Vec::new(),
            spans: Vec::new(),
            mentions: Vec::new(),
        }
    }

    fn crash(check: &'static str, table: &str, detail: String) -> Finding {
        Finding {
            crash: true,
            ..Finding::lake(check, table, detail)
        }
    }

    fn against(
        check: &'static str,
        tables: Vec<String>,
        inputs: Vec<String>,
        detail: String,
    ) -> Finding {
        Finding {
            tables,
            inputs,
            lake_only: false,
            ..Finding::lake(check, "", detail)
        }
    }
}

/// What `arc lake check` reads, and where it writes.
pub(crate) struct Options {
    /// The catalogue: a file, or an http(s) URL, with or without `ducklake:`.
    pub catalog: String,
    /// Folders holding the Protocols that publish into the lake.
    pub protocols: Vec<PathBuf>,
    /// A README whose `rows` tables state each table's size.
    pub readme: Option<PathBuf>,
    pub json: Option<PathBuf>,
    pub alert: Option<PathBuf>,
    pub report: Option<PathBuf>,
    /// A file the summary is appended to as well, such as `$GITHUB_STEP_SUMMARY`.
    pub step_summary: Option<PathBuf>,
}

/// Every finding, sorted, and the notes a reader should see beside them.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub checks: Vec<(&'static str, u8)>,
    /// The README read, relative to its repository, as a report names it.
    pub readme: Option<String>,
    pub findings: Vec<Finding>,
    pub notes: Vec<String>,
}

impl Outcome {
    fn of(&self, kind: &str) -> Vec<&Finding> {
        self.findings.iter().filter(|f| f.kind == kind).collect()
    }
}

// ------------------------------------------------------------------- Protocols

/// A table a Protocol publishes into the lake.
#[derive(Debug, Clone)]
struct Published {
    /// The Protocol's `arcform.yaml`, relative to the repository.
    manifest: String,
    /// Its `engine_version`, if it declares one.
    engine_version: Option<String>,
    /// The readable copy's address, when its step names one.
    url: Option<String>,
    /// The data file its step publishes, relative to the Protocol's folder.
    from: Option<String>,
    /// The descriptor its step publishes beside it.
    descriptor: Option<String>,
    /// Every step of the Protocol, as its manifest writes them.
    steps: Arc<Vec<serde_yaml::Value>>,
}

/// Each table a Protocol under `dirs` publishes, by `schema.table`, read from its
/// `ducklake_write` steps. A path is relative to `root`.
fn protocols(dirs: &[PathBuf], root: &Path) -> Result<BTreeMap<String, Published>> {
    let mut manifests = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            return Err(fault(format!("{} is not a folder", dir.display())));
        }
        crate::protocol_tree::walk_dir(dir, &mut manifests)
            .map_err(|e| fault(format!("{} could not be read: {e}", dir.display())))?;
    }
    let mut out = BTreeMap::new();
    for manifest in manifests {
        let text = std::fs::read_to_string(&manifest)
            .map_err(|e| fault(format!("{} could not be read: {e}", manifest.display())))?;
        let doc: serde_yaml::Value = serde_yaml::from_str(&text)
            .map_err(|e| fault(format!("{} is not YAML: {e}", manifest.display())))?;
        let rel = relative(&manifest, root)?;
        let engine_version = doc
            .get("engine_version")
            .and_then(serde_yaml::Value::as_str)
            .map(str::to_string);
        // Each step that runs something: a block's own steps stand where the block is.
        let steps: Vec<serde_yaml::Value> = doc
            .get("steps")
            .and_then(serde_yaml::Value::as_sequence)
            .into_iter()
            .flatten()
            .flat_map(
                |entry| match entry.get("steps").and_then(serde_yaml::Value::as_sequence) {
                    Some(inner) => inner.clone(),
                    None => vec![entry.clone()],
                },
            )
            .collect();
        let steps = Arc::new(steps);
        for step in steps.iter() {
            let op = step
                .get("op")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("");
            if op.split('@').next() != Some("ducklake_write") {
                continue;
            }
            let with = step.get("with");
            let base = with
                .and_then(|w| w.get("public_base"))
                .and_then(serde_yaml::Value::as_str);
            let tables = with
                .and_then(|w| w.get("tables"))
                .and_then(serde_yaml::Value::as_sequence);
            for t in tables.into_iter().flatten() {
                let Some(name) = t.get("table").and_then(serde_yaml::Value::as_str) else {
                    continue;
                };
                let name = if name.contains('.') {
                    name.to_string()
                } else {
                    format!("main.{name}")
                };
                let url = match (
                    base,
                    t.get("readable_copy").and_then(serde_yaml::Value::as_str),
                ) {
                    (Some(base), Some(key)) => Some(format!(
                        "{}/{}",
                        base.trim_end_matches('/'),
                        key.trim_start_matches('/')
                    )),
                    _ => None,
                };
                let path = |key: &str| {
                    t.get(key)
                        .and_then(serde_yaml::Value::as_str)
                        .map(str::to_string)
                };
                out.insert(
                    name,
                    Published {
                        from: path("from"),
                        descriptor: path("descriptor"),
                        manifest: rel.clone(),
                        engine_version: engine_version.clone(),
                        url,
                        steps: Arc::clone(&steps),
                    },
                );
            }
        }
    }
    Ok(out)
}

/// `path` relative to `root`, both resolved, refusing one outside it.
fn relative(path: &Path, root: &Path) -> Result<String> {
    let full = std::fs::canonicalize(path)
        .map_err(|e| fault(format!("{} could not be read: {e}", path.display())))?;
    full.strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .map_err(|_| {
            fault(format!(
                "{} is outside the repository at {}",
                path.display(),
                root.display()
            ))
        })
}

// ------------------------------------------------------------------------- git

/// A full git checkout, which dates the repository files a finding compares the lake with.
pub(crate) struct Git {
    root: PathBuf,
}

impl Git {
    /// The checkout holding `dir`, refusing a shallow one: a finding is sorted by when its
    /// inputs last changed, which a shallow history cannot say.
    pub(crate) fn open(dir: &Path) -> Result<Git> {
        let run = |args: &[&str]| -> Result<String> {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .map_err(|e| fault(format!("git could not be run: {e}")))?;
            if !out.status.success() {
                return Err(fault(format!(
                    "{} is not in a git checkout, so no input's change time can be read: {}",
                    dir.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let root = PathBuf::from(run(&["rev-parse", "--show-toplevel"])?);
        if run(&["rev-parse", "--is-shallow-repository"])? != "false" {
            return Err(fault(format!(
                "{} is a shallow checkout, so no input's change time can be read; fetch its \
                 full history",
                root.display()
            )));
        }
        let root = std::fs::canonicalize(&root)
            .map_err(|e| fault(format!("{} could not be read: {e}", root.display())))?;
        Ok(Git { root })
    }

    fn log(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(args)
            .output()
    }

    /// The commit time, in seconds, of the newest commit touching any of `paths`; 0 when
    /// none does.
    fn whole(&self, paths: &[String]) -> Result<i64> {
        let mut args = vec!["log", "-1", "--format=%ct", "--"];
        args.extend(paths.iter().map(String::as_str));
        let out = self
            .log(&args)
            .map_err(|e| fault(format!("git could not be run: {e}")))?;
        if !out.status.success() {
            return Err(fault(format!(
                "git log over {} failed: {}",
                paths.join(", "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(0))
    }

    /// The commit time the first commit `git log -1 -s <args>` names, 0 when it names
    /// none, or `None` when git fails.
    fn first(&self, args: &[&str]) -> Option<i64> {
        let mut all = vec!["log", "-1", "-s", "--format=%x00%ct"];
        all.extend_from_slice(args);
        let out = self.log(&all).ok().filter(|o| o.status.success())?;
        let text = String::from_utf8_lossy(&out.stdout);
        Some(
            text.lines()
                .find_map(|l| l.strip_prefix('\0'))
                .and_then(|t| t.trim().parse().ok())
                .unwrap_or(0),
        )
    }

    /// When `finding`'s inputs last changed: its lines and mentions when it has them,
    /// else its inputs whole, and its spans either way. A line of a file that differs from HEAD, or one git cannot
    /// follow, is dated by its whole file.
    fn dated(&self, finding: &Finding) -> Result<i64> {
        let mut newest = 0;
        if finding.lines.is_empty() && finding.mentions.is_empty() && !finding.inputs.is_empty() {
            newest = self.whole(&finding.inputs)?;
        }
        let lines = finding.lines.iter().map(|(path, line)| (path, line, line));
        let spans = finding
            .spans
            .iter()
            .map(|(path, from, to)| (path, from, to));
        for (path, from, to) in lines.chain(spans) {
            let dirty = self
                .log(&["diff", "--quiet", "HEAD", "--", path])
                .map_or(true, |o| !o.status.success());
            let at = if dirty {
                None
            } else {
                self.first(&[&format!("-L{from},{to}:{path}")])
            };
            newest = newest.max(match at {
                Some(t) => t,
                None => self.whole(std::slice::from_ref(path))?,
            });
        }
        for (path, pattern) in &finding.mentions {
            let at = self
                .first(&[&format!("-G{pattern}"), "--", path])
                .ok_or_else(|| fault(format!("git log -G over {path} failed")))?;
            newest = newest.max(at);
        }
        Ok(newest)
    }
}

/// `text` as an extended regular expression matching it literally, as `git log -G` reads one.
fn literal_regex(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if ".[]*^$\\+?(){}|".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Seconds since the epoch as ISO UTC to the second.
fn iso(seconds: i64) -> String {
    let at = std::time::UNIX_EPOCH
        + std::time::Duration::from_secs(u64::try_from(seconds).unwrap_or_default());
    humantime::format_rfc3339_seconds(at).to_string()
}

/// An ISO time as seconds since the epoch.
fn seconds(text: &str) -> Option<i64> {
    let at = humantime::parse_rfc3339_weak(text.trim().trim_end_matches('Z')).ok()?;
    let secs = at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(secs).ok()
}

/// Sort `finding`, recording the times it was sorted on. The lake against itself and a
/// check that could not be made are drift; a finding about no table is about the
/// repository alone, which no publish closes; any other is awaiting publish when one of
/// its tables is not published or its inputs changed after the publish, and otherwise what
/// the finding settles as: main disagrees, or drift for a check of the lake's own tables.
fn sort(
    finding: &mut Finding,
    created: &BTreeMap<String, String>,
    git: Option<&Git>,
) -> Result<()> {
    if finding.lake_only || finding.crash {
        finding.kind = DRIFT;
        return Ok(());
    }
    if finding.tables.is_empty() {
        finding.kind = MAIN;
        return Ok(());
    }
    let changed = match git {
        Some(git) => git.dated(finding)?,
        None => 0,
    };
    finding.last_change_at = (changed > 0).then(|| iso(changed));
    finding.kind = finding.settled;
    for table in &finding.tables {
        let published = created.get(table);
        finding.published_at = published.cloned();
        let awaiting = match published.and_then(|p| seconds(p)) {
            // A served copy no publish accounts for is not waiting for one.
            None => finding.settled != DRIFT,
            Some(at) => changed > at,
        };
        if awaiting {
            finding.kind = AWAITING;
            break;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------- copies

/// One table's readable copy, downloaded.
struct Copy {
    table: String,
    /// The resource's `path`, as stored.
    url: String,
    resource: String,
    stored: Value,
    publication: Option<Publication>,
    file: PathBuf,
    /// The SHA-256 of `file`, as lowercase hex.
    sha256: String,
}

/// The one resource of `descriptor`: its name and its `path`, an http(s) address.
fn resource_of(descriptor: &Value) -> std::result::Result<(String, String), String> {
    let resources = descriptor
        .get("resources")
        .and_then(Value::as_array)
        .filter(|r| r.len() == 1)
        .ok_or("the stored descriptor does not declare exactly one resource")?;
    let path = resources[0]
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| p.starts_with("https://") || p.starts_with("http://"))
        .ok_or("the stored resource's `path` is not an http(s) address")?;
    let name = resources[0]
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok((name.to_string(), path.to_string()))
}

/// Download every table's readable copy into `dir`, holding each to its publication.
/// A table whose copy could not be read is left out of the copies, with its finding.
fn download_all(lake: &Lake, dir: &Path, findings: &mut Vec<Finding>) -> Vec<Copy> {
    let nonce = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let mut copies = Vec::new();
    for (n, (table, stored)) in lake.stored().iter().enumerate() {
        let (resource, url) = match resource_of(stored) {
            Ok(found) => found,
            Err(why) => {
                findings.push(Finding::lake("verify", table, format!("{table}: {why}")));
                continue;
            }
        };
        // Read past a cache in front of the lake, with a key no earlier request made,
        // and follow no redirect. The download comes first, so the lake is asked about
        // the bytes read here and never reads the copy again at its plain address.
        let read = format!(
            "{url}{}v={nonce}",
            if url.contains('?') { '&' } else { '?' }
        );
        let file = dir.join(format!("{n:04}.parquet"));
        let measured = match crate::object::download(&read, &file) {
            Ok(m) => m,
            Err(Error::ObjectCheckFailed(why)) => {
                findings.push(Finding::lake("verify", table, format!("{table}: {why}")));
                continue;
            }
            Err(e) => {
                findings.push(Finding::crash("verify", table, format!("{table}: {e}")));
                continue;
            }
        };
        let publication = match lake.served_measured(&url, measured.bytes) {
            Ok(Served::Published { publication, .. }) => Some(publication),
            Ok(Served::Unaccounted { why }) => {
                findings.push(Finding::lake("verify", table, why));
                None
            }
            Ok(Served::NoTable) => None,
            // A lake that cannot say which publish this is leaves the copy unread, so no
            // later check files its findings against a publish it does not know.
            Err(e) => {
                findings.push(Finding::crash("verify", table, format!("{table}: {e}")));
                continue;
            }
        };
        if let Some(p) = &publication {
            let mut differ = Vec::new();
            if measured.bytes != p.bytes {
                differ.push(format!(
                    "bytes: snapshot {} published {}; {url} serves {}",
                    p.snapshot, p.bytes, measured.bytes
                ));
            }
            if measured.sha256 != p.sha256 {
                differ.push(format!(
                    "hash: snapshot {} published sha256:{}; {url} serves sha256:{}",
                    p.snapshot, p.sha256, measured.sha256
                ));
            }
            if !differ.is_empty() {
                findings.push(Finding::lake(
                    "verify",
                    table,
                    format!(
                        "{table}: the copy served is not the one published\n  {}",
                        differ.join("\n  ")
                    ),
                ));
            }
        }
        copies.push(Copy {
            table: table.clone(),
            url,
            resource,
            stored: stored.clone(),
            publication,
            file,
            sha256: measured.sha256,
        });
    }
    copies
}

/// What a copy's footer says: its stamped descriptor entries and its writer.
struct Footer {
    descriptors: Vec<String>,
    created_by: Option<String>,
    rows: u64,
}

fn read_footer(file: &Path) -> std::result::Result<Footer, String> {
    let conn = crate::scratch_duckdb::open_in_memory()
        .map_err(|e| format!("DuckDB could not be opened: {e}"))?;
    let path = file.display().to_string();
    let descriptors = conn
        .prepare("SELECT decode(value) FROM parquet_kv_metadata(?) WHERE decode(key) = ?")
        .and_then(|mut s| {
            s.query_map([path.as_str(), crate::operator::DESCRIPTOR_KEY], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<duckdb::Result<Vec<_>>>()
        })
        .map_err(|e| format!("its footer could not be read: {e}"))?;
    let created_by = conn
        .query_row(
            "SELECT created_by FROM parquet_file_metadata(?) LIMIT 1",
            [path.as_str()],
            |r| r.get::<_, Option<String>>(0),
        )
        .map_err(|e| format!("its footer could not be read: {e}"))?;
    let rows = conn
        .query_row(
            "SELECT count(*) FROM read_parquet(?)",
            [path.as_str()],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| format!("its rows could not be counted: {e}"))?;
    Ok(Footer {
        descriptors,
        created_by,
        rows: u64::try_from(rows).unwrap_or_default(),
    })
}

/// A descriptor as a file carries it: no `created`, and no `bytes` or `hash` on any
/// resource, a resource's http(s) `path` without its query string.
fn embedded_form(descriptor: &Value) -> Value {
    let mut copy = descriptor.clone();
    if let Some(o) = copy.as_object_mut() {
        o.remove("created");
    }
    if let Some(list) = copy.get_mut("resources").and_then(Value::as_array_mut) {
        for r in list.iter_mut().filter_map(Value::as_object_mut) {
            r.remove("bytes");
            r.remove("hash");
            if let Some(Value::String(p)) = r.get_mut("path") {
                *p = row_counts::plain(p).to_string();
            }
        }
    }
    copy
}

fn short(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 120 {
        format!("{}…", text.chars().take(120).collect::<String>())
    } else {
        text
    }
}

/// Every place `lake` and `footer` differ, by JSON Pointer.
fn differences(at: &str, lake: &Value, footer: &Value, out: &mut Vec<String>) {
    match (lake, footer) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for key in keys {
                let here = format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"));
                match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => differences(&here, x, y, out),
                    (Some(x), None) => out.push(format!(
                        "at {here}: the lake stores {}, the footer carries nothing",
                        short(x)
                    )),
                    (None, Some(y)) => out.push(format!(
                        "at {here}: the lake stores nothing, the footer carries {}",
                        short(y)
                    )),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                differences(&format!("{at}/{i}"), x, y, out);
            }
        }
        _ if lake != footer => out.push(format!(
            "at {}: the lake stores {}, the footer carries {}",
            if at.is_empty() { "/" } else { at },
            short(lake),
            short(footer)
        )),
        _ => {}
    }
}

/// The footer check: one `datapackage.json` entry, a JSON object stating no `bytes` or
/// `hash` of its own, equal to the stored descriptor apart from those and `created`.
fn check_footer(copy: &Copy, footer: &Footer) -> Vec<Finding> {
    let table = &copy.table;
    let key = crate::operator::DESCRIPTOR_KEY;
    let text = match footer.descriptors.as_slice() {
        [] => {
            return vec![Finding::lake(
                "footer",
                table,
                format!(
                    "{table}: {} carries no `{key}` in its footer, so a reader holding only the file has no description of it",
                    copy.url
                ),
            )];
        }
        [one] => one,
        many => {
            return vec![Finding::lake(
                "footer",
                table,
                format!(
                    "{table}: {} carries {} `{key}` entries in its footer, so which describes it is not said",
                    copy.url,
                    many.len()
                ),
            )];
        }
    };
    let Some(carried) = serde_json::from_str::<Value>(text)
        .ok()
        .filter(Value::is_object)
    else {
        return vec![Finding::lake(
            "footer",
            table,
            format!(
                "{table}: the `{key}` in {}'s footer is not a JSON object",
                copy.url
            ),
        )];
    };
    let mut found = Vec::new();
    for r in carried
        .get("resources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for k in ["bytes", "hash"] {
            if r.get(k).is_some() {
                found.push(Finding::lake(
                    "footer",
                    table,
                    format!("{table}: the descriptor in {}'s footer states its own `{k}`, which a file cannot: writing it changes it", copy.url),
                ));
            }
        }
    }
    let mut diffs = Vec::new();
    differences(
        "",
        &embedded_form(&copy.stored),
        &embedded_form(&carried),
        &mut diffs,
    );
    if !diffs.is_empty() {
        let total = diffs.len();
        let mut lines: Vec<String> = diffs.into_iter().take(MAX_DIFFERENCES).collect();
        if total > MAX_DIFFERENCES {
            lines.push(format!("and {} more", total - MAX_DIFFERENCES));
        }
        found.push(Finding::lake(
            "footer",
            table,
            format!(
                "{table}: the descriptor in {}'s footer differs from the one the lake stores\n  {}",
                copy.url,
                lines.join("\n  ")
            ),
        ));
    }
    found
}

/// The DuckDB versions the run whose log is `record` wrote a stamped footer with: the
/// `duckdb==` pin of a step running a `stamp_descriptor` script, and, for a
/// `parquet_export` that stamped a descriptor, the DuckDB the log says arc links.
fn pins(record: &Value) -> Vec<String> {
    let linked = record
        .pointer("/run/engine/duckdb")
        .and_then(Value::as_str)
        .map(|v| v.trim().trim_start_matches('v').to_string())
        .filter(|v| !v.is_empty());
    let mut out = Vec::new();
    for step in record
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let with = step.get("resolved_with").unwrap_or(&Value::Null);
        let script = with.get("script").and_then(Value::as_str).unwrap_or("");
        if script.contains("stamp_descriptor") {
            for dep in with
                .get("deps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(v) = dep.as_str().and_then(|d| d.strip_prefix("duckdb==")) {
                    out.push(v.to_string());
                }
            }
        } else if step.pointer("/op_ref/name").and_then(Value::as_str) == Some("parquet_export")
            && with.get("descriptor").is_some_and(|d| !d.is_null())
            && let Some(v) = &linked
        {
            out.push(v.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The `x.y.z` in a Parquet `created_by` DuckDB wrote: `DuckDB version v2.0.1 (build …)`.
fn writer_version(created_by: &str) -> Option<String> {
    let lower = created_by.to_ascii_lowercase();
    let at = lower.find("duckdb version")?;
    let rest = created_by[at + "duckdb version".len()..].trim_start();
    let rest = rest.strip_prefix(['v', 'V']).unwrap_or(rest);
    let version: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    (version.split('.').filter(|p| !p.is_empty()).count() == 3).then_some(version)
}

/// The engine check: the footer's writer against its run's pin, or, with no pin on
/// record, against its Protocol's `engine_version` at HEAD.
fn check_engine(
    lake: &Lake,
    copy: &Copy,
    footer: &Footer,
    published: &BTreeMap<String, Published>,
    notes: &mut Vec<String>,
) -> Vec<Finding> {
    let table = &copy.table;
    let Some(created_by) = footer
        .created_by
        .as_deref()
        .filter(|c| !c.trim().is_empty())
    else {
        return vec![Finding::lake(
            "engine",
            table,
            format!(
                "{table}: {}'s footer names no writer (`created_by`), so no engine is on record",
                copy.url
            ),
        )];
    };
    let Some(writer) = writer_version(created_by) else {
        return vec![Finding::lake(
            "engine",
            table,
            format!(
                "{table}: {}'s footer names its writer `{created_by}`, not a DuckDB version",
                copy.url
            ),
        )];
    };
    let (pinned, why) = match &copy.publication {
        None => (Vec::new(), "the lake names no publish of it".to_string()),
        Some(p) => match lake.record(&p.record) {
            Ok(Some(record)) => {
                let found = pins(&record);
                let why = format!("its run log {} names no stamp step's DuckDB", p.record);
                (found, why)
            }
            Ok(None) => (
                Vec::new(),
                format!("its run log {} is not served", p.record),
            ),
            Err(e) => (
                Vec::new(),
                format!("its run log {} could not be read: {e}", p.record),
            ),
        },
    };
    if !pinned.is_empty() {
        if pinned.contains(&writer) {
            return Vec::new();
        }
        let run = copy
            .publication
            .as_ref()
            .map_or_else(String::new, |p| p.record.clone());
        return vec![Finding::lake(
            "engine",
            table,
            format!(
                "{table}: {} was written by DuckDB {writer}, and the run that published it ({run}) wrote with {}",
                copy.url,
                pinned.join(", ")
            ),
        )];
    }
    let Some(protocol) = published.get(table) else {
        notes.push(format!(
            "engine: {table} is held to no pin, because {why} and no Protocol given publishes it"
        ));
        return Vec::new();
    };
    notes.push(format!(
        "engine: {table} is held to {}'s engine_version at HEAD, because {why}",
        protocol.manifest
    ));
    let Some(range) = protocol.engine_version.as_deref() else {
        return Vec::new();
    };
    let holds = semver::VersionReq::parse(range)
        .ok()
        .zip(semver::Version::parse(&writer).ok())
        .map(|(req, v)| req.matches(&v));
    match holds {
        Some(true) => Vec::new(),
        Some(false) => vec![Finding::against(
            "engine",
            vec![table.clone()],
            vec![protocol.manifest.clone()],
            format!(
                "{table}: {} was written by DuckDB {writer}, outside {}'s engine_version `{range}` at HEAD",
                copy.url, protocol.manifest
            ),
        )],
        None => vec![Finding::against(
            "engine",
            vec![table.clone()],
            vec![protocol.manifest.clone()],
            format!(
                "{table}: {}'s engine_version `{range}` is not a version range arc reads",
                protocol.manifest
            ),
        )],
    }
}

/// The data check: the stored descriptor held to the copy's rows.
fn check_data(
    copy: &Copy,
    references: &BTreeMap<String, PathBuf>,
    urls: &BTreeMap<PathBuf, String>,
    stored: &BTreeSet<String>,
) -> Vec<Finding> {
    let table = &copy.table;
    // The rules name a referenced copy by its file, a scratch path gone once the check
    // ends; a finding names it by its address instead.
    let readable = |line: String| {
        urls.iter().fold(line, |line, (file, url)| {
            line.replace(&file.display().to_string(), url)
        })
    };
    match crate::operator::descriptor_check::hold(&copy.stored, &copy.file, references) {
        Ok(()) => Vec::new(),
        Err(lines) => lines
            .into_iter()
            .map(|line| {
                let line = readable(line);
                // A reference with no copy read: the describe step's own fix
                // (`references:` in its `with:`) is not this check's. A table the lake
                // stores but whose copy could not be read leaves the key unchecked, a
                // crash beside that table's verify finding, not drift.
                let Some((head, _)) = line.split_once(", which the step cannot read;") else {
                    return Finding::lake("data", table, format!("{table}: {line}"));
                };
                let resource = head
                    .rsplit_once("references resource '")
                    .and_then(|(_, r)| r.strip_suffix('\''))
                    .unwrap_or_default();
                if stored.contains(resource) {
                    Finding::crash(
                        "data",
                        table,
                        format!(
                            "{table}: {head}, whose copy could not be read; see its verify finding"
                        ),
                    )
                } else {
                    Finding::lake(
                        "data",
                        table,
                        format!("{table}: {head}, which no table in the lake has as its resource"),
                    )
                }
            })
            .collect(),
    }
}

/// The row counts a README states, against the copies' rows. `readme` is relative to
/// the repository.
fn check_row_counts(
    text: &str,
    readme: &str,
    copies: &[(&Copy, u64)],
    unread: &[String],
    published: &BTreeMap<String, Published>,
) -> Result<Vec<Finding>> {
    let rows = row_counts::parse(text).map_err(|e| fault(format!("{readme}: {e}")))?;
    let by_url: BTreeMap<&str, &(&Copy, u64)> = copies
        .iter()
        .map(|c| (row_counts::plain(&c.0.url), c))
        .collect();
    let mut listed = BTreeSet::new();
    let mut found = Vec::new();
    for row in &rows {
        let link = row_counts::plain(&row.link);
        let Some((copy, count)) = by_url.get(link).copied() else {
            // A copy the lake declares and could not be read: verify reported it.
            if unread.iter().any(|u| row_counts::plain(u) == link) {
                continue;
            }
            // A row naming an address a Protocol publishes to waits for that publish.
            let publisher = published
                .iter()
                .find(|(_, p)| p.url.as_deref().map(row_counts::plain) == Some(link))
                .map(|(t, _)| t.clone());
            let mut f = Finding::against(
                "row_counts",
                publisher.into_iter().collect(),
                vec![readme.to_string()],
                format!(
                    "{readme} line {} links to {}, and no table in the lake has its readable copy there",
                    row.line + 1,
                    row.link
                ),
            );
            f.lines = vec![(readme.to_string(), row.line + 1)];
            found.push(f);
            continue;
        };
        listed.insert(copy.table.clone());
        let rendered = row_counts::render(*count, &row.stated);
        let detail = match rendered {
            None => format!(
                "{readme} line {} states {:?}, which is not a row count arc can read; {} holds {count} rows",
                row.line + 1,
                row.stated,
                copy.url
            ),
            Some(r) if r == row.stated => continue,
            Some(r) => format!(
                "{readme} line {} states {}; {} holds {count} rows, which is {r} written as the row writes it",
                row.line + 1,
                row.stated,
                copy.url
            ),
        };
        let mut f = Finding::against(
            "row_counts",
            vec![copy.table.clone()],
            vec![readme.to_string()],
            detail,
        );
        f.lines = vec![(readme.to_string(), row.line + 1)];
        found.push(f);
    }
    for (copy, _) in copies {
        if listed.contains(&copy.table) {
            continue;
        }
        let link = row_counts::plain(&copy.url);
        let key = link.split_once("://").map_or(link, |(_, r)| r);
        let key = key.split_once('/').map_or(key, |(_, k)| k);
        let mut f = Finding::against(
            "row_counts",
            vec![copy.table.clone()],
            vec![readme.to_string()],
            format!(
                "{}: published at {link}, and no row of {readme} links to it, so nothing there states its size",
                copy.table
            ),
        );
        f.mentions = vec![(readme.to_string(), literal_regex(key))];
        found.push(f);
    }
    Ok(found)
}

/// Each Protocol's own checks, run over the tables the lake serves: the readable copies
/// and the lake's full descriptors placed at the files its publishing step reads.
fn check_protocols(
    lake: &Lake,
    copies: &[Copy],
    published: &BTreeMap<String, Published>,
    root: &Path,
    scratch: &Path,
    notes: &mut Vec<String>,
) -> Result<Vec<Finding>> {
    let mut full: BTreeMap<&str, std::result::Result<Value, String>> = BTreeMap::new();
    for table in lake.stored().keys() {
        let publication = copies
            .iter()
            .find(|c| &c.table == table)
            .and_then(|c| c.publication.as_ref());
        let descriptor = match publication {
            Some(p) => lake.completed(table, Some(p)).map_err(|e| e.to_string()),
            None => Err(format!(
                "need {table}'s publish, which the lake cannot name"
            )),
        };
        full.insert(table, descriptor);
    }
    let write = |name: &str, value: &Value| -> Result<PathBuf> {
        let path = scratch.join(name);
        std::fs::write(&path, crate::lake::descriptor::encode(value))
            .map_err(|e| fault(format!("{} could not be written: {e}", path.display())))?;
        Ok(path)
    };
    let mut files: BTreeMap<&str, std::result::Result<PathBuf, String>> = BTreeMap::new();
    for (n, (table, descriptor)) in full.iter().enumerate() {
        let file = match descriptor {
            Ok(value) => Ok(write(&format!("descriptor-{n:04}.json"), value)?),
            Err(why) => Err(why.clone()),
        };
        files.insert(table, file);
    }
    // Every table's, as `lake_descriptor`'s `all` writes them: whole, or not at all.
    let every: std::result::Result<serde_json::Map<String, Value>, String> = full
        .iter()
        .map(|(table, d)| d.clone().map(|d| ((*table).to_string(), d)))
        .collect();
    let every = match every {
        Ok(map) => Ok(write("descriptors.json", &Value::Object(map))?),
        Err(why) => Err(why),
    };
    let missing = |table: &str| Err(format!("need {table}, which the lake does not hold"));
    let descriptor_of = |table: &str| files.get(table).cloned().unwrap_or_else(|| missing(table));

    let mut protocols: BTreeMap<&str, Vec<(&String, &Published)>> = BTreeMap::new();
    for (table, p) in published {
        protocols.entry(&p.manifest).or_default().push((table, p));
    }
    let mut found = Vec::new();
    for (manifest, tables) in protocols {
        let own: BTreeSet<&str> = tables.iter().map(|(t, _)| t.as_str()).collect();
        if !own.iter().any(|t| copies.iter().any(|c| c.table == *t)) {
            notes.push(format!(
                "protocol_checks: {manifest} was not run, because none of the tables it \
                 publishes has a copy that could be read"
            ));
            continue;
        }
        let folder = Path::new(manifest).parent().unwrap_or(Path::new(""));
        let dir = root.join(folder);
        let steps = &tables[0].1.steps;
        let mut placed = Vec::new();
        for (table, p) in &tables {
            if let Some(path) = &p.from {
                let copy = copies.iter().find(|c| &c.table == *table);
                placed.push(Placed {
                    path: path.clone(),
                    file: copy.map_or_else(
                        || Err(format!("need {table}, whose copy could not be read")),
                        |c| Ok(c.file.clone()),
                    ),
                    table: Some((*table).clone()),
                    others: false,
                });
            }
            if let Some(path) = &p.descriptor {
                placed.push(Placed {
                    path: path.clone(),
                    file: descriptor_of(table),
                    table: Some((*table).clone()),
                    others: false,
                });
            }
        }
        // What a step would read from the lake is this lake's, already read.
        for (path, table) in lake_reads(steps) {
            placed.push(match table {
                Some(table) => Placed {
                    path,
                    file: descriptor_of(&table),
                    others: !own.contains(table.as_str()),
                    table: None,
                },
                None => Placed {
                    path,
                    file: every.clone(),
                    others: true,
                    table: None,
                },
            });
        }
        // A fetch of another table's readable copy would read this lake's, already read. A
        // file the publishing step reads is the Protocol's own table, whatever else wrote it.
        // Two served tables of the same lake disagreeing on a join is the lake contradicting
        // itself (drift), not a shared repository input, so `others` stays false while
        // `table` stays `None` (making no step downstream of this Protocol's own tables).
        let at = |path: &str| crate::manifest::normalize_declared_path(path).to_lowercase();
        let taken: BTreeSet<String> = placed.iter().map(|p| at(&p.path)).collect();
        for fetch in fetches(steps) {
            if !taken.contains(&at(&fetch.out))
                && let Some(file) = served_copy(lake, copies, &own, &fetch)
            {
                placed.push(Placed {
                    path: fetch.out,
                    file,
                    others: false,
                    table: None,
                });
            }
        }
        let served = match run_over_served(&dir, &placed, &params_of(lake, copies, &own)) {
            Ok(served) => served,
            Err(why) => {
                let mut f = Finding::crash(
                    "protocol_checks",
                    "",
                    format!("{manifest}: its checks could not be run on the tables served: {why}"),
                );
                f.tables = own.iter().map(|t| (*t).to_string()).collect();
                found.push(f);
                continue;
            }
        };
        found.extend(
            served
                .found
                .iter()
                .map(|judged| protocol_finding(manifest, folder, judged)),
        );
        let mut note = format!(
            "protocol_checks: {manifest} ran {} on the tables served",
            counted(served.ran.len(), "step")
        );
        for (why, steps) in &served.left_out {
            note.push_str(&format!(
                "; not run, because they {why}: {}",
                steps.join(", ")
            ));
        }
        notes.push(note);
        for warned in &served.warned {
            notes.push(format!("protocol_checks: {manifest} warns: {warned}"));
        }
    }
    Ok(found)
}

/// The parameters of the run that last published one of `tables`, as its run log states them:
/// its checks held the tables to what it was given. A redacted value is not one, and with no
/// log to read there are none, which fails the run of a Protocol that requires one.
fn params_of(lake: &Lake, copies: &[Copy], tables: &BTreeSet<&str>) -> IndexMap<String, String> {
    let newest = copies
        .iter()
        .filter(|c| tables.contains(c.table.as_str()))
        .filter_map(|c| c.publication.as_ref())
        .max_by_key(|p| p.snapshot);
    let Some(record) = newest.and_then(|p| lake.record(&p.record).ok().flatten()) else {
        return IndexMap::new();
    };
    let text = |param: &Value, key: &str| Some(param.get(key)?.as_str()?.to_string());
    record
        .pointer("/run/params")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| Some((text(p, "key")?, text(p, "value")?)))
        .filter(|(_, value)| !crate::contract::is_redaction_marker(value))
        .collect()
}

fn counted(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// The `with:` of each of `steps` that runs the operator `name`.
fn steps_running<'a>(
    steps: &'a [serde_yaml::Value],
    name: &str,
) -> impl Iterator<Item = &'a serde_yaml::Value> {
    steps
        .iter()
        .filter(move |step| {
            let op = step.get("op").and_then(serde_yaml::Value::as_str);
            op.and_then(|op| op.split('@').next()) == Some(name)
        })
        .filter_map(|step| step.get("with"))
}

/// The text `with` gives `key`.
fn text_of(with: &serde_yaml::Value, key: &str) -> Option<String> {
    with.get(key)
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_string)
}

/// Each file a `lake_descriptor` step among `steps` writes, with the table it describes, or
/// `None` for the file holding every table's.
fn lake_reads(steps: &[serde_yaml::Value]) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for with in steps_running(steps, "lake_descriptor") {
        if let (Some(file), Some(table)) = (text_of(with, "out"), text_of(with, "table")) {
            out.push((file, Some(table)));
        }
        if let Some(file) = text_of(with, "all") {
            out.push((file, None));
        }
    }
    out
}

/// What an `http_fetch` step fetches, and where it writes it.
struct Fetch {
    url: String,
    out: String,
    /// The digest the step pins its bytes to, as written.
    sha256: Option<String>,
}

/// What each `http_fetch` step among `steps` fetches into the Protocol's folder.
fn fetches(steps: &[serde_yaml::Value]) -> Vec<Fetch> {
    let mut fetched = Vec::new();
    for with in steps_running(steps, "http_fetch") {
        if let (Some(url), Some(out)) = (text_of(with, "url"), text_of(with, "out"))
            && !crate::record::leaves_the_folder(&out)
        {
            fetched.push(Fetch {
                url,
                out,
                sha256: text_of(with, "sha256"),
            });
        }
    }
    fetched
}

/// The file `fetch` would write, when it names the readable copy of a table the lake serves
/// and the Protocol does not publish (`own`), or why that copy is not there. `None` when it
/// fetches anything else: a table of the Protocol's own, whose copy before the publish is
/// gone, or bytes pinned to a digest the copy does not have.
fn served_copy(
    lake: &Lake,
    copies: &[Copy],
    own: &BTreeSet<&str>,
    fetch: &Fetch,
) -> Option<std::result::Result<PathBuf, String>> {
    // A query string the lake does not store, such as `?v=<hash>`, names the same copy.
    let names = |url: &str| fetch.url == url || row_counts::plain(&fetch.url) == url;
    let (table, _) = lake
        .stored()
        .iter()
        .find(|(_, stored)| resource_of(stored).is_ok_and(|(_, url)| names(&url)))?;
    if own.contains(table.as_str()) {
        return None;
    }
    let Some(copy) = copies.iter().find(|c| &c.table == table) else {
        return Some(Err(format!("need {table}, whose copy could not be read")));
    };
    if let Some(pin) = &fetch.sha256
        && crate::fetch_cache::parse_digest(pin).as_deref() != Some(copy.sha256.as_str())
    {
        return None;
    }
    Some(Ok(copy.file.clone()))
}

/// What a Protocol's step found, as a finding: dated by every repository file it reads, and
/// drift when none changed since the publish and it reads nothing shared.
fn protocol_finding(manifest: &str, folder: &Path, judged: &Judged) -> Finding {
    let mut inputs: Vec<String> = judged
        .files
        .iter()
        .map(|file| crate::manifest::normalize_declared_path(&folder.join(file).to_string_lossy()))
        // A path above the repository has no history here.
        .filter(|file| !crate::record::leaves_the_folder(file))
        .collect();
    if judged.lines.is_none() {
        inputs.push(manifest.to_string());
    }
    let mut f = Finding::against(
        "protocol_checks",
        judged.tables.iter().cloned().collect(),
        inputs,
        format!("{manifest} step '{}': {}", judged.step, judged.detail),
    );
    for (from, to) in judged.lines.iter().flatten() {
        f.spans.push((manifest.to_string(), *from, *to));
    }
    f.crash = judged.crash;
    // A crash is drift whatever git says, so nothing dates it.
    if f.crash {
        f.inputs.clear();
        f.spans.clear();
    }
    if !judged.shared {
        f.settled = DRIFT;
    }
    f
}

/// A scratch folder of its own under the system's temporary folder, removed when dropped,
/// on every return path.
struct Scratch(PathBuf);

impl Scratch {
    fn make() -> Result<Scratch> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        for attempt in 0..16u32 {
            let dir = std::env::temp_dir().join(format!(
                "arc-lake-check-{:x}-{:x}-{attempt}",
                std::process::id(),
                nanos
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Scratch(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(fault(format!("a scratch folder could not be made: {e}"))),
            }
        }
        Err(fault(
            "a scratch folder could not be made: every name tried was taken",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ------------------------------------------------------------------------- run

/// Read the lake at `opts.catalog` and run every check, sorting what each finds.
pub(crate) fn check(opts: &Options) -> Result<Outcome> {
    let needs_git = opts.readme.is_some() || !opts.protocols.is_empty();
    let git = if needs_git {
        let from = opts
            .readme
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| opts.protocols.first().cloned())
            .unwrap_or_else(|| PathBuf::from("."));
        Some(Git::open(&from)?)
    } else {
        None
    };
    let root = git.as_ref().map(|g| g.root.clone());
    let published = match &root {
        Some(root) => protocols(&opts.protocols, root)?,
        None => BTreeMap::new(),
    };
    let readme = match (&opts.readme, &root) {
        (Some(path), Some(root)) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| fault(format!("{} could not be read: {e}", path.display())))?;
            Some((relative(path, root)?, text))
        }
        _ => None,
    };

    let lake = read_lake(&opts.catalog).map_err(|e| fault(e.to_string()))?;
    if lake.stored().is_empty() {
        return Err(fault(format!(
            "the lake at {} stores no descriptor, so the check would read nothing",
            opts.catalog
        )));
    }
    let dir = Scratch::make()?;
    let mut findings = Vec::new();
    let mut notes = Vec::new();
    let copies = download_all(&lake, dir.path(), &mut findings);

    let references: BTreeMap<String, PathBuf> = copies
        .iter()
        .filter(|c| !c.resource.is_empty())
        .map(|c| (c.resource.clone(), c.file.clone()))
        .collect();
    let stored: BTreeSet<String> = lake
        .stored()
        .values()
        .filter_map(|d| resource_of(d).ok().map(|(name, _)| name))
        .filter(|name| !name.is_empty())
        .collect();
    let urls: BTreeMap<PathBuf, String> = copies
        .iter()
        .map(|c| (c.file.clone(), c.url.clone()))
        .collect();
    let mut counted = Vec::new();
    for copy in &copies {
        let footer = match read_footer(&copy.file) {
            Ok(f) => f,
            Err(why) => {
                findings.push(Finding::crash(
                    "footer",
                    &copy.table,
                    format!("{}: {} {why}", copy.table, copy.url),
                ));
                continue;
            }
        };
        findings.extend(check_footer(copy, &footer));
        findings.extend(check_engine(&lake, copy, &footer, &published, &mut notes));
        findings.extend(check_data(copy, &references, &urls, &stored));
        counted.push((copy, footer.rows));
    }
    if let Some((rel, text)) = &readme {
        // The addresses of the tables whose copy could not be read.
        let unread: Vec<String> = lake
            .stored()
            .iter()
            .filter(|(t, _)| !counted.iter().any(|(c, _)| &c.table == *t))
            .filter_map(|(_, d)| resource_of(d).ok().map(|(_, url)| url))
            .collect();
        findings.extend(check_row_counts(text, rel, &counted, &unread, &published)?);
    }

    if let Some(root) = root.as_deref().filter(|_| !published.is_empty()) {
        findings.extend(check_protocols(
            &lake,
            &copies,
            &published,
            root,
            dir.path(),
            &mut notes,
        )?);
    }

    let created: BTreeMap<String, String> = copies
        .iter()
        .filter_map(|c| Some((c.table.clone(), c.publication.as_ref()?.created.clone())))
        .collect();
    for f in &mut findings {
        sort(f, &created, git.as_ref())?;
    }
    let checks = CHECKS
        .iter()
        .filter(|c| match **c {
            "row_counts" => readme.is_some(),
            "protocol_checks" => !published.is_empty(),
            _ => true,
        })
        .map(|c| {
            let of: Vec<&Finding> = findings.iter().filter(|f| f.check == *c).collect();
            let status = if of.iter().any(|f| f.crash) {
                2
            } else {
                u8::from(!of.is_empty())
            };
            (*c, status)
        })
        .collect();
    Ok(Outcome {
        checks,
        readme: readme.map(|(rel, _)| rel),
        findings,
        notes,
    })
}

// --------------------------------------------------------------------- outputs

const DRIFT_TITLE: &str = "Drift ({n}): the lake contradicts itself, and the check fails";
const MAIN_TITLE: &str =
    "Main disagrees with the lake ({n}): fixed on `main` in a batch, not failed on";
const AWAITING_TITLE: &str = "Awaiting publish ({n}): merged and not yet published, not failed on";

fn section(title: &str, items: &[&Finding]) -> Vec<String> {
    let mut lines = vec![
        String::new(),
        format!("#### {}", title.replace("{n}", &items.len().to_string())),
        String::new(),
    ];
    if items.is_empty() {
        lines.push("None.".into());
    }
    for item in items {
        let when = if !item.tables.is_empty() && (!item.inputs.is_empty() || !item.spans.is_empty())
        {
            format!(
                " (published {}, inputs last changed {})",
                item.published_at.as_deref().unwrap_or("never"),
                item.last_change_at.as_deref().unwrap_or("never")
            )
        } else {
            String::new()
        };
        lines.push(format!("- **{}**{when}", item.check));
        lines.push(String::new());
        lines.push("  ```".into());
        lines.extend(item.detail.lines().map(|l| format!("  {l}")));
        lines.push("  ```".into());
    }
    lines
}

/// `text`, cut to fit an issue body, saying so.
fn capped(text: String) -> String {
    if text.len() <= ISSUE_LIMIT {
        return text;
    }
    let mut end = ISSUE_LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut cut = text[..end]
        .rsplit_once('\n')
        .map_or(&text[..end], |(a, _)| a)
        .to_string();
    if cut.matches("```").count() % 2 == 1 {
        cut.push_str("\n  ```");
    }
    cut + "\n\n(Cut to fit an issue. Every finding is in the check's JSON and its summary.)\n"
}

/// The summary: each check's status, the notes, and every finding by kind.
pub(crate) fn summary(outcome: &Outcome) -> String {
    let mut lines = vec![
        "### Lake check".to_string(),
        String::new(),
        "| check | exit |".into(),
        "|---|---|".into(),
    ];
    lines.extend(outcome.checks.iter().map(|(c, s)| format!("| {c} | {s} |")));
    if !outcome.notes.is_empty() {
        lines.extend([
            String::new(),
            format!(
                "#### Notes ({}): read these, they are not findings",
                outcome.notes.len()
            ),
            String::new(),
        ]);
        lines.extend(outcome.notes.iter().map(|n| format!("- {n}")));
    }
    lines.extend(section(DRIFT_TITLE, &outcome.of(DRIFT)));
    lines.extend(section(MAIN_TITLE, &outcome.of(MAIN)));
    lines.extend(section(AWAITING_TITLE, &outcome.of(AWAITING)));
    lines.join("\n") + "\n"
}

/// The alert issue's body: what a reader of the lake can see is wrong.
pub(crate) fn alert_text(outcome: &Outcome) -> String {
    let mut lines = vec![
        "The lake check found the lake contradicting itself. A reader of the lake can see each finding \
         below: a served file that is not the one its publish declares, a footer that disagrees with the \
         descriptor the lake stores, rows that break their descriptor or their Protocol's own checks, a \
         footer from another engine than its run's, or a check that could not be made. Fix the lake, usually by republishing the table, \
         and run the check again."
            .to_string(),
    ];
    lines.extend(section(DRIFT_TITLE, &outcome.of(DRIFT)));
    capped(lines.join("\n") + "\n")
}

/// The report issue's body: where the repository and the lake disagree.
pub(crate) fn report_text(outcome: &Outcome, catalog: &str) -> String {
    let main = outcome.of(MAIN);
    let mut lines = vec![
        "Where the repository and the lake disagree, as of the latest lake check. None of these fails the \
         check: each is fixed in the repository, or closed by the publish it waits for."
            .to_string(),
    ];
    if let Some(readme) = &outcome.readme
        && main.iter().any(|f| f.check == "row_counts")
    {
        lines.extend([
            String::new(),
            "A README row count is rewritten from the lake's own count, not by hand:".into(),
            String::new(),
            "```sh".into(),
            format!("arc lake row-counts --catalog {catalog} --readme {readme} --write",),
            "```".into(),
        ]);
    }
    lines.extend(section(MAIN_TITLE, &main));
    lines.extend(section(AWAITING_TITLE, &outcome.of(AWAITING)));
    capped(lines.join("\n") + "\n")
}

/// The findings as JSON: `checks`, `drift`, `main_disagrees`, `awaiting_publish`, `notes`.
pub(crate) fn json_of(outcome: &Outcome) -> Value {
    let checks: serde_json::Map<String, Value> = outcome
        .checks
        .iter()
        .map(|(c, s)| ((*c).to_string(), json!(s)))
        .collect();
    json!({
        "checks": checks,
        DRIFT: outcome.of(DRIFT),
        MAIN: outcome.of(MAIN),
        AWAITING: outcome.of(AWAITING),
        "notes": outcome.notes,
    })
}

/// `arc lake check`: run, write each output asked for, print the summary, and fail on drift.
pub(crate) fn run(opts: &Options, out: &mut impl Write) -> Result<()> {
    let outcome = check(opts)?;
    let write = |path: &Path, text: &str| {
        std::fs::write(path, text)
            .map_err(|e| fault(format!("{} could not be written: {e}", path.display())))
    };
    if let Some(path) = &opts.json {
        let text =
            serde_json::to_string_pretty(&json_of(&outcome)).expect("findings serialise") + "\n";
        write(path, &text)?;
    }
    if let Some(path) = &opts.alert {
        write(path, &alert_text(&outcome))?;
    }
    if let Some(path) = &opts.report {
        write(path, &report_text(&outcome, &opts.catalog))?;
    }
    let text = summary(&outcome);
    out.write_all(text.as_bytes())?;
    if let Some(path) = &opts.step_summary {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| fault(format!("the step summary could not be written: {e}")))?;
        f.write_all(text.as_bytes())?;
    }
    let (drift, main, awaiting) = (
        outcome.of(DRIFT).len(),
        outcome.of(MAIN).len(),
        outcome.of(AWAITING).len(),
    );
    let line =
        format!("lake check: {drift} drift, {main} main disagrees, {awaiting} awaiting publish");
    if drift > 0 {
        return Err(Error::LakeCheckDrift(line));
    }
    writeln!(out, "{line}")?;
    Ok(())
}

/// `arc lake row-counts`: hold a README's row counts to the lake's copies, and with
/// `write` rewrite each stale figure in place.
///
/// A row is one of four: it agrees; it is stale; its figure cannot be read; or it links
/// a copy the lake does not serve, such as a table not yet published. Each is counted
/// apart, so the closing line never says a row agrees that was not checked. A stale or
/// unreadable figure fails without `write`; with it, a stale one is rewritten and an
/// unreadable one, which has no form to rewrite into, still fails. A row linking no
/// served copy is reported and does not fail, since it waits for a publish.
pub(crate) fn row_counts_command(
    catalog: &str,
    readme: &Path,
    write: bool,
    out: &mut impl Write,
) -> Result<()> {
    let mut text = std::fs::read_to_string(readme)
        .map_err(|e| fault(format!("{} could not be read: {e}", readme.display())))?;
    let rows = row_counts::parse(&text).map_err(|e| fault(format!("{}: {e}", readme.display())))?;
    let lake = read_lake(catalog).map_err(|e| fault(e.to_string()))?;
    if lake.stored().is_empty() {
        return Err(fault(format!(
            "the lake at {catalog} stores no descriptor, so no row count can be checked"
        )));
    }
    let dir = Scratch::make()?;
    let mut findings = Vec::new();
    let copies = download_all(&lake, dir.path(), &mut findings);
    // A table whose copy could not be read has no count: refuse rather than leave its row
    // reading as one the lake does not serve. A copy read but not the one published is
    // counted as served, which is what its readers get, and named.
    let unread: Vec<&String> = lake
        .stored()
        .keys()
        .filter(|t| !copies.iter().any(|c| &c.table == *t))
        .collect();
    if !unread.is_empty() {
        let why: Vec<&str> = findings.iter().map(|f| f.detail.as_str()).collect();
        return Err(fault(format!(
            "the copies of {} could not be read, so their rows cannot be counted: {}",
            unread
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            why.join("; ")
        )));
    }
    for f in &findings {
        writeln!(out, "note: {}", f.detail)?;
    }
    let mut counts = BTreeMap::new();
    for copy in &copies {
        let rows = read_footer(&copy.file)
            .map_err(|e| fault(format!("{}: {e}", copy.url)))?
            .rows;
        counts.insert(
            row_counts::plain(&copy.url).to_string(),
            (copy.url.clone(), rows),
        );
    }
    let (mut agree, mut stale, mut unreadable, mut unserved) = (0, 0, 0, 0);
    for row in &rows {
        let Some((url, count)) = counts.get(row_counts::plain(&row.link)) else {
            unserved += 1;
            writeln!(
                out,
                "line {}: {} is not a copy the lake serves; left as it is",
                row.line + 1,
                row.link
            )?;
            continue;
        };
        match row_counts::render(*count, &row.stated) {
            None => {
                unreadable += 1;
                writeln!(
                    out,
                    "line {}: {:?} is not a row count arc can read; {url} holds {count} rows",
                    row.line + 1,
                    row.stated
                )?;
            }
            Some(r) if r == row.stated => agree += 1,
            Some(r) => {
                stale += 1;
                writeln!(
                    out,
                    "line {}: {} -> {r} ({count} rows in {url})",
                    row.line + 1,
                    row.stated
                )?;
                if write {
                    text = row_counts::rewrite(&text, row, &r);
                }
            }
        }
    }
    if write && stale > 0 {
        std::fs::write(readme, &text)
            .map_err(|e| fault(format!("{} could not be written: {e}", readme.display())))?;
    }
    let tally = format!(
        "row counts: {agree} agree, {stale} {}, {unreadable} unreadable, {unserved} linking no served copy",
        if write { "rewritten" } else { "stale" }
    );
    if unreadable > 0 || (stale > 0 && !write) {
        let mut fixes = Vec::new();
        if unreadable > 0 {
            fixes.push("write each unreadable figure in full or as 3.4M");
        }
        if stale > 0 && !write {
            fixes.push("rewrite each stale one with --write");
        }
        let fix = fixes.join(", and ");
        return Err(Error::LakeCheckDrift(format!("{tally}; {fix}")));
    }
    writeln!(out, "{tally}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::lake::descriptor::fixture::FixtureLake;

    /// The publish time the fixture lake's run commits at.
    const PUBLISHED: &str = "2026-11-14 10:30:03";

    fn descriptor(url: &str) -> Value {
        json!({
            "name": "fips",
            "licenses": [{"name": "CC0-1.0"}],
            "resources": [{
                "name": "fips",
                "format": "parquet",
                "path": url,
                "schema": {
                    "fields": [
                        {"name": "code", "type": "string", "constraints": {"required": true}},
                        {"name": "name", "type": "string"},
                    ],
                    "primaryKey": ["code"],
                },
            }],
        })
    }

    /// A Parquet of two states, with `footer` stamped under `datapackage.json` when given.
    fn parquet(dir: &Path, footer: Option<&Value>) -> Vec<u8> {
        let path = dir.join("made.parquet");
        let kv = footer.map_or(String::new(), |d| {
            format!(
                ", KV_METADATA {{'datapackage.json': '{}'}}",
                d.to_string().replace('\'', "''")
            )
        });
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT * FROM (VALUES ('01', 'Alabama'), ('02', 'Alaska')) t(code, name)) \
             TO '{}' (FORMAT parquet{kv});",
            path.display()
        ))
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        bytes
    }

    /// The DuckDB arc links, as a run log names it.
    fn linked() -> String {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.query_row("SELECT version()", [], |r| r.get::<_, String>(0))
            .unwrap()
    }

    struct Fixture {
        _dir: TempDir,
        lake: FixtureLake,
        url: String,
        work: PathBuf,
    }

    /// A lake holding `census.fips`, its copy stamped with the stored descriptor's
    /// embedded form, `change` made to the stored descriptor (and to the stamped copy too
    /// unless `footer_only`), published by a run whose log names a stamping
    /// `parquet_export` and `engine` as the DuckDB arc linked.
    fn published(change: impl Fn(&mut Value), footer_only: bool, engine: &str) -> Fixture {
        let dir = TempDir::new().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let lake = FixtureLake::new(&dir.path().join("lake"));
        let url = lake.server.url("census/fips.parquet");
        let mut stored = descriptor(&url);
        let mut stamped = embedded_form(&stored);
        // The change lands in both copies, or in the stored one alone.
        change(&mut stored);
        if !footer_only {
            change(&mut stamped);
        }
        lake.store("census.fips", &stored);
        let bytes = parquet(&work, Some(&stamped));
        lake.run(
            "run-1",
            PUBLISHED,
            &["census.fips"],
            &[("census/fips.parquet", &bytes)],
            &[],
        );
        let path = lake.root.join("runs/run-1.json");
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["run"] = json!({"run_id": "run-1", "engine": {"arc": "0.2.0", "duckdb": engine}});
        record["steps"].as_array_mut().unwrap().insert(
            0,
            json!({"name": "stamp", "op_ref": {"name": "parquet_export"},
                   "resolved_with": {"descriptor": "build/stage/described.json"}}),
        );
        std::fs::write(&path, record.to_string()).unwrap();
        Fixture {
            _dir: dir,
            lake,
            url,
            work,
        }
    }

    fn sound() -> Fixture {
        published(|_| {}, false, &linked())
    }

    fn options(f: &Fixture) -> Options {
        Options {
            catalog: f.lake.catalog_url(),
            protocols: Vec::new(),
            readme: None,
            json: None,
            alert: None,
            report: None,
            step_summary: None,
        }
    }

    fn kinds(outcome: &Outcome) -> Vec<(&'static str, &'static str)> {
        outcome.findings.iter().map(|f| (f.check, f.kind)).collect()
    }

    #[test]
    fn a_sound_lake_has_no_finding() {
        let f = sound();
        let outcome = check(&options(&f)).unwrap();
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert_eq!(
            outcome.checks,
            vec![("verify", 0), ("footer", 0), ("data", 0), ("engine", 0)]
        );
        let mut out = Vec::new();
        run(&options(&f), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("lake check: 0 drift, 0 main disagrees, 0 awaiting publish"),
            "{text}"
        );
    }

    /// The break test a length check cannot pass: the copy rewritten to other bytes of
    /// the same length after its publish.
    #[test]
    fn a_copy_rewritten_to_the_same_length_is_drift() {
        let f = sound();
        let path = f.lake.root.join("census/fips.parquet");
        let mut bytes = std::fs::read(&path).unwrap();
        // A byte of the magic number at the head, so the length stays and the hash moves.
        bytes[1] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();
        let outcome = check(&options(&f)).unwrap();
        let verify: Vec<&Finding> = outcome
            .findings
            .iter()
            .filter(|x| x.check == "verify")
            .collect();
        assert_eq!(verify.len(), 1, "{:#?}", outcome.findings);
        assert!(
            verify[0].detail.contains("hash: snapshot"),
            "{}",
            verify[0].detail
        );
        assert_eq!(verify[0].kind, DRIFT);
        let err = run(&options(&f), &mut Vec::new()).unwrap_err();
        assert!(matches!(err, Error::LakeCheckDrift(_)), "{err}");
        assert_eq!(err.exit_code(), 1);
    }

    #[test]
    fn a_footer_that_differs_from_the_stored_descriptor_is_drift() {
        let f = published(
            |d| d["resources"][0]["schema"]["fields"][1]["description"] = json!("The state's name"),
            true,
            &linked(),
        );
        let outcome = check(&options(&f)).unwrap();
        assert_eq!(
            kinds(&outcome),
            vec![("footer", DRIFT)],
            "{:#?}",
            outcome.findings
        );
        let detail = &outcome.findings[0].detail;
        assert!(
            detail.contains("at /resources/0/schema/fields/1/description: the lake stores \"The state's name\", the footer carries nothing"),
            "{detail}"
        );
    }

    #[test]
    fn a_footer_with_no_descriptor_is_drift() {
        let dir = TempDir::new().unwrap();
        let f = sound();
        std::fs::write(
            f.lake.root.join("census/fips.parquet"),
            parquet(dir.path(), None),
        )
        .unwrap();
        // Same rows, other bytes: verify finds it, and the footer check finds no descriptor.
        let outcome = check(&options(&f)).unwrap();
        assert!(
            outcome
                .findings
                .iter()
                .any(|x| x.check == "footer" && x.detail.contains("carries no `datapackage.json`")),
            "{:#?}",
            outcome.findings
        );
    }

    #[test]
    fn rows_that_break_the_stored_descriptor_are_drift() {
        let f = published(
            |d| d["resources"][0]["schema"]["fields"][0]["constraints"]["maxLength"] = json!(1),
            false,
            &linked(),
        );
        let outcome = check(&options(&f)).unwrap();
        assert_eq!(
            kinds(&outcome),
            vec![("data", DRIFT)],
            "{:#?}",
            outcome.findings
        );
        assert!(
            outcome.findings[0].detail.contains("maxLength"),
            "{}",
            outcome.findings[0].detail
        );
    }

    #[test]
    fn a_foreign_key_into_a_resource_the_lake_lacks_is_drift_in_the_lakes_words() {
        let f = published(
            |d| {
                d["resources"][0]["schema"]["foreignKeys"] = json!([
                    {"fields": ["code"], "reference": {"resource": "states", "fields": ["code"]}}
                ]);
            },
            false,
            &linked(),
        );
        let outcome = check(&options(&f)).unwrap();
        assert_eq!(
            kinds(&outcome),
            vec![("data", DRIFT)],
            "{:#?}",
            outcome.findings
        );
        let detail = &outcome.findings[0].detail;
        assert!(
            detail.contains("which no table in the lake has as its resource"),
            "{detail}"
        );
        assert!(
            !detail.contains("references:") && !detail.contains("arc-lake-check-"),
            "{detail}"
        );
    }

    #[test]
    fn a_foreign_key_into_a_table_whose_copy_failed_is_a_crash_not_a_missing_table() {
        let f = published(
            |d| {
                d["resources"][0]["schema"]["foreignKeys"] = json!([
                    {"fields": ["code"], "reference": {"resource": "states", "fields": ["code"]}}
                ]);
            },
            false,
            &linked(),
        );
        // The lake stores `states`, but nothing serves its copy.
        let mut states = descriptor(&f.lake.server.url("census/states.parquet"));
        states["name"] = json!("states");
        states["resources"][0]["name"] = json!("states");
        f.lake.store("census.states", &states);
        let outcome = check(&options(&f)).unwrap();
        let data: Vec<&Finding> = outcome
            .findings
            .iter()
            .filter(|x| x.check == "data")
            .collect();
        assert_eq!(data.len(), 1, "{:#?}", outcome.findings);
        assert!(data[0].crash, "{:#?}", data[0]);
        assert!(
            data[0].detail.contains("whose copy could not be read")
                && !data[0].detail.contains("no table in the lake"),
            "{}",
            data[0].detail
        );
        assert!(
            outcome
                .findings
                .iter()
                .any(|x| x.check == "verify" && x.tables == ["census.states"]),
            "{:#?}",
            outcome.findings
        );
    }

    #[test]
    fn a_footer_from_another_engine_than_its_runs_is_drift() {
        let f = published(|_| {}, false, "v1.5.0");
        let outcome = check(&options(&f)).unwrap();
        assert_eq!(
            kinds(&outcome),
            vec![("engine", DRIFT)],
            "{:#?}",
            outcome.findings
        );
        assert!(
            outcome.findings[0].detail.contains("wrote with 1.5.0"),
            "{}",
            outcome.findings[0].detail
        );
    }

    #[test]
    fn a_run_log_naming_no_pin_is_a_note() {
        let f = sound();
        let path = f.lake.root.join("runs/run-1.json");
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["steps"].as_array_mut().unwrap().remove(0);
        std::fs::write(&path, record.to_string()).unwrap();
        let outcome = check(&options(&f)).unwrap();
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0].contains("names no stamp step's DuckDB"),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn the_writer_version_is_read_from_created_by() {
        assert_eq!(
            writer_version("DuckDB version v2.0.1 (build abc)").as_deref(),
            Some("2.0.1")
        );
        assert_eq!(
            writer_version("duckdb version 1.5.5").as_deref(),
            Some("1.5.5")
        );
        assert_eq!(writer_version("parquet-cpp-arrow version 14.0.0"), None);
        assert_eq!(writer_version("DuckDB version v2.0"), None);
    }

    // ------------------------------------------------------- sorting, with git

    fn git(repo: &Path, args: &[&str], date: &str) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repository holding `README.md` with `rows` stated for `link`, committed on `date`.
    fn repo(f: &Fixture, rows: &[(&str, &str)], date: &str) -> PathBuf {
        let repo = f.work.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"], date);
        write_readme(&repo, rows);
        git(&repo, &["add", "."], date);
        git(&repo, &["commit", "-q", "-m", "readme"], date);
        repo
    }

    fn write_readme(repo: &Path, rows: &[(&str, &str)]) {
        let mut text = String::from("# Lake\n\n| Dataset | Rows |\n|---|--:|\n");
        for (link, count) in rows {
            text.push_str(&format!("| [table]({link}) | {count} |\n"));
        }
        text.push_str("\nAfter.\n");
        std::fs::write(repo.join("README.md"), text).unwrap();
    }

    fn with_readme(f: &Fixture, repo: &Path) -> Options {
        Options {
            readme: Some(repo.join("README.md")),
            ..options(f)
        }
    }

    #[test]
    fn a_row_count_unchanged_since_the_publish_is_main_disagrees() {
        let f = sound();
        let repo = repo(&f, &[(&f.url, "3")], "2026-11-01T00:00:00Z");
        let outcome = check(&with_readme(&f, &repo)).unwrap();
        assert_eq!(
            kinds(&outcome),
            vec![("row_counts", MAIN)],
            "{:#?}",
            outcome.findings
        );
        let found = &outcome.findings[0];
        assert!(found.detail.contains("line 5 states 3"), "{}", found.detail);
        assert_eq!(found.published_at.as_deref(), Some("2026-11-14T10:30:03Z"));
        assert_eq!(
            found.last_change_at.as_deref(),
            Some("2026-11-01T00:00:00Z")
        );
        let report = report_text(&outcome, "CAT");
        assert!(
            report.contains("arc lake row-counts --catalog CAT --readme README.md --write"),
            "{report}"
        );
    }

    #[test]
    fn a_row_count_changed_after_the_publish_is_awaiting_publish() {
        let f = sound();
        let repo = repo(&f, &[(&f.url, "2")], "2026-11-01T00:00:00Z");
        write_readme(&repo, &[(&f.url, "3")]);
        git(
            &repo,
            &["commit", "-q", "-am", "bump"],
            "2026-12-01T00:00:00Z",
        );
        let outcome = check(&with_readme(&f, &repo)).unwrap();
        assert_eq!(
            kinds(&outcome),
            vec![("row_counts", AWAITING)],
            "{:#?}",
            outcome.findings
        );
        assert_eq!(
            outcome.findings[0].last_change_at.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
    }

    #[test]
    fn a_row_count_that_agrees_is_no_finding() {
        let f = sound();
        let repo = repo(&f, &[(&f.url, "2")], "2026-11-01T00:00:00Z");
        let outcome = check(&with_readme(&f, &repo)).unwrap();
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(outcome.checks.contains(&("row_counts", 0)));
    }

    #[test]
    fn a_published_table_with_no_row_is_dated_by_its_rows_removal() {
        let f = sound();
        let repo = repo(&f, &[(&f.url, "2")], "2026-11-01T00:00:00Z");
        write_readme(&repo, &[]);
        std::fs::write(
            repo.join("README.md"),
            "# Lake\n\n| Dataset | Rows |\n|---|--:|\n| [other](https://example.invalid/x.parquet) | 1 |\n",
        )
        .unwrap();
        git(
            &repo,
            &["commit", "-q", "-am", "drop the row"],
            "2026-12-01T00:00:00Z",
        );
        let outcome = check(&with_readme(&f, &repo)).unwrap();
        let missing = outcome
            .findings
            .iter()
            .find(|x| x.detail.contains("no row of README.md links to it"))
            .expect("a finding for the table with no row");
        assert_eq!(missing.kind, AWAITING, "{missing:#?}");
        assert_eq!(
            missing.last_change_at.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
        // The row naming an object no one publishes is about the repository alone.
        let stray = outcome
            .findings
            .iter()
            .find(|x| x.detail.contains("https://example.invalid/x.parquet"))
            .unwrap();
        assert_eq!(stray.kind, MAIN);
    }

    #[test]
    fn a_row_for_a_table_a_protocol_will_publish_is_awaiting_publish() {
        let f = sound();
        let repo = repo(
            &f,
            &[(&f.url, "2"), ("https://lake.example/bls/soc.parquet", "5")],
            "2026-11-01T00:00:00Z",
        );
        let protocol = repo.join("datasets/soc");
        std::fs::create_dir_all(&protocol).unwrap();
        std::fs::write(
            protocol.join("arcform.yaml"),
            "name: soc\nsteps:\n  - name: publish\n    op: ducklake_write@1\n    with:\n      public_base: https://lake.example/\n      tables:\n        - table: bls.soc\n          readable_copy: bls/soc.parquet\n",
        )
        .unwrap();
        git(&repo, &["add", "."], "2026-11-02T00:00:00Z");
        git(
            &repo,
            &["commit", "-q", "-m", "soc"],
            "2026-11-02T00:00:00Z",
        );
        let opts = Options {
            protocols: vec![repo.join("datasets")],
            ..with_readme(&f, &repo)
        };
        let outcome = check(&opts).unwrap();
        assert_eq!(
            kinds(&outcome),
            vec![("row_counts", AWAITING)],
            "{:#?}",
            outcome.findings
        );
        assert_eq!(outcome.findings[0].tables, vec!["bls.soc".to_string()]);
        assert_eq!(outcome.findings[0].published_at, None);
    }

    #[test]
    fn a_shallow_or_absent_history_is_refused() {
        let f = sound();
        let dir = f.work.join("not-a-repo");
        std::fs::create_dir_all(&dir).unwrap();
        write_readme(&dir, &[(&f.url, "2")]);
        let err = check(&with_readme(&f, &dir)).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
    }

    #[test]
    fn the_json_names_each_kind_and_each_crash() {
        let f = sound();
        std::fs::remove_file(f.lake.root.join("census/fips.parquet")).unwrap();
        let json_path = f.work.join("out.json");
        let alert = f.work.join("alert.md");
        let opts = Options {
            json: Some(json_path.clone()),
            alert: Some(alert.clone()),
            ..options(&f)
        };
        let err = run(&opts, &mut Vec::new()).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        let found: Value = serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
        assert_eq!(found["drift"].as_array().unwrap().len(), 1, "{found:#}");
        assert_eq!(found["main_disagrees"], json!([]));
        assert_eq!(found["awaiting_publish"], json!([]));
        assert_eq!(found["drift"][0]["check"], "verify");
        // A copy no longer served is a finding about the lake, not a check that failed.
        assert_eq!(found["drift"][0]["crash"], false, "{found:#}");
        assert_eq!(found["checks"]["verify"], 1, "{found:#}");
        assert!(
            std::fs::read_to_string(&alert)
                .unwrap()
                .contains("Drift (1)")
        );
    }

    #[test]
    fn row_counts_rewrites_a_stale_figure_and_fails_without_write() {
        let f = sound();
        let readme = f.work.join("README.md");
        std::fs::write(
            &readme,
            format!("| Dataset | Rows |\n|---|---|\n| [t]({}) | 7 |\n", f.url),
        )
        .unwrap();
        let err =
            row_counts_command(&f.lake.catalog_url(), &readme, false, &mut Vec::new()).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        let mut out = Vec::new();
        row_counts_command(&f.lake.catalog_url(), &readme, true, &mut out).unwrap();
        assert_eq!(
            std::fs::read_to_string(&readme).unwrap(),
            format!("| Dataset | Rows |\n|---|---|\n| [t]({}) | 2 |\n", f.url)
        );
        row_counts_command(&f.lake.catalog_url(), &readme, false, &mut Vec::new()).unwrap();
    }

    #[test]
    fn row_counts_fails_on_a_figure_it_cannot_read_and_counts_each_row_apart() {
        let f = sound();
        let readme = f.work.join("README.md");
        let text = format!(
            "| Dataset | Rows |\n|---|---|\n| [t]({}) | about two |\n| [u](https://example.invalid/u.parquet) | 9 |\n",
            f.url
        );
        std::fs::write(&readme, &text).unwrap();
        for write in [false, true] {
            let err = row_counts_command(&f.lake.catalog_url(), &readme, write, &mut Vec::new())
                .unwrap_err();
            assert_eq!(err.exit_code(), 1, "{err}");
            assert!(
                err.to_string().contains("0 agree")
                    && err
                        .to_string()
                        .contains("1 unreadable, 1 linking no served copy"),
                "{err}"
            );
        }
        assert_eq!(std::fs::read_to_string(&readme).unwrap(), text);
    }

    #[test]
    fn row_counts_refuses_an_empty_lake() {
        let dir = TempDir::new().unwrap();
        let lake = FixtureLake::new(dir.path());
        let readme = dir.path().join("README.md");
        std::fs::write(
            &readme,
            "| Dataset | Rows |\n|---|---|\n| [t](https://x.invalid/t.parquet) | 7 |\n",
        )
        .unwrap();
        let err =
            row_counts_command(&lake.catalog_url(), &readme, false, &mut Vec::new()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
    }

    #[test]
    fn row_counts_refuses_when_a_copy_cannot_be_read() {
        let f = sound();
        std::fs::remove_file(f.lake.root.join("census/fips.parquet")).unwrap();
        let readme = f.work.join("README.md");
        std::fs::write(
            &readme,
            format!("| Dataset | Rows |\n|---|---|\n| [t]({}) | 7 |\n", f.url),
        )
        .unwrap();
        let err =
            row_counts_command(&f.lake.catalog_url(), &readme, true, &mut Vec::new()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("census.fips"), "{err}");
    }

    // ------------------------------------------------- a Protocol's own checks

    const BEFORE: &str = "2026-11-01T00:00:00Z";
    const AFTER: &str = "2026-12-01T00:00:00Z";

    const PROTOCOL: &str = r#"name: fips
engine: duckdb
db: build/fips.db
steps:
  - name: fetch
    op: http_fetch@1
    with: {url: "http://127.0.0.1:9/never.csv", out: build/raw.csv}
  - name: load
    sql: models/load.sql
  - name: check_loaded
    check: checks/loaded.sql
    risk: a table loads empty
  - name: emit
    op: lake_descriptor@1
    with: {catalog: "http://127.0.0.1:9/never.ducklake", all: build/lake.json}
  - name: stamp
    op: parquet_export@1
    with: {input: fips, dest: build/fips.parquet}
  - name: inputs
    sql: models/inputs.sql
  - name: check_codes
    check: checks/codes.sql
    risk: a code is published that no state has
  - name: check_notice
    check: checks/notice.sql
    risk: a licence publishes without its notice
  - name: check_lake
    check: checks/lake.sql
    risk: a table disagrees with the rest of the lake
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: census.fips
          from: build/fips.parquet
          descriptor: build/datapackage.json
          readable_copy: census/fips.parquet
      credential:
        type: r2
        bucket: b
        env: {key_id: LAKE_T_KEY, secret: LAKE_T_SECRET, account_id: LAKE_T_ACCOUNT}
  - name: after
    command: "touch ../../ran-after-the-publish"
    depends_on: [build/fips.parquet]
"#;

    /// A repository whose `datasets/fips` publishes `census.fips`, every check of which
    /// passes on the fixture lake, with `changes` made to its files, committed `BEFORE`.
    fn protocol_repo(f: &Fixture, changes: &[(&str, &str)]) -> PathBuf {
        let repo = f.work.join("repo");
        let mut files = BTreeMap::from([
            ("datasets/fips/arcform.yaml", PROTOCOL),
            (
                "datasets/fips/models/load.sql",
                "CREATE OR REPLACE TABLE fips AS SELECT * FROM read_csv('build/raw.csv');",
            ),
            (
                "datasets/fips/checks/loaded.sql",
                "SELECT code FROM fips WHERE code IS NULL;",
            ),
            (
                "datasets/fips/models/inputs.sql",
                "CREATE OR REPLACE VIEW served AS SELECT * FROM read_parquet('build/fips.parquet');\n\
                 CREATE OR REPLACE VIEW described AS SELECT content FROM read_text('build/datapackage.json');",
            ),
            (
                "datasets/fips/checks/codes.sql",
                "SELECT code FROM served WHERE code NOT IN ('01', '02');",
            ),
            (
                "datasets/fips/checks/notice.sql",
                "SELECT d.content FROM described d, read_text('../../notices.json') n \
                 WHERE NOT contains(n.content, json_extract_string(d.content, '$.licenses[0].name'));",
            ),
            (
                "datasets/fips/checks/lake.sql",
                "SELECT s.code FROM served s, read_text('build/lake.json') l \
                 WHERE NOT contains(l.content, 'census.fips');",
            ),
            ("notices.json", "[\"CC0-1.0\"]"),
        ]);
        files.extend(changes.iter().copied());
        for (path, text) in files {
            put(&repo, path, text);
        }
        git(&repo, &["init", "-q"], BEFORE);
        commit(&repo, BEFORE);
        repo
    }

    fn put(repo: &Path, path: &str, text: &str) {
        let path = repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit(repo: &Path, date: &str) {
        git(repo, &["add", "."], date);
        git(repo, &["commit", "-q", "-m", "change"], date);
    }

    /// The lake check's outcome with that repository's Protocols, holding the repository
    /// to being left as it was.
    fn protocol_outcome(f: &Fixture, repo: &Path) -> Outcome {
        let outcome = check(&Options {
            protocols: vec![repo.join("datasets")],
            ..options(f)
        })
        .unwrap();
        let left: Vec<_> = std::fs::read_dir(repo.join("datasets"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["fips"], "a copy was left behind");
        assert!(!repo.join("datasets/fips/build").exists());
        assert!(!repo.join("ran-after-the-publish").exists());
        outcome
    }

    #[test]
    fn a_protocols_checks_run_on_the_served_table_without_its_fetch() {
        let f = sound();
        let repo = protocol_repo(&f, &[]);
        let outcome = protocol_outcome(&f, &repo);
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert_eq!(outcome.checks.last(), Some(&("protocol_checks", 0)));
        assert_eq!(
            outcome.notes,
            [
                "protocol_checks: datasets/fips/arcform.yaml ran 4 steps on the tables served; not \
              run, because they need step 'fetch', which fetches (http_fetch): check_loaded"
            ]
        );
    }

    #[test]
    fn a_check_of_the_table_alone_is_drift() {
        let f = sound();
        let repo = protocol_repo(
            &f,
            &[(
                "datasets/fips/checks/codes.sql",
                "SELECT code, name FROM served WHERE code = '02';",
            )],
        );
        // A change to a file the check does not read dates nothing.
        put(&repo, "notices.json", "[\"CC0-1.0\", \"MIT\"]");
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", DRIFT)],
            "{:#?}",
            outcome.findings
        );
        let found = &outcome.findings[0];
        assert_eq!(
            found.detail,
            "datasets/fips/arcform.yaml step 'check_codes': a code is published that no state \
             has\n1 row: code | name\n  02 | Alaska"
        );
        assert_eq!(found.tables, ["census.fips"]);
        assert_eq!(
            found.inputs,
            [
                "datasets/fips/checks/codes.sql",
                "datasets/fips/models/inputs.sql"
            ]
        );
        assert!(!found.crash);
    }

    #[test]
    fn a_check_whose_own_file_changed_after_the_publish_is_awaiting_publish() {
        let f = sound();
        let repo = protocol_repo(&f, &[]);
        put(
            &repo,
            "datasets/fips/checks/codes.sql",
            "SELECT code FROM served;",
        );
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", AWAITING)]);
    }

    #[test]
    fn a_check_against_a_shared_file_is_main_disagrees_until_that_file_changes() {
        let f = sound();
        let repo = protocol_repo(&f, &[("notices.json", "[]")]);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", MAIN)],
            "{:#?}",
            outcome.findings
        );
        assert!(
            outcome.findings[0]
                .inputs
                .contains(&"notices.json".to_string()),
            "{:?}",
            outcome.findings[0].inputs
        );
        put(&repo, "notices.json", "[\"MIT\"]");
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", AWAITING)]);
    }

    #[test]
    fn a_check_against_the_other_tables_is_main_disagrees() {
        let f = sound();
        let repo = protocol_repo(
            &f,
            &[(
                "datasets/fips/checks/lake.sql",
                "SELECT s.code FROM served s, read_text('build/lake.json') l;",
            )],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", MAIN)]);
    }

    #[test]
    fn a_step_that_cannot_run_is_a_crash_and_the_checks_beside_it_still_run() {
        let f = sound();
        let repo = protocol_repo(
            &f,
            &[
                (
                    "datasets/fips/checks/codes.sql",
                    "SELECT no_such_column FROM served;",
                ),
                ("notices.json", "[]"),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", DRIFT), ("protocol_checks", MAIN)],
            "{:#?}",
            outcome.findings
        );
        let crash = &outcome.findings[0];
        assert!(crash.crash && crash.detail.contains("no_such_column"));
        assert!(!crash.detail.contains(".arc-test-"), "{}", crash.detail);
        assert_eq!(outcome.checks.last(), Some(&("protocol_checks", 2)));
    }

    #[test]
    fn a_failed_setup_step_names_the_checks_it_kept_from_running() {
        let f = sound();
        let repo = protocol_repo(
            &f,
            &[(
                "datasets/fips/models/inputs.sql",
                "CREATE OR REPLACE VIEW served AS SELECT * FROM read_parquet('build/fips.parquet');\n\
                 CREATE OR REPLACE TABLE described AS SELECT error('no descriptor') AS content \
                 FROM read_text('build/datapackage.json');",
            )],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)]);
        assert!(outcome.findings[0].crash);
        assert!(
            outcome.notes[0].contains(
                "need step 'inputs', which failed: check_codes, check_notice, check_lake"
            ),
            "{:?}",
            outcome.notes
        );
    }

    /// The graph does not see a table read inside a macro, so the step reading it looks
    /// runnable until it runs.
    #[test]
    fn a_step_reading_a_fetched_table_out_of_sight_is_left_out_not_drift() {
        let f = sound();
        let repo = protocol_repo(
            &f,
            &[(
                "datasets/fips/models/inputs.sql",
                "CREATE OR REPLACE VIEW served AS SELECT * FROM read_parquet('build/fips.parquet');\n\
                 CREATE OR REPLACE MACRO loaded() AS TABLE SELECT * FROM fips;\n\
                 CREATE OR REPLACE TABLE described AS SELECT code AS content FROM loaded();",
            )],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0].contains(
                "need step 'fetch', which fetches (http_fetch): check_loaded, check_codes, \
                 check_notice, check_lake"
            ),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn a_protocol_runs_with_the_parameters_its_publishing_run_had() {
        let f = sound();
        let path = f.lake.root.join("runs/run-1.json");
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["run"]["params"] = json!([
            {"key": "as_of", "value": "2026-11-14", "source": "cli"},
            {"key": "gone", "value": "x", "source": "cli"},
        ]);
        std::fs::write(&path, record.to_string()).unwrap();
        let manifest = PROTOCOL.replace(
            "steps:\n  - name: fetch",
            "params:\n  as_of: {}\nsteps:\n  - name: fetch",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (
                    "datasets/fips/checks/codes.sql",
                    "SELECT code, getenv('ARC_PARAM_AS_OF') AS as_of FROM served WHERE code = '01';",
                ),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)]);
        assert!(
            outcome.findings[0].detail.ends_with("01 | 2026-11-14"),
            "{}",
            outcome.findings[0].detail
        );

        // With no value on record the run is refused, and says so.
        record["run"]["params"][0]["value"] = json!("[redacted]");
        std::fs::write(&path, record.to_string()).unwrap();
        let outcome = protocol_outcome(&f, &repo);
        assert!(
            outcome.findings[0].crash && outcome.findings[0].detail.contains("as_of"),
            "{:#?}",
            outcome.findings
        );
    }

    /// `PROTOCOL` with `from` replaced by `to`.
    fn protocol_with(from: &str, to: &str) -> String {
        assert!(PROTOCOL.contains(from), "{from}");
        PROTOCOL.replacen(from, to, 1)
    }

    const FAILS: (&str, &str) = (
        "datasets/fips/checks/codes.sql",
        "SELECT code FROM served WHERE code = '01';",
    );

    /// `PROTOCOL` fetching the readable copy at `url` as well, and a check joining it to the
    /// published table.
    fn joining(url: &str) -> String {
        protocol_with(
            "  - name: load\n",
            &format!(
                "  - name: fetch_states\n    op: http_fetch@1\n    \
                 with: {{url: \"{url}\", out: ./build/states.parquet}}\n  - name: load\n"
            ),
        )
        .replacen(
            "  - name: check_notice\n",
            "  - name: check_join\n    check: checks/join.sql\n    \
             risk: a code is in no state of the other table\n  - name: check_notice\n",
            1,
        )
    }

    const JOIN: (&str, &str) = (
        "datasets/fips/checks/join.sql",
        "SELECT s.code FROM served s ANTI JOIN read_parquet('build/states.parquet') o \
         USING (code);",
    );

    /// `sound`, with a second sound table, `census.states`, holding `rows`.
    fn beside(rows: &str) -> (Fixture, String) {
        let f = sound();
        let url = f.lake.server.url("census/states.parquet");
        let mut stored = descriptor(&url);
        stored["name"] = json!("states");
        stored["resources"][0]["name"] = json!("states");
        let stamped = embedded_form(&stored);
        f.lake.store("census.states", &stored);
        let path = f.work.join("states.parquet");
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT * FROM (VALUES {rows}) t(code, name)) TO '{}' \
             (FORMAT parquet, KV_METADATA {{'datapackage.json': '{}'}});",
            path.display(),
            stamped.to_string().replace('\'', "''")
        ))
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        f.lake.run(
            "run-2",
            PUBLISHED,
            &["census.states"],
            &[("census/states.parquet", &bytes)],
            &[],
        );
        let record_path = f.lake.root.join("runs/run-2.json");
        let mut record: Value =
            serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
        record["run"] = json!({"run_id": "run-2", "engine": {"arc": "0.2.0", "duckdb": linked()}});
        record["steps"].as_array_mut().unwrap().insert(
            0,
            json!({"name": "stamp", "op_ref": {"name": "parquet_export"},
                   "resolved_with": {"descriptor": "build/stage/described.json"}}),
        );
        std::fs::write(&record_path, record.to_string()).unwrap();
        (f, url)
    }

    /// What `protocol_checks` found and noted of a repository whose Protocol is `manifest`.
    fn joined(f: &Fixture, manifest: &str) -> (Vec<Finding>, String) {
        let repo = protocol_repo(f, &[("datasets/fips/arcform.yaml", manifest), JOIN]);
        let outcome = protocol_outcome(f, &repo);
        std::fs::remove_dir_all(&repo).unwrap();
        let mut found = outcome.findings;
        found.retain(|x| x.check == "protocol_checks");
        (found, outcome.notes.join("\n"))
    }

    #[test]
    fn a_check_joining_a_fetched_copy_of_another_table_runs_on_the_one_served() {
        let (f, url) = beside("('01', 'Alabama'), ('02', 'Alaska')");
        // A read past a cache names the same copy.
        for url in [url.clone(), format!("{url}?v=2")] {
            let (found, notes) = joined(&f, &joining(&url));
            assert!(found.is_empty(), "{found:#?}");
            assert!(
                notes.contains(
                    "ran 5 steps on the tables served; not run, because they need step 'fetch', \
                     which fetches (http_fetch): check_loaded"
                ),
                "{notes}"
            );
            assert!(!notes.contains("check_join"), "{notes}");
        }
    }

    #[test]
    fn a_fetch_pinned_to_the_digest_of_the_copy_served_reads_that_copy() {
        let (f, url) = beside("('01', 'Alabama')");
        let copy = f.lake.root.join("census/states.parquet");
        let digest = crate::fetch_cache::hash_file(&copy).unwrap();
        let pinned = joining(&url).replacen(
            "out: ./build/states.parquet",
            &format!("out: ./build/states.parquet, sha256: \"{digest}\""),
            1,
        );
        assert!(pinned.contains(&digest));
        let (found, _) = joined(&f, &pinned);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].detail.ends_with("1 row: code\n  02"), "{found:#?}");
    }

    #[test]
    fn a_check_that_fails_against_another_tables_copy_is_drift() {
        let (f, url) = beside("('01', 'Alabama')");
        let repo = protocol_repo(&f, &[("datasets/fips/arcform.yaml", &joining(&url)), JOIN]);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", DRIFT)],
            "{:#?}",
            outcome.findings
        );
        let found = &outcome.findings[0];
        assert_eq!(found.tables, ["census.fips"]);
        assert!(!found.crash);
        assert!(found.detail.ends_with("1 row: code\n  02"), "{found:#?}");
        let opts = Options {
            protocols: vec![repo.join("datasets")],
            ..options(&f)
        };
        let err = run(&opts, &mut Vec::new()).unwrap_err();
        assert!(matches!(err, Error::LakeCheckDrift(_)), "{err}");
        assert_eq!(err.exit_code(), 1);
    }

    #[test]
    fn a_check_against_another_tables_copy_changed_after_publish_is_awaiting_publish() {
        let (f, url) = beside("('01', 'Alabama')");
        let manifest = joining(&url);
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (
                    JOIN.0,
                    "SELECT s.code FROM served s ANTI JOIN read_parquet('build/states.parquet') o \
                     USING (code) WHERE s.code = '01';",
                ),
            ],
        );
        // Editing the check SQL after the publish makes the failing join awaiting_publish.
        put(&repo, JOIN.0, JOIN.1);
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", AWAITING)],
            "{:#?}",
            outcome.findings
        );
        let opts = Options {
            protocols: vec![repo.join("datasets")],
            ..options(&f)
        };
        run(&opts, &mut Vec::new()).unwrap();
        std::fs::remove_dir_all(&repo).unwrap();

        // Editing the check's lines in arcform.yaml after the publish does the same.
        let repo = protocol_repo(&f, &[("datasets/fips/arcform.yaml", &manifest), JOIN]);
        let edited = manifest.replacen(
            "risk: a code is in no state of the other table",
            "risk: a code is missing from states",
            1,
        );
        put(&repo, "datasets/fips/arcform.yaml", &edited);
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", AWAITING)],
            "{:#?}",
            outcome.findings
        );
        let opts = Options {
            protocols: vec![repo.join("datasets")],
            ..options(&f)
        };
        run(&opts, &mut Vec::new()).unwrap();
    }

    #[test]
    fn repointing_a_fetched_copy_after_publish_is_awaiting_publish() {
        let (f, states_url) = beside("('01', 'Alabama'), ('02', 'Alaska')");
        // Add a second sound served table (`census.subset`) missing code `'02'`.
        let subset_url = f.lake.server.url("census/subset.parquet");
        let mut stored = descriptor(&subset_url);
        stored["name"] = json!("subset");
        stored["resources"][0]["name"] = json!("subset");
        let stamped = embedded_form(&stored);
        f.lake.store("census.subset", &stored);
        let path = f.work.join("subset.parquet");
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT * FROM (VALUES ('01', 'Alabama')) t(code, name)) TO '{}' \
             (FORMAT parquet, KV_METADATA {{'datapackage.json': '{}'}});",
            path.display(),
            stamped.to_string().replace('\'', "''")
        ))
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        f.lake.run(
            "run-3",
            PUBLISHED,
            &["census.subset"],
            &[("census/subset.parquet", &bytes)],
            &[],
        );
        let record_path = f.lake.root.join("runs/run-3.json");
        let mut record: Value =
            serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
        record["run"] = json!({"run_id": "run-3", "engine": {"arc": "0.2.0", "duckdb": linked()}});
        record["steps"].as_array_mut().unwrap().insert(
            0,
            json!({"name": "stamp", "op_ref": {"name": "parquet_export"},
                   "resolved_with": {"descriptor": "build/stage/described.json"}}),
        );
        std::fs::write(&record_path, record.to_string()).unwrap();

        let before = joining(&states_url);
        let repo = protocol_repo(&f, &[("datasets/fips/arcform.yaml", &before), JOIN]);
        // Repoint only `fetch_states`'s `url:` after publish without editing `checks/join.sql`
        // or `check_join`: the new failing join is awaiting_publish (exit 0).
        let after = before.replacen(&states_url, &subset_url, 1);
        put(&repo, "datasets/fips/arcform.yaml", &after);
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", AWAITING)],
            "{:#?}",
            outcome.findings
        );
        let opts = Options {
            protocols: vec![repo.join("datasets")],
            ..options(&f)
        };
        run(&opts, &mut Vec::new()).unwrap();
        std::fs::remove_dir_all(&repo).unwrap();

        // Editing `fetch_states` still does not date an unrelated failing check (`check_codes`).
        let repo = protocol_repo(&f, &[("datasets/fips/arcform.yaml", &before), JOIN, FAILS]);
        put(&repo, "datasets/fips/arcform.yaml", &after);
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        let codes = outcome
            .findings
            .iter()
            .find(|x| x.detail.contains("step 'check_codes'"))
            .expect("check_codes finding");
        let join = outcome
            .findings
            .iter()
            .find(|x| x.detail.contains("step 'check_join'"))
            .expect("check_join finding");
        assert_eq!(codes.kind, DRIFT, "{codes:#?}");
        assert_eq!(join.kind, AWAITING, "{join:#?}");
    }

    #[test]
    fn a_check_joining_another_tables_copy_and_a_shared_file_is_main_disagrees() {
        let (f, url) = beside("('01', 'Alabama')");
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &joining(&url)),
                (
                    JOIN.0,
                    "SELECT s.code FROM served s ANTI JOIN read_parquet('build/states.parquet') o \
                     USING (code), read_text('../../notices.json') n WHERE n.content != '';",
                ),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", MAIN)],
            "{:#?}",
            outcome.findings
        );
        let opts = Options {
            protocols: vec![repo.join("datasets")],
            ..options(&f)
        };
        run(&opts, &mut Vec::new()).unwrap();
    }

    #[test]
    fn a_fetched_copy_makes_no_step_downstream_of_the_published_table() {
        let (f, url) = beside("('01', 'Alabama')");
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &joining(&url)),
                (
                    JOIN.0,
                    "SELECT code FROM read_parquet('build/states.parquet');",
                ),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        let notes = outcome.notes.join("\n");
        assert!(
            notes.contains("read none of the published files: check_join"),
            "{notes}"
        );
    }

    #[test]
    fn a_fetch_that_is_not_another_tables_served_copy_still_keeps_its_checks_from_running() {
        let (f, url) = beside("('01', 'Alabama'), ('02', 'Alaska')");
        let pinned = joining(&url).replacen(
            "out: ./build/states.parquet",
            &format!("out: ./build/states.parquet, sha256: {}", "a".repeat(64)),
            1,
        );
        let elsewhere = f.lake.server.url("census/other.parquet");
        // The copy this Protocol publishes is no longer the one it fetched before publishing.
        for manifest in [joining(&elsewhere), joining(&f.url), pinned] {
            let (found, notes) = joined(&f, &manifest);
            assert!(found.is_empty(), "{found:#?}");
            assert!(
                notes.contains("need step 'fetch_states', which fetches (http_fetch): check_join"),
                "{notes}"
            );
        }
    }

    #[test]
    fn a_fetched_copy_that_could_not_be_read_keeps_its_checks_from_running() {
        let (f, url) = beside("('01', 'Alabama'), ('02', 'Alaska')");
        std::fs::remove_file(f.lake.root.join("census/states.parquet")).unwrap();
        let (found, notes) = joined(&f, &joining(&url));
        assert!(found.is_empty(), "{found:#?}");
        assert!(
            notes.contains("need census.states, whose copy could not be read: check_join"),
            "{notes}"
        );
    }

    #[test]
    fn a_fetched_copy_never_stands_in_for_the_file_the_protocol_publishes() {
        let (f, url) = beside("('99', 'Nowhere')");
        // It publishes the file it fetched as it came, so no other step writes it.
        let stamp = "  - name: stamp\n    op: parquet_export@1\n    \
                     with: {input: fips, dest: build/fips.parquet}\n";
        let manifest = joining(&url);
        assert!(manifest.contains(stamp));
        let manifest = manifest.replacen(stamp, "", 1).replacen(
            "./build/states.parquet",
            "./build/fips.parquet",
            1,
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (JOIN.0, "SELECT code FROM served WHERE code = '99';"),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert!(
            !outcome
                .findings
                .iter()
                .any(|x| x.check == "protocol_checks"),
            "{:#?}",
            outcome.findings
        );
        assert!(
            !outcome.notes.join("\n").contains("check_join"),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn a_check_between_two_publishes_runs_and_one_after_the_last_is_named() {
        let f = sound();
        let first = "  - name: publish_first\n    op: ducklake_write@1\n    with:\n      \
             public_base: https://lake.example/\n      catalog: catalog/open.ducklake\n      \
             data_path: lake/\n      local_catalog: build/lake/open.ducklake\n      tables:\n        \
             - table: census.other\n          from: build/other.parquet\n          \
             descriptor: build/other.json\n          readable_copy: census/other.parquet\n      \
             credential:\n        type: r2\n        bucket: b\n        \
             env: {key_id: LAKE_T_KEY, secret: LAKE_T_SECRET, account_id: LAKE_T_ACCOUNT}\n";
        let manifest = protocol_with(
            "  - name: check_codes",
            &format!("{first}  - name: check_codes"),
        ) + "  - name: check_late\n    check: checks/codes.sql\n    risk: too late\n";
        let repo = protocol_repo(&f, &[("datasets/fips/arcform.yaml", &manifest), FAILS]);
        let outcome = protocol_outcome(&f, &repo);
        let found: Vec<_> = outcome
            .findings
            .iter()
            .filter(|f| f.check == "protocol_checks")
            .collect();
        assert_eq!(found.len(), 1, "{:#?}", outcome.findings);
        assert!(
            found[0].detail.contains("step 'check_codes'"),
            "{}",
            found[0].detail
        );
        assert!(
            outcome.notes.iter().any(|n| n
                .contains("not run, because they run only after the publish: check_late")),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn a_hook_the_copy_never_runs_keeps_no_check_from_running() {
        let f = sound();
        let manifest = protocol_with(
            "steps:\n",
            "hooks:\n  on_success:\n    name: tell\n    sql: models/tell.sql\nsteps:\n",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (
                    "datasets/fips/models/tell.sql",
                    "COPY (SELECT 1) TO 's3://elsewhere/x.parquet';",
                ),
                FAILS,
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", DRIFT)],
            "{:?}",
            outcome.notes
        );
        assert!(!outcome.findings[0].crash);
    }

    #[test]
    fn a_finding_is_dated_by_the_manifest_lines_of_its_own_steps() {
        let f = sound();
        let repo = protocol_repo(&f, &[FAILS]);
        // Another step's lines say nothing of this finding.
        let other = protocol_with("a table loads empty", "the table loads empty");
        put(&repo, "datasets/fips/arcform.yaml", &other);
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)]);
        // The step it reads through does.
        let own = other.replace(
            "    sql: models/inputs.sql\n",
            "    sql: models/inputs.sql\n    description: what is served\n",
        );
        put(&repo, "datasets/fips/arcform.yaml", &own);
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", AWAITING)]);
    }

    #[test]
    fn a_macro_made_in_a_step_of_its_own_is_there_for_the_checks() {
        let f = sound();
        let manifest = protocol_with(
            "  - name: inputs\n",
            "  - name: helpers\n    sql: models/helpers.sql\n  - name: inputs\n",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (
                    "datasets/fips/models/helpers.sql",
                    "CREATE OR REPLACE MACRO known(x) AS x IN ('01', '02');",
                ),
                (
                    "datasets/fips/checks/codes.sql",
                    "SELECT code FROM served WHERE NOT known(code);",
                ),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0].contains("ran 5 steps"),
            "{:?}",
            outcome.notes
        );

        // Nothing links the macro to the check, and its change after the publish still dates it.
        put(
            &repo,
            "datasets/fips/models/helpers.sql",
            "CREATE OR REPLACE MACRO known(x) AS x IN ('02');",
        );
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", AWAITING)]);
    }

    /// A copy has no earlier runs, and a measure of a fetched table is not taken: a check on
    /// either would pass for want of rows.
    #[test]
    fn a_check_on_measures_that_were_not_taken_is_named_not_passed() {
        let f = sound();
        let manifest = protocol_with(
            "  - name: check_codes\n",
            "  - name: count_served\n    measure: measures/served.sql\n  \
             - name: check_served\n    check: checks/served.sql\n    risk: too few rows\n  \
             - name: check_history\n    check: checks/history.sql\n    risk: rows vanish\n  \
             - name: count_loaded\n    measure: measures/loaded.sql\n  \
             - name: check_loss\n    check: checks/loss.sql\n    risk: rows are lost\n  \
             - name: check_codes\n",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (
                    "datasets/fips/measures/served.sql",
                    "SELECT count(*) AS n FROM served;",
                ),
                (
                    "datasets/fips/measures/loaded.sql",
                    "SELECT count(*) AS n FROM fips;",
                ),
                (
                    "datasets/fips/checks/served.sql",
                    "SELECT * FROM measures WHERE name = 'count_served.n' AND value < 1000;",
                ),
                (
                    "datasets/fips/checks/history.sql",
                    "SELECT m.* FROM measures m JOIN measure_history h USING (name), served;",
                ),
                (
                    "datasets/fips/checks/loss.sql",
                    "SELECT m.* FROM measures m, served WHERE m.name = 'count_loaded.n';",
                ),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(
            kinds(&outcome),
            [("protocol_checks", DRIFT)],
            "{:#?}",
            outcome.findings
        );
        assert!(outcome.findings[0].detail.contains("step 'check_served'"));
        let note = &outcome.notes[0];
        assert!(
            note.contains("read measure_history, and a copy has no earlier runs: check_history"),
            "{note}"
        );
        assert!(
            note.contains(
                "need step 'fetch', which fetches (http_fetch): check_loaded, check_loss"
            ),
            "{note}"
        );
    }

    /// A check that reads no published table says nothing of one, so it is named as not run.
    #[test]
    fn a_check_reading_nothing_published_is_named_not_run() {
        let f = sound();
        let manifest = protocol_with(
            "  - name: check_codes\n",
            "  - name: check_alone\n    check: checks/alone.sql\n    risk: none\n  \
             - name: check_codes\n",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                ("datasets/fips/checks/alone.sql", "SELECT 1 AS found;"),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        std::fs::remove_dir_all(&repo).unwrap();
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0].contains("read none of the published files: check_alone"),
            "{:?}",
            outcome.notes
        );
    }

    /// A macro is kept with whatever else its file does, and a check that lacks one because
    /// that needs a fetch, or failed, is named and not a second crash.
    #[test]
    fn a_macro_stands_or_falls_with_the_rest_of_its_step() {
        let f = sound();
        let manifest = protocol_with(
            "  - name: check_codes\n",
            "  - name: copy_served\n    sql: models/copied.sql\n  - name: helpers\n    \
             sql: models/helpers.sql\n  - name: check_codes\n",
        );
        let of = |copied: &str, first: &str| {
            let copied = format!("CREATE OR REPLACE TABLE copied AS {copied};");
            let helpers = format!(
                "-- helpers\n{first};\n-- known states\nCREATE MACRO known(x) AS x = '02';"
            );
            let repo = protocol_repo(
                &f,
                &[
                    ("datasets/fips/arcform.yaml", &manifest),
                    ("datasets/fips/models/copied.sql", &copied),
                    ("datasets/fips/models/helpers.sql", &helpers),
                    (
                        "datasets/fips/checks/codes.sql",
                        "SELECT code FROM served WHERE NOT known(code);",
                    ),
                ],
            );
            let outcome = protocol_outcome(&f, &repo);
            std::fs::remove_dir_all(&repo).unwrap();
            outcome
        };
        // The first table comes from no published file, so only the index calls for it.
        for (copied, first) in [
            (
                "SELECT '02' AS code",
                "CREATE INDEX by_code ON copied (code)",
            ),
            (
                "SELECT * FROM served",
                "UPDATE copied SET code = trim(code)",
            ),
        ] {
            let outcome = of(copied, first);
            assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)], "{first}");
            assert!(!outcome.findings[0].crash, "{:#?}", outcome.findings);
        }
        for first in [
            "CREATE INDEX by_code ON fips (code)",
            "UPDATE fips SET code = trim(code)",
        ] {
            let outcome = of("SELECT * FROM served", first);
            assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
            assert!(
                outcome.notes[0].contains("which fetches (http_fetch): check_loaded, check_codes"),
                "{first}: {:?}",
                outcome.notes
            );
        }
        let outcome = of("SELECT * FROM served", "SELECT error('broken')");
        assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)]);
        assert!(outcome.findings[0].detail.contains("step 'helpers'"));
        assert!(
            outcome.notes[0].contains("need step 'helpers', which failed: check_codes"),
            "{:?}",
            outcome.notes
        );
    }

    /// An index makes no table, and is no macro either: it says nothing of the checks after it.
    #[test]
    fn an_index_on_a_fetched_table_neither_runs_nor_dates_a_finding() {
        let f = sound();
        let manifest = protocol_with(
            "  - name: inputs\n",
            "  - name: index\n    sql: models/index.sql\n  - name: unindex\n    \
             sql: models/unindex.sql\n  - name: inputs\n",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (
                    "datasets/fips/models/index.sql",
                    "CREATE INDEX by_created_at ON fips (code);",
                ),
                (
                    "datasets/fips/models/unindex.sql",
                    "-- before the load that will recreate it\nDROP INDEX by_created_at;",
                ),
                FAILS,
            ],
        );
        put(
            &repo,
            "datasets/fips/models/index.sql",
            "CREATE UNIQUE INDEX by_created_at ON fips (code);",
        );
        commit(&repo, AFTER);
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)]);
        assert!(!outcome.findings[0].crash, "{:#?}", outcome.findings);
    }

    /// arc measures every table a step makes, and the copy holds only those made in it.
    #[test]
    fn a_check_on_measures_runs_only_on_those_it_names_that_were_taken() {
        let f = sound();
        let manifest = protocol_with(
            "  - name: check_codes\n",
            "  - name: count_served\n    measure: measures/served.sql\n  \
             - name: copy_served\n    sql: models/copied.sql\n  - name: check_codes\n",
        );
        let of = |check: &str| {
            let repo = protocol_repo(
                &f,
                &[
                    ("datasets/fips/arcform.yaml", &manifest),
                    (
                        "datasets/fips/measures/served.sql",
                        "SELECT count(*) AS n FROM served;",
                    ),
                    (
                        "datasets/fips/models/copied.sql",
                        "CREATE OR REPLACE TABLE copied AS SELECT * FROM served;",
                    ),
                    ("datasets/fips/checks/codes.sql", check),
                ],
            );
            let outcome = protocol_outcome(&f, &repo);
            std::fs::remove_dir_all(&repo).unwrap();
            outcome
        };
        // The fetched table's rows are not there to compare.
        let outcome = of("SELECT * FROM measures, served WHERE name = 'table:fips.row_count';");
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0].contains("which fetches (http_fetch): check_loaded, check_codes"),
            "{:?}",
            outcome.notes
        );
        // Nor can one that names none be told to have them.
        let outcome = of("SELECT * FROM measures WHERE name LIKE '%.row_count' AND value = 0;");
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0].contains("read measures without naming one taken here: check_codes"),
            "{:?}",
            outcome.notes
        );
        // A table made here from the served one is measured here.
        let outcome = of("SELECT * FROM measures WHERE name = 'table:copied.row_count';");
        assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)]);
        assert!(!outcome.findings[0].crash, "{:#?}", outcome.findings);
    }

    /// A missing file is the Protocol's fault, however like a fetched table's its name is.
    #[test]
    fn a_missing_file_named_like_a_fetched_table_is_a_crash() {
        let f = sound();
        let repo = protocol_repo(
            &f,
            &[(
                "datasets/fips/checks/codes.sql",
                "SELECT s.code FROM served s, read_csv('fips.csv') t;",
            )],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert_eq!(kinds(&outcome), [("protocol_checks", DRIFT)]);
        assert!(outcome.findings[0].crash, "{:#?}", outcome.findings);
    }

    /// A child Protocol's script is as able to fetch as the Protocol's own.
    #[test]
    fn a_child_protocol_that_runs_a_script_is_not_started() {
        let f = sound();
        let manifest = protocol_with(
            "  - name: inputs\n",
            "  - name: child\n    op: run_protocol@1\n    with: {protocol: ./child}\n    \
             produces: [build/ref.csv]\n  - name: inputs\n",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                (
                    "datasets/fips/child/arcform.yaml",
                    "name: child\nengine: duckdb\nsteps:\n  - name: get\n    \
                     command: \"touch ../../../../ran-after-the-publish\"\n",
                ),
                (
                    "datasets/fips/checks/codes.sql",
                    "SELECT code FROM served WHERE code NOT IN (SELECT code FROM read_csv('build/ref.csv'));",
                ),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0]
                .contains("need step 'child', which runs a script that may fetch: check_codes"),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn a_warning_check_is_a_note_not_a_finding() {
        let f = sound();
        let manifest = PROTOCOL.replace(
            "risk: a code is published that no state has",
            "risk: an odd code\n    severity: warn",
        );
        let repo = protocol_repo(
            &f,
            &[
                ("datasets/fips/arcform.yaml", &manifest),
                ("datasets/fips/checks/codes.sql", "SELECT code FROM served;"),
            ],
        );
        let outcome = protocol_outcome(&f, &repo);
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[1].contains("warns: check_codes: an odd code\n2 rows: code"),
            "{:?}",
            outcome.notes
        );
    }

    #[test]
    fn a_protocol_whose_table_is_not_in_the_lake_is_a_note() {
        let f = sound();
        let manifest = PROTOCOL.replace("table: census.fips", "table: census.new");
        let repo = protocol_repo(&f, &[("datasets/fips/arcform.yaml", &manifest)]);
        let outcome = protocol_outcome(&f, &repo);
        assert!(outcome.findings.is_empty(), "{:#?}", outcome.findings);
        assert!(
            outcome.notes[0].contains("was not run"),
            "{:?}",
            outcome.notes
        );
    }
}
