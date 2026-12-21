//! Running a Protocol's own checks over the files its lake serves, for `arc lake check`.
//!
//! A Protocol checks what it publishes before it publishes it. Those steps run here a
//! second time, in a copy of the Protocol like a test's, with the served files placed where
//! the publishing step reads them. The steps that wrote those files are left out, as are the
//! publishing step and everything after it. What runs is every step downstream of a placed
//! file, and what those steps need, unless that rebuilds from a fetch: a step that needs one
//! is left out too, and named, so nobody reads its absence as a pass.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::asset::{AssetGraph, StepAssets};
use crate::asset_kind::{AssetKind, is_remote};
use crate::connection::{engine_is_runnable, resolved_step_connection};
use crate::contract::Contract;
use crate::engine::DuckDbEngine;
use crate::introspect::engine_is_duckdb;
use crate::manifest::{Manifest, Severity, Step, normalize_declared_path};

use super::plan::{
    Placement, Reach, RootOptions, TestPlan, declared_case, inspect_protocol, operator,
};
use super::run::run_kept;

/// How many of a failing check's rows a finding shows.
const SAMPLE_LINES: usize = 5;

/// A path the publishing Protocol reads or writes, and what stands there.
#[derive(Debug, Clone)]
pub(crate) struct Placed {
    /// The path as the Protocol names it, relative to its folder.
    pub path: String,
    /// The file to put there, or why there is none.
    pub file: std::result::Result<PathBuf, String>,
    /// The published table it is the data or the descriptor of. `None` for a file that only
    /// says what the lake holds, which makes no step downstream of the published tables.
    pub table: Option<String>,
    /// Whether it describes tables other than the ones this Protocol publishes.
    pub others: bool,
}

/// Something one of the Protocol's steps found.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Judged {
    pub step: String,
    pub detail: String,
    /// The step could not be run to an answer.
    pub crash: bool,
    /// The published tables it reads, through the steps before it.
    pub tables: BTreeSet<String>,
    /// The files it reads the same way, relative to the Protocol's folder: data, and the
    /// SQL of the check and of the steps it reads through.
    pub files: BTreeSet<String>,
    /// Whether it reads anything beyond its tables and its Protocol's folder.
    pub shared: bool,
}

/// What running a Protocol's checks over its served tables came to.
#[derive(Debug, Default)]
pub(crate) struct Served {
    pub found: Vec<Judged>,
    /// The steps that ran to an answer.
    pub ran: Vec<String>,
    /// The checks that did not run, by why.
    pub left_out: BTreeMap<String, Vec<String>>,
    /// A `warn` check's rows: it did not hold back the publish, so it is no finding.
    pub warned: Vec<String>,
}

/// Where a step stands when only the served files are given.
#[derive(Debug, Clone, Default)]
struct Standing {
    /// Why it cannot run; `None` when it can.
    blocked: Option<String>,
    /// The published tables it reads, through the steps before it.
    tables: BTreeSet<String>,
    files: BTreeSet<String>,
    shared: bool,
    /// The steps it reads from, by position.
    needs: BTreeSet<usize>,
}

/// One spelling for a path or table however it was written, as the graph lowercases it.
fn key(name: &str) -> String {
    normalize_declared_path(name).to_lowercase()
}

/// Whether a step only judges: a check, or an operator that writes nothing.
fn is_gate(step: &Step, assets: &StepAssets) -> bool {
    step.is_check() || (step.op.is_some() && assets.produces.is_empty())
}

/// Whether what a failed step printed is its own judgement of the data, not a fault in
/// running it. The two gate operators end a refusal with a line of their own; any other
/// failure cannot be told from a fault, and is taken as one.
fn is_verdict(step: &Step, error: &str) -> bool {
    match operator(step).map(|op| op.name()) {
        Some("frictionless_validate") => error.contains(" stated rejection(s); "),
        Some("finetype_validate") => error.contains(" column(s) drifted from "),
        _ => false,
    }
}

