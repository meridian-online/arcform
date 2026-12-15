//! The report `arc report write` and the `report_write` tool put beside a Protocol.
//!
//! The agent supplies the prose: the answer, its caveats, what to do next. Arc
//! appends what it knows from the newest run contract (or the one a run id
//! names): how the answer was derived, the charts and the run. Row counts and
//! content hashes are the contract's own, so the database is never read for them.
//! The chart check reads the Protocol's current database, read-only, when one
//! exists, and otherwise the tables its steps make; the Charts section says which.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::chart_check::{CheckedCharts, check_charts_for_target};
use crate::contract::{Contract, load_contract};
use crate::error::Result;
use crate::history::LocalHistory;
use crate::manifest::{MANIFEST_FILENAME, Manifest};
use crate::protocol_files::replace_file_with_history;

/// The report's place in the Protocol's folder.
pub(crate) const REPORT_FILENAME: &str = "report.md";

/// What the report's Run section's first line starts with, before the run id in
/// backticks.
pub(crate) const RUN_LINE_PREFIX: &str = "- Run: ";

/// Write `report.md` in the Protocol folder `dir`: `prose`, then the three
/// sections arc generates from the run contract, and record the file in its
/// history. The newest run's contract is used unless `run_id` names one; with `target`,
/// the newest run on that target, and a `run_id` of another target's run is refused. The
/// charts are checked against the database of the target the reported run was on.
///
/// Refused, with nothing written: a folder with no `arcform.yaml`, empty prose,
/// a Protocol that has not run, and a run id with no contract. Returns the
/// report's path relative to `dir`.
pub(crate) fn write_report(
    dir: &Path,
    prose: &str,
    run_id: Option<&str>,
    target: Option<&str>,
    history: &LocalHistory,
) -> Result<PathBuf> {
    let refuse = crate::record::refused;
    if !dir.join(MANIFEST_FILENAME).is_file() {
        return Err(refuse(format!(
            "{} holds no {MANIFEST_FILENAME}; make the Protocol first",
            dir.display()
        )));
    }
    if prose.trim().is_empty() {
        return Err(refuse(
            "the report has no prose; write the answer, its caveats and the next steps".to_string(),
        ));
    }
    let contract = load_contract(dir, run_id, target)?;
    let (descriptions, manifest_note) = match Manifest::load(dir) {
        Ok(m) => (
            m.steps
                .into_iter()
                .filter_map(|s| s.description.map(|d| (s.name, d)))
                .collect::<std::collections::BTreeMap<_, _>>(),
            None,
        ),
        Err(e) => (Default::default(), Some(e.to_string())),
    };
    // The charts are held to the database of the target the reported run was on.
    let checked =
        check_charts_for_target(dir, contract.run.target.as_deref()).map_err(|e| e.to_string());

    let mut text = String::from(prose.trim_end());
    text.push_str("\n\n");
    derivation(
        &mut text,
        &contract,
        &descriptions,
        manifest_note.as_deref(),
    );
    charts(&mut text, dir, &checked);
    run_section(&mut text, &contract);

    let path = dir.join(REPORT_FILENAME);
    if !crate::protocol_files::resolves_inside_for_replace(dir, &path)? {
        return Err(refuse(format!(
            "{REPORT_FILENAME} is outside the Protocol folder {}",
            dir.display()
        )));
    }
    replace_file_with_history(&path, &text, history)?;
    Ok(PathBuf::from(REPORT_FILENAME))
}

/// `text` on one line, so it cannot break a list item.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn rows(n: i64) -> String {
    format!("{n} row{}", if n == 1 { "" } else { "s" })
}

fn derivation(
    text: &mut String,
    contract: &Contract,
    descriptions: &std::collections::BTreeMap<String, String>,
    manifest_note: Option<&str>,
) {
    text.push_str("## How this was derived\n\n");
    if let Some(note) = manifest_note {
        let _ = writeln!(
            text,
            "Step descriptions from the Protocol were not read: {}\n",
            one_line(note)
        );
    }
    if contract.steps.is_empty() {
        text.push_str("The run had no steps.\n\n");
    }
    for (i, step) in contract.steps.iter().enumerate() {
        let described = step
            .narrative
            .doc
            .as_ref()
            .or(step.narrative.label.as_ref())
            .or(descriptions.get(&step.name));
        let _ = write!(text, "{}. `{}`", i + 1, step.name);
        if let Some(description) = described {
            let _ = write!(text, ": {}", one_line(description));
        }
        let _ = write!(text, " ({})", step.status.state);
        let made: Vec<String> = contract
            .assets
            .iter()
            .filter(|a| a.produced_by.as_deref() == Some(step.name.as_str()))
            .map(|a| match (&a.path, a.row_count) {
                (Some(path), Some(n)) => format!("`{path}` ({})", rows(n)),
                (Some(path), None) => format!("`{path}`"),
                (None, Some(n)) => format!("`{}` ({})", a.name, rows(n)),
                (None, None) => format!("`{}`", a.name),
            })
            .collect();
        if !made.is_empty() {
            let _ = write!(text, ", made {}", made.join(", "));
        }
        text.push('\n');
    }
    text.push('\n');
}

fn charts(text: &mut String, dir: &Path, checked: &std::result::Result<CheckedCharts, String>) {
    text.push_str("## Charts\n\n");
    let (from_database, files) = match checked {
        Ok((from_database, files)) => (*from_database, files),
        Err(reason) => {
            let _ = writeln!(text, "Charts not checked: {}\n", one_line(reason));
            return;
        }
    };
    if files.is_empty() {
        text.push_str("The Protocol has no charts or dashboards.\n\n");
        return;
    }
    text.push_str(if from_database {
        "Findings are checked against the Protocol's current database, not the run's.\n\n"
    } else {
        "Findings are checked against the tables the Protocol's steps make; it has no database yet.\n\n"
    });
    for (path, findings) in files {
        let title = fs::read_to_string(dir.join(path))
            .ok()
            .and_then(|s| serde_yaml::from_str::<serde_yaml::Value>(&s).ok())
            .and_then(|v| v.get("title").and_then(|t| t.as_str()).map(one_line));
        let _ = write!(text, "- `{}`", path.display());
        if let Some(title) = title {
            let _ = write!(text, ": {title}");
        }
        text.push('\n');
        for finding in findings {
            let _ = writeln!(text, "  - Check: {}", one_line(&finding.to_string()));
        }
    }
    text.push('\n');
}

fn run_section(text: &mut String, contract: &Contract) {
    let run = &contract.run;
    text.push_str("## Run\n\n");
    let _ = writeln!(text, "{RUN_LINE_PREFIX}`{}`", run.run_id);
    let _ = writeln!(
        text,
        "- Finished: {}",
        run.finished_at.as_deref().unwrap_or("not recorded")
    );
    let _ = writeln!(text, "- Outcome: {}", run.outcome);
    if !contract.assets.is_empty() {
        text.push_str("- Assets, by content hash:\n");
        for asset in &contract.assets {
            let _ = writeln!(
                text,
                "  - `{}`: {}",
                asset.id,
                asset.content_hash.as_deref().unwrap_or("not measured")
            );
        }
    }
}
