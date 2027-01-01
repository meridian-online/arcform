//! Validation and resolution for Protocol-bound Markdown reports.
//!
//! Resolves `{{ measures.<step>.<col> }}`, `{{ tables.<table>... }}`, `{{ run.<field> }}`,
//! standalone `{{ table(...) }}` directives, inline chart embeds, and `<!-- guard: ... -->`
//! blocks against either a Protocol's read-only DuckDB database or an offline `.results/`
//! Parquet directory + `run-summary.json`. No SQL from the report or Protocol is ever
//! executed during validation or resolution.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use duckdb::types::{TimeUnit, Value as DuckValue};
use duckdb::{AccessMode, Config, Connection, ToSql};
use serde::{Deserialize, Serialize};

use crate::asset::AssetGraph;
use crate::chart_check::{CHARTS_DIR, check_chart_for_target, not_a_chart, not_a_dashboard};
use crate::contract::{
    Contract, load_contract, load_contract_exact_target, newest_contract, quote_ident, runs_dir,
};
use crate::error::{Error, Result};
use crate::manifest::{MANIFEST_FILENAME, Manifest, Severity};
use crate::protocol_files::{resolves_inside, stays_inside_by_name};
use crate::report_parse::{
    ChartEmbed, DEFAULT_REPORT_FILENAME, LookupLiteral, ReportNode, RunField, TableDirective,
    ValueBinding, ValueFormat, ValueRef, parse_report, report_path,
};

/// One pipeline step recorded in [`RunSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryStep {
    pub name: String,
    pub description: Option<String>,
    pub state: String,
    pub made: Vec<String>,
}

/// One asset recorded in [`RunSummary`] (relational or file/directory name, never a host path).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryAsset {
    pub name: String,
    pub kind: String,
    pub row_count: Option<i64>,
    pub content_hash: Option<String>,
}

/// Verdict of one `check:` step recorded in [`RunSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryCheck {
    pub name: String,
    pub risk: String,
    pub severity: String,
    pub success: bool,
    pub rows_returned: u64,
    pub error: Option<String>,
}

/// Compact, host-path-free run provenance written to `.results/run-summary.json` for
/// offline report previews and attached to [`ResolvedReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: String,
    pub finished_at: Option<String>,
    pub outcome: String,
    pub manifest_sha256: Option<String>,
    pub steps: Vec<SummaryStep>,
    pub assets: Vec<SummaryAsset>,
    pub measures: BTreeMap<String, Option<f64>>,
    pub checks: BTreeMap<String, SummaryCheck>,
}

/// Where [`resolve_report`] reads Protocol tables and run metadata from.
#[derive(Debug, Clone, PartialEq)]
pub enum TableSource {
    /// Read-only access to the Protocol's DuckDB database (and latest run contract).
    Database(PathBuf),
    /// Offline access to exported `.results/*.parquet` files and a [`RunSummary`].
    ParquetResults {
        results_dir: PathBuf,
        summary: RunSummary,
    },
}

/// Outcome of a `check:` step named in a `<!-- guard: ... -->` comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardStatus {
    Passed,
    Failed {
        name: String,
        risk: String,
        rows_returned: u64,
    },
    NotRun {
        name: String,
    },
}

/// Materialised inline `{{ table(...) }}` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTable {
    pub name: String,
    pub columns: Vec<String>,
    pub numeric_columns: Vec<bool>,
    pub rows: Vec<Vec<String>>,
    pub total_rows: usize,
    pub truncated: bool,
}

/// Resolved inline chart, dashboard or panel embed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChart {
    pub path: String,
    pub caption: String,
}

/// One resolved segment of a bound report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedBlock {
    Markdown(String),
    Table(ResolvedTable),
    Chart(ResolvedChart),
    Guarded {
        statuses: Vec<GuardStatus>,
        children: Vec<ResolvedBlock>,
    },
}

/// Complete resolved bound report ready for preview or PDF typesetting.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedReport {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub provenance_enabled: bool,
    pub blocks: Vec<ResolvedBlock>,
    pub charts: Vec<ResolvedChart>,
    pub failed_guards: Vec<GuardStatus>,
    pub provenance: RunSummary,
}

/// Severity of a diagnostic emitted by [`check_report`] or [`check_report_markdown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

/// One validation finding on a bound report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportDiagnostic {
    pub line: Option<usize>,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

/// Aggregate result of checking a bound report against its Protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportCheckResult {
    pub bindings_checked: usize,
    pub charts_checked: usize,
    pub guards_checked: usize,
    pub diagnostics: Vec<ReportDiagnostic>,
    pub failed_guards: Vec<GuardStatus>,
}

impl ReportCheckResult {
    /// True when the report has any validation error or any failing/unrun guard.
    pub fn has_errors(&self) -> bool {
        self.has_write_errors() || !self.failed_guards.is_empty()
    }

    /// True when syntax, bindings, charts or run state prevent writing the report.
    pub(crate) fn has_write_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error)
    }
}

// ---------------------------------------------------------------- RunSummary

/// Message placed in [`SummaryCheck::error`] instead of DuckDB's raw error string so
/// local host paths never leave the local run log.
const SCRUBBED_CHECK_ERROR: &str =
    "the check's query did not run; the local run log holds DuckDB's message";

/// Build a host-path-free [`RunSummary`] from a run [`Contract`], [`Manifest`], and Protocol directory.
pub(crate) fn run_summary_from_contract(
    contract: &Contract,
    manifest: &Manifest,
    dir: &Path,
) -> RunSummary {
    let manifest_descriptions: HashMap<&str, Option<&str>> = manifest
        .leaves()
        .into_iter()
        .map(|s| (s.name.as_str(), s.description.as_deref()))
        .collect();
    let mut host_roots = vec![dir.to_string_lossy().into_owned()];
    let contract_dir = contract.run.protocol.dir.as_str();
    if !contract_dir.is_empty() && Path::new(contract_dir).is_absolute() {
        host_roots.push(contract_dir.to_string());
    }
    let prefixes = collect_host_prefixes(&host_roots);

    let mut made_by_step: HashMap<&str, Vec<String>> = HashMap::new();
    let mut assets = Vec::with_capacity(contract.assets.len());
    for asset in &contract.assets {
        let scrubbed_name = scrub_host_paths(&asset.name, &prefixes);
        if let Some(producer) = asset.produced_by.as_deref() {
            made_by_step
                .entry(producer)
                .or_default()
                .push(scrubbed_name.clone());
        }
        assets.push(SummaryAsset {
            name: scrubbed_name,
            kind: asset.kind.clone(),
            row_count: asset.row_count,
            content_hash: asset.content_hash.clone(),
        });
    }

    let mut steps = Vec::with_capacity(contract.steps.len());
    let mut measures = BTreeMap::new();
    let mut checks = BTreeMap::new();

    for step in &contract.steps {
        let description = step
            .narrative
            .doc
            .clone()
            .or_else(|| step.narrative.label.clone())
            .or_else(|| {
                manifest_descriptions
                    .get(step.name.as_str())
                    .and_then(|d| d.map(str::to_string))
            })
            .map(|d| scrub_host_paths(&d, &prefixes));
        let made = made_by_step.remove(step.name.as_str()).unwrap_or_default();
        steps.push(SummaryStep {
            name: step.name.clone(),
            description,
            state: step.status.state.clone(),
            made,
        });

        if let Some(m) = &step.measure {
            for (k, v) in &m.values {
                measures.insert(k.clone(), *v);
            }
        }
        if let Some(c) = &step.check {
            checks.insert(
                step.name.clone(),
                SummaryCheck {
                    name: c.name.clone(),
                    risk: scrub_host_paths(&c.risk, &prefixes),
                    severity: c.severity.clone(),
                    success: c.success,
                    rows_returned: c.rows_returned,
                    error: c.error.as_ref().map(|_| SCRUBBED_CHECK_ERROR.to_string()),
                },
            );
        }
    }

    RunSummary {
        run_id: contract.run.run_id.clone(),
        finished_at: contract.run.finished_at.clone(),
        outcome: contract.run.outcome.clone(),
        manifest_sha256: contract.run.protocol.manifest_sha256.clone(),
        steps,
        assets,
        measures,
        checks,
    }
}

fn collect_host_prefixes(extra_roots: &[String]) -> Vec<String> {
    let mut prefixes = Vec::new();
    let mut push_prefix = |raw: &str| {
        let raw_path = Path::new(raw);
        let trimmed = raw.trim_end_matches(['/', '\\']);
        if !trimmed.is_empty()
            && raw_path.is_absolute()
            && raw_path.parent().is_some()
            && Path::new(trimmed).parent().is_some()
        {
            prefixes.push(trimmed.to_string());
        }
        if let Ok(canon) = fs::canonicalize(raw) {
            let s = canon.to_string_lossy();
            let ctrimmed = s.trim_end_matches(['/', '\\']);
            if !ctrimmed.is_empty()
                && canon.parent().is_some()
                && Path::new(ctrimmed).parent().is_some()
            {
                prefixes.push(ctrimmed.to_string());
            }
        }
    };
    for root in extra_roots {
        push_prefix(root);
    }
    for var in ["HOME", "USERPROFILE", "TMPDIR"] {
        if let Ok(val) = std::env::var(var) {
            push_prefix(&val);
        }
    }
    let temp = std::env::temp_dir();
    push_prefix(&temp.to_string_lossy());
    prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    prefixes.dedup();
    prefixes
}

