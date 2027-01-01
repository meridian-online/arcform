//! The files beside a Protocol's spec that `arc protocol write-file` and the
//! `protocol_write_file` tool write: a table's schema, a chart, a dashboard, a
//! check query, the README; and the move of a Protocol's old `panels/` files
//! into `dashboards/`.
//!
//! One function does the work for both surfaces, so the same request writes the
//! same bytes from either. Every refusal is decided before anything is created,
//! so a refused request leaves the folder as it was: no new `schemas/`,
//! `charts/`, `dashboards/` or `checks/` folder, and no file.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::bound_dir::{BoundDir, Entry};
use crate::chart_check::{CHARTS_DIR, DASHBOARDS_DIR, PANELS_DIR};
use crate::error::{Error, Result};
use crate::history::LocalHistory;
use crate::manifest::MANIFEST_FILENAME;

/// The folder holding a Protocol's check SQL queries, relative to the Protocol's folder.
pub(crate) const CHECKS_DIR: &str = "checks";

/// What a path inside a Protocol's folder is, among the files this module writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtocolFileKind {
    Schema,
    Chart,
    Dashboard,
    Check,
    Readme,
    Report,
}

impl ProtocolFileKind {
    /// The kind of the file at `rel`, a path relative to the Protocol's folder:
    /// `schemas/<name>.json`, `charts/<name>.yaml`, `dashboards/<name>.yaml`,
    /// `checks/<name>.sql`, `README.md` or `report.md`.
    /// Any other path is none.
    pub(crate) fn from_path(rel: &Path) -> Option<Self> {
        let parts: Vec<&str> = rel
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .map(|c| match c {
                Component::Normal(part) => part.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let named = |file: &str, extension: &str| {
            file.strip_suffix(extension)
                .is_some_and(|stem| !stem.is_empty())
        };
        match parts.as_slice() {
            ["README.md"] => Some(Self::Readme),
            ["report.md"] => Some(Self::Report),
            ["schemas", file] if named(file, ".json") => Some(Self::Schema),
            [CHARTS_DIR, file] if named(file, ".yaml") => Some(Self::Chart),
            [DASHBOARDS_DIR, file] if named(file, ".yaml") => Some(Self::Dashboard),
            [CHECKS_DIR, file] if named(file, ".sql") => Some(Self::Check),
            _ => None,
        }
    }

    /// The word the result names the kind by.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Schema => "schema",
            Self::Chart => "chart",
            Self::Dashboard => "dashboard",
            Self::Check => "check",
            Self::Readme => "readme",
            Self::Report => "report",
        }
    }
}

/// A file written, as the caller reports it.
#[derive(Debug)]
pub(crate) struct WrittenFile {
    /// The file's path relative to the Protocol's folder.
    pub(crate) path: PathBuf,
    pub(crate) kind: ProtocolFileKind,
    /// Things the content does that the writer would have the author know; the
    /// file is written all the same.
    pub(crate) warnings: Vec<String>,
}

/// Whether `rel` names a place inside a folder by its components alone: a
/// relative path with no `..`, root or drive prefix.
pub(crate) fn stays_inside_by_name(rel: &Path) -> bool {
    rel.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Whether `path`, a place under `dir`, resolves inside `dir`: the nearest
/// ancestor of it that exists, canonicalised, must sit under the canonical
/// `dir`, which catches a symbolic link that points out. Creates nothing.
pub(crate) fn resolves_inside(dir: &Path, path: &Path) -> Result<bool> {
    match crate::subflow::canonicalize_inside(dir, path) {
        Ok(_) => Ok(true),
        Err(Error::ManifestValidation(_)) => Ok(false),
        Err(other) => Err(other),
    }
}

/// Resolve a manifest-supplied SQL path `sql_path` inside `dir`, refusing traversal
/// components (`..`, root/drive prefixes) and symbolic links escaping `dir`.
pub(crate) fn checked_sql_path(dir: &Path, sql_path: &str) -> Result<PathBuf> {
    let rel_path = Path::new(sql_path);
    let full = dir.join(rel_path);
    if !stays_inside_by_name(rel_path) || !resolves_inside(dir, &full)? {
        return Err(Error::ManifestValidation(format!(
            "SQL path '{sql_path}' resolves outside the Protocol directory"
        )));
    }
    Ok(full)
}

/// Whether `path` may be atomically replaced inside `dir`. The replacement is renamed
/// into `path`'s folder, so that folder must resolve inside `dir` (a linked folder
/// outside holding a link back in is refused); then `path` itself must resolve inside
/// [`resolves_inside`], or be a dangling symbolic link (an atomic rename replaces the
/// link without writing to its target).
pub(crate) fn resolves_inside_for_replace(dir: &Path, path: &Path) -> Result<bool> {
    match path.parent() {
        Some(parent) if resolves_inside(dir, parent)? => {}
        _ => return Ok(false),
    }
    if resolves_inside(dir, path)? {
        return Ok(true);
    }
    let is_dangling_leaf = fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_symlink())
        && fs::canonicalize(path).is_err();
    if is_dangling_leaf && let Some(parent) = path.parent() {
        return resolves_inside(dir, parent);
    }
    Ok(false)
}

/// Why a writer may not replace a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplaceFault {
    /// The file, or the folder it is in, resolves outside the Protocol's folder.
    Outside,
    /// The file is the spec or version log of this name, of the Protocol or of one
    /// nested in it, by its own name or because the spec or log links to it.
    Protected(&'static str),
}

/// Why the file at `path` may not be replaced by a writer working in the Protocol at
/// `dir`, or `None` when it may. Creates nothing, so a caller asks before it writes
/// and words the refusal for its own request; [`replace_file`] asks again. A place that
/// cannot be resolved, `dir` itself included, is not known to be inside, so is outside.
pub(crate) fn replace_fault(dir: &Path, path: &Path) -> Option<ReplaceFault> {
    if !resolves_inside_for_replace(dir, path).unwrap_or(false) {
        return Some(ReplaceFault::Outside);
    }
    protected_destination(dir, path).map(ReplaceFault::Protected)
}

/// The files a Protocol's folder holds that no writer here may replace.
const PROTECTED: [&str; 3] = [
    MANIFEST_FILENAME,
    crate::history::VERSIONS_FILENAME,
    crate::history::OLD_VERSIONS_FILENAME,
];

/// The protected filename `path` carries as its own name, if any (case-insensitive).
pub(crate) fn protected_name(path: &Path) -> Option<&'static str> {
    // A path with no file name gives an empty one, which is none of these.
    let name = Path::new(path.file_name().unwrap_or_default());
    PROTECTED
        .into_iter()
        .find(|own| crate::subflow::same_place(name, Path::new(own)))
}

