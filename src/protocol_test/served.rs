//! Running a Protocol's own checks over the files its lake serves, for `arc lake check`.
//!
//! A Protocol checks what it publishes before it publishes it. Those steps run here a
//! second time, in a copy of the Protocol like a test's, with the served files placed where
//! the publishing step reads them. The steps that wrote those files are left out, as are every
//! publishing step and everything after the last one. What runs is every step downstream of a placed
//! file, and what those steps need, unless that rebuilds from a fetch: a step that needs one
//! is left out too, and named, so nobody reads its absence as a pass.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::asset::{AssetGraph, BuiltAssetGraph, StepAssets};
use crate::asset_kind::{AssetKind, is_remote};
use crate::check::{is_reserved_table, names_a_measure};
use crate::connection::{engine_is_runnable, resolved_step_connection};
use crate::contract::Contract;
use crate::engine::DuckDbEngine;
use crate::introspect::{StepSql, engine_is_duckdb};
use crate::manifest::{Manifest, Severity, Step, normalize_declared_path};
use crate::operator::RunProtocolConfig;
use crate::operator::pinned_script::runs_a_carried_script;
use crate::runner::component_matches;
use crate::subflow::{MAX_SUBFLOW_DEPTH, ProtocolRef, parse_protocol_ref};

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
    /// says what the lake holds, or is another table's data, which makes no step downstream
    /// of the published tables.
    pub table: Option<String>,
    /// Whether it describes tables other than the ones this Protocol publishes (such as a
    /// `lake_descriptor` bundle), marking steps reading it as `shared`.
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
    /// SQL, carried script or child Protocol of the check and of the steps it reads through. A
    /// script a `command:` runs is one only when the step's `depends_on:` names it.
    pub files: BTreeSet<String>,
    /// The lines of the manifest that define those steps, 1-based and inclusive. `None`
    /// when one cannot be told from its neighbours, so the manifest counts whole.
    pub lines: Option<Vec<(usize, usize)>>,
    /// Whether it reads anything shared beyond served tables of the lake and its Protocol's
    /// folder.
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
    /// Replaced steps (such as a placed fetch of another table's copy) whose manifest lines
    /// still date findings without running or blocking downstream steps.
    dated_by: BTreeSet<usize>,
    /// The statements making what the graph does not follow, which any later step may use.
    unseen: String,
}

/// One spelling for a path or table however it was written, as the graph lowercases it.
fn key(name: &str) -> String {
    normalize_declared_path(name).to_lowercase()
}