fn scrub_host_paths(text: &str, prefixes: &[String]) -> String {
    let path_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    let mut out = text.to_string();
    for prefix in prefixes {
        let prefix_lower = prefix.to_ascii_lowercase();
        let out_lower = out.to_ascii_lowercase();
        let ascii_case_safe = out_lower.len() == out.len();
        let haystack = if ascii_case_safe {
            out_lower.as_str()
        } else {
            out.as_str()
        };
        let needle = if ascii_case_safe {
            prefix_lower.as_str()
        } else {
            prefix.as_str()
        };
        let mut rebuilt = String::with_capacity(out.len());
        let mut cursor = 0usize;
        while let Some(rel) = haystack[cursor..].find(needle) {
            let at = cursor + rel;
            let after = at + needle.len();
            let mut rest = out[after..].chars();
            let is_path_boundary = match rest.next() {
                None | Some('/' | '\\') => true,
                Some('.') => rest.find(|c| *c != '.').is_none_or(|c| !path_char(c)),
                Some(c) => !path_char(c),
            };
            if is_path_boundary {
                rebuilt.push_str(&out[cursor..at]);
                rebuilt.push_str("<redacted>");
                cursor = after;
            } else {
                let step = out[at..].chars().next().map_or(1, char::len_utf8);
                rebuilt.push_str(&out[cursor..at + step]);
                cursor = at + step;
            }
        }
        if cursor > 0 {
            rebuilt.push_str(&out[cursor..]);
            out = rebuilt;
        }
    }
    out
}

/// Build a [`RunSummary`] from the newest run of the Protocol in `dir`.
pub fn run_summary(dir: &Path) -> Result<RunSummary> {
    run_summary_for_target(dir, None)
}

/// Build a [`RunSummary`] from the newest run of the Protocol in `dir` on `target`.
pub(crate) fn run_summary_for_target(dir: &Path, target: Option<&str>) -> Result<RunSummary> {
    let contract = load_contract(dir, None, target)?;
    let effective_target = target.or(contract.run.target.as_deref());
    let manifest = Manifest::load_on_target(dir, effective_target)?;
    Ok(run_summary_from_contract(&contract, &manifest, dir))
}

// ------------------------------------------------------------ Public checks

/// Validate the bound report configured in `dir` (default `report.md`).
pub fn check_report(dir: &Path) -> Result<ReportCheckResult> {
    check_report_for_target(dir, None)
}

/// Validate the bound report configured in `dir` against `target`.
pub(crate) fn check_report_for_target(
    dir: &Path,
    target: Option<&str>,
) -> Result<ReportCheckResult> {
    let rel = discover_report_file(dir)?;
    let full = dir.join(&rel);
    let markdown = fs::read_to_string(&full).map_err(|e| Error::FileRead {
        path: full,
        source: e,
    })?;
    check_report_markdown_for_target(dir, &markdown, target)
}

/// Validate candidate bound-report Markdown against the Protocol in `dir`.
pub fn check_report_markdown(dir: &Path, markdown: &str) -> Result<ReportCheckResult> {
    check_report_markdown_for_target(dir, markdown, None)
}

/// Validate candidate bound-report Markdown against the Protocol in `dir` on `target`.
pub(crate) fn check_report_markdown_for_target(
    dir: &Path,
    markdown: &str,
    target: Option<&str>,
) -> Result<ReportCheckResult> {
    let mut manifest = Manifest::load_on_target(dir, target)?;
    let parsed = match parse_report(markdown) {
        Ok(parsed) => parsed,
        Err(Error::ReportParse { line, detail }) => {
            return Ok(ReportCheckResult {
                bindings_checked: 0,
                charts_checked: 0,
                guards_checked: 0,
                diagnostics: vec![ReportDiagnostic {
                    line: Some(line),
                    severity: DiagnosticSeverity::Error,
                    message: detail,
                }],
                failed_guards: Vec::new(),
            });
        }
        Err(e) => return Err(e),
    };

    let mut result = ReportCheckResult {
        bindings_checked: 0,
        charts_checked: 0,
        guards_checked: 0,
        diagnostics: Vec::new(),
        failed_guards: Vec::new(),
    };

    for key in &parsed.frontmatter.unknown_keys {
        result.diagnostics.push(ReportDiagnostic {
            line: Some(1),
            severity: DiagnosticSeverity::Warning,
            message: format!("unknown frontmatter key `{key}` will be ignored"),
        });
    }

    let mut summary: Option<RunSummary> = None;
    let mut backend: Option<TableBackend> = None;
    let mut effective_target: Option<String> = target.map(str::to_string);

    match load_contract(dir, None, target) {
        Ok(contract) => {
            if effective_target.is_none()
                && let Some(run_target) = contract.run.target.as_deref()
            {
                effective_target = Some(run_target.to_string());
                manifest = Manifest::load_on_target(dir, Some(run_target))?;
            }
            let s = run_summary_from_contract(&contract, &manifest, dir);
            if let Err(err) = ensure_run_green(&s, Some(&contract)) {
                result.diagnostics.push(ReportDiagnostic {
                    line: None,
                    severity: DiagnosticSeverity::Error,
                    message: err.to_string(),
                });
            } else if let Some((file, detail)) = detect_stale_edit(dir, &contract, &manifest)? {
                result.diagnostics.push(ReportDiagnostic {
                    line: None,
                    severity: DiagnosticSeverity::Error,
                    message: Error::ReportStale { file, detail }.to_string(),
                });
            }
            summary = Some(s);

            match manifest.db_path(dir) {
                Ok(db_path) if db_path.is_file() => match TableBackend::open_database(&db_path) {
                    Ok(b) => backend = Some(b),
                    Err(e) => result.diagnostics.push(ReportDiagnostic {
                        line: None,
                        severity: DiagnosticSeverity::Error,
                        message: e.to_string(),
                    }),
                },
                Ok(db_path) => {
                    let results_dir = dir.join(".results");
                    let matching_results = effective_target.is_none()
                        && read_run_summary_file(&results_dir.join("run-summary.json"))
                            .is_ok_and(|rs| rs.run_id == contract.run.run_id);
                    if matching_results {
                        match TableBackend::open_parquet(&results_dir) {
                            Ok(b) => backend = Some(b),
                            Err(e) => result.diagnostics.push(ReportDiagnostic {
                                line: None,
                                severity: DiagnosticSeverity::Error,
                                message: e.to_string(),
                            }),
                        }
                    } else {
                        result.diagnostics.push(ReportDiagnostic {
                            line: None,
                            severity: DiagnosticSeverity::Error,
                            message: format!(
                                "no database for this Protocol yet at {}: run the Protocol to make it",
                                db_path.display()
                            ),
                        });
                    }
                }
                Err(e) => result.diagnostics.push(ReportDiagnostic {
                    line: None,
                    severity: DiagnosticSeverity::Error,
                    message: e.to_string(),
                }),
            }
        }
        Err(contract_err) => {
            let runs = runs_dir(dir);
            let results_dir = dir.join(".results");
            let summary_path = results_dir.join("run-summary.json");
            if target.is_none() && newest_contract(&runs).is_none() && summary_path.is_file() {
                match read_run_summary_file(&summary_path) {
                    Ok(s) => {
                        if let Err(err) = ensure_run_green(&s, None) {
                            result.diagnostics.push(ReportDiagnostic {
                                line: None,
                                severity: DiagnosticSeverity::Error,
                                message: err.to_string(),
                            });
                        }
                        summary = Some(s);
                        match TableBackend::open_parquet(&results_dir) {
                            Ok(b) => backend = Some(b),
                            Err(e) => result.diagnostics.push(ReportDiagnostic {
                                line: None,
                                severity: DiagnosticSeverity::Error,
                                message: e.to_string(),
                            }),
                        }
                    }
                    Err(e) => result.diagnostics.push(ReportDiagnostic {
                        line: None,
                        severity: DiagnosticSeverity::Error,
                        message: e.to_string(),
                    }),
                }
            } else {
                result.diagnostics.push(ReportDiagnostic {
                    line: None,
                    severity: DiagnosticSeverity::Error,
                    message: contract_err.to_string(),
                });
            }
        }
    }

    let produced_tables: Option<BTreeSet<String>> = if backend.is_none() {
        let graph = AssetGraph::build(&manifest, dir);
        Some(
            graph
                .steps
                .values()
                .flat_map(|s| s.produces.iter().map(|t| bare_name(t).to_lowercase()))
                .collect(),
        )
    } else {
        None
    };

    let mut ctx = CheckCtx {
        dir,
        target: effective_target.as_deref(),
        manifest: &manifest,
        summary: summary.as_ref(),
        backend: backend.as_mut(),
        produced_tables: produced_tables.as_ref(),
        result: &mut result,
        seen_failed_guards: BTreeSet::new(),
    };
    check_nodes(&parsed.nodes, &mut ctx);
    Ok(result)
}

// ------------------------------------------------------------------ Resolve

