//! What an application that opens a Protocol written by someone else needs to read from
//! it, with arc's own rules: where its database and run logs live, which tables its newest
//! run made and what they held, which run a legacy report names, and the versions its
//! version history records.
//!
//! Each function reads the filesystem and writes nothing.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::contract::load_contract;
use crate::error::{Error, Result};
use crate::history::{VersionLine, parse_version_line};
use crate::manifest::{MANIFEST_FILENAME, Manifest};
use crate::report::{REPORT_FILENAME, RUN_LINE_PREFIX};
use crate::report_parse::report_path;

/// Where the Protocol in `dir` keeps the working database a run on no target uses: the
/// `db:` its manifest names, else a file in arc's data folder. The file may not exist yet.
/// [`protocol_db_path_for_target`] gives a target's.
pub fn protocol_db_path(dir: &Path) -> Result<PathBuf> {
    protocol_db_path_for_target(dir, None)
}

/// Where the Protocol in `dir` keeps the working database a run on `target` uses, as
/// `arc run --target` names one from the manifest's `targets:`: the target's `db:`, else
/// the top-level `db:`, else a file in arc's data folder named for the target. `None` is
/// a run on no target, as [`protocol_db_path`] gives. A target the manifest does not
/// declare is refused. The file may not exist yet.
pub fn protocol_db_path_for_target(dir: &Path, target: Option<&str>) -> Result<PathBuf> {
    Manifest::load_on_target(dir, target)?.db_path(dir)
}

/// Where `arc run` writes a run's contract (`<run_id>.json`) and live status stream
/// (`<run_id>.jsonl`) for the Protocol in `dir`: `<dir>/build/.arcform/runs`. The
/// directory may not exist yet.
pub fn runs_dir(dir: &Path) -> PathBuf {
    crate::contract::runs_dir(dir)
}

/// The tables a run made, each with the content hash its contract records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTables {
    /// The run the tables are of.
    pub run_id: String,
    /// Each table the run made, with its content hash, `None` when the run could not measure it.
    pub tables: BTreeMap<String, Option<String>>,
}

/// The tables of the run `run_id` names, or of the newest run when it is `None`, from
/// the run's contract. Sources the run only read are not included. A run with no contract, and a Protocol that has not run, are
/// refused.
pub fn run_tables(dir: &Path, run_id: Option<&str>) -> Result<RunTables> {
    let contract = load_contract(dir, run_id, None)?;
    let tables = contract
        .assets
        .into_iter()
        .filter(|asset| asset.kind == "table")
        .map(|asset| (asset.name, asset.content_hash))
        .collect();
    Ok(RunTables {
        run_id: contract.run.run_id,
        tables,
    })
}

/// The run id a legacy snapshot report in `dir` (`report.md`, or the path in
/// `arcform.yaml`'s `report:` field) names in its `## Run` section (`- Run: \`<id>\``),
/// or `None` when there is no report, the configured report file does not exist, or the
/// report names no run.
///
/// Bound reports written by `arc report write` carry no static `## Run` section because
/// they resolve live against the latest run via [`resolve_report`](crate::spec::resolve_report),
/// so this function returns `Ok(None)` for them.
pub fn report_run(dir: &Path) -> Result<Option<String>> {
    let path = if dir.join(MANIFEST_FILENAME).is_file() {
        match report_path(dir) {
            Ok(Some(rel)) => dir.join(rel),
            Ok(None) => return Ok(None),
            Err(Error::FileRead { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
    } else {
        dir.join(REPORT_FILENAME)
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::FileRead { path, source: e }),
    };
    // The Run section is arc's and comes last, so the last such line is its own even
    // when the prose quotes one.
    Ok(text.lines().rev().find_map(|line| {
        let id = line.strip_prefix(RUN_LINE_PREFIX)?.strip_prefix('`')?;
        Some(id.strip_suffix('`')?.to_string())
    }))
}

/// The lines of the log the Protocol in `dir` keeps, in file order. A line that is not
/// one of the log's is skipped, and a Protocol with no log has none.
pub fn read_versions(dir: &Path) -> Result<Vec<VersionLine>> {
    let text = match crate::history::read_versions_text(dir) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(Vec::new()),
        Err((path, source)) => return Err(Error::FileRead { path, source }),
    };
    Ok(text.lines().filter_map(parse_version_line).collect())
}
