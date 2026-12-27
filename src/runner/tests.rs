//! Unit tests for running a Protocol, one module per concern, with the helpers more than one
//! of them uses.

use super::run_log::*;
use super::staleness::*;
use super::*;
use crate::asset::StepAssets;
use crate::engine::mock::{MockCall, MockEngine};
use crate::state;
use crate::state::mock::MockStateBackend;
use std::fs;

mod captures;
mod child_runs;
mod connections;
mod directory_assets;
mod engine_version;
mod glob_patterns;
mod hooks;
mod loaded_extensions;
mod outputs;
mod parameters;
mod preconditions;
mod preflight;
mod retries;
mod run_log;
mod run_secrets;
mod staleness;
mod step_kinds;
mod steps;
mod upstream;

fn setup_project(dir: &Path, yaml: &str, files: &[(&str, &str)]) {
    fs::write(dir.join("arcform.yaml"), yaml).unwrap();
    for (path, content) in files {
        let full = dir.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }
}

const ONE_SQL_STEP: &str = "name: t\nsteps:\n  - name: s\n    sql: s.sql\n";

/// The newest run record under `dir`'s runs folder, as JSON.
fn latest_record(dir: &Path) -> serde_json::Value {
    let mut records: Vec<PathBuf> = std::fs::read_dir(contract::runs_dir(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    records.sort();
    let path = records.last().expect("a run record");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

// ---- What the record says of the DuckDB the steps ran on ----

/// The contract the one run in `dir` wrote.
fn only_contract(dir: &Path) -> crate::contract::Contract {
    let runs = dir.join("build/.arcform/runs");
    let json = fs::read_dir(&runs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .expect("the run wrote its contract");
    serde_json::from_str(&fs::read_to_string(json).unwrap()).unwrap()
}