/// Resolve every value binding, inline table, chart embed, and guard in `dir`'s bound report.
pub fn resolve_report(dir: &Path, source: &TableSource) -> Result<ResolvedReport> {
    let rel = discover_report_file(dir)?;
    let full = dir.join(&rel);
    let markdown = fs::read_to_string(&full).map_err(|e| Error::FileRead {
        path: full,
        source: e,
    })?;
    let parsed = parse_report(&markdown)?;
    let manifest = Manifest::load(dir)?;

    let (summary, mut backend) = match source {
        TableSource::Database(db_path) => {
            let target = matching_target_for_db(&manifest, dir, db_path);
            let manifest_target = if target.is_some() {
                Manifest::load_on_target(dir, target.as_deref())?
            } else {
                manifest.clone()
            };
            let contract = load_contract_exact_target(dir, target.as_deref())?;
            let summary = run_summary_from_contract(&contract, &manifest_target, dir);
            ensure_run_green(&summary, Some(&contract))?;
            if let Some((file, detail)) = detect_stale_edit(dir, &contract, &manifest_target)? {
                return Err(Error::ReportStale { file, detail });
            }
            let backend = TableBackend::open_database(db_path)?;
            (summary, backend)
        }
        TableSource::ParquetResults {
            results_dir,
            summary,
        } => {
            ensure_run_green(summary, None)?;
            let backend = TableBackend::open_parquet(results_dir)?;
            (summary.clone(), backend)
        }
    };

    let mut errors = Vec::new();
    let mut charts = Vec::new();
    let mut seen_charts = BTreeSet::new();
    let mut failed_guards = Vec::new();
    let mut seen_failed_guards = BTreeSet::new();

    let blocks = resolve_nodes(
        &parsed.nodes,
        &mut ResolveCtx {
            dir,
            manifest: &manifest,
            summary: &summary,
            backend: &mut backend,
            errors: &mut errors,
            charts: &mut charts,
            seen_charts: &mut seen_charts,
            failed_guards: &mut failed_guards,
            seen_failed_guards: &mut seen_failed_guards,
        },
    );

    if !errors.is_empty() {
        return Err(Error::ReportResolve { errors });
    }

    Ok(ResolvedReport {
        title: parsed.frontmatter.title,
        subtitle: parsed.frontmatter.subtitle,
        provenance_enabled: parsed.frontmatter.provenance,
        blocks,
        charts,
        failed_guards,
        provenance: summary,
    })
}

fn discover_report_file(dir: &Path) -> Result<PathBuf> {
    match report_path(dir)? {
        Some(rel) => Ok(rel),
        None => Err(Error::FileRead {
            path: dir.join(DEFAULT_REPORT_FILENAME),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no bound report file at '{DEFAULT_REPORT_FILENAME}'"),
            ),
        }),
    }
}

fn matching_target_for_db(manifest: &Manifest, dir: &Path, db_path: &Path) -> Option<String> {
    let target_canon = fs::canonicalize(db_path).ok();
    for name in manifest.targets.keys() {
        if let Ok(m) = Manifest::load_on_target(dir, Some(name))
            && let Ok(p) = m.db_path(dir)
        {
            if p == db_path {
                return Some(name.clone());
            }
            if let (Some(a), Some(b)) = (&target_canon, fs::canonicalize(&p).ok())
                && *a == b
            {
                return Some(name.clone());
            }
        }
    }
    None
}

fn read_run_summary_file(path: &Path) -> Result<RunSummary> {
    let text = fs::read_to_string(path).map_err(|e| Error::FileRead {
        path: path.to_path_buf(),
        source: e,
    })?;
    serde_json::from_str(&text).map_err(|e| {
        crate::record::refused(format!("run summary {} is unreadable: {e}", path.display()))
    })
}

// ---------------------------------------------------- Run gate & stale edits

fn ensure_run_green(summary: &RunSummary, contract: Option<&Contract>) -> Result<()> {
    if summary.outcome == "success" {
        return Ok(());
    }
    let detail = run_not_green_detail(summary, contract);
    Err(Error::ReportRunNotGreen {
        outcome: summary.outcome.clone(),
        detail,
    })
}

fn run_not_green_detail(summary: &RunSummary, contract: Option<&Contract>) -> String {
    if let Some(c) = contract
        && let Some(step) = c.failed_step()
    {
        if let Some(check) = summary.checks.get(&step.name) {
            return format_failed_check_reason(&step.name, check);
        }
        if let Some(check) = &step.check {
            let sc = SummaryCheck {
                name: check.name.clone(),
                risk: check.risk.clone(),
                severity: check.severity.clone(),
                success: check.success,
                rows_returned: check.rows_returned,
                error: check.error.clone(),
            };
            return format_failed_check_reason(&step.name, &sc);
        }
        return format!(": step '{}' failed", step.name);
    }
    // Without the full contract (offline run-summary.json), a block whose inner step
    // failed precedes that step in `summary.steps`, so taking the last failed step
    // prefers the inner step while falling back to the block when no inner step failed.
    if let Some(step) = summary.steps.iter().rev().find(|s| s.state == "failed") {
        if let Some(check) = summary.checks.get(&step.name) {
            return format_failed_check_reason(&step.name, check);
        }
        return format!(": step '{}' failed", step.name);
    }
    if let Some((_, check)) = summary
        .checks
        .iter()
        .find(|(_, c)| !c.success && (c.severity == "error" || c.error.is_some()))
    {
        return format_failed_check_reason(&check.name, check);
    }
    String::new()
}

fn format_failed_check_reason(step_name: &str, check: &SummaryCheck) -> String {
    match (&check.error, check.risk.trim().is_empty()) {
        (Some(err), false) => format!(
            ": step '{step_name}' failed ({err}; risk: {})",
            check.risk.trim()
        ),
        (Some(err), true) => format!(": step '{step_name}' failed ({err})"),
        (None, false) => format!(
            ": step '{step_name}' failed ({} rows returned; risk: {})",
            check.rows_returned,
            check.risk.trim()
        ),
        (None, true) => format!(
            ": step '{step_name}' failed ({} rows returned)",
            check.rows_returned
        ),
    }
}

fn detect_stale_edit(
    dir: &Path,
    contract: &Contract,
    manifest: &Manifest,
) -> Result<Option<(String, String)>> {
    if let Some(expected_sha) = &contract.run.protocol.manifest_sha256 {
        let manifest_path = dir.join(MANIFEST_FILENAME);
        let bytes = fs::read(&manifest_path).map_err(|e| Error::FileRead {
            path: manifest_path,
            source: e,
        })?;
        let actual_sha = crate::state::content_hash(&bytes);
        if &actual_sha != expected_sha {
            return Ok(Some((
                MANIFEST_FILENAME.to_string(),
                "manifest SHA-256 changed since the latest run".to_string(),
            )));
        }
    }

    let started = contract
        .run
        .started_at
        .as_deref()
        .and_then(parse_rfc3339_utc);

    for step in manifest.leaves() {
        let Some(rel_sql) = step.sql_file() else {
            continue;
        };
        let full = dir.join(rel_sql);
        if let Some(recorded) = contract
            .steps
            .iter()
            .find(|cs| cs.name == step.name)
            .and_then(|cs| cs.sql.as_ref())
            .filter(|s| !s.sql_hash.is_empty())
        {
            match fs::read(&full) {
                Ok(bytes) => {
                    if crate::state::content_hash(&bytes) != recorded.sql_hash {
                        return Ok(Some((
                            rel_sql.to_string(),
                            "SQL file content changed after the latest run".to_string(),
                        )));
                    }
                }
                Err(_) => {
                    return Ok(Some((
                        rel_sql.to_string(),
                        "SQL file is no longer readable after the latest run".to_string(),
                    )));
                }
            }
        }

        if let Some((started_secs, started_nanos)) = started {
            match fs::metadata(&full).and_then(|meta| meta.modified()) {
                Ok(modified) if is_mtime_after(modified, started_secs, started_nanos) => {
                    return Ok(Some((
                        rel_sql.to_string(),
                        "file modification time is after the latest run started".to_string(),
                    )));
                }
                Err(_) if !full.exists() => {
                    return Ok(Some((
                        rel_sql.to_string(),
                        "SQL file is missing after the latest run".to_string(),
                    )));
                }
                _ => {}
            }
        }
    }

    Ok(None)
}

fn is_mtime_after(modified: SystemTime, started_secs: i64, started_nanos: Option<u32>) -> bool {
    let (mtime_secs, mtime_nanos) = match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let secs = d.as_secs() as i64;
            let nanos = d.subsec_nanos();
            if nanos == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - nanos)
            }
        }
    };
    match started_nanos {
        // When `started_at` carries sub-second precision, compare nanoseconds too.
        Some(sn) => (mtime_secs, mtime_nanos) > (started_secs, sn),
        // `contract::now_iso()` truncates to whole seconds, so comparing sub-second mtimes
        // against `.000Z` would falsely flag files written in the same second before `arc run`.
        None => mtime_secs > started_secs,
    }
}

// ------------------------------------------------------------ Node checking

struct CheckCtx<'a> {
    dir: &'a Path,
    target: Option<&'a str>,
    manifest: &'a Manifest,
    summary: Option<&'a RunSummary>,
    backend: Option<&'a mut TableBackend>,
    produced_tables: Option<&'a BTreeSet<String>>,
    result: &'a mut ReportCheckResult,
    seen_failed_guards: BTreeSet<String>,
}

fn check_nodes(nodes: &[ReportNode], ctx: &mut CheckCtx<'_>) {
    for node in nodes {
        match node {
            ReportNode::Markdown(_) => {}
            ReportNode::Value(binding) => {
                ctx.result.bindings_checked += 1;
                check_value_binding(binding, ctx);
            }
            ReportNode::Table(directive) => {
                ctx.result.bindings_checked += 1;
                check_table_directive(directive, ctx);
            }
            ReportNode::Chart(embed) => {
                ctx.result.charts_checked += 1;
                check_chart_embed(embed, ctx);
            }
            ReportNode::Guard {
                checks,
                line,
                children,
            } => {
                for check_name in checks {
                    ctx.result.guards_checked += 1;
                    check_guard_ref(check_name, *line, ctx);
                }
                check_nodes(children, ctx);
            }
        }
    }
}