/// The symlink trails of every spec or version log under a Protocol's folder, scanned
/// once so callers checking many destinations (such as archive members or a subflow's
/// directory output) do not walk the tree for each file.
pub(crate) struct ProtectedTargets {
    links: Vec<(&'static str, crate::subflow::Trail)>,
}

/// The priority of a protected filename (`arcform.yaml` before `protocol-versions.jsonl`
/// before `arcform-log.txt`), matching [`PROTECTED`].
fn protected_rank(path: &Path) -> usize {
    let name = Path::new(path.file_name().unwrap_or_default());
    PROTECTED
        .into_iter()
        .position(|own| crate::subflow::same_place(name, Path::new(own)))
        .unwrap_or(PROTECTED.len())
}

/// Directory entries of `folder` in deterministic order: protected files first in
/// [`PROTECTED`] order (`arcform.yaml`, `protocol-versions.jsonl`, `arcform-log.txt`),
/// then remaining entries by case-insensitive name.
fn sorted_entries(folder: &Path) -> Vec<fs::DirEntry> {
    let mut entries: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    entries.sort_by(|a, b| {
        let a_path = a.path();
        let b_path = b.path();
        let a_name = a.file_name();
        let b_name = b.file_name();
        protected_rank(&a_path)
            .cmp(&protected_rank(&b_path))
            .then_with(|| {
                a_name
                    .to_string_lossy()
                    .to_lowercase()
                    .cmp(&b_name.to_string_lossy().to_lowercase())
            })
            .then_with(|| a_name.cmp(&b_name))
    });
    entries
}

impl ProtectedTargets {
    pub(crate) fn scan(dir: &Path) -> Self {
        let mut links = Vec::new();
        // A folder that cannot be listed holds no spec arc could read, and is passed over.
        let mut folders = VecDeque::from([dir.to_path_buf()]);
        while let Some(folder) = folders.pop_front() {
            for found in sorted_entries(&folder) {
                let Ok(kind) = found.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if found.file_name() != ".git" {
                        folders.push_back(found.path());
                    }
                } else if kind.is_symlink()
                    && let Some(own) = protected_name(&found.path())
                {
                    links.push((own, crate::subflow::follow(&found.path())));
                }
            }
        }
        Self { links }
    }

    /// The name of the spec or version log `path` would write over, if any.
    pub(crate) fn check(&self, path: &Path) -> Option<&'static str> {
        if let Some(own) = protected_name(path) {
            return Some(own);
        }
        let end = crate::subflow::follow(path).end;
        if let Some(own) = end.as_deref().and_then(protected_name) {
            return Some(own);
        }
        self.check_links(path, end.as_deref())
    }

    fn check_links(&self, path: &Path, end: Option<&Path>) -> Option<&'static str> {
        use crate::subflow::{follow, same_place};

        if self.links.is_empty() {
            return None;
        }
        // The entry a write replaces: `path` itself, which may be a link.
        let folder = path.parent().and_then(|parent| follow(parent).end);
        let (Some(folder), Some(name)) = (folder, path.file_name()) else {
            return None;
        };
        let entry = folder.join(name);
        for (own, trail) in &self.links {
            let ends = trail.end.as_deref().zip(end);
            let mut places = trail.links.iter().chain(&trail.end);
            if places.any(|place| same_place(place, &entry))
                || ends.is_some_and(|(theirs, ours)| same_place(theirs, ours))
            {
                return Some(*own);
            }
        }
        None
    }

    /// Whether replacing or clearing `target_dir` would remove a spec or version log:
    /// either a file of a protected name inside `target_dir`, or any hop or resolved
    /// target of a protected symlink that lies inside `target_dir`.
    pub(crate) fn check_dir(&self, target_dir: &Path) -> Option<&'static str> {
        if let Some(own) = dir_holds_protected(target_dir) {
            return Some(own);
        }
        if self.links.is_empty() {
            return None;
        }
        let canon_dir = crate::subflow::follow(target_dir).end?;
        for (own, trail) in &self.links {
            let mut places = trail.links.iter().chain(&trail.end);
            if places.any(|place| path_within(place, &canon_dir)) {
                return Some(*own);
            }
        }
        None
    }
}

/// Whether `path` is `dir` or sits below it, compared component-by-component without
/// regard to case (matching [`crate::subflow::same_place`]).
fn path_within(path: &Path, dir: &Path) -> bool {
    let mut path_parts = path.components();
    for dir_part in dir.components() {
        let Some(part) = path_parts.next() else {
            return false;
        };
        let folded = |c: std::path::Component<'_>| c.as_os_str().to_string_lossy().to_lowercase();
        if folded(part) != folded(dir_part) {
            return false;
        }
    }
    true
}

/// Whether `dir` (without following linked folders) holds a spec or version log anywhere
/// inside it. Used before replacing an existing folder whole.
pub(crate) fn dir_holds_protected(dir: &Path) -> Option<&'static str> {
    let mut folders = VecDeque::from([dir.to_path_buf()]);
    while let Some(folder) = folders.pop_front() {
        for found in sorted_entries(&folder) {
            let Ok(kind) = found.file_type() else {
                continue;
            };
            if let Some(own) = protected_name(&found.path()) {
                return Some(own);
            }
            if kind.is_dir() && found.file_name() != ".git" {
                folders.push_back(found.path());
            }
        }
    }
    None
}

/// The name of the spec or version log `path` would write over, if any: by its own
/// name, by the name it resolves to, or by being a place that a spec or version log
/// under `dir` links to or through. A file not yet there counts, since writing it would
/// give a dangling link its file, and so does a link that leads nowhere, since the write
/// replaces it with a file. Names are compared without regard to case.
///
/// `path` may be outside `dir`, where a spec or log kept behind a link can be; a writer
/// that stays inside asks [`replace_fault`].
pub(crate) fn protected_destination(dir: &Path, path: &Path) -> Option<&'static str> {
    if let Some(own) = protected_name(path) {
        return Some(own);
    }
    let end = crate::subflow::follow(path).end;
    if let Some(own) = end.as_deref().and_then(protected_name) {
        return Some(own);
    }
    ProtectedTargets::scan(dir).check_links(path, end.as_deref())
}

/// The folder of `path` held open, with the file's name in it. [`replace_fault`] is
/// asked twice: before a missing folder is made, so a refusal creates nothing, and of
/// the place that was opened, which may have changed since.
fn bind(dir: &Path, path: &Path) -> Result<(BoundDir, OsString)> {
    bind_unless(dir, path, true, |path| replace_fault(dir, path))
}

/// [`bind`], asking `fault_with` why a file may not be replaced, and making missing
/// folders only with `create`.
fn bind_unless(
    dir: &Path,
    path: &Path,
    create: bool,
    fault_with: impl Fn(&Path) -> Option<ReplaceFault>,
) -> Result<(BoundDir, OsString)> {
    let refuse = |why: &str| crate::record::refused(format!("{} {why}", path.display()));
    let outside = || refuse("is outside the Protocol folder; arc does not write it");
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(outside());
    };
    let check = |path: &Path| match fault_with(path) {
        None => Ok(()),
        Some(ReplaceFault::Outside) => Err(outside()),
        Some(ReplaceFault::Protected(own)) => Err(refuse(&format!(
            "is a Protocol's {own}; arc does not write over a spec or a version log"
        ))),
    };
    check(path)?;
    let folder = BoundDir::open(dir, parent, create)?.ok_or_else(outside)?;
    check(&folder.path().join(name))?;
    Ok((folder, name.to_os_string()))
}