/// Whether a step only judges: a check, or an operator that writes nothing.
fn is_gate(step: &Step, assets: &StepAssets) -> bool {
    step.is_check()
        || (operator(step).is_some_and(|op| !op.publishes()) && assets.produces.is_empty())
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

/// The folder of the child Protocol a `run_protocol` step runs, relative to its own.
fn child_folder(step: &Step) -> Option<String> {
    operator(step).filter(|op| op.name() == "run_protocol")?;
    let config = RunProtocolConfig::parse_and_validate(step.with.as_ref()?).ok()?;
    match parse_protocol_ref(&config.protocol).ok()? {
        ProtocolRef::Local(folder) => Some(folder),
        ProtocolRef::Registry { .. } => None,
    }
}

/// Whether a step runs a script, whose own fetches arc cannot see: a `command:` step, one
/// running a script the Protocol carries, or one running a child Protocol that holds such a
/// step or hook. A child that cannot be read is refused by `inspect`.
fn runs_a_script(step: &Step, dir: &Path, depth: usize) -> bool {
    if step.command.is_some() || operator(step).is_some_and(|op| runs_a_carried_script(op.name())) {
        return true;
    }
    let Some(folder) = child_folder(step) else {
        return false;
    };
    let folder = dir.join(folder);
    let Ok(child) = Manifest::load(&folder) else {
        return false;
    };
    let hooks = &child.hooks;
    depth >= MAX_SUBFLOW_DEPTH
        || child
            .leaves()
            .into_iter()
            .chain(&hooks.on_init)
            .chain(&hooks.on_success)
            .chain(&hooks.on_failure)
            .chain(&hooks.on_exit)
            .any(|step| runs_a_script(step, &folder, depth + 1))
}

/// The statements of a SQL step, lowercased, that make what the graph does not follow, such
/// as a macro, a type or a schema: nothing says which later steps use it. An index is
/// followed to its table, and arc's own scratch table is gone when its step ends.
fn makes_the_unseen(step: &Step, sql: Option<&StepSql>, dir: &Path) -> String {
    let text = step.sql.as_ref().map(|file| dir.join(file));
    let text = text.and_then(|file| std::fs::read_to_string(file).ok());
    let (Some(sql), Some(text)) = (sql, text) else {
        return String::new();
    };
    let made = sql.statements.iter().zip(&sql.byte_ranges);
    let made = made.filter_map(|(assets, range)| {
        // A statement that cannot be placed has no text, so it makes nothing.
        let (start, end) = range.unwrap_or_default();
        let statement = text.get(start..end).unwrap_or_default().to_lowercase();
        let followed = [&assets.outputs, &assets.destroys, &assets.tracks_creates];
        let scratch = statement.split_once(" table ").is_some_and(|(_, name)| {
            name.trim_start_matches('"')
                .starts_with(crate::introspect::SCRATCH_PREFIX)
        });
        let unseen =
            statement.starts_with("create") && !scratch && followed.iter().all(|a| a.is_empty());
        unseen.then_some(statement)
    });
    made.collect::<Vec<_>>().join("\n")
}

/// Give `standing` what the step `maker` before it reads, and what keeps that from running.
fn inherit(standing: &mut Standing, why: &mut Vec<String>, before: &[Standing], maker: usize) {
    let earlier = &before[maker];
    standing.needs.insert(maker);
    standing.dated_by.extend(earlier.dated_by.iter().copied());
    standing.tables.extend(earlier.tables.iter().cloned());
    standing.files.extend(earlier.files.iter().cloned());
    standing.shared |= earlier.shared;
    why.extend(earlier.blocked.clone());
}

/// Each step before the last publishing one, by position, and where it stands.
fn standings(
    manifest: &Manifest,
    graph: &AssetGraph,
    sql: &BTreeMap<String, StepSql>,
    condition_sqls: &BTreeMap<String, StepSql>,
    dir: &Path,
    placed: &[Placed],
) -> Vec<Standing> {
    let given: BTreeMap<String, &Placed> = placed.iter().map(|p| (key(&p.path), p)).collect();
    let reach = Reach::new(manifest);
    let none = StepAssets::default();
    // Each step that runs something, the steps inside a block among them.
    let steps = manifest.leaves();
    let before = steps
        .iter()
        .rposition(|s| operator(s).is_some_and(|op| op.publishes()))
        .unwrap_or(steps.len());
    let has_checks = manifest
        .leaves()
        .into_iter()
        .any(|s| s.is_check() || s.is_measure());
    let mut makers: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut out: Vec<Standing> = Vec::with_capacity(before);
    for (at, step) in steps[..before].iter().copied().enumerate() {
        let assets = graph.steps.get(&step.name).unwrap_or(&none);
        let mut standing = Standing {
            unseen: makes_the_unseen(step, sql.get(&step.name), dir),
            ..Standing::default()
        };
        let mut why: Vec<String> = Vec::new();
        if let Some(sql) = step.sql_file() {
            standing.files.insert(normalize_declared_path(sql));
        }
        if let Some(folder) = child_folder(step) {
            standing.files.insert(normalize_declared_path(&folder));
        }
        if operator(step).is_some_and(|op| runs_a_carried_script(op.name()))
            && let Some(script) = step.with.as_ref().and_then(|w| w.get("script")?.as_str())
        {
            standing.files.insert(normalize_declared_path(script));
        }
        if operator(step).is_some_and(|op| op.publishes()) {
            why.push(format!("need step '{}', which publishes", step.name));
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
        // An enclosing conditional block's `only_if` runs before any step inside the
        // block, so every step inside inherits what the condition reads and needs.
        if let Some(block) = manifest.block_of(&step.name)
            && block.only_if.is_some()
            && let Some(block_assets) = graph.steps.get(&block.name)
        {
            if let Some(alias) = reach.read_by(block, block_assets) {
                why.push(format!(
                    "need block '{}', which reads {}",
                    block.name,
                    reach.describe(&alias)
                ));
            }
            let cond_reserved: BTreeSet<String> = if has_checks {
                condition_sqls
                    .get(&block.name)
                    .map(|s| s.merged().inputs)
                    .into_iter()
                    .flatten()
                    .map(|t| key(&t))
                    .filter(|t| is_reserved_table(t))
                    .collect()
            } else {
                BTreeSet::new()
            };
            if cond_reserved.contains("measure_history") {
                why.push("read measure_history, and a copy has no earlier runs".to_string());
            }
            if cond_reserved.contains("measures") {
                let text = block.only_if.as_deref().unwrap_or_default().to_lowercase();
                let measured: BTreeSet<usize> = (0..at)
                    .filter(|earlier| {
                        manifest
                            .block_of(&steps[*earlier].name)
                            .is_none_or(|b| b.name != block.name)
                            && names_a_measure(steps[*earlier], graph, &text)
                    })
                    .collect();
                if measured.is_empty() {
                    why.push("read measures without naming one taken here".to_string());
                }
                for maker in measured {
                    inherit(&mut standing, &mut why, &out, maker);
                }
            }
            for read in &block_assets.reads {
                let name = key(read);
                if let Some(p) = given.get(&name) {
                    standing.tables.extend(p.table.clone());
                    standing.shared |= p.others;
                    if p.table.is_none() {
                        standing
                            .dated_by
                            .extend(makers_of(&makers, &name).into_iter().filter(|maker| {
                                manifest
                                    .block_of(&steps[*maker].name)
                                    .is_none_or(|b| b.name != block.name)
                            }));
                    }
                    if let Err(reason) = &p.file {
                        why.push(reason.clone());
                    }
                    continue;
                }
                let from: BTreeSet<usize> = makers_of(&makers, &name)
                    .into_iter()
                    .filter(|maker| {
                        manifest
                            .block_of(&steps[*maker].name)
                            .is_none_or(|b| b.name != block.name)
                    })
                    .collect();
                if !from.is_empty() {
                    for maker in from {
                        inherit(&mut standing, &mut why, &out, maker);
                    }
                    continue;
                }
                let written = declared_case(block_assets, read);
                if is_remote(&written) {
                    why.push(format!("need {written}, which is a fetch"));
                    continue;
                }
                if block_assets.declared_kind.get(read) == Some(&AssetKind::Table) {
                    continue;
                }
                let path = normalize_declared_path(&written);
                if Path::new(&path).starts_with("build") {
                    why.push(format!(
                        "need {path}, which no step before the publish makes"
                    ));
                    continue;
                }
                standing.shared |= crate::record::leaves_the_folder(&path);
                standing.files.insert(path);
            }
        }
        // The graph leaves out the tables arc keeps for checks and measures.
        let mut kept_by_arc = BTreeSet::new();
        if step.is_check() || step.is_measure() {
            let read = sql.get(&step.name).map(|sql| sql.merged().inputs);
            kept_by_arc = read.into_iter().flatten().map(|t| key(&t)).collect();
            kept_by_arc.retain(|table| is_reserved_table(table));
        }
        if kept_by_arc.remove("measure_history") {
            why.push("read measure_history, and a copy has no earlier runs".to_string());
        }
        // Only a measure the check names can be told to have been taken here.
        let mut measured = BTreeSet::new();
        if kept_by_arc.contains("measures") {
            let file = step.sql_file().map(|f| dir.join(f));
            let text = file.and_then(|f| std::fs::read_to_string(f).ok());
            let text = text.unwrap_or_default().to_lowercase();
            measured = (0..at)
                .filter(|earlier| names_a_measure(steps[*earlier], graph, &text))
                .collect();
            if measured.is_empty() {
                why.push("read measures without naming one taken here".to_string());
            }
        }
        for maker in measured {
            inherit(&mut standing, &mut why, &out, maker);
        }
        for indexed in &assets.tracks_creates {
            for maker in makers_of(&makers, &key(indexed)) {
                inherit(&mut standing, &mut why, &out, maker);
            }
        }
        for read in &assets.reads {
            let name = key(read);
            if let Some(p) = given.get(&name) {
                standing.tables.extend(p.table.clone());
                standing.shared |= p.others;
                if p.table.is_none() {
                    standing.dated_by.extend(makers_of(&makers, &name));
                }
                if let Err(reason) = &p.file {
                    why.push(reason.clone());
                }
                continue;
            }
            let from = makers_of(&makers, &name);
            if !from.is_empty() {
                for maker in from {
                    inherit(&mut standing, &mut why, &out, maker);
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
        if standing.tables.is_empty() && runs_a_script(step, dir, 0) {
            why.push(format!(
                "need step '{}', which runs a script that may fetch",
                step.name
            ));
        }
        if why.is_empty()
            && let Err(refusal) = inspect(manifest, graph, dir, &|s| s == step.name)
        {
            why.push(format!(
                "need step '{}', which cannot run here ({refusal})",
                step.name
            ));
        }
        standing.blocked = why.into_iter().next();
        for made in &assets.produces {
            makers.entry(key(made)).or_default().push(at);
        }
        out.push(standing);
    }
    out
}

/// The steps that make `name`: by that name, or, for a path, as a folder it is in, a file in
/// the folder it names, or a file its pattern matches.
fn makers_of(makers: &BTreeMap<String, Vec<usize>>, name: &str) -> BTreeSet<usize> {
    makers
        .iter()
        .filter(|(made, _)| {
            *made == name || (name.contains('/') && made.contains('/') && paths_meet(name, made))
        })
        .flat_map(|(_, steps)| steps.iter().copied())
        .collect()
}

/// Whether two paths, either of which may be a pattern, can name the same file or one a
/// folder the other is in. Two patterns in one component, or a `**`, are taken to meet.
fn paths_meet(a: &str, b: &str) -> bool {
    let wild = |part: &str| part.contains(['*', '?', '[']);
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(a, b)| *a != "**" && *b != "**")
        .all(|(a, b)| (wild(a) && wild(b)) || component_matches(a, b) || component_matches(b, a))
}

/// Why `error` came of leaving steps out, when it says that a table or file one of them
/// makes is not there: the graph does not see every read, such as one inside a macro. A file
/// in `given` is there.
fn lacks_left_out(
    manifest: &Manifest,
    graph: &AssetGraph,
    standings: &[Standing],
    given: &BTreeSet<String>,
    error: &str,
) -> Option<String> {
    let error = error.to_lowercase();
    let missing = error.lines().find(|line| {
        ["does not exist", "no files found", "no such file"]
            .iter()
            .any(|said| line.contains(said))
    })?;
    // DuckDB names a missing table, macro, type or schema `with name <name>`, a table's
    // without its schema.
    let table = missing
        .split_once(" with name ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(|name| name.trim_matches('"'));
    let lacks = |made: &str| match table {
        Some(table) => made == table || made.rsplit('.').next() == Some(table),
        None => made.contains(['/', '.']) && !given.contains(made) && names_path(missing, made),
    };
    manifest.leaves()[..standings.len()]
        .iter()
        .zip(standings)
        .filter(|(step, standing)| {
            let assets = graph.steps.get(&step.name);
            let mut words = standing
                .unseen
                .split(|c: char| !(c.is_alphanumeric() || c == '_'));
            assets.is_some_and(|assets| assets.produces.iter().any(|made| lacks(&key(made))))
                || table.is_some_and(|name| words.any(|word| word == name))
        })
        .find_map(|(_, standing)| standing.blocked.clone())
}

/// Whether `line` names `path` or something in it: as quoted text or a word, however either
/// is spelled, and not as part of a longer name.
fn names_path(line: &str, path: &str) -> bool {
    let quoted = ['"', '\'', '`']
        .into_iter()
        .flat_map(|quote| line.split(quote));
    let mut named = quoted.chain(line.split_whitespace()).chain(line.split(':'));
    named.any(|name| {
        let around = |c: char| c.is_whitespace() || "\"'`:,;".contains(c);
        let name = key(name.trim_matches(around));
        name.strip_prefix(path)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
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
        .leaves()
        .into_iter()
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
            .leaves()
            .into_iter()
            .any(|s| keep(&s.name) && resolved_step_connection(manifest, s).is_some());
    let placed_block_assets = super::plan::placed_block_assets(manifest, graph, |block, step| {
        removed_steps.iter().any(|r| r == &step.name)
            && block
                .steps
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|s| keep(&s.name))
    });
    Ok(TestPlan {
        removed_steps,
        placements: Vec::new(),
        writes,
        removed_connections,
        engine_to_duckdb,
        placed_block_assets,
        placed_assets_drive_skips: false,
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
    let mut manifest = Manifest::load(dir).map_err(|e| e.to_string())?;
    // The copy runs without these, so what they would reach refuses nothing.
    manifest.hooks.on_success = None;
    manifest.hooks.on_failure = None;
    manifest.hooks.on_exit = None;
    let mut params = params.clone();
    params.retain(|name, _| manifest.params.contains_key(name));
    crate::connection::refuse_unrunnable_engine(&manifest, false).map_err(|e| e.to_string())?;
    let BuiltAssetGraph {
        graph,
        sql_steps,
        condition_sqls,
    } = AssetGraph::build_with_sql(&manifest, dir, None);
    if !graph.passthrough_refusals.is_empty() {
        return Err(graph.passthrough_refusals.join("\n"));
    }
    crate::check::refuse_conditional_check_reads_outer(&manifest, dir, &graph)
        .map_err(|e| e.to_string())?;
    crate::block::refuse_conditional_outer_asset_writes(&manifest, &graph)
        .map_err(|e| e.to_string())?;
    let none = StepAssets::default();
    let mut standings = standings(&manifest, &graph, &sql_steps, &condition_sqls, dir, placed);
    let mut served = Served::default();
    let given: BTreeSet<String> = placed
        .iter()
        .filter(|p| p.file.is_ok())
        .map(|p| key(&p.path))
        .collect();
    let text = std::fs::read_to_string(dir.join("arcform.yaml")).unwrap_or_default();
    // Each step that runs something, as `standings` counts them.
    let steps = manifest.leaves();
    // top level: `step_lines` finds an entry of `steps:` by its place, so a step inside a
    // block is given its block's lines.
    let entries = manifest.top_level_steps();
    let entry_lines = crate::edit::step_lines(&text, entries.len());
    let defined: Vec<Option<(usize, usize)>> = steps
        .iter()
        .map(|step| {
            let holds = |entry: &Step| {
                entry.name == step.name || entry.steps.iter().flatten().any(|s| s.name == step.name)
            };
            entry_lines[entries.iter().position(holds)?]
        })
        .collect();
    for step in steps[standings.len()..].iter().copied() {
        if is_gate(step, graph.steps.get(&step.name).unwrap_or(&none)) {
            let why = "run only after the publish".to_string();
            let steps = served.left_out.entry(why).or_default();
            steps.push(step.name.clone());
        }
    }

    let mut kept: BTreeSet<usize> = BTreeSet::new();
    let mut queue: Vec<usize> = Vec::new();
    for (at, standing) in standings.iter().enumerate() {
        let step = steps[at];
        let assets = graph.steps.get(&step.name).unwrap_or(&none);
        if standing.blocked.is_none()
            && (!standing.tables.is_empty() || !standing.unseen.is_empty())
        {
            queue.push(at);
        } else if is_gate(step, assets) {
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
        let names: BTreeSet<&str> = kept.iter().map(|at| steps[*at].name.as_str()).collect();
        let mut plan = inspect(&manifest, &graph, dir, &|name| names.contains(name))?;
        plan.placements = placements(placed);
        let run = run_kept(dir, &plan, &params, &DuckDbEngine)?;
        let judged = |at: usize, detail: String, crash: bool| {
            // Nothing says which steps use a macro or a schema, so every later one may.
            let mut through = with_needs(&standings, at);
            for unseen in kept
                .range(..at)
                .filter(|s| !standings[**s].unseen.is_empty())
            {
                through.extend(with_needs(&standings, *unseen));
            }
            let mut line_steps = through.clone();
            for step in &through {
                line_steps.extend(&standings[*step].dated_by);
            }
            Judged {
                step: steps[at].name.clone(),
                detail,
                crash,
                tables: standings[at].tables.clone(),
                files: through
                    .iter()
                    .flat_map(|step| standings[*step].files.iter().cloned())
                    .collect(),
                lines: line_steps.iter().map(|step| defined[*step]).collect(),
                shared: through.iter().any(|step| standings[*step].shared),
            }
        };
        let Some(message) = run.failure else {
            let log = run
                .log
                .ok_or("the run of its checks left no run log".to_string())?;
            for at in &kept {
                let step = steps[*at];
                if let Some(reason) = log
                    .steps
                    .iter()
                    .find(|s| s.name == step.name)
                    .and_then(|s| s.status.skip_reason)
                    .filter(|r| {
                        matches!(
                            r,
                            crate::state::SkipReason::ConditionNo
                                | crate::state::SkipReason::UpstreamSkipped
                        )
                    })
                {
                    if is_gate(step, graph.steps.get(&step.name).unwrap_or(&none)) {
                        let why = match reason {
                            crate::state::SkipReason::ConditionNo => {
                                "are in a block whose condition said no"
                            }
                            crate::state::SkipReason::UpstreamSkipped => {
                                "depend on a block whose condition said no"
                            }
                            _ => reason.as_str(),
                        };
                        served
                            .left_out
                            .entry(why.to_string())
                            .or_default()
                            .push(step.name.clone());
                    }
                    continue;
                }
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
        let Some(entry) = run.log.as_ref().and_then(|log| log.failed_step()) else {
            return Err(message);
        };
        if let Some(at) = kept
            .iter()
            .copied()
            .find(|at| steps[*at].name == entry.name)
        {
            let error = entry.status.error.clone().unwrap_or(message);
            let lacks = lacks_left_out(&manifest, &graph, &standings, &given, &error);
            let crash = !is_verdict(steps[at], &error);
            // A needed step reading no published table is still what kept those checks from
            // running, so it is filed under the tables they read.
            let mut out = judged(at, error, crash);
            let gone = dependants(&standings, &kept, at);
            let why = lacks
                .clone()
                .unwrap_or_else(|| format!("need step '{}', which failed", out.step));
            for other in &gone {
                out.tables.extend(standings[*other].tables.iter().cloned());
                // What a later step lacks of this one's, out of the graph's sight, is lacked for
                // the same reason.
                standings[*other].blocked = Some(why.clone());
                let step = steps[*other];
                let reported = *other == at && lacks.is_none();
                if !reported && is_gate(step, graph.steps.get(&step.name).unwrap_or(&none)) {
                    let steps = served.left_out.entry(why.clone()).or_default();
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
        } else if entry.kind == crate::contract::StepKind::Block {
            // The block itself failed (for example its condition failed or gave no clear
            // answer): leave out the kept steps in this block and their dependants, and
            // run the rest.
            let in_block: Vec<usize> = kept
                .iter()
                .copied()
                .filter(|at| {
                    manifest
                        .block_of(&steps[*at].name)
                        .is_some_and(|b| b.name == entry.name)
                })
                .collect();
            if in_block.is_empty() {
                return Err(message);
            }
            let error = entry.status.error.clone().unwrap_or(message);
            let why = lacks_left_out(&manifest, &graph, &standings, &given, &error)
                .unwrap_or_else(|| format!("need block '{}', which failed", entry.name));
            let mut gone = BTreeSet::new();
            for at in in_block {
                gone.extend(dependants(&standings, &kept, at));
            }
            for other in &gone {
                standings[*other].blocked = Some(why.clone());
                let step = steps[*other];
                if is_gate(step, graph.steps.get(&step.name).unwrap_or(&none)) {
                    let steps = served.left_out.entry(why.clone()).or_default();
                    steps.push(step.name.clone());
                }
            }
            kept.retain(|k| !gone.contains(k));
        } else {
            return Err(message);
        }
    }
    Ok(served)
}

/// `at` and every step it reads from, directly or through others.
fn with_needs(standings: &[Standing], at: usize) -> BTreeSet<usize> {
    let mut all = BTreeSet::new();
    let mut queue = vec![at];
    while let Some(at) = queue.pop() {
        if all.insert(at) {
            queue.extend(&standings[at].needs);
        }
    }
    all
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
        // A pattern beside a file is not a pattern that matches it.
        assert!(of("build/part_*.parquet").is_empty());
        assert!(of("build/parts/*.parquet").is_empty());
        assert_eq!(of("build/**/a.csv"), [0, 1, 2]);
    }

    #[test]
    fn a_uv_step_is_dated_by_its_script() {
        let step: Step = serde_yaml::from_str(
            "name: shape\nop: uv@1\nwith: {script: scripts/shape.py, sha256: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa, reads: [build/a.parquet], \
             produces: [build/b.parquet]}",
        )
        .unwrap();
        let mut manifest: Manifest =
            serde_yaml::from_str("name: p\nengine: duckdb\nsteps: []").unwrap();
        *manifest.top_level_steps_mut() = vec![step];
        let dir = Path::new("no-such-folder");
        let BuiltAssetGraph {
            graph,
            sql_steps,
            condition_sqls,
        } = AssetGraph::build_with_sql(&manifest, dir, None);
        let placed = Placed {
            path: "build/a.parquet".into(),
            file: Ok("a.parquet".into()),
            table: Some("s.a".into()),
            others: false,
        };
        let standings = standings(
            &manifest,
            &graph,
            &sql_steps,
            &condition_sqls,
            dir,
            &[placed],
        );
        assert!(standings[0].files.contains("scripts/shape.py"));
        assert_eq!(standings[0].tables, BTreeSet::from(["s.a".to_string()]));
        assert!(runs_a_script(&manifest.top_level_steps()[0], dir, 0));
    }

    #[test]
    fn a_missing_file_is_excused_only_when_a_step_left_out_makes_it() {
        let manifest: Manifest =
            serde_yaml::from_str("name: p\nengine: duckdb\nsteps: [{name: fetch, command: x}]")
                .unwrap();
        let made = StepAssets {
            produces: [
                "build/raw.csv",
                "build/raw data.csv",
                "build/fips.parquet",
                "directory",
                "s.fips",
            ]
            .map(String::from)
            .into(),
            ..StepAssets::default()
        };
        let mut graph = AssetGraph::build(&manifest, Path::new("no-such-folder"));
        graph.steps.insert("fetch".into(), made);
        let standings = [Standing {
            blocked: Some("need the fetch".into()),
            ..Standing::default()
        }];
        let given = BTreeSet::from(["build/fips.parquet".to_string()]);
        let excused =
            |error: &str| lacks_left_out(&manifest, &graph, &standings, &given, error).is_some();
        for error in [
            "FileNotFoundError: [Errno 2] No such file or directory: 'build/raw.csv'",
            "cat: build/raw.csv: No such file or directory",
            "cat: ./build/raw.csv: No such file or directory",
            "cat: build/raw data.csv: No such file or directory",
            "cannot read build/raw.csv, no such file or directory",
            "IO Error: No files found that match the pattern \"build//raw.csv\"",
            "IO Error: No files found that match the pattern \"build/raw.csv\"",
            "Catalog Error: Table with name fips does not exist!",
            "IO Error: Cannot open file \"build/raw data.csv\": No such file or directory",
        ] {
            assert!(excused(error), "{error}");
        }
        for error in [
            "cat: raw.csv: No such file or directory",
            "IO Error: No files found that match the pattern \"fips.csv\"",
            "Catalog Error: Table with name states does not exist!",
            "Conversion Error in build/raw.csv",
            "No such file or directory: 'build/fips.parquet' -> 'out/fips.parquet'",
            "IO Error: No files found that match the pattern \"build/typo_*.parquet\"",
            "cat: old/build/raw.csv: No such file or directory",
            "cat: build/raw.csv.gz: No such file or directory",
        ] {
            assert!(!excused(error), "{error}");
        }
    }

    // A macro may be used by any later step. The scratch table a recorded search makes is
    // gone when its step ends, so it gives no later step a reason to run that step.
    #[test]
    fn arcs_scratch_table_is_not_something_a_later_step_may_use() {
        let dir = tempfile::tempdir().unwrap();
        let step: Step = serde_yaml::from_str("name: hits\nsql: hits.sql").unwrap();
        let unseen = |text: &str| {
            std::fs::write(dir.path().join("hits.sql"), text).unwrap();
            makes_the_unseen(&step, Some(&crate::introspect::read_sql(text)), dir.path())
        };
        assert_eq!(
            unseen(
                "CREATE OR REPLACE TEMP TABLE __arc_search_hits AS SELECT * FROM notes;\n\
                 CREATE OR REPLACE TEMP TABLE \"__arc_search_a b\" AS SELECT * FROM notes;"
            ),
            ""
        );
        assert_eq!(
            unseen("CREATE MACRO twice(x) AS x * 2;"),
            "create macro twice(x) as x * 2;"
        );
    }

    #[test]
    fn a_measure_is_named_whole_and_as_a_string() {
        let step: Step = serde_yaml::from_str("name: rows\nmeasure: m.sql").unwrap();
        let manifest: Manifest =
            serde_yaml::from_str("name: p\nengine: duckdb\nsteps: []").unwrap();
        let graph = AssetGraph::build(&manifest, Path::new("no-such-folder"));
        assert!(names_a_measure(&step, &graph, "where name = 'rows.n'"));
        assert!(!names_a_measure(
            &step,
            &graph,
            "where name = 'served_rows.n'"
        ));
        assert!(!names_a_measure(
            &step,
            &graph,
            "select rows.code from rows"
        ));
    }

    fn write_test_parquet(path: &Path, sql_select: &str) {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let literal = path.display().to_string().replace('\'', "''");
        conn.execute_batch(&format!(
            "COPY ({sql_select}) TO '{literal}' (FORMAT parquet);"
        ))
        .unwrap();
    }

    #[test]
    fn served_check_in_skipped_conditional_block_is_left_out_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let served_file = dir.path().join("served_t.parquet");
        write_test_parquet(&served_file, "SELECT 1 AS id, 10 AS val");

        std::fs::write(
            dir.path().join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: export
    sql: export.sql
  - name: no_branch
    only_if: "SELECT false"
    steps:
      - name: stage_no
        sql: stage_no.sql
      - name: check_no
        check: check_no.sql
        risk: negative value in skipped branch
  - name: outer_check
    check: outer_check.sql
    risk: negative value in served table
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: main.t
          from: build/t.parquet
          descriptor: t.datapackage.json
          readable_copy: main/t.parquet
      credential:
        type: r2
        bucket: lake
        env: { key_id: K, secret: S, account_id: A }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("export.sql"),
            "COPY (SELECT 1 AS id, 10 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("stage_no.sql"),
            "CREATE OR REPLACE TABLE staged_no AS SELECT * FROM read_parquet('build/t.parquet');",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("check_no.sql"),
            "SELECT * FROM staged_no WHERE val < 0;",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("outer_check.sql"),
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        )
        .unwrap();

        let placed = [Placed {
            path: "build/t.parquet".to_string(),
            file: Ok(served_file),
            table: Some("main.t".to_string()),
            others: false,
        }];
        let served = run_over_served(dir.path(), &placed, &IndexMap::new())
            .expect("a skipped check in a conditional block must not fail run_over_served");
        assert!(served.found.is_empty(), "{:?}", served.found);
        assert!(
            served.ran.contains(&"outer_check".to_string()),
            "{:?}",
            served.ran
        );
        assert!(
            !served.ran.contains(&"check_no".to_string()),
            "skipped check must not be listed in ran: {:?}",
            served.ran
        );
        assert_eq!(
            served
                .left_out
                .get("are in a block whose condition said no")
                .map(Vec::as_slice),
            Some(["check_no".to_string()].as_slice()),
            "{:?}",
            served.left_out
        );
    }

    #[test]
    fn served_failing_step_inside_conditional_block_reports_inner_step_and_runs_rest() {
        let dir = tempfile::tempdir().unwrap();
        let served_file = dir.path().join("served_t.parquet");
        write_test_parquet(&served_file, "SELECT 1 AS id, 10 AS val");

        std::fs::write(
            dir.path().join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: export
    sql: export.sql
  - name: yes_branch
    only_if: "SELECT true"
    steps:
      - name: bad_stage
        sql: bad_stage.sql
      - name: check_yes
        check: check_yes.sql
        risk: negative value
  - name: outer_check
    check: outer_check.sql
    risk: negative value in served table
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: main.t
          from: build/t.parquet
          descriptor: t.datapackage.json
          readable_copy: main/t.parquet
      credential:
        type: r2
        bucket: lake
        env: { key_id: K, secret: S, account_id: A }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("export.sql"),
            "COPY (SELECT 1 AS id, 10 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("bad_stage.sql"),
            "CREATE OR REPLACE TABLE staged_yes AS SELECT CAST('not_a_number' AS INT) AS val FROM read_parquet('build/t.parquet');",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("check_yes.sql"),
            "SELECT * FROM staged_yes WHERE val < 0;",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("outer_check.sql"),
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        )
        .unwrap();

        let placed = [Placed {
            path: "build/t.parquet".to_string(),
            file: Ok(served_file),
            table: Some("main.t".to_string()),
            others: false,
        }];
        let served = run_over_served(dir.path(), &placed, &IndexMap::new())
            .expect("failing step inside block should be filed rather than failing the whole run");
        assert_eq!(served.found.len(), 1, "{:?}", served.found);
        assert_eq!(served.found[0].step, "bad_stage");
        assert!(
            served.ran.contains(&"outer_check".to_string()),
            "independent check should still run: {:?}",
            served.ran
        );
    }

    #[test]
    fn served_check_in_conditional_block_reading_placed_file_directly_runs() {
        let dir = tempfile::tempdir().unwrap();
        let served_file = dir.path().join("served_t.parquet");
        write_test_parquet(&served_file, "SELECT 1 AS id, 10 AS val");

        std::fs::write(
            dir.path().join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: gate
    only_if: "SELECT true"
    steps:
      - name: export
        sql: export.sql
      - name: check_direct
        check: check_direct.sql
        risk: negative value in published parquet
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: main.t
          from: build/t.parquet
          descriptor: t.datapackage.json
          readable_copy: main/t.parquet
      credential:
        type: r2
        bucket: lake
        env: { key_id: K, secret: S, account_id: A }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("export.sql"),
            "COPY (SELECT 1 AS id, 10 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("check_direct.sql"),
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        )
        .unwrap();

        let placed = [Placed {
            path: "build/t.parquet".to_string(),
            file: Ok(served_file),
            table: Some("main.t".to_string()),
            others: false,
        }];
        let served = run_over_served(dir.path(), &placed, &IndexMap::new())
            .expect("check reading placed file inside conditional block should run");
        assert!(served.found.is_empty(), "{:?}", served.found);
        assert!(
            served.ran.contains(&"check_direct".to_string()),
            "{:?}",
            served.ran
        );
    }

    #[test]
    fn served_block_whose_condition_reads_fetched_table_leaves_inner_check_out_and_runs_outer() {
        let dir = tempfile::tempdir().unwrap();
        let served_file = dir.path().join("served_t.parquet");
        write_test_parquet(&served_file, "SELECT 1 AS id, 10 AS val");

        std::fs::write(
            dir.path().join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_raw
    op: http_fetch@1
    with:
      url: https://example.com/new.csv
      out: build/new.csv
  - name: load_new
    sql: load_new.sql
  - name: export
    sql: export.sql
  - name: if_new
    only_if: "SELECT count(*) > 0 FROM new_prices"
    steps:
      - name: stage_in_block
        sql: stage_in_block.sql
      - name: inner_check
        check: inner_check.sql
        risk: negative value in conditional branch
  - name: outer_check
    check: outer_check.sql
    risk: negative value in served table
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: main.t
          from: build/t.parquet
          descriptor: t.datapackage.json
          readable_copy: main/t.parquet
      credential:
        type: r2
        bucket: lake
        env: { key_id: K, secret: S, account_id: A }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("load_new.sql"),
            "CREATE OR REPLACE TABLE new_prices AS SELECT * FROM read_csv('build/new.csv');",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("export.sql"),
            "COPY (SELECT 1 AS id, 10 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("stage_in_block.sql"),
            "CREATE OR REPLACE TABLE staged AS SELECT * FROM read_parquet('build/t.parquet');",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("inner_check.sql"),
            "SELECT * FROM staged WHERE val < 0;",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("outer_check.sql"),
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        )
        .unwrap();

        let placed = [Placed {
            path: "build/t.parquet".to_string(),
            file: Ok(served_file),
            table: Some("main.t".to_string()),
            others: false,
        }];
        let served = run_over_served(dir.path(), &placed, &IndexMap::new())
            .expect("block depending on fetch must leave inner check out and run outer check");
        assert!(served.found.is_empty(), "{:?}", served.found);
        assert!(
            served.ran.contains(&"outer_check".to_string()),
            "{:?}",
            served.ran
        );
        assert!(
            !served.ran.contains(&"inner_check".to_string()),
            "{:?}",
            served.ran
        );
        assert!(
            served
                .left_out
                .values()
                .any(|v| v.iter().any(|s| s == "inner_check")),
            "inner_check should be in left_out: {:?}",
            served.left_out
        );
    }

    #[test]
    fn served_block_whose_condition_fails_at_runtime_leaves_block_out_and_runs_outer() {
        let dir = tempfile::tempdir().unwrap();
        let served_file = dir.path().join("served_t.parquet");
        write_test_parquet(&served_file, "SELECT 1 AS id, 10 AS val");

        std::fs::write(
            dir.path().join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: export
    sql: export.sql
  - name: unclear_gate
    only_if: "SELECT true WHERE false"
    steps:
      - name: stage_in_block
        sql: stage_in_block.sql
      - name: inner_check
        check: inner_check.sql
        risk: negative value in unclear branch
  - name: outer_check
    check: outer_check.sql
    risk: negative value in served table
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: main.t
          from: build/t.parquet
          descriptor: t.datapackage.json
          readable_copy: main/t.parquet
      credential:
        type: r2
        bucket: lake
        env: { key_id: K, secret: S, account_id: A }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("export.sql"),
            "COPY (SELECT 1 AS id, 10 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("stage_in_block.sql"),
            "CREATE OR REPLACE TABLE staged AS SELECT * FROM read_parquet('build/t.parquet');",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("inner_check.sql"),
            "SELECT * FROM staged WHERE val < 0;",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("outer_check.sql"),
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        )
        .unwrap();

        let placed = [Placed {
            path: "build/t.parquet".to_string(),
            file: Ok(served_file),
            table: Some("main.t".to_string()),
            others: false,
        }];
        let served = run_over_served(dir.path(), &placed, &IndexMap::new())
            .expect("failing block condition should leave block out and still run outer check");
        assert!(
            served.ran.contains(&"outer_check".to_string()),
            "{:?}",
            served.ran
        );
        assert!(
            served
                .left_out
                .values()
                .any(|v| v.iter().any(|s| s == "inner_check")),
            "inner_check should be in left_out: {:?}",
            served.left_out
        );
    }

    #[test]
    fn served_ordinary_check_runs_when_one_of_two_opposite_export_blocks_says_no() {
        let dir = tempfile::tempdir().unwrap();
        let served_file = dir.path().join("served_t.parquet");
        write_test_parquet(&served_file, "SELECT 1 AS id, -5 AS val");

        std::fs::write(
            dir.path().join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: file
steps:
  - name: from_api
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'api'"
    steps:
      - name: export_api
        sql: export_api.sql
      - name: check_api
        check: check_api.sql
        risk: negative value in api export
  - name: from_file
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'file'"
    steps:
      - name: export_file
        sql: export_file.sql
  - name: outer_check
    check: outer_check.sql
    risk: negative value in served table
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: main.t
          from: build/t.parquet
          descriptor: t.datapackage.json
          readable_copy: main/t.parquet
      credential:
        type: r2
        bucket: lake
        env: { key_id: K, secret: S, account_id: A }
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("export_api.sql"),
            "COPY (SELECT 1 AS id, 10 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("check_api.sql"),
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("export_file.sql"),
            "COPY (SELECT 1 AS id, 20 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("outer_check.sql"),
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        )
        .unwrap();

        let placed = [Placed {
            path: "build/t.parquet".to_string(),
            file: Ok(served_file),
            table: Some("main.t".to_string()),
            others: false,
        }];
        let mut params = IndexMap::new();
        params.insert("mode".to_string(), "file".to_string());
        let served = run_over_served(dir.path(), &placed, &params)
            .expect("ordinary check on served file must run when the other export block says no");
        assert!(
            served.ran.contains(&"outer_check".to_string()),
            "outer_check must run over served file: {:?}",
            served.ran
        );
        assert_eq!(served.found.len(), 1, "{:?}", served.found);
        assert_eq!(served.found[0].step, "outer_check");
        assert_eq!(
            served
                .left_out
                .get("are in a block whose condition said no")
                .map(Vec::as_slice),
            Some(["check_api".to_string()].as_slice()),
            "{:?}",
            served.left_out
        );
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