fn check_value_binding(binding: &ValueBinding, ctx: &mut CheckCtx<'_>) {
    match &binding.reference {
        ValueRef::Measure { step, column } => {
            if let Some(err) = check_measure_step_in_manifest(ctx.manifest, step, column) {
                ctx.result.diagnostics.push(ReportDiagnostic {
                    line: Some(binding.line),
                    severity: DiagnosticSeverity::Error,
                    message: format!("line {}: {err}", binding.line),
                });
                return;
            }
            if let Some(summary) = ctx.summary
                && let Err(err) = resolve_measure_value(binding, step, column, summary)
            {
                ctx.result.diagnostics.push(ReportDiagnostic {
                    line: Some(binding.line),
                    severity: DiagnosticSeverity::Error,
                    message: err,
                });
            }
        }
        ValueRef::TableIndex { .. }
        | ValueRef::TableSingle { .. }
        | ValueRef::TableLookup { .. } => {
            if let Some(backend) = ctx.backend.as_deref_mut() {
                if let Err(err) = resolve_table_value(binding, backend) {
                    ctx.result.diagnostics.push(ReportDiagnostic {
                        line: Some(binding.line),
                        severity: DiagnosticSeverity::Error,
                        message: err,
                    });
                }
            } else if let Some(produced) = ctx.produced_tables {
                let table = binding_table_name(&binding.reference).expect("table ref");
                if !produced.contains(&bare_name(table).to_lowercase()) {
                    ctx.result.diagnostics.push(ReportDiagnostic {
                        line: Some(binding.line),
                        severity: DiagnosticSeverity::Error,
                        message: format!(
                            "line {}: table '{table}' is not produced by any step in {}",
                            binding.line, MANIFEST_FILENAME
                        ),
                    });
                }
            }
        }
        ValueRef::RunField(_) => {
            if let Some(summary) = ctx.summary
                && let Err(err) = resolve_run_field(binding, summary)
            {
                ctx.result.diagnostics.push(ReportDiagnostic {
                    line: Some(binding.line),
                    severity: DiagnosticSeverity::Error,
                    message: err,
                });
            }
        }
    }
}

fn check_table_directive(directive: &TableDirective, ctx: &mut CheckCtx<'_>) {
    if let Some(backend) = ctx.backend.as_deref_mut() {
        if let Err(err) = validate_table_directive(directive, backend) {
            ctx.result.diagnostics.push(ReportDiagnostic {
                line: Some(directive.line),
                severity: DiagnosticSeverity::Error,
                message: err,
            });
        }
    } else if let Some(produced) = ctx.produced_tables
        && !produced.contains(&bare_name(&directive.table).to_lowercase())
    {
        ctx.result.diagnostics.push(ReportDiagnostic {
            line: Some(directive.line),
            severity: DiagnosticSeverity::Error,
            message: format!(
                "line {}: table '{}' is not produced by any step in {}",
                directive.line, directive.table, MANIFEST_FILENAME
            ),
        });
    }
}

fn check_chart_embed(embed: &ChartEmbed, ctx: &mut CheckCtx<'_>) {
    let rel = Path::new(&embed.path);
    if let Err(message) = validate_chart_path(ctx.dir, rel, embed.line, &embed.path) {
        ctx.result.diagnostics.push(ReportDiagnostic {
            line: Some(embed.line),
            severity: DiagnosticSeverity::Error,
            message,
        });
        return;
    }
    match check_chart_for_target(ctx.dir, rel, ctx.target) {
        Ok(findings) => {
            for finding in findings {
                ctx.result.diagnostics.push(ReportDiagnostic {
                    line: Some(embed.line),
                    severity: DiagnosticSeverity::Error,
                    message: format!("line {}: {}: {finding}", embed.line, embed.path),
                });
            }
        }
        Err(e) => {
            ctx.result.diagnostics.push(ReportDiagnostic {
                line: Some(embed.line),
                severity: DiagnosticSeverity::Error,
                message: format!("line {}: {}: {e}", embed.line, embed.path),
            });
        }
    }
}

fn validate_chart_path(
    dir: &Path,
    rel: &Path,
    line: usize,
    raw_path: &str,
) -> std::result::Result<PathBuf, String> {
    if !stays_inside_by_name(rel) {
        return Err(format!(
            "line {line}: chart path '{raw_path}' resolves outside the Protocol folder"
        ));
    }
    let full = dir.join(rel);
    match resolves_inside(dir, &full) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "line {line}: chart path '{raw_path}' resolves outside the Protocol folder"
            ));
        }
        Err(e) => {
            return Err(format!("line {line}: {raw_path}: {e}"));
        }
    }
    if !full.is_file() {
        return Err(format!(
            "line {line}: chart file '{raw_path}' does not exist"
        ));
    }
    Ok(full)
}

fn check_guard_ref(check_name: &str, line: usize, ctx: &mut CheckCtx<'_>) {
    let Some(step) = ctx
        .manifest
        .leaves()
        .into_iter()
        .find(|s| s.name == check_name)
    else {
        ctx.result.diagnostics.push(ReportDiagnostic {
            line: Some(line),
            severity: DiagnosticSeverity::Error,
            message: format!("line {line}: unknown check '{check_name}' in guard"),
        });
        return;
    };
    if !step.is_check() {
        ctx.result.diagnostics.push(ReportDiagnostic {
            line: Some(line),
            severity: DiagnosticSeverity::Error,
            message: format!("line {line}: step '{check_name}' in guard is not a `check:` step"),
        });
        return;
    }
    if step.severity_or_default() == Severity::Error {
        ctx.result.diagnostics.push(ReportDiagnostic {
            line: Some(line),
            severity: DiagnosticSeverity::Warning,
            message: format!(
                "line {line}: guard targets '{check_name}', which has `severity: error` \
                 (a failure halts the run before rendering; consider `severity: warn`)"
            ),
        });
    }
    if let Some(summary) = ctx.summary {
        let status = evaluate_guard_status(check_name, summary);
        match &status {
            GuardStatus::Passed => {}
            GuardStatus::Failed {
                name,
                risk,
                rows_returned,
            } => {
                ctx.result.diagnostics.push(ReportDiagnostic {
                    line: Some(line),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "line {line}: guard '{name}' failed ({rows_returned} rows returned): risk: {risk}"
                    ),
                });
                if ctx.seen_failed_guards.insert(check_name.to_string()) {
                    ctx.result.failed_guards.push(status);
                }
            }
            GuardStatus::NotRun { name } => {
                ctx.result.diagnostics.push(ReportDiagnostic {
                    line: Some(line),
                    severity: DiagnosticSeverity::Warning,
                    message: format!("line {line}: guard '{name}' did not run in the latest run"),
                });
                if ctx.seen_failed_guards.insert(check_name.to_string()) {
                    ctx.result.failed_guards.push(status);
                }
            }
        }
    }
}

// ----------------------------------------------------------- Node resolving

struct ResolveCtx<'a> {
    dir: &'a Path,
    manifest: &'a Manifest,
    summary: &'a RunSummary,
    backend: &'a mut TableBackend,
    errors: &'a mut Vec<String>,
    charts: &'a mut Vec<ResolvedChart>,
    seen_charts: &'a mut BTreeSet<String>,
    failed_guards: &'a mut Vec<GuardStatus>,
    seen_failed_guards: &'a mut BTreeSet<String>,
}

fn push_markdown_block(blocks: &mut Vec<ResolvedBlock>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(ResolvedBlock::Markdown(prev)) = blocks.last_mut() {
        prev.push_str(text);
    } else {
        blocks.push(ResolvedBlock::Markdown(text.to_string()));
    }
}

fn resolve_nodes(nodes: &[ReportNode], ctx: &mut ResolveCtx<'_>) -> Vec<ResolvedBlock> {
    let mut blocks = Vec::new();
    for node in nodes {
        match node {
            ReportNode::Markdown(text) => push_markdown_block(&mut blocks, text),
            ReportNode::Value(binding) => match resolve_value_binding(binding, ctx) {
                Ok(rendered) => push_markdown_block(&mut blocks, &rendered),
                Err(err) => ctx.errors.push(err),
            },
            ReportNode::Table(directive) => match resolve_table_directive(directive, ctx.backend) {
                Ok(table) => blocks.push(ResolvedBlock::Table(table)),
                Err(err) => ctx.errors.push(err),
            },
            ReportNode::Chart(embed) => match resolve_chart_embed(embed, ctx.dir) {
                Ok(chart) => {
                    if ctx.seen_charts.insert(chart.path.clone()) {
                        ctx.charts.push(chart.clone());
                    }
                    blocks.push(ResolvedBlock::Chart(chart));
                }
                Err(err) => ctx.errors.push(err),
            },
            ReportNode::Guard {
                checks,
                line,
                children,
            } => {
                let mut statuses = Vec::with_capacity(checks.len());
                for check_name in checks {
                    let declared_in_manifest = ctx
                        .manifest
                        .leaves()
                        .into_iter()
                        .any(|s| s.name == *check_name && s.is_check());
                    if !declared_in_manifest && !ctx.summary.checks.contains_key(check_name) {
                        ctx.errors.push(format!(
                            "line {line}: unknown check '{check_name}' in guard"
                        ));
                        continue;
                    }
                    let status = evaluate_guard_status(check_name, ctx.summary);
                    if !matches!(status, GuardStatus::Passed)
                        && ctx.seen_failed_guards.insert(check_name.clone())
                    {
                        ctx.failed_guards.push(status.clone());
                    }
                    statuses.push(status);
                }
                let resolved_children = resolve_nodes(children, ctx);
                blocks.push(ResolvedBlock::Guarded {
                    statuses,
                    children: resolved_children,
                });
            }
        }
    }
    blocks
}

fn resolve_value_binding(
    binding: &ValueBinding,
    ctx: &mut ResolveCtx<'_>,
) -> std::result::Result<String, String> {
    match &binding.reference {
        ValueRef::Measure { step, column } => {
            if let Some(err) = check_measure_step_in_manifest(ctx.manifest, step, column) {
                return Err(format!("line {}: {err}", binding.line));
            }
            resolve_measure_value(binding, step, column, ctx.summary)
        }
        ValueRef::TableIndex { .. }
        | ValueRef::TableSingle { .. }
        | ValueRef::TableLookup { .. } => resolve_table_value(binding, ctx.backend),
        ValueRef::RunField(_) => resolve_run_field(binding, ctx.summary),
    }
}

