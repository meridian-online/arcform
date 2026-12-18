//! The files beside a Protocol's spec that `arc protocol write-file` and the
//! `protocol_write_file` tool write: a table's schema, a chart, a dashboard, a
//! check query, the README; and the move of a Protocol's old `panels/` files
//! into `dashboards/`.
//!
//! One function does the work for both surfaces, so the same request writes the
//! same bytes from either. Every refusal is decided before anything is created,
//! so a refused request leaves the folder as it was: no new `schemas/`,
//! `charts/`, `dashboards/` or `checks/` folder, and no file.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::chart_check::{CHARTS_DIR, DASHBOARDS_DIR, PANELS_DIR};
use crate::edit::write_atomic;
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

/// Whether `path` may be atomically replaced inside `dir`: allows [`resolves_inside`],
/// plus a dangling symbolic link at the leaf `path` itself when its parent resolves
/// inside `dir` (an atomic rename replaces the link without writing to its target).
pub(crate) fn resolves_inside_for_replace(dir: &Path, path: &Path) -> Result<bool> {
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

/// Replace the file at `path` with `content`, keeping both the old and the new
/// state in the file's history.
///
/// A file already there may never have been written through arc: its text is
/// kept before it is replaced, and the write waits until that is kept. The new
/// text is never merged into the last entry, so two quick writes keep both
/// versions. The caller has made the parent folder and decided the path is
/// inside the Protocol.
pub(crate) fn replace_file_with_history(
    path: &Path,
    content: &str,
    history: &LocalHistory,
) -> Result<()> {
    let mut held = None;
    if path.exists() {
        let current = fs::read_to_string(path).map_err(|e| Error::FileRead {
            path: path.to_path_buf(),
            source: e,
        })?;
        held = history.checkpoint_held_for_file(path, &current)?;
    }
    write_atomic(path, content.as_bytes())?;
    // The checkpoint's line in the folder's log lands with the write it was for.
    if let Some(held) = held {
        held.land();
    }
    history.record_save_unmerged_for_file(path, content)?;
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

/// Write `content` to the file at `rel` in the Protocol folder `dir`, and
/// record it in that file's history.
///
/// Refused, with nothing written or created: a path that leaves the folder by
/// name or through a link, a path that is none of the five places
/// [`ProtocolFileKind::from_path`] names, `report.md` (which has a verb of its
/// own), a folder with no `arcform.yaml`, and content that does not read as its
/// kind: a schema is JSON, a chart is YAML with one `plot` at its top level, a
/// dashboard is YAML holding a `plot` or naming a chart, and a check is one
/// DuckDB SQL query.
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
            if let Some(reason) = not_a_check(content) {
                return Err(refuse(reason));
            }
        }
        ProtocolFileKind::Readme | ProtocolFileKind::Report => {}
    }
    let path = dir.join(rel);
    if !resolves_inside_for_replace(dir, &path)? {
        return Err(refuse(format!(
            "{} is outside the Protocol folder {}; name a file inside it",
            rel.display(),
            dir.display()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    replace_file_with_history(&path, content, history)?;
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
        if !resolves_inside(dir, &dir.join(from))?
            || !resolves_inside_for_replace(dir, &dir.join(to))?
        {
            return Err(refuse(format!(
                "{} or {} is outside the Protocol folder {}; nothing was moved",
                from.display(),
                to.display(),
                dir.display()
            )));
        }
    }
    for (from, to) in &moves {
        let source = dir.join(from);
        let text = fs::read_to_string(&source).map_err(|e| Error::FileRead {
            path: source.clone(),
            source: e,
        })?;
        let target = dir.join(to);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        replace_file_with_history(&target, &text, history)?;
        fs::remove_file(&source)?;
    }
    // Left in place when it still holds something other than the files moved.
    let _ = fs::remove_dir(dir.join(PANELS_DIR));
    Ok(moves)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