/// The text of the file `name` in `folder`, or `None` when there is none, a dangling
/// link included. A link is followed only to a file inside `dir`.
fn current_text(dir: &Path, folder: &BoundDir, name: &OsStr) -> Result<Option<String>> {
    let path = folder.path().join(name);
    let failed = |source: std::io::Error| Error::FileRead {
        path: path.clone(),
        source,
    };
    let moved = || failed(std::io::Error::other("the link changed while it was read"));
    let mut file = match folder.entry(name).map_err(failed)? {
        Entry::Absent => return Ok(None),
        Entry::Opened(file) => file,
        Entry::Link => {
            let Ok(target) = fs::canonicalize(&path) else {
                return Ok(None);
            };
            let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
                return Err(moved());
            };
            let folder = BoundDir::open(dir, parent, false)?.ok_or_else(moved)?;
            match folder.entry(name).map_err(failed)? {
                Entry::Opened(file) => file,
                Entry::Absent | Entry::Link => return Err(moved()),
            }
        }
    };
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(failed(std::io::Error::other("not a regular file")));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(failed)?;
    Ok(Some(text))
}

/// Replace the file at `path`, a place in the Protocol at `dir`, with `bytes`, making
/// the folders missing on the way. Refused as [`replace_fault`] describes. The file is
/// written in the folder that was checked, whatever is put in that folder's place
/// meanwhile (see [`crate::bound_dir`]).
pub(crate) fn replace_file(dir: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    let (folder, name) = bind(dir, path)?;
    folder.replace(&name, bytes)?;
    Ok(())
}

/// [`replace_file`], keeping both the old and the new state in the file's history.
///
/// A file already there may never have been written through arc: its text is
/// kept before it is replaced, and the write waits until that is kept. The new
/// text is never merged into the last entry, so two quick writes keep both
/// versions.
pub(crate) fn replace_file_with_history(
    dir: &Path,
    path: &Path,
    content: &str,
    history: &LocalHistory,
) -> Result<()> {
    let (folder, name) = bind(dir, path)?;
    let path = folder.path().join(&name);
    let mut held = None;
    if let Some(current) = current_text(dir, &folder, &name)? {
        held = history.checkpoint_held_for_file(&path, &current)?;
    }
    folder.replace(&name, content.as_bytes())?;
    // The checkpoint's line in the folder's log lands with the write it was for.
    if let Some(held) = held {
        held.land();
    }
    history.record_save_unmerged_for_file(&path, content)?;
    Ok(())
}

/// Why `content`, written as a check SQL file, is not one: `None` when DuckDB
/// parses it as exactly one query (matching the shape `check:` steps accept
/// when wrapped in `CREATE TEMP TABLE __arc_rows AS ...`). Parses in memory
/// without binding or executing anything.
pub(crate) fn not_a_check(content: &str) -> Option<String> {
    if content.contains('\0') {
        return Some("the check is not valid SQL: contains a NUL byte".to_string());
    }
    match crate::record::duckdb_statement_count(content) {
        0 => Some(describe_unparsed_check(content)),
        1 => {
            let wrapped = format!("CREATE TEMP TABLE __arc_rows AS\n{content}");
            if crate::record::duckdb_statement_count(&wrapped) != 1 {
                Some(
                    "the check holds a statement that is not a query; a check file holds \
                     exactly one query"
                        .to_string(),
                )
            } else {
                None
            }
        }
        count => Some(format!(
            "the check holds {count} statements; a check file holds exactly one query"
        )),
    }
}

/// Explain why `content` yielded zero statements from DuckDB's statement
/// extractor: either it holds no SQL statement (empty or comments only) or
/// DuckDB rejected it with a parser error.
fn describe_unparsed_check(content: &str) -> String {
    if let Some(tree) = crate::record::duckdb_sql_tree(content) {
        if tree["error"] == serde_json::Value::Bool(false) {
            return "the check holds no SQL statement; a check file holds exactly one query"
                .to_string();
        }
        if let Some(msg) = tree["error_message"].as_str() {
            return format!("the check is not valid SQL: {msg}");
        }
    }
    "the check is not valid SQL, or holds no statement; a check file holds exactly one query"
        .to_string()
}

/// Why `content`, written as a check SQL file in `dir`, is not one: `None` when
/// DuckDB parses it as one query, or when a non-DuckDB dialect declared by the
/// Protocol's manifest (a non-runnable `engine:` or a connection's
/// [`crate::connection::ConnectionType::passthrough_dialect`]) parses it as one
/// query. Parses in memory without binding or running anything.
pub(crate) fn not_a_check_in_dir(dir: &Path, content: &str) -> Option<String> {
    let duckdb_reason = not_a_check(content)?;
    if content.contains('\0') {
        return Some(duckdb_reason);
    }
    let Ok(manifest) = crate::manifest::Manifest::load(dir) else {
        return Some(duckdb_reason);
    };
    let mut dialects: Vec<&str> = Vec::new();
    if !crate::connection::engine_is_runnable(&manifest.engine) {
        dialects.push(&manifest.engine);
    }
    for conn in manifest.connections.values() {
        let dialect = conn.r#type.passthrough_dialect();
        if dialect != "duckdb" {
            dialects.push(dialect);
        }
    }
    if dialects
        .into_iter()
        .any(|dialect| is_single_query_in_dialect(content, dialect))
    {
        return None;
    }
    Some(duckdb_reason)
}

/// Whether sqlparser-rs parses `content` in the non-DuckDB `dialect` as exactly
/// one query that writes nothing. The parse is strict: the lineage reader's
/// fallback, which stands `1` in for a projection it cannot parse, would let
/// malformed SQL through. A query that writes (`WITH x AS (...) DELETE ...`, a
/// write in a CTE, `SELECT ... INTO`) is refused, as a run would refuse it.
fn is_single_query_in_dialect(content: &str, dialect: &str) -> bool {
    let dialect = crate::introspect::dialect_for_engine(dialect);
    match crate::introspect::parse_sql_guarded(&*dialect, content).as_deref() {
        Ok([sqlparser::ast::Statement::Query(query)]) => !crate::connection::query_writes(query),
        _ => false,
    }
}