fn check_measure_step_in_manifest(manifest: &Manifest, step: &str, column: &str) -> Option<String> {
    let Some(found) = manifest.leaves().into_iter().find(|s| s.name == step) else {
        return Some(format!(
            "unknown step '{step}' in measure reference 'measures.{step}.{column}'"
        ));
    };
    if !found.is_measure() {
        return Some(format!(
            "step '{step}' in 'measures.{step}.{column}' is not a `measure:` step"
        ));
    }
    None
}

fn resolve_measure_value(
    binding: &ValueBinding,
    step: &str,
    column: &str,
    summary: &RunSummary,
) -> std::result::Result<String, String> {
    let key = format!("{step}.{column}");
    let Some(recorded) = summary.measures.get(&key) else {
        return Err(format!(
            "line {}: measure '{key}' was not recorded in run '{}'",
            binding.line, summary.run_id
        ));
    };
    match recorded {
        None => binding.default.clone().ok_or_else(|| {
            format!(
                "line {}: measure '{key}' is SQL NULL and has no `| default(\"...\")` fallback",
                binding.line
            )
        }),
        Some(val) => format_cell_value(&CellValue::Float(*val), binding.format, binding.line),
    }
}

fn resolve_run_field(
    binding: &ValueBinding,
    summary: &RunSummary,
) -> std::result::Result<String, String> {
    let ValueRef::RunField(field) = binding.reference else {
        unreachable!("resolve_run_field called on non-RunField");
    };
    match field {
        RunField::Id => format_cell_value(
            &CellValue::Text(summary.run_id.clone()),
            binding.format,
            binding.line,
        ),
        RunField::Outcome => format_cell_value(
            &CellValue::Text(summary.outcome.clone()),
            binding.format,
            binding.line,
        ),
        RunField::FinishedAt | RunField::FinishedDate => {
            let field_name = if matches!(field, RunField::FinishedAt) {
                "run.finished_at"
            } else {
                "run.finished_date"
            };
            let Some(ts) = summary.finished_at.as_deref() else {
                return binding.default.clone().ok_or_else(|| {
                    format!(
                        "line {}: `{field_name}` is unset and has no `| default(\"...\")` fallback",
                        binding.line
                    )
                });
            };
            let fmt = match field {
                RunField::FinishedAt => binding.format,
                RunField::FinishedDate => Some(binding.format.unwrap_or(ValueFormat::Date)),
                _ => unreachable!(),
            };
            format_cell_value(&CellValue::Text(ts.to_string()), fmt, binding.line)
        }
    }
}

fn evaluate_guard_status(check_name: &str, summary: &RunSummary) -> GuardStatus {
    match summary.checks.get(check_name) {
        Some(c) if c.success => GuardStatus::Passed,
        Some(c) => GuardStatus::Failed {
            name: c.name.clone(),
            risk: c.risk.clone(),
            rows_returned: c.rows_returned,
        },
        None => GuardStatus::NotRun {
            name: check_name.to_string(),
        },
    }
}

fn resolve_chart_embed(
    embed: &ChartEmbed,
    dir: &Path,
) -> std::result::Result<ResolvedChart, String> {
    let rel = Path::new(&embed.path);
    let full = validate_chart_path(dir, rel, embed.line, &embed.path)?;
    let content = fs::read_to_string(&full)
        .map_err(|e| format!("line {}: failed to read '{}': {e}", embed.line, embed.path))?;

    let is_chart = rel
        .components()
        .find(|c| !matches!(c, std::path::Component::CurDir))
        .is_some_and(|c| c == std::path::Component::Normal(CHARTS_DIR.as_ref()));
    let invalid_reason = if is_chart {
        not_a_chart(&content)
    } else {
        not_a_dashboard(&content)
    };
    if let Some(reason) = invalid_reason {
        return Err(format!("line {}: '{}': {reason}", embed.line, embed.path));
    }

    let caption = if !embed.alt.trim().is_empty() {
        embed.alt.trim().to_string()
    } else {
        chart_yaml_title(&content).unwrap_or_else(|| {
            rel.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| embed.path.clone())
        })
    };

    Ok(ResolvedChart {
        path: embed.path.clone(),
        caption,
    })
}

fn chart_yaml_title(content: &str) -> Option<String> {
    let val: serde_yaml::Value = serde_yaml::from_str(content).ok()?;
    let title = val.get("title")?.as_str()?;
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

// ------------------------------------------------------------ Table backend

enum BackendKind {
    Database,
    ParquetResults { results_dir: PathBuf },
}

#[derive(Clone)]
struct TableMeta {
    from_sql: String,
    columns: Vec<(String, String)>,
    row_count: usize,
}

struct DbTableEntry {
    schema: String,
    name: String,
    table_type: String,
}

struct TableBackend {
    conn: Connection,
    kind: BackendKind,
    db_tables: Option<Vec<DbTableEntry>>,
    cache: HashMap<String, std::result::Result<TableMeta, String>>,
}

impl TableBackend {
    fn open_database(db_path: &Path) -> Result<Self> {
        if !db_path.is_file() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "no database for this Protocol at {}: run the Protocol first",
                    db_path.display()
                ),
            )));
        }
        let config = Config::default()
            .access_mode(AccessMode::ReadOnly)
            .and_then(|c| c.with("autoinstall_known_extensions", "false"))
            .map_err(duck_to_err)?;
        let conn = crate::scratch_duckdb::open_with_flags(db_path, config).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("Could not set lock on file")
                || msg.contains("Conflicting lock is held")
            {
                Error::Io(std::io::Error::other(format!(
                    "the Protocol's database at {} is in use by another process",
                    db_path.display()
                )))
            } else {
                duck_to_err(e)
            }
        })?;
        Ok(Self {
            conn,
            kind: BackendKind::Database,
            db_tables: None,
            cache: HashMap::new(),
        })
    }

    fn open_parquet(results_dir: &Path) -> Result<Self> {
        if !results_dir.is_dir() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("results directory {} does not exist", results_dir.display()),
            )));
        }
        let config = Config::default()
            .with("autoinstall_known_extensions", "false")
            .map_err(duck_to_err)?;
        let conn = crate::scratch_duckdb::open_in_memory_with_flags(config).map_err(duck_to_err)?;
        Ok(Self {
            conn,
            kind: BackendKind::ParquetResults {
                results_dir: results_dir.to_path_buf(),
            },
            db_tables: None,
            cache: HashMap::new(),
        })
    }

    fn table_meta(&mut self, table: &str) -> std::result::Result<TableMeta, String> {
        let key = table.to_lowercase();
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        let loaded = self.load_table_meta(table);
        self.cache.insert(key, loaded.clone());
        loaded
    }

    fn load_table_meta(&mut self, table: &str) -> std::result::Result<TableMeta, String> {
        let from_sql = match &self.kind {
            BackendKind::Database => {
                if self.db_tables.is_none() {
                    let mut stmt = self
                        .conn
                        .prepare(
                            "SELECT table_schema, table_name, table_type FROM information_schema.tables \
                             WHERE table_schema NOT IN ('information_schema', 'pg_catalog') \
                             AND NOT starts_with(table_schema, '_arcform_')",
                        )
                        .map_err(|e| format!("database error listing tables: {e}"))?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok(DbTableEntry {
                                schema: r.get::<_, String>(0)?,
                                name: r.get::<_, String>(1)?,
                                table_type: r.get::<_, String>(2)?,
                            })
                        })
                        .map_err(|e| format!("database error reading tables: {e}"))?;
                    let mut list = Vec::new();
                    for row in rows {
                        list.push(row.map_err(|e| format!("database error: {e}"))?);
                    }
                    self.db_tables = Some(list);
                }
                let list = self.db_tables.as_ref().expect("populated above");
                let found = list
                    .iter()
                    .find(|e| e.schema == "main" && e.name == table && e.table_type == "BASE TABLE")
                    .or_else(|| {
                        list.iter().find(|e| {
                            e.schema == "main"
                                && e.name.eq_ignore_ascii_case(table)
                                && e.table_type == "BASE TABLE"
                        })
                    })
                    .or_else(|| list.iter().find(|e| e.schema == "main" && e.name == table))
                    .or_else(|| {
                        list.iter()
                            .find(|e| e.schema == "main" && e.name.eq_ignore_ascii_case(table))
                    })
                    .or_else(|| {
                        list.iter()
                            .find(|e| e.name == table && e.table_type == "BASE TABLE")
                    })
                    .or_else(|| {
                        list.iter().find(|e| {
                            e.name.eq_ignore_ascii_case(table) && e.table_type == "BASE TABLE"
                        })
                    })
                    .or_else(|| list.iter().find(|e| e.name == table))
                    .or_else(|| list.iter().find(|e| e.name.eq_ignore_ascii_case(table)))
                    .ok_or_else(|| format!("table '{table}' does not exist in the database"))?;
                if found.table_type != "BASE TABLE" {
                    return Err(format!(
                        "table '{table}' is a view, not a materialized table; materialize it as a table to bind it in a report"
                    ));
                }
                if found.schema == "main" {
                    quote_ident(&found.name)
                } else {
                    format!(
                        "{}.{}",
                        quote_ident(&found.schema),
                        quote_ident(&found.name)
                    )
                }
            }
            BackendKind::ParquetResults { results_dir } => {
                let pq_file = parquet_name(&table.to_lowercase());
                let pq_path = results_dir.join(&pq_file);
                match resolves_inside(results_dir, &pq_path) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(format!(
                            "table '{table}' Parquet path resolves outside {}",
                            results_dir.display()
                        ));
                    }
                    Err(e) => {
                        return Err(format!("table '{table}' path check failed: {e}"));
                    }
                }
                if !pq_path.is_file() {
                    return Err(format!(
                        "table '{table}' does not exist in results (expected {pq_file})"
                    ));
                }
                let escaped = pq_path.to_string_lossy().replace('\'', "''");
                format!("read_parquet('{escaped}')")
            }
        };

        let mut desc = self
            .conn
            .prepare(&format!("DESCRIBE SELECT * FROM {from_sql}"))
            .map_err(|e| format!("could not inspect table '{table}': {e}"))?;
        let col_rows = desc
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| format!("could not inspect columns of '{table}': {e}"))?;
        let mut columns = Vec::new();
        for row in col_rows {
            columns.push(row.map_err(|e| format!("could not read column of '{table}': {e}"))?);
        }

        let total: i64 = self
            .conn
            .query_row(&format!("SELECT count(*) FROM {from_sql}"), [], |r| {
                r.get(0)
            })
            .map_err(|e| format!("could not count rows of '{table}': {e}"))?;

        Ok(TableMeta {
            from_sql,
            columns,
            row_count: usize::try_from(total).unwrap_or(0),
        })
    }
}