/// Each step before the first publishing one, by position, and where it stands.
fn standings(
    manifest: &Manifest,
    graph: &AssetGraph,
    dir: &Path,
    placed: &[Placed],
) -> Vec<Standing> {
    let given: BTreeMap<String, &Placed> = placed.iter().map(|p| (key(&p.path), p)).collect();
    let reach = Reach::new(manifest);
    let none = StepAssets::default();
    let before = manifest
        .steps
        .iter()
        .position(|s| operator(s).is_some_and(|op| op.publishes()))
        .unwrap_or(manifest.steps.len());
    let mut makers: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut out: Vec<Standing> = Vec::with_capacity(before);
    for (at, step) in manifest.steps[..before].iter().enumerate() {
        let assets = graph.steps.get(&step.name).unwrap_or(&none);
        let mut standing = Standing::default();
        let mut why: Vec<String> = Vec::new();
        if let Some(sql) = step.sql_file() {
            standing.files.insert(normalize_declared_path(sql));
        }
        if assets.produces.iter().any(|p| given.contains_key(&key(p))) {
            why.push(format!(
                "need what step '{}' makes beside the served files",
                step.name
            ));
        }
        if let Some(op) = operator(step).filter(|op| op.ingress()) {
            why.push(format!(
                "need step '{}', which fetches ({})",
                step.name,
                op.name()
            ));
        }
        if let Some(alias) = reach.read_by(step, assets) {
            why.push(format!(
                "need step '{}', which reads {}",
                step.name,
                reach.describe(&alias)
            ));
        }
        for read in &assets.reads {
            let name = key(read);
            if let Some(p) = given.get(&name) {
                standing.tables.extend(p.table.clone());
                standing.shared |= p.others;
                if let Err(reason) = &p.file {
                    why.push(reason.clone());
                }
                continue;
            }
            let from = makers_of(&makers, &name);
            if !from.is_empty() {
                for maker in &from {
                    let earlier = &out[*maker];
                    standing.needs.insert(*maker);
                    standing.tables.extend(earlier.tables.iter().cloned());
                    standing.files.extend(earlier.files.iter().cloned());
                    standing.shared |= earlier.shared;
                    why.extend(earlier.blocked.clone());
                }
                continue;
            }
            let written = declared_case(assets, read);
            if is_remote(&written) {
                why.push(format!("need {written}, which is a fetch"));
                continue;
            }
            if assets.declared_kind.get(read) == Some(&AssetKind::Table) {
                continue;
            }
            let path = normalize_declared_path(&written);
            // A copy starts with no `build/`, so nothing is there that no step makes.
            if Path::new(&path).starts_with("build") {
                why.push(format!(
                    "need {path}, which no step before the publish makes"
                ));
                continue;
            }
            standing.shared |= crate::record::leaves_the_folder(&path);
            standing.files.insert(path);
        }
        // A script reading none of the served files may be the fetch itself.
        let script = step.command.is_some() || operator(step).is_some_and(|op| op.name() == "uv");
        if script && standing.tables.is_empty() {
            why.push(format!(
                "need step '{}', a script that may fetch",
                step.name
            ));
        }
        if why.is_empty()
            && let Err(refusal) = inspect(manifest, graph, dir, &|s| s == step.name)
        {
            why.push(refusal);
        }
        standing.blocked = why.into_iter().next();
        for made in &assets.produces {
            makers.entry(key(made)).or_default().push(at);
        }
        out.push(standing);
    }
    out
}