/// Write `content` to the file at `rel` in the Protocol folder `dir`, and
/// record it in that file's history.
///
/// Refused, with nothing written or created: a path that leaves the folder by
/// name or through a link, a path that is none of the five places
/// [`ProtocolFileKind::from_path`] names, `report.md` (which has a verb of its
/// own), a folder with no `arcform.yaml`, and content that does not read as its
/// kind: a schema is JSON, a chart is YAML with one `plot` at its top level, a
/// dashboard is YAML holding a `plot` or naming a chart, and a check is one
/// SQL query (DuckDB, or a non-DuckDB dialect declared in `arcform.yaml`).
pub(crate) fn write_protocol_file(
    dir: &Path,
    rel: &Path,
    content: &str,
    history: &LocalHistory,
) -> Result<WrittenFile> {
    let refuse = crate::record::refused;
    if !stays_inside_by_name(rel) {
        return Err(refuse(format!(
            "{} is outside the Protocol folder {}; name a file inside it",
            rel.display(),
            dir.display()
        )));
    }
    let kind = ProtocolFileKind::from_path(rel).ok_or_else(|| {
        let first = rel.components().find_map(|c| match c {
            Component::Normal(part) => Some(part),
            _ => None,
        });
        if first.is_some_and(|part| part == PANELS_DIR) {
            return refuse(format!(
                "{} is under panels/, which is kept for the Panel; write a chart \
                 (one plot) to charts/<name>.yaml and a dashboard (charts arranged \
                 together) to dashboards/<name>.yaml",
                rel.display()
            ));
        }
        refuse(format!(
            "{} is not a file arc writes; the places are schemas/<name>.json, \
             charts/<name>.yaml, dashboards/<name>.yaml, checks/<name>.sql, README.md and report.md",
            rel.display()
        ))
    })?;
    if kind == ProtocolFileKind::Report {
        return Err(refuse(
            "report.md is written by the report_write tool, not this one".to_string(),
        ));
    }
    if !dir.join(MANIFEST_FILENAME).is_file() {
        return Err(refuse(format!(
            "{} holds no {MANIFEST_FILENAME}; make the Protocol first",
            dir.display()
        )));
    }
    match kind {
        ProtocolFileKind::Schema => {
            serde_json::from_str::<serde_json::Value>(content)
                .map_err(|e| refuse(format!("the schema is not valid JSON: {e}")))?;
        }
        ProtocolFileKind::Chart => {
            if let Some(reason) = crate::chart_check::not_a_chart(content) {
                return Err(refuse(reason));
            }
        }
        ProtocolFileKind::Dashboard => {
            if let Some(reason) = crate::chart_check::not_a_dashboard(content) {
                return Err(refuse(reason));
            }
        }
        ProtocolFileKind::Check => {
            if let Some(reason) = not_a_check_in_dir(dir, content) {
                return Err(refuse(reason));
            }
        }
        ProtocolFileKind::Readme | ProtocolFileKind::Report => {}
    }
    let path = dir.join(rel);
    match replace_fault(dir, &path) {
        None => {}
        Some(ReplaceFault::Outside) => {
            return Err(refuse(format!(
                "{} is outside the Protocol folder {}; name a file inside it",
                rel.display(),
                dir.display()
            )));
        }
        Some(ReplaceFault::Protected(own)) => {
            return Err(refuse(format!(
                "{} is a Protocol's {own}; arc does not write over a spec or a version log",
                rel.display()
            )));
        }
    }
    replace_file_with_history(dir, &path, content, history)?;
    // The file is kept whatever it names; what the Protocol does not make is said.
    let warnings = if matches!(kind, ProtocolFileKind::Chart | ProtocolFileKind::Dashboard) {
        match crate::chart_check::check_chart(dir, rel) {
            Ok(findings) => findings.iter().map(ToString::to_string).collect(),
            Err(e) => vec![format!(
                "the {} was not checked against the Protocol: {e}",
                kind.word()
            )],
        }
    } else {
        Vec::new()
    };
    Ok(WrittenFile {
        path: rel
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .collect(),
        kind,
        warnings,
    })
}

/// Move each `panels/*.yaml` of the Protocol in `dir`, a file from before
/// `charts/` and `dashboards/` that arc reads as a dashboard, to
/// `dashboards/<same name>.yaml`, and return each move as (from, to), relative
/// to `dir`, in name order. The new file is recorded in its own history and the
/// old one's history is kept; `panels/` is removed once it is empty.
///
/// Refused, with nothing moved: a folder with no `arcform.yaml`, and a file
/// whose place under `dashboards/` is already taken.
pub(crate) fn move_panels(dir: &Path, history: &LocalHistory) -> Result<Vec<(PathBuf, PathBuf)>> {
    let refuse = crate::record::refused;
    if !dir.join(MANIFEST_FILENAME).is_file() {
        return Err(refuse(format!(
            "{} holds no {MANIFEST_FILENAME}; make the Protocol first",
            dir.display()
        )));
    }
    let moves: Vec<(PathBuf, PathBuf)> = crate::chart_check::yaml_files(dir, PANELS_DIR)?
        .into_iter()
        .map(|from| {
            let to = crate::chart_check::dashboard_for_panel(&from);
            (from, to)
        })
        .collect();
    for (from, to) in &moves {
        if dir.join(to).exists() {
            return Err(refuse(format!(
                "{} cannot move to {}, which is already there; nothing was moved",
                from.display(),
                to.display()
            )));
        }
        for rel in [from, to] {
            match replace_fault(dir, &dir.join(rel)) {
                None => {}
                Some(ReplaceFault::Outside) => {
                    return Err(refuse(format!(
                        "{} is outside the Protocol folder {}; nothing was moved",
                        rel.display(),
                        dir.display()
                    )));
                }
                Some(ReplaceFault::Protected(own)) => {
                    return Err(refuse(format!(
                        "{} is a Protocol's {own}; nothing was moved",
                        rel.display()
                    )));
                }
            }
        }
    }
    for (from, to) in &moves {
        let source = dir.join(from);
        // The file is read from and removed from the same folder, held open.
        let (folder, name) = bind(dir, &source)?;
        let text = current_text(dir, &folder, &name)?.ok_or_else(|| Error::FileRead {
            path: source.clone(),
            source: std::io::ErrorKind::NotFound.into(),
        })?;
        replace_file_with_history(dir, &dir.join(to), &text, history)?;
        folder.remove(&name)?;
    }
    // Left in place when it still holds something other than the files moved.
    let _ = fs::remove_dir(dir.join(PANELS_DIR));
    Ok(moves)
}