fn duck_to_err(e: duckdb::Error) -> Error {
    Error::Io(std::io::Error::other(format!("database: {e}")))
}

/// Canonical filename for an exported table inside `.results/`.
fn parquet_name(table: &str) -> String {
    let mut name = String::with_capacity(table.len() + 8);
    for byte in table.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name.push_str(".parquet");
    name
}

fn find_column<'a>(
    meta: &'a TableMeta,
    table: &str,
    requested: &str,
    line: usize,
) -> std::result::Result<&'a (String, String), String> {
    meta.columns
        .iter()
        .find(|(name, _)| name == requested)
        .or_else(|| {
            meta.columns
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(requested))
        })
        .ok_or_else(|| format!("line {line}: table '{table}' has no column '{requested}'"))
}

fn resolve_table_value(
    binding: &ValueBinding,
    backend: &mut TableBackend,
) -> std::result::Result<String, String> {
    let line = binding.line;
    let table = binding_table_name(&binding.reference).expect("table ref");
    let meta = backend
        .table_meta(table)
        .map_err(|e| format!("line {line}: {e}"))?;

    let cell = match &binding.reference {
        ValueRef::TableIndex {
            table,
            index,
            column,
        } => {
            let (col_name, _) = find_column(&meta, table, column, line)?;
            let row_count = meta.row_count;
            let offset = if *index >= 0 {
                let idx = *index as usize;
                if idx >= row_count {
                    return Err(format!(
                        "line {line}: index {index} out of range for table '{table}' ({row_count} rows)"
                    ));
                }
                idx
            } else {
                let Some(pos) = i128::try_from(row_count)
                    .ok()
                    .and_then(|rc| rc.checked_add(*index as i128))
                    .filter(|&p| p >= 0)
                else {
                    return Err(format!(
                        "line {line}: index {index} out of range for table '{table}' ({row_count} rows)"
                    ));
                };
                pos as usize
            };
            let qcol = quote_ident(col_name);
            let sql = format!(
                "SELECT {qcol}, CAST({qcol} AS VARCHAR) FROM {} LIMIT 1 OFFSET {offset}",
                meta.from_sql
            );
            query_single_cell(&backend.conn, &sql, &[])
                .map_err(|e| format!("line {line}: reading '{table}.{column}': {e}"))?
        }
        ValueRef::TableSingle { table, column } => {
            let (col_name, _) = find_column(&meta, table, column, line)?;
            if meta.row_count != 1 {
                return Err(format!(
                    "line {line}: single-row lookup 'tables.{table}.{column}' requires exactly 1 row, found {} rows in '{table}'",
                    meta.row_count
                ));
            }
            let qcol = quote_ident(col_name);
            let sql = format!(
                "SELECT {qcol}, CAST({qcol} AS VARCHAR) FROM {} LIMIT 1",
                meta.from_sql
            );
            query_single_cell(&backend.conn, &sql, &[])
                .map_err(|e| format!("line {line}: reading '{table}.{column}': {e}"))?
        }
        ValueRef::TableLookup {
            table,
            key_column,
            key_value,
            column,
        } => {
            let (col_name, _) = find_column(&meta, table, column, line)?;
            let (key_name, key_type) = find_column(&meta, table, key_column, line)?;
            let pred_desc = format_lookup_predicate(key_column, key_value);
            let (where_clause, param) = build_lookup_where(key_name, key_type, key_value)
                .map_err(|e| format!("line {line}: lookup '{table}[{pred_desc}]': {e}"))?;

            let count_sql = format!(
                "SELECT count(*) FROM {} WHERE {where_clause}",
                meta.from_sql
            );
            let mut stmt = backend
                .conn
                .prepare(&count_sql)
                .map_err(|e| format!("line {line}: lookup '{table}[{pred_desc}]': {e}"))?;
            let matches: i64 = stmt
                .query_row([&param as &dyn ToSql], |r| r.get(0))
                .map_err(|e| format!("line {line}: lookup '{table}[{pred_desc}]': {e}"))?;
            if matches != 1 {
                return Err(format!(
                    "line {line}: lookup 'tables.{table}[{pred_desc}].{column}' matched {matches} rows (expected exactly 1)"
                ));
            }

            let qcol = quote_ident(col_name);
            let sql = format!(
                "SELECT {qcol}, CAST({qcol} AS VARCHAR) FROM {} WHERE {where_clause} LIMIT 1",
                meta.from_sql
            );
            query_single_cell(&backend.conn, &sql, &[&param as &dyn ToSql])
                .map_err(|e| format!("line {line}: reading '{table}.{column}': {e}"))?
        }
        ValueRef::Measure { .. } | ValueRef::RunField(_) => unreachable!(),
    };

    if matches!(cell, CellValue::Null) {
        let col = binding_column_name(&binding.reference).unwrap_or("");
        return binding.default.clone().ok_or_else(|| {
            format!(
                "line {line}: '{table}.{col}' resolved to SQL NULL and has no `| default(\"...\")` fallback"
            )
        });
    }

    format_cell_value(&cell, binding.format, line)
}

fn validate_table_directive(
    directive: &TableDirective,
    backend: &mut TableBackend,
) -> std::result::Result<Vec<(String, String)>, String> {
    let line = directive.line;
    let meta = backend
        .table_meta(&directive.table)
        .map_err(|e| format!("line {line}: {e}"))?;
    let selected = match &directive.cols {
        Some(cols) => {
            let mut out = Vec::with_capacity(cols.len());
            for c in cols {
                let found = find_column(&meta, &directive.table, c, line)?;
                out.push(found.clone());
            }
            out
        }
        None => meta.columns.clone(),
    };
    Ok(selected)
}

fn resolve_table_directive(
    directive: &TableDirective,
    backend: &mut TableBackend,
) -> std::result::Result<ResolvedTable, String> {
    let selected = validate_table_directive(directive, backend)?;
    let meta = backend
        .table_meta(&directive.table)
        .map_err(|e| format!("line {}: {e}", directive.line))?;

    let columns: Vec<String> = selected.iter().map(|(n, _)| n.clone()).collect();
    let numeric_columns: Vec<bool> = selected
        .iter()
        .map(|(_, ty)| is_numeric_duckdb_type(ty))
        .collect();

    let mut select_list = Vec::with_capacity(selected.len() * 2);
    for (col_name, _) in &selected {
        let q = quote_ident(col_name);
        select_list.push(q.clone());
        select_list.push(format!("CAST({q} AS VARCHAR)"));
    }

    let sql = format!(
        "SELECT {} FROM {} LIMIT {}",
        select_list.join(", "),
        meta.from_sql,
        directive.limit
    );
    let mut stmt = backend
        .conn
        .prepare(&sql)
        .map_err(|e| format!("line {}: table '{}': {e}", directive.line, directive.table))?;
    let width = selected.len();
    let mapped = stmt
        .query_map([], |r| {
            let mut row = Vec::with_capacity(width);
            for i in 0..width {
                let val: DuckValue = r.get(i * 2)?;
                let cast: Option<String> = r.get(i * 2 + 1)?;
                let cell = CellValue::from_duckdb(val, cast);
                row.push(format_table_cell(&cell));
            }
            Ok(row)
        })
        .map_err(|e| format!("line {}: table '{}': {e}", directive.line, directive.table))?;

    let mut rows = Vec::new();
    for row in mapped {
        rows.push(
            row.map_err(|e| format!("line {}: table '{}': {e}", directive.line, directive.table))?,
        );
    }

    Ok(ResolvedTable {
        name: directive.table.clone(),
        columns,
        numeric_columns,
        rows,
        total_rows: meta.row_count,
        truncated: meta.row_count > directive.limit,
    })
}

fn query_single_cell(
    conn: &Connection,
    sql: &str,
    params: &[&dyn ToSql],
) -> std::result::Result<CellValue, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    stmt.query_row(params, |r| {
        let val: DuckValue = r.get(0)?;
        let cast: Option<String> = r.get(1)?;
        Ok(CellValue::from_duckdb(val, cast))
    })
    .map_err(|e| e.to_string())
}

