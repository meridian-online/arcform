//! Bound Markdown reports written by `arc report write` and checked by
//! `arc report check` (and the `report_write` / `report_check` MCP tools).
//!
//! A Protocol's report (`report.md`, or the path named by `arcform.yaml`'s
//! `report:` field) is validated against the Protocol's latest green run,
//! database, charts, and checks before writing, and written verbatim with no
//! static sections appended. Replaced reports are preserved in local history.

use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::history::LocalHistory;
use crate::manifest::{MANIFEST_FILENAME, Manifest, normalise_report_path, report_resolves_inside};
use crate::protocol_files::{ReplaceFault, replace_fault, replace_file_with_history};
use crate::report_parse::DEFAULT_REPORT_FILENAME;
use crate::report_resolve::{
    DiagnosticSeverity, GuardStatus, ReportDiagnostic, check_report_markdown_for_target,
};

/// The default report's place in the Protocol's folder.
pub(crate) const REPORT_FILENAME: &str = DEFAULT_REPORT_FILENAME;

/// What a Run section's run-id line starts with, before the run id in
/// backticks.
pub(crate) const RUN_LINE_PREFIX: &str = "- Run: ";

/// Summary of a bound report written by [`write_report`].
#[derive(Debug)]
#[cfg_attr(not(feature = "mcp"), allow(dead_code))]
pub(crate) struct WrittenReport {
    /// The report's path relative to the Protocol's folder.
    pub(crate) path: PathBuf,
    pub(crate) bindings_checked: usize,
    pub(crate) charts_checked: usize,
    pub(crate) guards_checked: usize,
    pub(crate) warnings: Vec<String>,
    pub(crate) failed_guards: Vec<GuardStatus>,
}

/// Format a [`ReportDiagnostic`] with its 1-based line number when present and
/// not already prefixed on `diag.message`.
pub(crate) fn format_diagnostic(diag: &ReportDiagnostic) -> String {
    match diag.line {
        Some(line) if !diag.message.starts_with(&format!("line {line}:")) => {
            format!("line {line}: {}", diag.message)
        }
        _ => diag.message.clone(),
    }
}

/// Validate `markdown` against the Protocol in `dir` (and optional `target`)
/// and write it verbatim to `manifest.report` or [`DEFAULT_REPORT_FILENAME`],
/// keeping any replaced file in `history`.
///
/// Refused, with nothing written and no parent directory created: a folder
/// with no `arcform.yaml`, empty Markdown, any parse/binding/chart/run/staleness
/// error (`has_write_errors()`), or a report path resolving outside `dir`.
/// Failing `severity: warn` guards do not block writing and are returned in
/// `warnings` and `failed_guards`.
pub(crate) fn write_report(
    dir: &Path,
    markdown: &str,
    target: Option<&str>,
    history: &LocalHistory,
) -> Result<WrittenReport> {
    let refuse = crate::record::refused;
    if !dir.join(MANIFEST_FILENAME).is_file() {
        return Err(refuse(format!(
            "{} holds no {MANIFEST_FILENAME}; make the Protocol first",
            dir.display()
        )));
    }
    if markdown.trim().is_empty() {
        return Err(refuse(
            "the report is empty; write a Markdown report with the findings".to_string(),
        ));
    }

    let check = check_report_markdown_for_target(dir, markdown, target)?;
    if check.has_write_errors() {
        let errors: Vec<String> = check
            .diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .map(format_diagnostic)
            .collect();
        return Err(refuse(format!(
            "report could not be written:\n{}",
            errors
                .iter()
                .map(|e| format!("  {e}"))
                .collect::<Vec<_>>()
                .join("\n")
        )));
    }

    let manifest = Manifest::load(dir)?;
    let raw = manifest.report.as_deref().unwrap_or(REPORT_FILENAME);
    let rel = normalise_report_path(raw)?;
    let outside = || {
        refuse(format!(
            "report: '{raw}' resolves outside the Protocol's folder"
        ))
    };
    if !report_resolves_inside(dir, &rel)? {
        return Err(outside());
    }
    let path = dir.join(&rel);
    match replace_fault(dir, &path)? {
        None => {}
        Some(ReplaceFault::Outside) => return Err(outside()),
        Some(ReplaceFault::Protected(own)) => {
            return Err(refuse(format!(
                "report: '{raw}' is a Protocol's {own}; arc does not write a report over a \
                 spec or a version log"
            )));
        }
    }
    if path.is_dir() {
        return Err(refuse(format!(
            "report path '{}' is a directory",
            rel.display()
        )));
    }

    replace_file_with_history(dir, &path, markdown, history)?;

    let warnings = check
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Warning)
        .map(format_diagnostic)
        .collect();

    Ok(WrittenReport {
        path: rel,
        bindings_checked: check.bindings_checked,
        charts_checked: check.charts_checked,
        guards_checked: check.guards_checked,
        warnings,
        failed_guards: check.failed_guards,
    })
}