/// Roll the file at `path` back to the state entry `id` of its history recorded, and
/// return that text and whether a file was there to replace. The text being replaced is
/// kept first, and no save is added, as [`LocalHistory::restore_for_file`] does it.
///
/// Refused as [`replace_fault`] describes, before any history is read, except that a
/// file named `arcform.yaml` may be restored under that name, a nested Protocol's and
/// one another spec links to included: its history holds specs. A file of any other name
/// that a spec or version log links to is refused, since its history may hold anything.
pub(crate) fn restore_file_with_history(
    dir: &Path,
    path: &Path,
    id: &str,
    history: &LocalHistory,
) -> Result<(String, bool)> {
    let (folder, name) = bind_unless(dir, path, false, |path| {
        replace_fault(dir, path).filter(|fault| {
            *fault == ReplaceFault::Outside
                || path.file_name() != Some(OsStr::new(MANIFEST_FILENAME))
        })
    })?;
    let path = folder.path().join(&name);
    let text = history.read_for_file(&path, id)?;
    let current = current_text(dir, &folder, &name)?;
    let held = match &current {
        Some(current) => history.checkpoint_held_for_file(&path, current)?,
        None => None,
    };
    folder.replace(&name, text.as_bytes())?;
    if let Some(held) = held {
        held.land();
    }
    Ok((text, current.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_file_in_a_linked_folder_outside_is_not_written_even_when_it_links_back_in() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("arcform.yaml"), "name: p\nsteps: []\n").unwrap();
        std::fs::write(dir.join("inside.sql"), "SELECT 1\n").unwrap();
        let away = root.path().join("away");
        std::fs::create_dir_all(&away).unwrap();
        std::os::unix::fs::symlink(dir.join("inside.sql"), away.join("q.sql")).unwrap();
        std::os::unix::fs::symlink(&away, dir.join("checks")).unwrap();
        assert!(!resolves_inside_for_replace(&dir, &dir.join("checks/q.sql")).unwrap());

        let history = LocalHistory::at_root(root.path().join("history"));
        let written = write_protocol_file(&dir, Path::new("checks/q.sql"), "SELECT 2", &history);
        assert!(written.is_err());
        assert!(
            std::fs::symlink_metadata(away.join("q.sql"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("inside.sql")).unwrap(),
            "SELECT 1\n"
        );
    }

    /// A Protocol in `<root>/p` whose spec is a link to `backing`, a path inside it.
    #[cfg(unix)]
    fn spec_behind(root: &Path, backing: &str) -> (PathBuf, LocalHistory) {
        let dir = root.join("p");
        let file = dir.join(backing);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, SPEC).unwrap();
        std::os::unix::fs::symlink(backing, dir.join(MANIFEST_FILENAME)).unwrap();
        (dir, LocalHistory::at_root(root.join("history")))
    }

    #[cfg(unix)]
    const SPEC: &str = "name: p\nsteps: []\n";

    #[cfg(unix)]
    #[test]
    fn a_file_a_dangling_spec_link_names_from_here_is_not_created() {
        for target in ["./q.sql", "./fresh/q.sql"] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("p");
            fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(target, dir.join(MANIFEST_FILENAME)).unwrap();
            let path = dir.join(target.trim_start_matches("./"));
            assert_eq!(
                replace_fault(&dir, &path),
                Some(ReplaceFault::Protected(MANIFEST_FILENAME)),
                "{target}"
            );
            assert!(replace_file(&dir, &path, b"x").is_err());
            assert!(!path.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_file_a_spec_links_to_is_not_written_or_moved() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = spec_behind(root.path(), "checks/q.sql");
        let err = write_protocol_file(&dir, Path::new("checks/q.sql"), "SELECT 2", &history)
            .expect_err("refused")
            .to_string();
        assert!(err.contains("a Protocol's arcform.yaml"), "{err}");
        assert!(replace_file(&dir, &dir.join("checks/q.sql"), b"x").is_err());
        assert_eq!(fs::read_to_string(dir.join("checks/q.sql")).unwrap(), SPEC);
        assert!(dir.join(MANIFEST_FILENAME).is_symlink());

        let root = tempfile::tempdir().unwrap();
        let (dir, history) = spec_behind(root.path(), "panels/a.yaml");
        let err = move_panels(&dir, &history)
            .expect_err("refused")
            .to_string();
        assert!(err.contains("nothing was moved"), "{err}");
        assert_eq!(fs::read_to_string(dir.join("panels/a.yaml")).unwrap(), SPEC);
        assert!(!dir.join(DASHBOARDS_DIR).exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_a_nested_spec_or_log_links_to_is_not_written() {
        for own in PROTECTED {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("p");
            fs::create_dir_all(dir.join("deep/child")).unwrap();
            fs::create_dir_all(dir.join("checks")).unwrap();
            fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
            let backing = dir.join("checks/q.sql");
            fs::write(&backing, "kept").unwrap();
            let link = dir.join("deep/child").join(own);
            std::os::unix::fs::symlink("../../checks/q.sql", &link).unwrap();
            assert_eq!(
                replace_fault(&dir, &backing),
                Some(ReplaceFault::Protected(own))
            );
            assert!(replace_file(&dir, &backing, b"x").is_err());
            assert_eq!(fs::read_to_string(&backing).unwrap(), "kept");
            assert!(link.is_symlink());

            // A refusal makes no folder.
            assert!(replace_file(&dir, &dir.join("new").join(own), b"x").is_err());
            assert!(!dir.join("new").exists());

            // A file beside it that nothing links to is still written.
            replace_file(&dir, &dir.join("checks/other.sql"), b"x").unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_a_dangling_spec_link_leads_to_is_not_created() {
        // A nested spec links to a file, or a folder, that is not there yet.
        for missing in ["checks/q.sql", "fresh/q.sql"] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("p");
            fs::create_dir_all(dir.join("child")).unwrap();
            fs::create_dir_all(dir.join("checks")).unwrap();
            fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
            let link = dir.join("child").join(MANIFEST_FILENAME);
            std::os::unix::fs::symlink(Path::new("..").join(missing), &link).unwrap();
            let path = dir.join(missing);
            assert_eq!(
                replace_fault(&dir, &path),
                Some(ReplaceFault::Protected(MANIFEST_FILENAME)),
                "{missing}"
            );
            assert!(replace_file(&dir, &path, b"x").is_err());
            assert!(!path.exists());
            assert!(!dir.join("fresh").exists());
        }

        // The Protocol's own spec links to a file that was deleted, then restored.
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = spec_behind(root.path(), "checks/q.sql");
        let path = dir.join("checks/q.sql");
        let id = history
            .record_save_for_file(&path, "SELECT 1")
            .unwrap()
            .unwrap()
            .id;
        fs::remove_file(&path).unwrap();
        assert!(restore_file_with_history(&dir, &path, &id, &history).is_err());
        assert!(!path.exists());
    }

    /// The entry a write would replace is a link that leads nowhere, and a nested spec
    /// passes through it.
    #[cfg(unix)]
    #[test]
    fn a_link_a_spec_passes_through_is_not_replaced() {
        for target in ["../child/arcform.yaml", "q.sql", "missing/.."] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("p");
            fs::create_dir_all(dir.join("child")).unwrap();
            fs::create_dir_all(dir.join("checks")).unwrap();
            fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
            let path = dir.join("checks/q.sql");
            std::os::unix::fs::symlink(target, &path).unwrap();
            // Nothing links through it yet, so only one that names a spec is refused.
            let fault = replace_fault(&dir, &path);
            assert_eq!(fault.is_some(), target.ends_with(MANIFEST_FILENAME));

            let spec = dir.join("child").join(MANIFEST_FILENAME);
            std::os::unix::fs::symlink("../checks/q.sql", spec).unwrap();
            assert_eq!(
                replace_fault(&dir, &path),
                Some(ReplaceFault::Protected(MANIFEST_FILENAME)),
                "{target}"
            );
            assert!(replace_file(&dir, &path, b"x").is_err());
            assert_eq!(fs::read_link(&path).unwrap(), Path::new(target));
        }
    }

    /// Where the file system ignores case, a name spelt in another case is the same file,
    /// one not yet written included, so it is refused everywhere.
    #[test]
    fn a_protected_name_in_another_case_is_not_written() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        fs::create_dir_all(dir.join("child")).unwrap();
        for (name, own) in [
            ("child/ARCFORM.YAML", MANIFEST_FILENAME),
            ("PROTOCOL-VERSIONS.JSONL", crate::history::VERSIONS_FILENAME),
            ("Arcform-Log.txt", crate::history::OLD_VERSIONS_FILENAME),
        ] {
            let path = dir.join(name);
            assert_eq!(
                replace_fault(&dir, &path),
                Some(ReplaceFault::Protected(own)),
                "{name}"
            );
            assert!(replace_file(&dir, &path, b"x").is_err());
            assert!(!path.exists());
        }
    }

    /// A spec's link may spell a folder, a file not yet written or another link in
    /// another case than the path a writer is given.
    #[cfg(unix)]
    #[test]
    fn a_file_a_spec_links_to_in_another_case_is_not_replaced() {
        // `at_path` is what stands at `checks/q.sql`: a link that loops, or nothing.
        for (at_path, spelt) in [
            (Some("q.sql"), "../CHECKS/q.sql"),
            (Some("q.sql"), "../checks/Q.sql"),
            (None, "../checks/Q.sql"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("p");
            fs::create_dir_all(dir.join("child")).unwrap();
            fs::create_dir_all(dir.join("checks")).unwrap();
            fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
            let path = dir.join("checks/q.sql");
            if let Some(target) = at_path {
                std::os::unix::fs::symlink(target, &path).unwrap();
            }
            let spec = dir.join("child").join(MANIFEST_FILENAME);
            std::os::unix::fs::symlink(spelt, spec).unwrap();
            assert_eq!(
                replace_fault(&dir, &path),
                Some(ReplaceFault::Protected(MANIFEST_FILENAME)),
                "{at_path:?} {spelt}"
            );
            assert_eq!(replace_fault(&dir, &dir.join("checks/other.sql")), None);
        }
    }

    #[test]
    fn a_folder_that_cannot_be_resolved_holds_nothing_to_replace() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        assert_eq!(
            replace_fault(&gone, &gone.join("a.sql")),
            Some(ReplaceFault::Outside)
        );
    }

    /// The place opened is asked about as well as the path given, since it may have
    /// changed between the two.
    #[test]
    fn a_fault_found_only_once_the_folder_is_open_refuses_the_write() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.sql");
        for fault in [
            ReplaceFault::Outside,
            ReplaceFault::Protected("arcform.yaml"),
        ] {
            let asked = std::cell::Cell::new(0);
            let bound = bind_unless(root.path(), &path, true, |_| {
                asked.set(asked.get() + 1);
                (asked.get() == 2).then_some(fault)
            });
            assert!(bound.is_err(), "{fault:?}");
            assert_eq!(asked.get(), 2);
        }
    }

    /// Links that loop lead to one place no more than links that lead nowhere do, and a
    /// spec in git's own folder is no Protocol's.
    #[cfg(unix)]
    #[test]
    fn a_loop_elsewhere_or_a_link_in_gits_folder_protects_nothing() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        fs::create_dir_all(dir.join("child")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
        fs::write(dir.join("a.sql"), "x").unwrap();
        let link = |target: &str, at: &str| {
            std::os::unix::fs::symlink(target, dir.join(at)).unwrap();
        };
        link(MANIFEST_FILENAME, "child/arcform.yaml");
        link("loop.sql", "loop.sql");
        link("../a.sql", ".git/arcform.yaml");
        for free in ["loop.sql", "a.sql"] {
            assert_eq!(replace_fault(&dir, &dir.join(free)), None, "{free}");
        }
    }

    /// What is there is kept before it is replaced, so a file whose text cannot be read
    /// or kept is left as it is.
    #[test]
    fn a_file_that_cannot_be_kept_in_history_is_not_replaced() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        fs::create_dir_all(dir.join("folder.sql")).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), "name: p\nsteps: []\n").unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));

        assert!(replace_file_with_history(&dir, &dir.join("folder.sql"), "x", &history).is_err());

        let path = dir.join("bytes.sql");
        let id = history
            .record_save_for_file(&path, "SELECT 1")
            .unwrap()
            .unwrap()
            .id;
        fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(replace_file_with_history(&dir, &path, "x", &history).is_err());
        assert!(restore_file_with_history(&dir, &path, &id, &history).is_err());
        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe]);

        // A store that cannot be written keeps nothing.
        let file = root.path().join("no-store");
        fs::write(&file, "").unwrap();
        fs::write(&path, "SELECT 2").unwrap();
        let unwritable = LocalHistory::at_root(file);
        assert!(replace_file_with_history(&dir, &path, "x", &unwritable).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "SELECT 2");
    }

    #[cfg(unix)]
    #[test]
    fn a_restore_makes_no_folder_and_a_spec_outside_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        let away = root.path().join("away");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&away).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
        let spec = away.join(MANIFEST_FILENAME);
        fs::write(&spec, "name: away\n").unwrap();
        std::os::unix::fs::symlink(&away, dir.join("linked")).unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        let id = history
            .record_save_for_file(&spec, "name: then\n")
            .unwrap()
            .unwrap()
            .id;
        let linked = dir.join("linked").join(MANIFEST_FILENAME);
        assert!(restore_file_with_history(&dir, &linked, &id, &history).is_err());
        assert_eq!(fs::read_to_string(&spec).unwrap(), "name: away\n");

        // A missing folder is named as missing, not as outside.
        let missing = dir.join("missing/a.sql");
        let err = restore_file_with_history(&dir, &missing, &id, &history)
            .expect_err("refused")
            .to_string();
        assert!(!err.contains("outside"), "{err}");
        assert!(!dir.join("missing").exists());

        // An id the file's history does not hold writes nothing.
        let path = dir.join("a.sql");
        fs::write(&path, "kept").unwrap();
        assert!(restore_file_with_history(&dir, &path, &id, &history).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "kept");
    }

    #[cfg(unix)]
    #[test]
    fn a_write_the_folder_does_not_allow_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        let folder = dir.join("checks");
        fs::create_dir_all(&folder).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
        let path = folder.join("q.sql");
        fs::write(&path, "kept").unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        let id = history
            .record_save_for_file(&path, "SELECT 1")
            .unwrap()
            .unwrap()
            .id;
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        // Running as a user the mode does not bind, there is nothing to test.
        let bound = fs::write(folder.join("probe"), "").is_err();
        let results = [
            replace_file(&dir, &path, b"x").is_err(),
            replace_file_with_history(&dir, &path, "x", &history).is_err(),
            restore_file_with_history(&dir, &path, &id, &history).is_err(),
        ];
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        if bound {
            assert_eq!(results, [true; 3]);
            assert_eq!(fs::read_to_string(&path).unwrap(), "kept");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_a_spec_reaches_through_a_dangling_folder_link_is_not_created() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        fs::create_dir_all(dir.join("child")).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
        std::os::unix::fs::symlink("checks", dir.join("alias")).unwrap();
        let spec = dir.join("child").join(MANIFEST_FILENAME);
        std::os::unix::fs::symlink("../alias/q.sql", spec).unwrap();
        let path = dir.join("checks/q.sql");
        assert_eq!(
            replace_fault(&dir, &path),
            Some(ReplaceFault::Protected(MANIFEST_FILENAME))
        );
        assert!(replace_file(&dir, &path, b"x").is_err());
        assert!(!dir.join("checks").exists());
    }

    #[cfg(unix)]
    #[test]
    fn panels_in_a_linked_folder_outside_are_not_moved_even_when_they_link_back_in() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        let away = root.path().join("away");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&away).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
        fs::write(dir.join("inside.yaml"), "kept").unwrap();
        std::os::unix::fs::symlink(dir.join("inside.yaml"), away.join("a.yaml")).unwrap();
        std::os::unix::fs::symlink(&away, dir.join(PANELS_DIR)).unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        // Whether the listing passes the linked folder over or the guard refuses it,
        // the entry outside stays.
        let _ = move_panels(&dir, &history);
        assert!(away.join("a.yaml").is_symlink());
        assert_eq!(
            replace_fault(&dir, &dir.join("panels/a.yaml")),
            Some(ReplaceFault::Outside)
        );
        assert_eq!(fs::read_to_string(dir.join("inside.yaml")).unwrap(), "kept");
    }

    #[cfg(all(unix, feature = "cli"))]
    #[test]
    fn a_restore_does_not_write_over_a_spec_behind_a_link_or_outside_the_folder() {
        let restore = |dir: &Path, file: &str, id: &str, history: &LocalHistory| {
            crate::cli::history_restore_files(dir, Some(Path::new(file)), id, history)
        };
        // The file had a history of its own before the spec became a link to it.
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = spec_behind(root.path(), "checks/q.sql");
        let path = dir.join("checks/q.sql");
        let id = history
            .record_save_for_file(&path, "SELECT 1")
            .unwrap()
            .unwrap()
            .id;
        let err = restore(&dir, "checks/q.sql", &id, &history)
            .err()
            .expect("refused")
            .to_string();
        assert!(err.contains("a Protocol's arcform.yaml"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), SPEC);
        assert_eq!(history.entries_for_file(&path).unwrap().len(), 1);

        // A linked folder outside whose file links back in.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        let away = root.path().join("away");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&away).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
        fs::write(dir.join("inside.sql"), "kept").unwrap();
        std::os::unix::fs::symlink(dir.join("inside.sql"), away.join("q.sql")).unwrap();
        std::os::unix::fs::symlink(&away, dir.join("checks")).unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        let id = history
            .record_save_for_file(&dir.join("checks/q.sql"), "SELECT 1")
            .unwrap()
            .unwrap()
            .id;
        // Refused for its place, whether or not the id names an entry.
        for id in [id.as_str(), "1-0-save"] {
            let err = restore(&dir, "checks/q.sql", id, &history)
                .err()
                .expect("refused")
                .to_string();
            assert!(err.contains("outside the Protocol folder"), "{err}");
        }
        assert!(away.join("q.sql").is_symlink());
        assert_eq!(fs::read_to_string(dir.join("inside.sql")).unwrap(), "kept");
    }

    /// With no file named, a restore writes the spec, under the same guard.
    #[cfg(all(unix, feature = "cli"))]
    #[test]
    fn a_restore_of_the_spec_reads_and_replaces_only_what_is_inside() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = spec_behind(root.path(), "kept/spec.yaml");
        let spec = dir.join(MANIFEST_FILENAME);
        let then = "name: then\nsteps: []\n";
        let id = history.record_save(&dir, then).unwrap().unwrap().id;

        // A link inside is replaced, and what it led to is kept in history.
        let restored = crate::cli::history_restore_files(&dir, None, &id, &history).unwrap();
        assert!(restored.replaced);
        assert_eq!(restored.target, spec);
        assert!(!spec.is_symlink());
        assert_eq!(fs::read_to_string(&spec).unwrap(), then);
        assert_eq!(
            fs::read_to_string(dir.join("kept/spec.yaml")).unwrap(),
            SPEC
        );
        assert_eq!(history.entries(&dir).unwrap().len(), 2);

        // A link outside is refused, and what it leads to stays out of history.
        let outside = root.path().join("outside.yaml");
        fs::write(&outside, "secret").unwrap();
        fs::remove_file(&spec).unwrap();
        std::os::unix::fs::symlink(&outside, &spec).unwrap();
        let err = crate::cli::history_restore_files(&dir, None, &id, &history)
            .err()
            .expect("refused")
            .to_string();
        assert!(err.contains("outside the Protocol folder"), "{err}");
        assert!(spec.is_symlink());
        assert_eq!(history.entries(&dir).unwrap().len(), 2);
    }

    #[test]
    fn a_restore_by_name_writes_a_nested_spec_and_a_file_that_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        fs::create_dir_all(dir.join("child")).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), "name: p\nsteps: []\n").unwrap();
        fs::write(dir.join("child/arcform.yaml"), "name: now\nsteps: []\n").unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        for (file, text, there) in [
            ("child/arcform.yaml", "name: then\nsteps: []\n", true),
            ("gone.sql", "SELECT 1", false),
        ] {
            let path = dir.join(file);
            let id = history
                .record_save_for_file(&path, text)
                .unwrap()
                .unwrap()
                .id;
            let (_, replaced) = restore_file_with_history(&dir, &path, &id, &history).unwrap();
            assert_eq!(replaced, there, "{file}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "{file}");
            // The text replaced was kept, and the restore added no save.
            let kept = if there { 2 } else { 1 };
            assert_eq!(history.entries_for_file(&path).unwrap().len(), kept);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_inside_is_replaced_and_what_it_led_to_is_kept_in_history() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        fs::create_dir_all(dir.join("checks")).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), SPEC).unwrap();
        fs::write(dir.join("real.sql"), "SELECT 1").unwrap();
        let path = dir.join("checks/q.sql");
        std::os::unix::fs::symlink("../real.sql", &path).unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        replace_file_with_history(&dir, &path, "SELECT 2", &history).unwrap();
        assert!(!path.is_symlink());
        assert_eq!(fs::read_to_string(&path).unwrap(), "SELECT 2");
        assert_eq!(
            fs::read_to_string(dir.join("real.sql")).unwrap(),
            "SELECT 1"
        );
        assert_eq!(history.entries_for_file(&path).unwrap().len(), 2);
    }

    #[test]
    fn from_path_recognises_checks_sql_and_rejects_bad_check_paths() {
        assert_eq!(
            ProtocolFileKind::from_path(Path::new("checks/no_nulls.sql")),
            Some(ProtocolFileKind::Check)
        );
        assert_eq!(
            ProtocolFileKind::from_path(Path::new("./checks/no_nulls.sql")),
            Some(ProtocolFileKind::Check)
        );
        assert_eq!(ProtocolFileKind::Check.word(), "check");

        for rejected in [
            "checks/.sql",
            "checks/sub/no_nulls.sql",
            "checks/no_nulls.yaml",
            "checks/no_nulls",
        ] {
            assert_eq!(
                ProtocolFileKind::from_path(Path::new(rejected)),
                None,
                "{rejected} should not match"
            );
        }
    }

    #[test]
    fn not_a_check_accepts_single_queries() {
        for sql in [
            "SELECT * FROM sales WHERE amount < 0;",
            "SELECT * FROM sales WHERE amount < 0",
            "-- leading comment\nWITH bad AS (SELECT 1 AS x) SELECT * FROM bad -- trailing comment",
            "FROM sales WHERE amount < 0",
            "VALUES (1, 'bad')",
            "PIVOT sales ON cat USING sum(amount)",
            "SELECT * FROM measures WHERE value < 0",
        ] {
            assert_eq!(not_a_check(sql), None, "expected valid check query: {sql}");
        }
    }

    #[test]
    fn not_a_check_refuses_empty_syntax_errors_multi_statement_and_non_queries() {
        for empty in ["", "   \n\t ", "-- just a comment\n", ";"] {
            let reason = not_a_check(empty).expect("empty check must be refused");
            assert!(
                reason.contains("no SQL statement"),
                "{empty:?} gave unexpected reason: {reason}"
            );
        }

        for broken in ["SELECT FROM WHERE", ".shell ls", "SELECT 1; NOT SQL"] {
            let reason = not_a_check(broken).expect("syntax error must be refused");
            assert!(
                reason.contains("not valid SQL") && reason.to_lowercase().contains("syntax error"),
                "{broken:?} gave unexpected reason: {reason}"
            );
        }

        let nul = not_a_check("SELECT 1\0").expect("NUL byte must be refused");
        assert!(nul.contains("NUL"), "{nul}");

        for multi in ["SELECT 1; SELECT 2;", "SELECT 1; DROP TABLE sales;"] {
            let reason = not_a_check(multi).expect("multi-statement check must be refused");
            assert!(
                reason.contains("2 statements"),
                "{multi:?} gave unexpected reason: {reason}"
            );
        }

        for non_query in [
            "CREATE TABLE t AS SELECT 1;",
            "DROP TABLE sales;",
            "INSERT INTO sales VALUES (1);",
            "UPDATE sales SET amount = 0;",
            "DELETE FROM sales;",
            "SET threads = 1;",
            "COPY (SELECT 1) TO 'out.csv';",
            "LOAD httpfs;",
            "EXPLAIN SELECT 1;",
        ] {
            let reason = not_a_check(non_query).expect("non-query must be refused");
            assert!(
                reason.contains("not a query"),
                "{non_query:?} gave unexpected reason: {reason}"
            );
        }
    }

    #[test]
    fn not_a_check_in_dir_accepts_declared_connection_and_non_runnable_dialects() {
        let bq_query = "SELECT ARRAY<INT64>[1, 2] FROM `my-proj.analytics.orders`;";
        let bq_drop = "DROP TABLE `my-proj.analytics.orders`;";
        let bq_multi = "SELECT ARRAY<INT64>[1] FROM `my-proj.analytics.orders`; SELECT ARRAY<INT64>[2] FROM `my-proj.analytics.items`;";
        let pg_query = "SELECT DISTINCT ON (k) k, data #>> '{a}' AS a FROM events;";

        // Plain DuckDB protocol refuses BigQuery typed-array and Postgres-only syntax.
        let duckdb_dir = tempfile::tempdir().unwrap();
        fs::write(
            duckdb_dir.path().join("arcform.yaml"),
            "name: d\nsteps: []\n",
        )
        .unwrap();
        assert!(not_a_check_in_dir(duckdb_dir.path(), bq_query).is_some());
        assert!(not_a_check_in_dir(duckdb_dir.path(), pg_query).is_some());

        // Runnable non-DuckDB engine with no connections still runs checks in DuckDB.
        let pg_engine_only = tempfile::tempdir().unwrap();
        fs::write(
            pg_engine_only.path().join("arcform.yaml"),
            "name: p\nengine: postgres\nsteps: []\n",
        )
        .unwrap();
        assert!(not_a_check_in_dir(pg_engine_only.path(), pg_query).is_some());

        // DuckDB-backed connection (sqlite -> passthrough_dialect == "duckdb") does not unlock
        // non-DuckDB syntax.
        let sqlite_dir = tempfile::tempdir().unwrap();
        fs::write(
            sqlite_dir.path().join("arcform.yaml"),
            "name: sq\nconnections:\n  local:\n    type: sqlite\n    path: local.db\nsteps: []\n",
        )
        .unwrap();
        assert!(not_a_check_in_dir(sqlite_dir.path(), bq_query).is_some());

        // Protocol with a BigQuery connection accepts a single BigQuery query,
        // while still refusing non-queries, multi-statement SQL, syntax errors, and NUL bytes.
        let bq_dir = tempfile::tempdir().unwrap();
        fs::write(
            bq_dir.path().join("arcform.yaml"),
            "name: bq\nconnections:\n  wh:\n    type: bigquery\n    database: my-proj\nsteps: []\n",
        )
        .unwrap();
        assert_eq!(not_a_check_in_dir(bq_dir.path(), bq_query), None);
        assert!(not_a_check_in_dir(bq_dir.path(), bq_drop).is_some());
        assert!(not_a_check_in_dir(bq_dir.path(), bq_multi).is_some());
        assert!(not_a_check_in_dir(bq_dir.path(), "SELECT FROM WHERE").is_some());
        let nul = not_a_check_in_dir(
            bq_dir.path(),
            "SELECT 'a\0b' FROM `my-proj.analytics.orders`",
        )
        .expect("NUL byte must be refused");
        assert!(nul.contains("NUL"), "{nul}");

        // Non-runnable engine protocol accepts single queries in its engine's dialect.
        let custom_dir = tempfile::tempdir().unwrap();
        fs::write(
            custom_dir.path().join("arcform.yaml"),
            "name: c\nengine: custom\nsteps: []\n",
        )
        .unwrap();
        assert_eq!(not_a_check_in_dir(custom_dir.path(), pg_query), None);
        assert!(not_a_check_in_dir(custom_dir.path(), "DROP TABLE events;").is_some());
    }

    #[test]
    fn protected_directory_scans_pick_entries_deterministically() {
        let root = tempfile::tempdir().unwrap();
        let both = root.path().join("both");
        fs::create_dir_all(&both).unwrap();
        fs::write(both.join("arcform-log.txt"), "").unwrap();
        fs::write(both.join("protocol-versions.jsonl"), "").unwrap();
        fs::write(both.join("arcform.yaml"), "name: p\n").unwrap();
        assert_eq!(dir_holds_protected(&both), Some("arcform.yaml"));

        let logs_only = root.path().join("logs_only");
        fs::create_dir_all(&logs_only).unwrap();
        fs::write(logs_only.join("arcform-log.txt"), "").unwrap();
        fs::write(logs_only.join("protocol-versions.jsonl"), "").unwrap();
        assert_eq!(
            dir_holds_protected(&logs_only),
            Some("protocol-versions.jsonl")
        );

        let shallow_vs_deep = root.path().join("shallow_vs_deep");
        fs::create_dir_all(shallow_vs_deep.join("a_child")).unwrap();
        fs::write(
            shallow_vs_deep.join("a_child/arcform.yaml"),
            "name: child\n",
        )
        .unwrap();
        fs::write(shallow_vs_deep.join("arcform-log.txt"), "").unwrap();
        assert_eq!(
            dir_holds_protected(&shallow_vs_deep),
            Some("arcform-log.txt")
        );

        let nested_only = root.path().join("nested_only");
        fs::create_dir_all(nested_only.join("sub")).unwrap();
        fs::write(nested_only.join("sub/arcform.yaml"), "name: child\n").unwrap();
        assert_eq!(dir_holds_protected(&nested_only), Some("arcform.yaml"));

        let bfs_depth = root.path().join("bfs_depth");
        fs::create_dir_all(bfs_depth.join("a_child/nested")).unwrap();
        fs::create_dir_all(bfs_depth.join("b_child")).unwrap();
        fs::write(
            bfs_depth.join("a_child/nested/arcform.yaml"),
            "name: deep\n",
        )
        .unwrap();
        fs::write(bfs_depth.join("b_child/arcform-log.txt"), "").unwrap();
        assert_eq!(dir_holds_protected(&bfs_depth), Some("arcform-log.txt"));

        let sibling_case = root.path().join("sibling_case");
        fs::create_dir_all(sibling_case.join("a_child")).unwrap();
        fs::create_dir_all(sibling_case.join("B_child")).unwrap();
        fs::write(sibling_case.join("a_child/arcform-log.txt"), "").unwrap();
        fs::write(sibling_case.join("B_child/arcform.yaml"), "name: b\n").unwrap();
        assert_eq!(dir_holds_protected(&sibling_case), Some("arcform-log.txt"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let linked = root.path().join("linked");
            fs::create_dir_all(linked.join("build")).unwrap();
            symlink("build/shared.dat", linked.join("arcform-log.txt")).unwrap();
            symlink("build/shared.dat", linked.join("protocol-versions.jsonl")).unwrap();
            symlink("build/shared.dat", linked.join("arcform.yaml")).unwrap();
            let targets = ProtectedTargets::scan(&linked);
            assert_eq!(
                targets.check(&linked.join("build/shared.dat")),
                Some("arcform.yaml")
            );
        }
    }
}