fn build_lookup_where(
    key_name: &str,
    key_type: &str,
    literal: &LookupLiteral,
) -> std::result::Result<(String, DuckValue), String> {
    let qkey = quote_ident(key_name);
    let upper = key_type.trim().to_ascii_uppercase();
    match literal {
        LookupLiteral::Str(s) => {
            if upper == "DATE" {
                Ok((
                    format!("{qkey} = TRY_CAST(? AS DATE)"),
                    DuckValue::Text(s.clone()),
                ))
            } else if upper == "TIMESTAMPTZ" || upper.starts_with("TIMESTAMP WITH TIME ZONE") {
                Ok((
                    format!("{qkey} = TRY_CAST(? AS TIMESTAMPTZ)"),
                    DuckValue::Text(s.clone()),
                ))
            } else if upper.starts_with("TIMESTAMP") {
                Ok((
                    format!("{qkey} = TRY_CAST(? AS TIMESTAMP)"),
                    DuckValue::Text(s.clone()),
                ))
            } else if upper == "BOOLEAN" || is_numeric_duckdb_type(key_type) {
                Err(format!(
                    "column '{key_name}' has type {key_type}, cannot compare to string literal"
                ))
            } else {
                Ok((format!("{qkey} = ?"), DuckValue::Text(s.clone())))
            }
        }
        LookupLiteral::Int(n) => {
            if is_numeric_duckdb_type(key_type) {
                Ok((format!("{qkey} = ?"), DuckValue::BigInt(*n)))
            } else {
                Err(format!(
                    "column '{key_name}' has type {key_type}, cannot compare to integer literal"
                ))
            }
        }
        LookupLiteral::Bool(b) => {
            if upper == "BOOLEAN" {
                Ok((format!("{qkey} = ?"), DuckValue::Boolean(*b)))
            } else {
                Err(format!(
                    "column '{key_name}' has type {key_type}, cannot compare to boolean literal"
                ))
            }
        }
    }
}

fn format_lookup_predicate(col: &str, lit: &LookupLiteral) -> String {
    match lit {
        LookupLiteral::Str(s) => format!("{col}=\"{s}\""),
        LookupLiteral::Int(n) => format!("{col}={n}"),
        LookupLiteral::Bool(b) => format!("{col}={b}"),
    }
}

fn binding_table_name(reference: &ValueRef) -> Option<&str> {
    match reference {
        ValueRef::TableIndex { table, .. }
        | ValueRef::TableSingle { table, .. }
        | ValueRef::TableLookup { table, .. } => Some(table.as_str()),
        ValueRef::Measure { .. } | ValueRef::RunField(_) => None,
    }
}

fn binding_column_name(reference: &ValueRef) -> Option<&str> {
    match reference {
        ValueRef::TableIndex { column, .. }
        | ValueRef::TableSingle { column, .. }
        | ValueRef::TableLookup { column, .. } => Some(column.as_str()),
        ValueRef::Measure { column, .. } => Some(column.as_str()),
        ValueRef::RunField(_) => None,
    }
}

fn bare_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn is_numeric_duckdb_type(kind: &str) -> bool {
    let upper = kind.trim().to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "TINYINT"
            | "SMALLINT"
            | "INTEGER"
            | "INT"
            | "BIGINT"
            | "HUGEINT"
            | "UTINYINT"
            | "USMALLINT"
            | "UINTEGER"
            | "UBIGINT"
            | "UHUGEINT"
            | "FLOAT"
            | "REAL"
            | "DOUBLE"
    ) || ((upper.starts_with("DECIMAL(") || upper.starts_with("NUMERIC(")) && upper.ends_with(')'))
}

// -------------------------------------------------- Values, dates & formats

enum CellValue {
    Null,
    Bool(bool),
    Int(i128),
    UInt(u128),
    Float(f64),
    Decimal {
        text: String,
        float_val: Option<f64>,
    },
    Date {
        year: i64,
        month: u32,
        day: u32,
    },
    Timestamp {
        year: i64,
        month: u32,
        day: u32,
        display: String,
    },
    Text(String),
}

impl CellValue {
    fn from_duckdb(val: DuckValue, cast_text: Option<String>) -> Self {
        match val {
            DuckValue::Null => Self::Null,
            DuckValue::Boolean(b) => Self::Bool(b),
            DuckValue::TinyInt(n) => Self::Int(i128::from(n)),
            DuckValue::SmallInt(n) => Self::Int(i128::from(n)),
            DuckValue::Int(n) => Self::Int(i128::from(n)),
            DuckValue::BigInt(n) => Self::Int(i128::from(n)),
            DuckValue::HugeInt(n) => Self::Int(n),
            DuckValue::UTinyInt(n) => Self::UInt(u128::from(n)),
            DuckValue::USmallInt(n) => Self::UInt(u128::from(n)),
            DuckValue::UInt(n) => Self::UInt(u128::from(n)),
            DuckValue::UBigInt(n) => Self::UInt(u128::from(n)),
            DuckValue::UHugeInt(n) => Self::UInt(n),
            DuckValue::Float(f) => Self::Float(f64::from(f)),
            DuckValue::Double(d) => Self::Float(d),
            DuckValue::Decimal(dec) => {
                let text = dec.to_string();
                let float_val = text.parse::<f64>().ok();
                Self::Decimal { text, float_val }
            }
            DuckValue::Date32(days) => {
                let (year, month, day) = days_to_civil(i64::from(days));
                Self::Date { year, month, day }
            }
            DuckValue::Timestamp(unit, raw) => {
                let secs = match unit {
                    TimeUnit::Second => raw,
                    TimeUnit::Millisecond => raw.div_euclid(1_000),
                    TimeUnit::Microsecond => raw.div_euclid(1_000_000),
                    TimeUnit::Nanosecond => raw.div_euclid(1_000_000_000),
                };
                let days = secs.div_euclid(86_400);
                let (year, month, day) = days_to_civil(days);
                let display = cast_text.unwrap_or_else(|| format_date_iso(year, month, day));
                Self::Timestamp {
                    year,
                    month,
                    day,
                    display,
                }
            }
            DuckValue::Text(s) => Self::Text(s),
            _ => Self::Text(cast_text.unwrap_or_default()),
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(n) => Some(*n as f64),
            Self::UInt(n) => Some(*n as f64),
            Self::Float(f) => Some(*f),
            Self::Decimal { float_val, .. } => *float_val,
            Self::Text(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }

    fn as_date_parts(&self) -> Option<(i64, u32, u32)> {
        match self {
            Self::Date { year, month, day }
            | Self::Timestamp {
                year, month, day, ..
            } => Some((*year, *month, *day)),
            Self::Text(s) => parse_date_parts(s),
            _ => None,
        }
    }
}

fn format_table_cell(cell: &CellValue) -> String {
    format_default_cell(cell).unwrap_or_default()
}

fn format_default_cell(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::Int(n) => Some(n.to_string()),
        CellValue::UInt(n) => Some(n.to_string()),
        CellValue::Float(f) => Some(format_default_float(*f)),
        CellValue::Decimal { text, float_val } => {
            if let Some((_, frac)) = text.split_once('.')
                && frac.len() > 4
                && let Some(f) = float_val
            {
                return Some(format_default_float(*f));
            }
            Some(trim_decimal_str(text))
        }
        CellValue::Date { year, month, day } => Some(format_date_iso(*year, *month, *day)),
        CellValue::Timestamp { display, .. } => Some(display.clone()),
        CellValue::Text(s) => Some(s.clone()),
    }
}

fn format_cell_value(
    cell: &CellValue,
    format: Option<ValueFormat>,
    line: usize,
) -> std::result::Result<String, String> {
    let Some(fmt) = format else {
        return Ok(format_default_cell(cell).unwrap_or_default());
    };
    match fmt {
        ValueFormat::Fixed {
            commas,
            plus,
            decimals,
        } => {
            let v = require_finite_f64(cell, line, "fixed numeric")?;
            Ok(format_fixed(v, commas, plus, decimals))
        }
        ValueFormat::Percent { plus, decimals } => {
            let v = require_finite_f64(cell, line, "percent")?;
            let mut out = format_fixed(v * 100.0, false, plus, decimals);
            out.push('%');
            Ok(out)
        }
        ValueFormat::PercentagePoints { plus, decimals } => {
            let v = require_finite_f64(cell, line, "percentage-points")?;
            let mut out = format_fixed(v, false, plus, decimals);
            out.push('%');
            Ok(out)
        }
        ValueFormat::Int => match cell {
            CellValue::Int(n) => Ok(format_signed_integer_commas(*n)),
            CellValue::UInt(n) => Ok(insert_commas(&n.to_string())),
            _ => {
                let v = require_finite_f64(cell, line, "int")?;
                Ok(format_fixed(v, true, false, 0))
            }
        },
        ValueFormat::Date => {
            let (year, month, day) = cell.as_date_parts().ok_or_else(|| {
                format!("line {line}: cannot apply `date` format to non-date value")
            })?;
            format_date_human(year, month, day)
                .ok_or_else(|| format!("line {line}: invalid date ({year:04}-{month:02}-{day:02})"))
        }
        ValueFormat::Iso => {
            let (year, month, day) = cell.as_date_parts().ok_or_else(|| {
                format!("line {line}: cannot apply `iso` format to non-date value")
            })?;
            Ok(format_date_iso(year, month, day))
        }
        ValueFormat::Year => {
            if let Some((year, _, _)) = cell.as_date_parts() {
                return Ok(format!("{year:04}"));
            }
            match cell {
                CellValue::Int(n) => Ok(format!("{n:04}")),
                CellValue::UInt(n) => Ok(format!("{n:04}")),
                CellValue::Float(f) if f.is_finite() && f.fract().abs() < 1e-9 => {
                    Ok(format!("{:04}", f.round() as i64))
                }
                CellValue::Decimal { text, float_val } => {
                    let trimmed = trim_decimal_str(text);
                    if let Ok(n) = trimmed.parse::<i64>() {
                        Ok(format!("{n:04}"))
                    } else if let Some(f) = float_val
                        && f.is_finite()
                        && f.fract().abs() < 1e-9
                    {
                        Ok(format!("{:04}", f.round() as i64))
                    } else {
                        Err(format!(
                            "line {line}: cannot apply `year` format to non-year value"
                        ))
                    }
                }
                CellValue::Text(s) if s.trim().parse::<i64>().is_ok() => {
                    let n = s.trim().parse::<i64>().expect("checked");
                    Ok(format!("{n:04}"))
                }
                _ => Err(format!(
                    "line {line}: cannot apply `year` format to non-date value"
                )),
            }
        }
    }
}

fn require_finite_f64(
    cell: &CellValue,
    line: usize,
    kind: &str,
) -> std::result::Result<f64, String> {
    let Some(v) = cell.as_f64() else {
        return Err(format!(
            "line {line}: cannot apply {kind} format to non-numeric value"
        ));
    };
    if !v.is_finite() {
        return Err(format!(
            "line {line}: cannot apply {kind} format to non-finite value ({v})"
        ));
    }
    Ok(v)
}

fn format_default_float(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    let s = format!("{v:.4}");
    trim_decimal_str(&s)
}

fn trim_decimal_str(raw: &str) -> String {
    let mut s = raw.to_string();
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" { "0".to_string() } else { s }
}

fn format_fixed(v: f64, commas: bool, plus: bool, decimals: u8) -> String {
    let rounded = format!("{:.*}", usize::from(decimals), v);
    let neg = rounded.starts_with('-');
    let unsigned = rounded.strip_prefix('-').unwrap_or(&rounded);
    let is_zero = unsigned.bytes().all(|b| b == b'0' || b == b'.');
    let body = if commas {
        if let Some((int_part, frac_part)) = unsigned.split_once('.') {
            format!("{}.{frac_part}", insert_commas(int_part))
        } else {
            insert_commas(unsigned)
        }
    } else {
        unsigned.to_string()
    };
    let sign = if neg && !is_zero {
        "-"
    } else if plus && !is_zero {
        "+"
    } else {
        ""
    };
    format!("{sign}{body}")
}

fn format_signed_integer_commas(n: i128) -> String {
    if n < 0 {
        format!("-{}", insert_commas(&n.unsigned_abs().to_string()))
    } else {
        insert_commas(&n.to_string())
    }
}

fn insert_commas(digits: &str) -> String {
    if digits.len() <= 3 {
        return digits.to_string();
    }
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    let len = digits.len();
    for (idx, ch) in digits.bytes().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(char::from(ch));
    }
    out
}