/// The steps that make `name`: by that name, or, for a path, as a folder it is in or a file
/// in the folder it names. A pattern's folder is what comes before its first wildcard.
fn makers_of(makers: &BTreeMap<String, Vec<usize>>, name: &str) -> BTreeSet<usize> {
    let literal = |path: &str| -> PathBuf {
        Path::new(path)
            .components()
            .take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?', '[']))
            .collect()
    };
    let wanted = literal(name);
    let by_path = name.contains('/');
    makers
        .iter()
        .filter(|(made, _)| {
            let path = literal(made);
            *made == name
                || (by_path
                    && made.contains('/')
                    && (wanted.starts_with(&path) || path.starts_with(&wanted)))
        })
        .flat_map(|(_, steps)| steps.iter().copied())
        .collect()
}

/// Why `error` came of leaving steps out, when it says that a table or file one of them
/// makes is not there: the graph does not see every read, such as one inside a macro.
fn lacks_left_out(
    manifest: &Manifest,
    graph: &AssetGraph,
    standings: &[Standing],
    error: &str,
) -> Option<String> {
    let error = error.to_lowercase();
    // Only what the message says is missing, not DuckDB's echo of the SQL under it.
    let missing = error.lines().find(|line| {
        ["does not exist", "no files found", "no such file"]
            .iter()
            .any(|said| line.contains(said))
    })?;
    let words: BTreeSet<&str> = missing
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .collect();
    manifest.steps[..standings.len()]
        .iter()
        .zip(standings)
        .find_map(|(step, standing)| {
            let why = standing.blocked.as_ref()?;
            let made = &graph.steps.get(&step.name)?.produces;
            made.iter()
                .any(|m| words.contains(m.as_str()) || (m.contains('/') && missing.contains(m)))
                .then(|| why.clone())
        })
}

/// The plan that runs the steps `keep` names, with no placement; or why one of them would
/// reach the network or write outside the Protocol's folder, as a test would refuse it.
fn inspect(
    manifest: &Manifest,
    graph: &AssetGraph,
    dir: &Path,
    keep: &dyn Fn(&str) -> bool,
) -> std::result::Result<TestPlan, String> {
    let left: IndexMap<&str, BTreeSet<String>> = manifest
        .steps
        .iter()
        .filter(|s| !keep(&s.name))
        .map(|s| (s.name.as_str(), BTreeSet::new()))
        .collect();
    let mut removed_steps = Vec::new();
    let mut writes = Vec::new();
    let mut active: BTreeSet<PathBuf> = std::fs::canonicalize(dir).into_iter().collect();
    let removed_connections = inspect_protocol(
        manifest,
        graph,
        dir,
        Some(RootOptions {
            tabled: &BTreeSet::new(),
            fixtured: &left,
            removed_steps: &mut removed_steps,
        }),
        &mut writes,
        &mut active,
        0,
    )?;
    // Another database's `engine:` stays only where a kept step still runs on it.
    let engine_to_duckdb = engine_is_runnable(&manifest.engine)
        && !engine_is_duckdb(&manifest.engine)
        && !manifest
            .steps
            .iter()
            .any(|s| keep(&s.name) && resolved_step_connection(manifest, s).is_some());
    Ok(TestPlan {
        removed_steps,
        placements: Vec::new(),
        writes,
        removed_connections,
        engine_to_duckdb,
    })
}

/// Run the checks of the Protocol in `dir` that read what it publishes, with `placed` where
/// its publishing step reads it, and each of `params` it declares given to the run. `Err`
/// when the Protocol cannot be read or run at all.
///
/// A check that returns rows does not stop the others. A step that fails does stop a run, so
/// it is taken out with what depends on it, and the rest run again.
pub(crate) fn run_over_served(
    dir: &Path,
    placed: &[Placed],
    params: &IndexMap<String, String>,
) -> std::result::Result<Served, String> {
    let manifest = Manifest::load(dir).map_err(|e| e.to_string())?;
    let mut params = params.clone();
    params.retain(|name, _| manifest.params.contains_key(name));
    crate::connection::refuse_unrunnable_engine(&manifest, false).map_err(|e| e.to_string())?;
    let graph = AssetGraph::build(&manifest, dir);
    if !graph.passthrough_refusals.is_empty() {
        return Err(graph.passthrough_refusals.join("\n"));
    }
    let none = StepAssets::default();
    let standings = standings(&manifest, &graph, dir, placed);
    let mut served = Served::default();

    let mut kept: BTreeSet<usize> = BTreeSet::new();
    let mut queue: Vec<usize> = Vec::new();
    for (at, standing) in standings.iter().enumerate() {
        let step = &manifest.steps[at];
        if standing.blocked.is_none() && !standing.tables.is_empty() {
            queue.push(at);
        } else if is_gate(step, graph.steps.get(&step.name).unwrap_or(&none)) {
            let why = standing
                .blocked
                .clone()
                .unwrap_or_else(|| "read none of the published files".into());
            let steps = served.left_out.entry(why).or_default();
            steps.push(step.name.clone());
        }
    }
    while let Some(at) = queue.pop() {
        if kept.insert(at) {
            queue.extend(&standings[at].needs);
        }
    }

    // A needed step reading no published table makes nothing worth running by itself.
    while kept.iter().any(|at| !standings[*at].tables.is_empty()) {
        let names: BTreeSet<&str> = kept
            .iter()
            .map(|at| manifest.steps[*at].name.as_str())
            .collect();
        let mut plan = inspect(&manifest, &graph, dir, &|name| names.contains(name))?;
        plan.placements = placements(placed);
        let run = run_kept(dir, &plan, &params, &DuckDbEngine)?;
        let judged = |at: usize, detail: String, crash: bool| Judged {
            step: manifest.steps[at].name.clone(),
            detail,
            crash,
            tables: standings[at].tables.clone(),
            files: standings[at].files.clone(),
            shared: standings[at].shared,
        };
        let Some(message) = run.failure else {
            let log = run
                .log
                .ok_or("the run of its checks left no run log".to_string())?;
            for at in &kept {
                let step = &manifest.steps[*at];
                served.ran.push(step.name.clone());
                if !step.is_check() {
                    continue;
                }
                match rows_found(&log, step)? {
                    None => {}
                    Some(detail) if step.severity_or_default() == Severity::Error => {
                        served.found.push(judged(*at, detail, false));
                    }
                    Some(detail) => served.warned.push(format!("{}: {detail}", step.name)),
                }
            }
            break;
        };
        let failed = run.log.as_ref().and_then(|log| {
            let entry = log.steps.iter().find(|s| s.status.state == "failed")?;
            let at = kept
                .iter()
                .copied()
                .find(|at| manifest.steps[*at].name == entry.name)?;
            Some((at, entry))
        });
        let Some((at, entry)) = failed else {
            return Err(message);
        };
        let error = entry.status.error.clone().unwrap_or(message);
        let lacks = lacks_left_out(&manifest, &graph, &standings, &error);
        let crash = !is_verdict(&manifest.steps[at], &error);
        // A needed step reading no published table is still what kept those checks from
        // running, so it is filed under the tables they read.
        let mut out = judged(at, error, crash);
        let gone = dependants(&standings, &kept, at);
        for other in &gone {
            out.tables.extend(standings[*other].tables.iter().cloned());
            let step = &manifest.steps[*other];
            let reported = *other == at && lacks.is_none();
            if !reported && is_gate(step, graph.steps.get(&step.name).unwrap_or(&none)) {
                let why = lacks
                    .clone()
                    .unwrap_or_else(|| format!("need step '{}', which failed", out.step));
                let steps = served.left_out.entry(why).or_default();
                steps.push(step.name.clone());
            }
        }
        if lacks.is_none() {
            if !crash {
                served.ran.push(out.step.clone());
            }
            served.found.push(out);
        }
        kept.retain(|k| !gone.contains(k));
    }
    Ok(served)
}

/// `at` and every kept step that reads from it, directly or through others.
fn dependants(standings: &[Standing], kept: &BTreeSet<usize>, at: usize) -> BTreeSet<usize> {
    let mut gone = BTreeSet::from([at]);
    // A step reads only from steps before it, so one pass in order finds them all.
    for step in kept {
        if standings[*step].needs.iter().any(|n| gone.contains(n)) {
            gone.insert(*step);
        }
    }
    gone
}

fn placements(placed: &[Placed]) -> Vec<Placement> {
    placed
        .iter()
        .filter_map(|p| {
            let file = p.file.as_ref().ok()?;
            Some(Placement {
                key: p.path.clone(),
                fixture: file.to_string_lossy().into_owned(),
                dest: p.path.clone(),
                statements: None,
                step_name: String::new(),
                table_target: None,
                table_schema: Vec::new(),
            })
        })
        .collect()
}

/// What the check `step` found, or `None` when it returned no rows. A check the log does
/// not hold is an error, never a pass.
fn rows_found(log: &Contract, step: &Step) -> std::result::Result<Option<String>, String> {
    let check = log
        .steps
        .iter()
        .find(|s| s.name == step.name)
        .and_then(|s| s.check.as_ref())
        .ok_or_else(|| format!("the run log holds no answer from check '{}'", step.name))?;
    if check.success {
        return Ok(None);
    }
    let noun = if check.rows_returned == 1 {
        "row"
    } else {
        "rows"
    };
    let mut lines = vec![
        check.risk.clone(),
        format!(
            "{} {noun}: {}",
            check.rows_returned,
            check.sample_columns.join(" | ")
        ),
    ];
    lines.extend(check.sample.iter().take(SAMPLE_LINES).map(|row| {
        let cells: Vec<&str> = row.iter().map(|c| c.as_deref().unwrap_or("null")).collect();
        format!("  {}", cells.join(" | "))
    }));
    Ok(Some(lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_made_by_the_step_that_makes_its_folder_or_files_in_it() {
        let makers = BTreeMap::from([
            ("build/raw".to_string(), vec![0]),
            ("build/parts/a.csv".to_string(), vec![1, 2]),
            ("orders".to_string(), vec![3]),
        ]);
        let of = |name: &str| makers_of(&makers, name).into_iter().collect::<Vec<_>>();
        assert_eq!(of("build/raw/*_national.txt"), [0]);
        assert_eq!(of("build/parts/*.csv"), [1, 2]);
        assert_eq!(of("build/parts/a.csv"), [1, 2]);
        assert_eq!(of("orders"), [3]);
        assert!(of("build/rawer/x.csv").is_empty());
        assert!(of("order").is_empty());
    }

    #[test]
    fn only_a_gate_operators_own_refusal_is_a_verdict() {
        let step =
            |op: &str| -> Step { serde_yaml::from_str(&format!("name: s\nop: {op}@1")).unwrap() };
        let refused = "frictionless 5.19.0: naics refused; 0 stated rejection(s); 1 fault(s)";
        let drifted = "finetype_validate: 1 column(s) drifted from s.json (2 rejecting row(s))";
        assert!(is_verdict(&step("frictionless_validate"), refused));
        assert!(is_verdict(&step("finetype_validate"), drifted));
        assert!(!is_verdict(
            &step("frictionless_validate"),
            "uv: no network"
        ));
        assert!(!is_verdict(&step("finetype_validate"), "no extension"));
        assert!(!is_verdict(&step("uv"), refused));
    }
}