fn format_date_human(year: i64, month: u32, day: u32) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let month_name = MONTHS.get(month.checked_sub(1)? as usize)?;
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some(format!("{day} {month_name} {year:04}"))
}

fn format_date_iso(year: i64, month: u32, day: u32) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

fn parse_date_parts(s: &str) -> Option<(i64, u32, u32)> {
    let trimmed = s.trim();
    if !trimmed.is_ascii() || trimmed.len() < 10 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if bytes.len() > 10 && bytes[10] != b'T' && bytes[10] != b' ' {
        return None;
    }
    let year: i64 = trimmed[..4].parse().ok()?;
    let month: u32 = trimmed[5..7].parse().ok()?;
    let day: u32 = trimmed[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap =
                (year.rem_euclid(4) == 0 && year.rem_euclid(100) != 0) || year.rem_euclid(400) == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// Parse an RFC3339/ISO-8601 UTC/offset timestamp into `(epoch_secs, optional_nanos)`.
fn parse_rfc3339_utc(text: &str) -> Option<(i64, Option<u32>)> {
    let trimmed = text.trim();
    if !trimmed.is_ascii() || trimmed.len() < 20 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = trimmed[..4].parse().ok()?;
    let month: u32 = trimmed[5..7].parse().ok()?;
    let day: u32 = trimmed[8..10].parse().ok()?;
    let hh: i64 = trimmed[11..13].parse().ok()?;
    let mm: i64 = trimmed[14..16].parse().ok()?;
    let ss: i64 = trimmed[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || !(0..=23).contains(&hh)
        || !(0..=59).contains(&mm)
        || !(0..=60).contains(&ss)
    {
        return None;
    }

    let mut rest = &trimmed[19..];
    let nanos = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            return None;
        }
        let frac_str = &after_dot[..digits_len.min(9)];
        let mut padded = String::from(frac_str);
        while padded.len() < 9 {
            padded.push('0');
        }
        let n: u32 = padded.parse().ok()?;
        rest = &after_dot[digits_len..];
        Some(n)
    } else {
        None
    };

    let offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() == 6 {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let rbytes = rest.as_bytes();
        if rbytes[3] != b':' {
            return None;
        }
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[4..6].parse().ok()?;
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };

    let days = civil_to_days(year, month, day);
    let local_secs = days * 86_400 + hh * 3_600 + mm * 60 + ss;
    Some((local_secs - offset_secs, nanos))
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn civil_to_days(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (inverse of [`civil_to_days`]).
fn days_to_civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::{
        collect_host_prefixes, parse_date_parts, parse_rfc3339_utc, run_summary_from_contract,
    };
    use crate::contract::Contract;
    use crate::manifest::Manifest;
    use std::path::Path;

    #[test]
    fn date_and_timestamp_parsers_reject_non_ascii_without_panicking() {
        for bad in [
            "2026-10-16T00:00:\u{2014}Z",
            "2026-10-16T00:00:00+é:00",
            "2026-10-\u{2014}",
            "2026-10-16\u{00e9}",
            "20\u{2014}-10-16T00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_utc(bad), None, "input: {bad}");
            assert_eq!(parse_date_parts(bad), None, "input: {bad}");
        }
    }

    #[test]
    fn relative_dir_does_not_scrub_dots_or_step_names_but_still_scrubs_host_paths() {
        let prefixes = collect_host_prefixes(&[".".into(), "sales".into()]);
        assert!(
            !prefixes.iter().any(|p| p == "." || p == "sales"),
            "relative paths must never be added verbatim to prefixes: {prefixes:?}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let abs_proto = tmp.path().join("sales");
        std::fs::create_dir_all(&abs_proto).unwrap();
        let raw_csv = abs_proto.join("raw.csv");
        let bad_csv = abs_proto.join("bad.csv");
        let out_csv = abs_proto.join("out.csv");

        let manifest = Manifest::from_yaml_str(
            "\
name: sales_proto
db: data.duckdb
steps:
  - name: build_sales
    sql: models/sales.sql
  - name: warn_sales
    check: checks/sales.sql
    risk: sales rows failed
    severity: warn
",
        )
        .unwrap();

        let contract_json = serde_json::json!({
            "contract_version": "b5/1",
            "run": {
                "run_id": "2026-12-12T000000Z-test",
                "attempt_id": "2026-12-12T000000Z-test",
                "protocol": {
                    "name": "sales_proto",
                    "manifest_sha256": null,
                    "dir": abs_proto.display().to_string()
                },
                "engine": {
                    "arc": "0.3.0",
                    "duckdb": null,
                    "duckdb_cli": null,
                    "platform": null,
                    "extensions": null
                },
                "params": [],
                "started_at": null,
                "finished_at": null,
                "outcome": "success"
            },
            "assets": [
                {
                    "id": "table:sales",
                    "kind": "table",
                    "name": "sales",
                    "path": null,
                    "bytes": null,
                    "row_count": 3,
                    "content_hash": null,
                    "produced_by": "build_sales",
                    "consumed_by": []
                },
                {
                    "id": "file:out.csv",
                    "kind": "file",
                    "name": out_csv.display().to_string(),
                    "path": "out.csv",
                    "bytes": 10,
                    "row_count": null,
                    "content_hash": null,
                    "produced_by": "build_sales",
                    "consumed_by": []
                }
            ],
            "steps": [
                {
                    "name": "build_sales",
                    "kind": "sql",
                    "op_ref": null,
                    "resolved_with": null,
                    "sql": null,
                    "status": { "state": "success", "skip_reason": null },
                    "attempts": 1,
                    "duration_sec": 0.1,
                    "retry": null,
                    "timeout_sec": null,
                    "io": { "stdout_path": null, "stderr_path": null },
                    "ingress_meta": null,
                    "report": null,
                    "narrative": {
                        "label": null,
                        "stage": null,
                        "doc": format!("Build sales table. Read {}.", raw_csv.display())
                    }
                },
                {
                    "name": "warn_sales",
                    "kind": "check",
                    "op_ref": null,
                    "resolved_with": null,
                    "sql": null,
                    "status": { "state": "success", "skip_reason": null },
                    "attempts": 1,
                    "duration_sec": 0.1,
                    "retry": null,
                    "timeout_sec": null,
                    "io": { "stdout_path": null, "stderr_path": null },
                    "ingress_meta": null,
                    "report": null,
                    "narrative": { "label": null, "stage": null, "doc": null },
                    "check": {
                        "name": "warn_sales",
                        "risk": format!("sales rows failed. Inspect {}.", bad_csv.display()),
                        "severity": "warn",
                        "success": false,
                        "rows_returned": 1,
                        "sample": [],
                        "sample_columns": []
                    }
                }
            ]
        });
        let contract: Contract = serde_json::from_value(contract_json).unwrap();

        for rel_dir in [Path::new("."), Path::new("sales")] {
            let summary = run_summary_from_contract(&contract, &manifest, rel_dir);
            assert_eq!(
                summary.steps[0].description.as_deref(),
                Some("Build sales table. Read <redacted>/raw.csv."),
                "rel_dir={}",
                rel_dir.display()
            );
            assert_eq!(
                summary.checks["warn_sales"].risk,
                "sales rows failed. Inspect <redacted>/bad.csv.",
                "rel_dir={}",
                rel_dir.display()
            );
            assert_eq!(summary.assets[0].name, "sales");
            assert_eq!(summary.assets[1].name, "<redacted>/out.csv");
        }
    }
}
