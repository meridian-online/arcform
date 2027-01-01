//! Planning one test against the manifest: which steps its fixtures replace, which
//! steps never run, and whether anything left would reach the network.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::asset::{AssetGraph, StepAssets};
use crate::asset_kind::{AssetKind, is_remote};
use crate::connection::{
    ConnectionAssetTarget, ConnectionCatalog, ConnectionType, IMPLICIT_ENGINE_ALIAS,
    connection_catalog, engine_is_runnable, resolved_step_connection,
};
use crate::introspect::{StepSql, engine_is_duckdb};
use crate::manifest::{InputKind, Manifest, Step, normalize_declared_path};
use crate::operator::{Operator, RunProtocolConfig};
use crate::record::leaves_the_folder;
use crate::subflow::{MAX_SUBFLOW_DEPTH, ProtocolRef, parse_protocol_ref};

use super::ProtocolTest;
use super::run::inside_copy;

/// What a test changes in its copy of the Protocol before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TestPlan {
    /// Steps taken out of the copy's manifest, in manifest order: every fixtured step
    /// and every publishing step.
    pub removed_steps: Vec<String>,
    /// Fixture files to copy into place, in `fixtures:` order.
    pub placements: Vec<Placement>,
    /// Every path a kept step, a `sql:` hook or a break writes, relative to the Protocol's
    /// folder, with who writes it (`step 'x'`, `hook 'on_init'`, `the break of x`,
    /// `connection 'x'`). Each is inside the folder as written; the run checks it again
    /// in the copy, where a copied link could still lead out.
    pub writes: Vec<Write>,
    /// The remote connections taken out of the copy's `connections:`, in manifest order.
    /// arc attaches every connection a Protocol declares in every DuckDB process it starts,
    /// so a remote one left in the copy would be reached even by a step that never names it.
    pub removed_connections: Vec<String>,
    /// Whether the copy's top-level `engine:` becomes `duckdb`: the engine is another
    /// database's, and every step whose query ran on it has a table fixture.
    pub engine_to_duckdb: bool,
    /// Assets created by steps removed from conditional blocks (replaced by fixtures or
    /// served files), keyed by block name, so the copy's `arc run` still counts them as
    /// made by the block.
    pub placed_block_assets: BTreeMap<String, PlacedBlockEntry>,
    /// Whether `placed_block_assets` should also drive `upstream_skipped` and two-yes
    /// checks in the copy (`true` for `arc test`, where a fixtured conditional block's
    /// condition still decides whether downstream steps run; `false` for `arc lake check`,
    /// where the served file is already present on disk).
    pub placed_assets_drive_skips: bool,
}

/// One path a test's run writes, and who writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Write {
    /// `step 'x'`, `hook 'on_init'` or `the break of x`.
    pub who: String,
    pub path: String,
}

/// The refusal for a fixture `key` whose file would land at `dest`, outside the folder.
pub(crate) fn fixture_outside(key: &str, dest: &str) -> String {
    format!(
        "fixture '{key}' lands at {dest}, outside the Protocol's folder; a test writes only \
         inside its copy"
    )
}

/// The refusal for `who` writing `path`, outside the folder.
pub(crate) fn write_outside(who: &str, path: &str) -> String {
    format!("{who} writes {path}, outside the Protocol's folder, which a test must not change")
}

/// One fixture file and where it lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    /// The `fixtures:` key it was given under.
    pub key: String,
    /// The checked-in file, relative to the Protocol's folder.
    pub fixture: String,
    /// Where it lands, relative to the Protocol's folder. For a file it stands in for, the
    /// output as the manifest declares it, so the file lands where the step reading it
    /// looks; for a table, `.arc-test/fixtures/<step>.<ext>`, or `<step>.<n>.<ext>` for the
    /// nth table of a step that makes several.
    pub dest: String,
    /// The `break:` statements to run on it once placed, if any.
    pub statements: Option<String>,
    /// The step it stands in for.
    pub step_name: String,
    /// For a fixture standing in for a table, made by a step that reads a remote connection
    /// or an operator that fetches, that table, spelt as the step makes it: the copy's step
    /// loads the placed file into it instead. `None` for a fixture standing in for a file.
    pub table_target: Option<String>,
    /// The parts that qualify `table_target`, as the step writes them (`analytics`,
    /// or a catalogue then a schema), each one identifier; empty when the table is not
    /// qualified, which a step on a connection never is.
    pub table_schema: Vec<String>,
}

/// The folder in the copy that a table fixture lands in.
const TABLE_FIXTURES_DIR: &str = ".arc-test/fixtures";

/// The file types a table fixture may be, by extension in lower case.
const TABLE_FIXTURE_TYPES: [&str; 7] = ["csv", "tsv", "parquet", "json", "jsonl", "ndjson", "xlsx"];

/// What a fixture keying a step stands in for.
enum StandsIn {
    /// The files the step writes.
    Files,
    /// The tables, lowercased, the step makes: one for a step reading a remote connection,
    /// one or more for an operator that fetches.
    Tables(Vec<String>),
}

/// What a `fixtures:` key resolved to.
enum FixtureTarget<'a> {
    Step {
        step: &'a Step,
        output: String,
        table: bool,
    },
    Input {
        slot: &'a str,
        dest: String,
    },
}

/// Work out what `test` replaces and removes in the Protocol whose manifest and graph
/// are given, or the refusal that makes it a failing test.
///
/// A fixture key is a step name first, then an output path (matched whatever its
/// case), and then a declared `inputs:` slot (by slot name or normalised path, matched
/// case-insensitively). A step-name key needs a step that writes exactly one file; an
/// output-path key needs a step that writes that file, and every file that step writes
/// must then be keyed, since a fixtured step does not run. An input key places the
/// fixture at that slot's declared path without removing any step. A fixture stands in for
/// a file, so a step that makes a table, a directory input, and a publishing step (which
/// never runs in a test) cannot have one. What is left must not reach the network: a fetch
/// step with no fixture, a SQL step reading or writing a URL, a wait of any kind, a
/// block's list or condition or a wait's query that reads a URL or a remote connection
/// (nothing can stand in for those), or an unfixtured
/// `run_protocol` step whose local child (recursively) fails those invariants or is a
/// registry reference refuses the test.
///
/// A table fixture stands in for two kinds of step. An operator that fetches and makes
/// only tables is keyed by its name when it makes one, and otherwise by each table. And a
/// `sql:` step that reads a remote connection (its query runs
/// on one, or its DuckDB SQL names a table on one), writes nothing there, and makes
/// exactly one table and nothing else may be keyed by its name or that table's. Its
/// fixture lands at `.arc-test/fixtures/<step>.<ext>`, and the copy's step loads it into
/// the table in place of the query. Any other step, check, measure, hook or break that
/// reads or writes a remote connection refuses the test, naming it and the connection,
/// as does a local database file connection (or a ducklake's local data folder) outside
/// the folder or reached through a link out of it. A ducklake whose data is at a URL is
/// remote to a test. The remote connections are taken out of the copy, and a non-DuckDB
/// `engine:` becomes `duckdb` there unless a kept step still runs on its (local)
/// database, in which case a table fixture is refused, as its step would run there too.
///
/// Nothing a fixture or a step arc runs writes may land outside the folder: a fixture
/// whose output path, or a path a kept `sql:`, `check:`, `measure:` or `op:` step, a
/// `sql:` hook or a break writes, that is absolute or climbs above the folder refuses
/// the test. A `command:` step's writes are not seen.
///
/// `dir` is the Protocol's folder; every path in the plan is relative to it. Hooks are
/// not in the graph, so a `sql:` hook's file is read from it and refused the same way
/// when it reads or writes a URL or a remote connection; any other hook runs as written.
/// A test's `break:` statements are read and refused the same way. On a Protocol arc
/// runs, both are read as the DuckDB SQL they are; on one whose engine arc only reads, in
/// that engine's dialect.
pub(crate) fn plan_test(
    manifest: &Manifest,
    graph: &AssetGraph,
    dir: &Path,
    test: &ProtocolTest,
) -> std::result::Result<TestPlan, String> {
    crate::check::refuse_conditional_check_reads_outer(manifest, dir, graph)
        .map_err(|e| e.to_string())?;
    crate::block::refuse_conditional_outer_asset_writes(manifest, graph)
        .map_err(|e| e.to_string())?;
    let no_assets = StepAssets::default();
    let assets = |step: &Step| step_assets(graph, step, &no_assets);
    let declared = |step: &Step, lowered: &str| declared_case(assets(step), lowered);
    let file_outputs = |step: &Step| -> Vec<String> {
        let a = assets(step);
        a.produces
            .iter()
            .filter(|p| a.declared_kind.get(*p) == Some(&AssetKind::File))
            .cloned()
            .collect()
    };
    let reach = Reach::new(manifest);
    let catalog = &reach.catalog;
    // A fixture cannot stand in for a publishing step, nor for one that makes a table,
    // unless that step reads a remote connection and makes only that one table, or is an
    // operator that fetches and makes nothing but tables.
    let refuse_unfixturable = |key: &str, step: &Step| -> std::result::Result<StandsIn, String> {
        if operator(step).is_some_and(|op| op.publishes()) {
            return Err(format!(
                "fixture '{key}': step '{}' publishes, and a publishing step never runs in a \
                 test; remove the fixture",
                step.name
            ));
        }
        let a = assets(step);
        if let Some((written, conn)) = a.produces.iter().find_map(|p| {
            reach
                .connection_of(p, a.declared_kind.get(p).copied())
                .map(|conn| (p, conn))
        }) {
            return Err(format!(
                "fixture '{key}': step '{}' writes {} on {}, and a fixture cannot stand in for \
                 a step that writes to a connection",
                step.name,
                declared(step, written),
                reach.describe(&conn)
            ));
        }
        if let Some(conn) = reach.read_by(step, a) {
            let kinds: Vec<Option<&AssetKind>> =
                a.produces.iter().map(|p| a.declared_kind.get(p)).collect();
            let reads_connection_op = operator(step).is_some_and(|op| {
                step.with
                    .as_ref()
                    .and_then(|w| op.connection(w))
                    .is_some_and(|u| !u.writes)
            });
            return match (a.produces.iter().next(), kinds.as_slice()) {
                (Some(table), [Some(AssetKind::Table)])
                    if step.sql.is_some() || reads_connection_op =>
                {
                    Ok(StandsIn::Tables(vec![table.clone()]))
                }
                _ => Err(format!(
                    "fixture '{key}': step '{}' reads {}, and a fixture stands in for such a \
                     step only when it is a sql: step that makes exactly one table and \
                     writes nothing else",
                    step.name,
                    reach.describe(&conn)
                )),
            };
        }
        let is_table = |p: &&String| a.declared_kind.get(*p) == Some(&AssetKind::Table);
        if operator(step).is_some_and(|op| op.ingress())
            && !a.produces.is_empty()
            && a.produces.iter().all(|p| is_table(&p))
        {
            return Ok(StandsIn::Tables(a.produces.iter().cloned().collect()));
        }
        if let Some(table) = a.produces.iter().find(is_table) {
            return Err(format!(
                "fixture '{key}': step '{}' makes the table {}, and a fixture stands in for a \
                 file; give the fixture to the step that writes the file it reads",
                step.name,
                declared_case(a, table)
            ));
        }
        Ok(StandsIn::Files)
    };

    // Each fixtured step (with the lowercased outputs its fixtures stand in for) and each
    // fixtured input slot.
    let mut keyed: IndexMap<&str, BTreeSet<String>> = IndexMap::new();
    let mut keyed_inputs: BTreeSet<&str> = BTreeSet::new();
    let mut placements = Vec::new();
    for (key, fixture) in &test.fixtures {
        let target = if let Some(step) = manifest.leaves().into_iter().find(|s| s.name == *key) {
            if let StandsIn::Tables(tables) = refuse_unfixturable(key, step)? {
                // A step is often named after one of the tables it makes.
                let lowered = key.to_lowercase();
                let named = match tables.as_slice() {
                    [one] => Some(one),
                    several => several.iter().find(|t| **t == lowered),
                };
                let Some(table) = named else {
                    let list: Vec<String> = tables.iter().map(|t| declared(step, t)).collect();
                    return Err(format!(
                        "fixture '{key}': step '{key}' makes {} tables ({}); key a fixture by \
                         each table instead",
                        tables.len(),
                        list.join(", ")
                    ));
                };
                FixtureTarget::Step {
                    step,
                    output: table.clone(),
                    table: true,
                }
            } else {
                match file_outputs(step).as_slice() {
                    [one] => FixtureTarget::Step {
                        step,
                        output: one.clone(),
                        table: false,
                    },
                    [] => {
                        return Err(format!(
                            "fixture '{key}': step '{key}' writes no file for a fixture to stand \
                             in for"
                        ));
                    }
                    many => {
                        let list: Vec<String> = many.iter().map(|p| declared(step, p)).collect();
                        return Err(format!(
                            "fixture '{key}': step '{key}' writes {} files ({}); key a fixture \
                             by each output path instead",
                            many.len(),
                            list.join(", ")
                        ));
                    }
                }
            }
        } else {
            let lowered = key.to_lowercase();
            let non_table_step = manifest.leaves().into_iter().find(|s| {
                let a = assets(s);
                a.produces.contains(&lowered)
                    && a.declared_kind.get(&lowered) != Some(&AssetKind::Table)
            });
            if let Some(step) = non_table_step {
                refuse_unfixturable(key, step)?;
                let a = assets(step);
                if a.declared_kind.get(&lowered) != Some(&AssetKind::File) {
                    return Err(format!(
                        "fixture '{key}': step '{}' does not write it as a single file, which is \
                         what a fixture stands in for",
                        step.name
                    ));
                }
                FixtureTarget::Step {
                    step,
                    output: lowered,
                    table: false,
                }
            } else if let Some((slot, spec)) =
                manifest.inputs.get_key_value(key.as_str()).or_else(|| {
                    let norm_key = normalize_declared_path(key);
                    manifest.inputs.iter().find(|(_, spec)| {
                        norm_key.eq_ignore_ascii_case(&normalize_declared_path(&spec.path))
                    })
                })
            {
                if spec.kind == InputKind::Directory {
                    return Err(format!(
                        "fixture '{key}': input '{slot}' is a directory, not a single file, which \
                         is what a fixture stands in for"
                    ));
                }
                FixtureTarget::Input {
                    slot: slot.as_str(),
                    dest: normalize_declared_path(&spec.path),
                }
            } else if let Some(step) = manifest
                .leaves()
                .into_iter()
                .find(|s| assets(s).produces.contains(&lowered))
            {
                // The key is one of this step's tables, so a step that passes is one whose
                // tables a fixture can stand in for.
                refuse_unfixturable(key, step)?;
                FixtureTarget::Step {
                    step,
                    output: lowered,
                    table: true,
                }
            } else {
                return Err(format!(
                    "fixture '{key}' is neither a step nor a file a step writes or a declared input"
                ));
            }
        };

        let (dest, step_name, table_target, table_schema) = match target {
            FixtureTarget::Step {
                step,
                output,
                table,
            } => {
                let declared_output = declared(step, &output);
                let (dest, table_target, table_schema) = if table {
                    // The graph names a DuckDB step's table without its schema; the copy's load
                    // must make it where the step made it. A step on a connection lands as the last
                    // part of its target, as `arc run` lands it. An operator names its table
                    // `table` or `schema.table`.
                    let mut parts = if step.op.is_some() {
                        Some(declared_output.split('.').map(str::to_string).collect())
                    } else if resolved_step_connection(manifest, step).is_none() {
                        qualified_target(dir, step, &output)
                    } else {
                        None
                    }
                    .unwrap_or_else(|| vec![declared_output.clone()]);
                    let table = parts.pop().unwrap_or_else(|| declared_output.clone());
                    let made = &assets(step).produces;
                    let nth = made.iter().position(|p| *p == output).unwrap_or(0) + 1;
                    let suffix = if made.len() > 1 {
                        format!(".{nth}")
                    } else {
                        String::new()
                    };
                    (
                        table_fixture_dest(key, &step.name, &suffix, fixture)?,
                        Some(table),
                        parts,
                    )
                } else {
                    (declared_output.clone(), None, Vec::new())
                };
                if leaves_the_folder(&dest) {
                    return Err(fixture_outside(key, &dest));
                }
                if !keyed.entry(&step.name).or_default().insert(output) {
                    return Err(format!(
                        "fixture '{key}': {declared_output} of step '{}' already has a fixture",
                        step.name
                    ));
                }
                (dest, step.name.clone(), table_target, table_schema)
            }
            FixtureTarget::Input { slot, dest } => {
                if leaves_the_folder(&dest) {
                    return Err(fixture_outside(key, &dest));
                }
                if !keyed_inputs.insert(slot) {
                    return Err(format!(
                        "fixture '{key}': {dest} of input '{slot}' already has a fixture"
                    ));
                }
                (dest, String::new(), None, Vec::new())
            }
        };
        placements.push(Placement {
            key: key.clone(),
            fixture: fixture.clone(),
            dest,
            statements: test.breaks.get(key).cloned(),
            step_name,
            table_target,
            table_schema,
        });
    }
    // The steps a table fixture stands in for: kept, with their query swapped for a load
    // of the fixture, so they are not removed and their outputs are not files.
    let tabled: BTreeSet<&str> = placements
        .iter()
        .filter(|p| p.table_target.is_some())
        .map(|p| p.step_name.as_str())
        .collect();

    // A fixtured step does not run, so every file it writes, or every table a table fixture
    // stands in for one of, has to come from a fixture.
    for step in manifest.leaves() {
        let Some(outputs) = keyed.get(step.name.as_str()) else {
            continue;
        };
        let a = assets(step);
        let made: Vec<String> = if tabled.contains(step.name.as_str()) {
            a.produces.iter().cloned().collect()
        } else {
            file_outputs(step)
        };
        let missing: Vec<String> = made
            .iter()
            .filter(|p| !outputs.contains(*p))
            .map(|p| declared_case(a, p))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "step '{}' has a fixture for some of its outputs but not for {}; a fixtured \
                 step does not run, so give each a fixture",
                step.name,
                missing.join(", ")
            ));
        }
    }

    let mut removed_steps = Vec::new();
    let mut writes = Vec::new();
    let mut active_path = BTreeSet::new();
    if let Ok(canon_dir) = std::fs::canonicalize(dir) {
        active_path.insert(canon_dir);
    }
    let removed_connections = inspect_protocol(
        manifest,
        graph,
        dir,
        Some(RootOptions {
            tabled: &tabled,
            fixtured: &keyed,
            removed_steps: &mut removed_steps,
        }),
        &mut writes,
        &mut active_path,
        0,
    )?;

    // A break is SQL the engine runs too, so it is read and refused the same way.
    for (key, statements) in &test.breaks {
        let assets = read_unfixturable_sql(manifest, catalog, statements).merged();
        let who = format!("the break of {key}");
        refuse_remote(
            &reach,
            &who,
            "a break runs on its fixture alone",
            with_kinds(&assets, assets.inputs.iter()),
            with_kinds(&assets, assets.outputs.iter()),
        )?;
        if assets.has_unresolved_file_write {
            return Err(format!(
                "{who} writes a file whose destination cannot be determined statically, \
                 so a test cannot guarantee it stays inside the Protocol's folder"
            ));
        }
        for path in assets
            .outputs
            .iter()
            .filter(|p| is_path(assets.kinds.get(*p)))
        {
            keep_inside(&mut writes, &who, path.clone())?;
        }
    }

    // A step with no `connection:` under a non-DuckDB `engine:` runs on the engine's
    // database, and a table fixture's step has its `connection:` taken out in the copy.
    // So the copy's engine becomes `duckdb` unless a kept step still runs on it (only a
    // local database file can, as a remote one refused the test above), and then a table
    // fixture's step would run on that engine too, which is refused.
    let mut engine_to_duckdb = false;
    if engine_is_runnable(&manifest.engine) && !engine_is_duckdb(&manifest.engine) {
        let on_engine = manifest.leaves().into_iter().find(|step| {
            !tabled.contains(step.name.as_str())
                && !removed_steps.contains(&step.name)
                && step.connection.is_none()
                && resolved_step_connection(manifest, step).is_some()
        });
        match (
            on_engine,
            placements.iter().find(|p| p.table_target.is_some()),
        ) {
            (None, _) => engine_to_duckdb = true,
            (Some(kept), Some(fixtured)) => {
                return Err(format!(
                    "step '{}' has a table fixture, and in the test's copy it would run on the \
                     engine: {} database, which step '{}' still runs on; name that step's \
                     connection under connection: so the copy can run on DuckDB",
                    fixtured.step_name,
                    manifest.engine.trim(),
                    kept.name
                ));
            }
            (Some(_), None) => {}
        }
    }

    // A table fixture's files in the copy (`.arc-test/fixtures/<step>.<ext>` and
    // `.arc-test/steps/<step>.sql`) are named after its step, so two steps whose names
    // differ only in case would share them on a disk that ignores case.
    let mut named: BTreeMap<String, &str> = BTreeMap::new();
    for placement in placements.iter().filter(|p| p.table_target.is_some()) {
        if let Some(other) = named.insert(placement.step_name.to_lowercase(), &placement.step_name)
            && other != placement.step_name
        {
            return Err(format!(
                "fixture '{}': steps '{other}' and '{}' both have a table fixture, and their \
                 files in the test's copy would be the same on a disk that ignores case; \
                 rename one of the steps",
                placement.key, placement.step_name
            ));
        }
    }
    // Two fixtures for files landing at paths that differ only in case are one file on a
    // disk that ignores case, once each is read without the file system (`./build/Data.csv`
    // is `build/data.csv` too). A path that leaves the folder was refused above.
    let mut landed: BTreeMap<String, &str> = BTreeMap::new();
    for placement in &placements {
        let dest = Path::new(&placement.dest);
        let key = super::run::normalise(dest)
            .unwrap_or_else(|| dest.to_path_buf())
            .to_string_lossy()
            .to_lowercase();
        if let Some(other) = landed.insert(key, &placement.key) {
            return Err(format!(
                "fixture '{}' lands at {}, the same file as fixture '{other}' on a disk that \
                 ignores case; have the two steps write files whose names differ in more than \
                 case",
                placement.key, placement.dest
            ));
        }
    }

    let fixtured_steps: BTreeSet<&str> = placements.iter().map(|p| p.step_name.as_str()).collect();
    let kept_reads: BTreeSet<String> = manifest
        .leaves()
        .into_iter()
        .filter(|s| !removed_steps.contains(&s.name))
        .filter_map(|s| graph.steps.get(&s.name))
        .flat_map(|sa| {
            sa.reads
                .iter()
                .chain(sa.through_reads.values().flatten())
                .chain(sa.changes.iter())
                .chain(sa.through_changes.iter())
                .chain(sa.destroys.iter())
                .chain(sa.through_destroys.iter())
                .chain(sa.tracks_creates.iter())
                .cloned()
        })
        .collect();
    let placed_block_assets = placed_block_assets(manifest, graph, |block, step| {
        if !removed_steps.iter().any(|r| r == &step.name) {
            return false;
        }
        if fixtured_steps.contains(step.name.as_str()) {
            return true;
        }
        // Removed publishing steps inside a conditional block (e.g. `database_write@1`
        // writing a local connection table) still belong to the block whenever the block
        // keeps another step (such as a check on that table) or a kept step reads/mutates
        // what the publishing step creates.
        let block_keeps_a_step = block
            .steps
            .iter()
            .flatten()
            .any(|inner| !removed_steps.contains(&inner.name));
        if block_keeps_a_step {
            return true;
        }
        graph.steps.get(&step.name).is_some_and(|sa| {
            sa.creates
                .iter()
                .chain(&sa.through_creates)
                .any(|asset| kept_reads.contains(asset))
        })
    });
    // `rewrite_manifest` retains an emptied conditional block (`only_if:`, no `for_each:`)
    // that appears in `placed_block_assets` so its condition still evaluates in the copy;
    // enforce the same offline/remote refusal that `inspect_protocol` applies to blocks
    // with unremoved steps.
    for block in manifest.blocks() {
        let retained_emptied = block.only_if.is_some()
            && block.for_each.is_none()
            && placed_block_assets.contains_key(&block.name)
            && block
                .steps
                .iter()
                .flatten()
                .all(|inner| removed_steps.contains(&inner.name));
        let Some(a) = graph.steps.get(&block.name).filter(|_| retained_emptied) else {
            continue;
        };
        let kind = |name: &String| a.declared_kind.get(name).copied();
        refuse_remote(
            &reach,
            &format!("block '{}'", block.name),
            "a fixture cannot stand in for a block's list or condition",
            a.reads.iter().map(|r| (declared_case(a, r), kind(r))),
            a.produces.iter().map(|p| (declared_case(a, p), kind(p))),
        )?;
    }
    Ok(TestPlan {
        removed_steps,
        placements,
        writes,
        removed_connections,
        engine_to_duckdb,
        placed_block_assets,
        placed_assets_drive_skips: true,
    })
}

/// Assets created by replaced steps inside one conditional block (`only_if:`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlacedBlockEntry {
    pub creates: Vec<(String, AssetKind)>,
    pub through_creates: Vec<String>,
}

/// Assets created by steps inside conditional blocks (`only_if:`) that were replaced by
/// fixtures or served files in the test or served copy, keyed by block name.
pub(super) fn placed_block_assets(
    manifest: &Manifest,
    graph: &AssetGraph,
    mut include_step: impl FnMut(&Step, &Step) -> bool,
) -> BTreeMap<String, PlacedBlockEntry> {
    let mut out: BTreeMap<String, PlacedBlockEntry> = BTreeMap::new();
    for block in manifest.blocks() {
        if block.only_if.is_none() {
            continue;
        }
        for step in block.steps.as_deref().unwrap_or_default() {
            if !include_step(block, step) {
                continue;
            }
            if let Some(sa) = graph.steps.get(&step.name) {
                let entry = out.entry(block.name.clone()).or_default();
                for asset in &sa.creates {
                    let kind = sa
                        .declared_kind
                        .get(asset)
                        .copied()
                        .unwrap_or(AssetKind::Table);
                    entry.creates.push((asset.clone(), kind));
                }
                for table in &sa.through_creates {
                    entry.through_creates.push(table.clone());
                }
            }
        }
    }
    out.retain(|_, entry| !entry.creates.is_empty() || !entry.through_creates.is_empty());
    out
}

fn step_assets<'a>(graph: &'a AssetGraph, step: &Step, empty: &'a StepAssets) -> &'a StepAssets {
    graph.steps.get(&step.name).unwrap_or(empty)
}

pub(super) fn declared_case(assets: &StepAssets, lowered: &str) -> String {
    assets
        .declared_case
        .get(lowered)
        .and_then(|spellings| spellings.iter().next())
        .cloned()
        .unwrap_or_else(|| lowered.to_string())
}

pub(super) struct RootOptions<'a> {
    pub(super) tabled: &'a BTreeSet<&'a str>,
    pub(super) fixtured: &'a IndexMap<&'a str, BTreeSet<String>>,
    pub(super) removed_steps: &'a mut Vec<String>,
}

/// Inspect a Protocol's kept steps, `run_protocol` children (recursively), `sql:` hooks,
/// and declared `connections:` for offline and write-containment invariants. Returns any
/// remote connections in `manifest` (to be stripped at root, or refused in a live child).
pub(super) fn inspect_protocol(
    manifest: &Manifest,
    graph: &AssetGraph,
    dir: &Path,
    mut root: Option<RootOptions<'_>>,
    writes: &mut Vec<Write>,
    active_path: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> std::result::Result<Vec<String>, String> {
    let reach = Reach::new(manifest);
    let catalog = &reach.catalog;
    let empty_assets = StepAssets::default();
    let is_root = root.is_some();
    for step in manifest.leaves() {
        let op = operator(step);
        if root
            .as_ref()
            .is_some_and(|r| r.tabled.contains(step.name.as_str()))
        {
            continue;
        }
        let is_fixtured = root
            .as_ref()
            .is_some_and(|r| r.fixtured.contains_key(step.name.as_str()));
        if is_fixtured || op.is_some_and(|op| op.publishes()) {
            if let Some(r) = root.as_mut() {
                r.removed_steps.push(step.name.clone());
            }
            continue;
        }
        if let Some(op) = op.filter(|op| op.ingress()) {
            return Err(format!(
                "step '{}' fetches data ({}) and the test gives it no fixture; add one under \
                 fixtures:",
                step.name,
                op.name()
            ));
        }
        // A step whose query runs on a remote connection reaches that database.
        let who = format!("step '{}'", step.name);
        let a = step_assets(graph, step, &empty_assets);
        let instead = if step.is_check() || step.is_measure() {
            "a fixture cannot stand in for a check or a measure"
        } else if step.wait.is_some() {
            "a fixture cannot stand in for a wait"
        } else {
            "give the step a table fixture under fixtures:"
        };
        if let Some((alias, _)) = resolved_step_connection(manifest, step)
            && reach.is_remote(alias)
        {
            return Err(format!(
                "{who} runs its query on {}, which a test cannot reach; {instead}",
                reach.describe(alias)
            ));
        }
        // A wait for an address asks the network, and nothing can stand in for it.
        if let Some(url) = step.wait.as_ref().and_then(|w| w.r#for.url.as_deref()) {
            return Err(format!(
                "{who} waits for {url}, which a test cannot reach; a fixture cannot stand in \
                 for a wait"
            ));
        }
        // A step DuckDB runs reads and writes what its SQL names, and so does a wait's
        // query; a URL or a table on a remote connection there is the network. An operator
        // step that reads or writes a remote connection (such as `mongodb_read@1`) reaches
        // the network too.
        if step.sql.is_some()
            || step.is_check()
            || step.is_measure()
            || step.wait.is_some()
            || step.op.is_some()
        {
            let kind = |name: &String| a.declared_kind.get(name).copied();
            refuse_remote(
                &reach,
                &who,
                instead,
                a.reads.iter().map(|r| (declared_case(a, r), kind(r))),
                a.produces.iter().map(|p| (declared_case(a, p), kind(p))),
            )?;
        }
        // A wait left in the copy would hold the test for as long as it holds a run.
        if step.wait.is_some() {
            return Err(format!(
                "{who} is a wait, which this version of arc can't pass over in a test"
            ));
        }
        // A path a step arc runs writes must stay in the copy. A `command:` step's writes
        // are its own: arc cannot see them, so what it declares is not held to this.
        if step.sql.is_some() || step.is_check() || step.is_measure() || step.op.is_some() {
            if a.has_unresolved_file_write {
                return Err(format!(
                    "{who} writes a file whose destination cannot be determined statically, \
                     so a test cannot guarantee it stays inside the Protocol's folder"
                ));
            }
            for path in a
                .produces
                .iter()
                .filter(|p| is_path(a.declared_kind.get(*p)))
            {
                keep_inside(writes, &who, declared_case(a, path))?;
            }
        }
        if op.is_some_and(|op| op.name() == "run_protocol") {
            inspect_live_child_step(step, dir, active_path, depth)?;
        }
    }

    // A block's node holds what its list and its condition read, which the engine asks
    // for as it does a step's SQL. A block whose steps are all left out of the copy is
    // left out with them.
    for block in manifest.blocks() {
        let kept = block.steps.iter().flatten().any(|inner| {
            root.as_ref()
                .is_none_or(|r| !r.removed_steps.contains(&inner.name))
        });
        let Some(a) = graph.steps.get(&block.name).filter(|_| kept) else {
            continue;
        };
        let kind = |name: &String| a.declared_kind.get(name).copied();
        refuse_remote(
            &reach,
            &format!("block '{}'", block.name),
            "a fixture cannot stand in for a block's list or condition",
            a.reads.iter().map(|r| (declared_case(a, r), kind(r))),
            a.produces.iter().map(|p| (declared_case(a, p), kind(p))),
        )?;
    }

    // Hooks are not in the graph, so a `sql:` hook's file is read here the same way.
    let hooks = &manifest.hooks;
    for (slot, hook) in [
        ("on_init", &hooks.on_init),
        ("on_success", &hooks.on_success),
        ("on_failure", &hooks.on_failure),
        ("on_exit", &hooks.on_exit),
    ] {
        // Defensive: the manifest loader refuses an `op:` hook, so this never fires on a
        // loaded manifest. A hook that fetches has no output a fixture could stand in for,
        // so if the loader came to allow one, it would refuse the test here.
        if let Some(op) = hook.as_ref().and_then(operator).filter(|op| op.ingress()) {
            return Err(format!(
                "hook '{slot}' fetches data ({}) and a test cannot give a hook a fixture",
                op.name()
            ));
        }
        let Some(path) = hook.as_ref().and_then(|h| h.sql.as_deref()) else {
            continue;
        };
        let full = crate::protocol_files::checked_sql_path(dir, path)
            .map_err(|e| format!("hook '{slot}': {e}"))?;
        // A file that cannot be read is the run's to report, not the plan's.
        let Ok(sql) = std::fs::read_to_string(&full) else {
            continue;
        };
        let assets = read_unfixturable_sql(manifest, catalog, &sql).merged();
        let who = format!("hook '{slot}'");
        refuse_remote(
            &reach,
            &who,
            "a test cannot give a hook a fixture",
            with_kinds(&assets, assets.inputs.iter()),
            with_kinds(&assets, assets.outputs.iter()),
        )?;
        if assets.has_unresolved_file_write {
            return Err(format!(
                "{who} writes a file whose destination cannot be determined statically, \
                 so a test cannot guarantee it stays inside the Protocol's folder"
            ));
        }
        for path in assets
            .outputs
            .iter()
            .filter(|p| is_path(assets.kinds.get(*p)))
        {
            keep_inside(writes, &who, path.clone())?;
        }
    }

    // Every connection is attached in every DuckDB process a run starts. A database file
    // outside the folder, or reached through a link that leads out of it, is not the
    // test's to open, and one written to must stay in the copy. A ducklake's data folder
    // is held to the same rule as its catalogue.
    let mut removed_connections = Vec::new();
    for (name, conn) in &manifest.connections {
        let Some(ConnectionAssetTarget::LocalFile(path)) = catalog.get(&name.to_ascii_lowercase())
        else {
            // At root, nothing kept reads a remote connection and it is removed from the copy;
            // in an unfixtured live child, it would still be attached at startup and must refuse.
            removed_connections.push(name.clone());
            continue;
        };
        let data_path = conn
            .options
            .get("data_path")
            .filter(|_| conn.r#type == ConnectionType::Ducklake);
        for opened in std::iter::once(path).chain(data_path) {
            if leaves_the_folder(opened) || !inside_copy(dir, Path::new(opened)) {
                return Err(format!(
                    "connection '{name}' opens {opened}, outside the Protocol's folder, which \
                     a test must not reach; keep its files inside the folder"
                ));
            }
            if conn.read_only == Some(false) {
                keep_inside(writes, &format!("connection '{name}'"), opened.clone())?;
            }
        }
    }
    if !is_root && let Some(conn_name) = removed_connections.first() {
        return Err(format!(
            "connection '{conn_name}' reaches a remote source, which an unfixtured subflow \
             cannot reach in `arc test`; give this step a fixture under fixtures:"
        ));
    }

    Ok(removed_connections)
}

/// Recursively load and inspect the child Protocol of an unfixtured `run_protocol` step.
fn inspect_live_child_step(
    step: &Step,
    dir: &Path,
    active_path: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> std::result::Result<(), String> {
    let with = step.with.as_ref().unwrap_or(&serde_yaml::Value::Null);
    let cfg = RunProtocolConfig::parse_and_validate(with)
        .map_err(|e| format!("step '{}': {e}", step.name))?;
    let proto_ref =
        parse_protocol_ref(&cfg.protocol).map_err(|e| format!("step '{}': {e}", step.name))?;
    let rel = match proto_ref {
        ProtocolRef::Registry {
            namespace,
            name,
            revision,
        } => {
            let display = match revision {
                Some(rev) => format!("{namespace}/{name}@{rev}"),
                None => format!("{namespace}/{name}"),
            };
            return Err(format!(
                "step '{}': live registry child protocol '{display}' cannot run in offline \
                 `arc test`; give this step a fixture under fixtures:",
                step.name
            ));
        }
        ProtocolRef::Local(rel) => rel,
    };

    if depth >= MAX_SUBFLOW_DEPTH {
        return Err(format!(
            "step '{}': maximum subflow nesting depth ({MAX_SUBFLOW_DEPTH}) exceeded",
            step.name
        ));
    }

    let candidate = dir.join(&rel);
    let canon_child = std::fs::canonicalize(&candidate).map_err(|e| {
        format!(
            "step '{}' (subflow '{rel}'): cannot resolve {}: {e}",
            step.name,
            candidate.display()
        )
    })?;
    if !canon_child.is_dir() {
        return Err(format!(
            "step '{}' (subflow '{rel}'): '{}' is not a directory",
            step.name,
            canon_child.display()
        ));
    }
    if active_path.contains(&canon_child) {
        return Err(format!(
            "step '{}' (subflow '{rel}'): subflow cycle detected at '{}'",
            step.name,
            canon_child.display()
        ));
    }

    let child_manifest = Manifest::load(&canon_child)
        .map_err(|e| format!("step '{}' (subflow '{rel}'): {e}", step.name))?;
    crate::connection::refuse_unrunnable_engine(&child_manifest, false).map_err(|e| {
        format!(
            "step '{}' (child protocol '{}'): {e}",
            step.name, child_manifest.name
        )
    })?;
    let child_graph = AssetGraph::build(&child_manifest, &canon_child);

    let mut child_writes = Vec::new();
    active_path.insert(canon_child.clone());
    let child_res = inspect_protocol(
        &child_manifest,
        &child_graph,
        &canon_child,
        None,
        &mut child_writes,
        active_path,
        depth + 1,
    );
    active_path.remove(&canon_child);
    child_res.map(|_| ()).map_err(|e| {
        format!(
            "step '{}' (child protocol '{}'): {e}",
            step.name, child_manifest.name
        )
    })
}

/// Read a hook's or a break's SQL, which no fixture can stand in for. On a Protocol arc
/// runs it is DuckDB SQL, read with the Protocol's connections; on one whose engine arc
/// only reads, it is read in that engine's dialect, as before.
fn read_unfixturable_sql(manifest: &Manifest, catalog: &ConnectionCatalog, sql: &str) -> StepSql {
    if engine_is_runnable(&manifest.engine) {
        crate::introspect::read_sql_with_connections(sql, "duckdb", None, catalog)
    } else {
        crate::introspect::read_sql_for_engine(sql, &manifest.engine)
    }
}

/// Each name of `names` with the kind `assets` gives it.
fn with_kinds<'a>(
    assets: &'a crate::introspect::SqlAssets,
    names: impl Iterator<Item = &'a String> + 'a,
) -> impl Iterator<Item = (String, Option<AssetKind>)> + 'a {
    names.map(|name| (name.clone(), assets.kinds.get(name).copied()))
}

/// What in a Protocol a test cannot reach: its remote connections, which for a test
/// include a ducklake whose catalogue is a local file but whose data is at a URL.
pub(super) struct Reach<'a> {
    manifest: &'a Manifest,
    /// The Protocol's connections, with such a ducklake made remote.
    catalog: ConnectionCatalog,
    /// The catalogue file of each such ducklake, lowercased as the asset graph names it,
    /// to its connection: a step's graph reads it as that file.
    remote_files: BTreeMap<String, String>,
}

impl<'a> Reach<'a> {
    pub(super) fn new(manifest: &'a Manifest) -> Self {
        let mut catalog = connection_catalog(manifest);
        let mut remote_files = BTreeMap::new();
        for (name, conn) in &manifest.connections {
            let remote_data = conn.r#type == ConnectionType::Ducklake
                && conn
                    .options
                    .get("data_path")
                    .is_some_and(|dp| !ConnectionType::Ducklake.is_local_file(Some(dp)));
            let alias = name.to_ascii_lowercase();
            if let Some(ConnectionAssetTarget::LocalFile(path)) = catalog.get(&alias)
                && remote_data
            {
                remote_files.insert(path.to_lowercase(), alias.clone());
                catalog.insert(alias, ConnectionAssetTarget::Remote);
            }
        }
        Reach {
            manifest,
            catalog,
            remote_files,
        }
    }

    /// Whether `alias` names a connection a test cannot reach.
    fn is_remote(&self, alias: &str) -> bool {
        !matches!(
            self.catalog.get(&alias.to_ascii_lowercase()),
            Some(ConnectionAssetTarget::LocalFile(_))
        )
    }

    /// The remote connection an asset of this kind named `name` is on: a remote asset
    /// that is not a URL (`app_db.public.orders`, `app_db:`) is on the connection its name
    /// starts with, and a file is on the ducklake whose catalogue it is. `None` otherwise.
    fn connection_of(&self, name: &str, kind: Option<AssetKind>) -> Option<String> {
        if kind == Some(AssetKind::Remote) && !is_remote(name) {
            return Some(connection_of(name).to_string());
        }
        self.remote_files.get(&name.to_lowercase()).cloned()
    }

    /// A remote connection `step` reads: the one its query runs on, or the first a table it
    /// reads is on. `None` when it reads none.
    pub(super) fn read_by(&self, step: &Step, assets: &StepAssets) -> Option<String> {
        if let Some((alias, _)) = resolved_step_connection(self.manifest, step)
            && self.is_remote(alias)
        {
            return Some(alias.to_string());
        }
        assets
            .reads
            .iter()
            .find_map(|r| self.connection_of(r, assets.declared_kind.get(r).copied()))
    }

    /// `connection 'app_db'`, or for the implicit connection of a non-DuckDB `engine:`,
    /// which the manifest does not name, `the engine: postgres database`.
    pub(super) fn describe(&self, alias: &str) -> String {
        if alias.eq_ignore_ascii_case(IMPLICIT_ENGINE_ALIAS) {
            format!("the engine: {} database", self.manifest.engine.trim())
        } else {
            format!("connection '{alias}'")
        }
    }
}

/// The parts of the name, as written and with its schema, that a DuckDB SQL step's
/// `CREATE TABLE` gives the table `table` (lowercased, as the graph names it):
/// `analytics`, `Orders` for `CREATE TABLE analytics.Orders AS ...`. `None` when
/// sqlparser-rs cannot read the file or no `CREATE TABLE` in it makes that table, and the
/// graph's name, unqualified, is then used.
fn qualified_target(dir: &Path, step: &Step, table: &str) -> Option<Vec<String>> {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::DuckDbDialect;
    let sql = std::fs::read_to_string(dir.join(step.sql.as_deref()?)).ok()?;
    let statements = crate::introspect::parse_sql_guarded(&DuckDbDialect {}, &sql).ok()?;
    statements.iter().find_map(|statement| {
        let Statement::CreateTable(create) = statement else {
            return None;
        };
        let parts: Vec<String> = create
            .name
            .0
            .iter()
            .map(|part| part.as_ident().map(|ident| ident.value.clone()))
            .collect::<Option<_>>()?;
        (parts.last()?.to_lowercase() == table).then_some(parts)
    })
}

/// The connection a remote connection asset is on: its name up to the first `.`
/// (`app_db.public.orders`) or `:` (`app_db:`), as connection names hold neither.
fn connection_of(name: &str) -> &str {
    name.split(['.', ':']).next().unwrap_or(name)
}

/// Where a table fixture for `step` lands: `.arc-test/fixtures/<step><suffix>.<ext>`, the
/// suffix telling apart the tables of a step that makes several and the extension the
/// fixture's own in lower case. Refused when the file is not a type a table
/// can be loaded from, or the step's name cannot be a file name.
fn table_fixture_dest(
    key: &str,
    step: &str,
    suffix: &str,
    fixture: &str,
) -> std::result::Result<String, String> {
    let extension = Path::new(fixture)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| TABLE_FIXTURE_TYPES.contains(&e.as_str()))
        .ok_or_else(|| {
            format!(
                "fixture '{key}': {fixture} is not a file a table can be loaded from; a table \
                 fixture is a .{} file",
                TABLE_FIXTURE_TYPES.join(", .")
            )
        })?;
    if !is_file_name(step) {
        return Err(format!(
            "fixture '{key}': the step name '{step}' cannot name a file in the test's copy; \
             rename the step"
        ));
    }
    Ok(format!("{TABLE_FIXTURES_DIR}/{step}{suffix}.{extension}"))
}

/// Whether `name` can be one file name in a folder: not empty, not `.` or `..`, and
/// holding no path separator, NUL or other control character.
pub(crate) fn is_file_name(name: &str) -> bool {
    !(name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control))
}

/// Refuse the first URL or table on a remote connection in what `who` (`step 'x'`,
/// `hook 'on_init'` or `the break of x`) reads, then in what it writes. `instead` says what
/// to do about a table on a connection.
fn refuse_remote(
    reach: &Reach,
    who: &str,
    instead: &str,
    reads: impl Iterator<Item = (String, Option<AssetKind>)>,
    writes: impl Iterator<Item = (String, Option<AssetKind>)>,
) -> std::result::Result<(), String> {
    for (name, kind) in reads {
        if is_remote(&name) {
            return Err(format!(
                "{who} reads {name}, which a test cannot reach; read it through a fetch step \
                 and give that a fixture"
            ));
        }
        if let Some(conn) = reach.connection_of(&name, kind) {
            return Err(format!(
                "{who} reads {name} on {}, which a test cannot reach; {instead}",
                reach.describe(&conn)
            ));
        }
    }
    for (name, kind) in writes {
        if is_remote(&name) {
            return Err(format!("{who} writes {name}, which a test must not reach"));
        }
        if let Some(conn) = reach.connection_of(&name, kind) {
            return Err(format!(
                "{who} writes {name} on {}, which a test must not reach",
                reach.describe(&conn)
            ));
        }
    }
    Ok(())
}

/// Whether an output of this kind is a path on disk: not a table and not a URL.
fn is_path(kind: Option<&AssetKind>) -> bool {
    !matches!(kind, Some(AssetKind::Table | AssetKind::Remote))
}

/// Refuse `path` when it is absolute or climbs above the folder, else add it to `writes`.
fn keep_inside(
    writes: &mut Vec<Write>,
    who: &str,
    path: String,
) -> std::result::Result<(), String> {
    if leaves_the_folder(&path) {
        return Err(write_outside(who, &path));
    }
    writes.push(Write {
        who: who.to_string(),
        path,
    });
    Ok(())
}

/// The operator an `op:` step names, if it resolves.
pub(super) fn operator(step: &Step) -> Option<&'static dyn Operator> {
    step.op
        .as_deref()
        .and_then(|op| crate::operator::resolve(op).ok())
}

#[cfg(all(test, feature = "http-fetch"))]
mod tests {
    use indexmap::IndexMap;

    use super::*;

    const FETCH: &str = "  - name: fetch\n    op: http_fetch@1\n    with:\n      url: https://example.com/a.csv\n      out: build/raw/a.csv\n";
    const PUBLISH: &str = "  - name: publish\n    op: ducklake_write@1\n    with:\n      public_base: https://lake.example/\n      catalog: catalog/test.ducklake\n      data_path: lake/\n      local_catalog: build/lake/test.ducklake\n      tables:\n        - table: demo.t\n          from: build/t.parquet\n          descriptor: t.datapackage.json\n      credential:\n        type: r2\n        bucket: test-bucket\n        env:\n          key_id: ARC_TEST_LAKE_KEY_ID\n          secret: ARC_TEST_LAKE_SECRET\n          account_id: ARC_TEST_LAKE_ACCOUNT_ID\n";
    const TWO_FILES: &str = "  - name: split\n    command: \"true\"\n    produces: [build/raw/a.csv, build/raw/b.csv]\n";
    const MAKES_TABLE: &str = "  - name: make\n    sql: make.sql\n";

    /// Plan `test` against a manifest of `steps`, with `files` written beside it.
    fn plan(
        steps: &str,
        files: &[(&str, &str)],
        test: &ProtocolTest,
    ) -> std::result::Result<TestPlan, String> {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        let manifest = Manifest::from_yaml_str(&format!("name: t\nsteps:\n{steps}")).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        plan_test(&manifest, &graph, dir.path(), test)
    }

    fn test_with(fixtures: &[(&str, &str)], breaks: &[(&str, &str)]) -> ProtocolTest {
        let map = |pairs: &[(&str, &str)]| -> IndexMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        ProtocolTest {
            name: "t".into(),
            risk: "r".into(),
            fixtures: map(fixtures),
            breaks: map(breaks),
            expect: None,
            checks: Vec::new(),
            params: IndexMap::new(),
            measure_history: None,
        }
    }

    fn placement(
        step: &str,
        key: &str,
        fixture: &str,
        dest: &str,
        statements: Option<&str>,
    ) -> Placement {
        Placement {
            key: key.into(),
            fixture: fixture.into(),
            dest: dest.into(),
            statements: statements.map(str::to_string),
            step_name: step.into(),
            table_target: None,
            table_schema: Vec::new(),
        }
    }

    #[test]
    fn the_fetch_operators_are_ingress_and_no_other_is() {
        let ingress: Vec<&str> = crate::operator::catalog_names()
            .into_iter()
            .filter(|name| crate::operator::resolve(name).unwrap().ingress())
            .collect();
        let expected = [
            "dlt",
            "html_link_discover",
            "http_fetch",
            "lake_descriptor",
            "opendal_fetch",
            "opendal_list",
            "reconcile",
        ];
        let mut ingress = ingress;
        ingress.sort_unstable();
        assert_eq!(ingress, expected);
    }

    #[test]
    fn a_fixture_by_step_name_replaces_the_fetch() {
        let test = test_with(&[("fetch", "testdata/a.csv")], &[]);
        let plan = plan(FETCH, &[], &test).unwrap();
        assert_eq!(plan.removed_steps, ["fetch"]);
        assert_eq!(
            plan.placements,
            [placement(
                "fetch",
                "fetch",
                "testdata/a.csv",
                "build/raw/a.csv",
                None
            )]
        );
    }

    #[test]
    fn a_fixture_by_output_path_replaces_its_step() {
        // The key matches whatever its case; the file lands in the declared spelling.
        let steps = FETCH.replace("build/raw/a.csv", "build/raw/Data.csv");
        let test = test_with(&[("build/raw/data.csv", "testdata/a.csv")], &[]);
        let plan = plan(&steps, &[], &test).unwrap();
        assert_eq!(plan.removed_steps, ["fetch"]);
        assert_eq!(
            plan.placements,
            [placement(
                "fetch",
                "build/raw/data.csv",
                "testdata/a.csv",
                "build/raw/Data.csv",
                None
            )]
        );
    }

    #[test]
    fn an_ingress_step_with_no_fixture_refuses_the_test() {
        let err = plan(FETCH, &[], &test_with(&[], &[])).unwrap_err();
        assert!(err.contains("step 'fetch'"), "{err}");
        assert!(err.contains("fetches data"), "{err}");
        assert!(err.contains("http_fetch"), "{err}");
    }

    #[test]
    fn a_wait_that_would_hold_the_test_refuses_it() {
        for what in [
            "for: { sec: 600 }",
            "for: { file: ready.txt }\n      at_most_sec: 600",
            "for: { query: \"SELECT false\" }\n      at_most_sec: 600",
        ] {
            let manifest = Manifest::from_yaml_str(&format!(
                "name: t\nsteps:\n  - name: w\n    wait:\n      {what}\n"
            ))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let graph = AssetGraph::build(&manifest, dir.path());
            let err = plan_test(&manifest, &graph, dir.path(), &test_with(&[], &[]))
                .expect_err("a test doesn't wait");
            assert_eq!(
                err,
                "step 'w' is a wait, which this version of arc can't pass over in a test"
            );
        }
    }

    #[test]
    fn a_wait_for_an_address_refuses_the_test() {
        let err = plan(
            "  - name: w\n    wait:\n      for: { url: \"https://example.com/ready\" }\n      at_most_sec: 60\n",
            &[],
            &test_with(&[], &[]),
        )
        .unwrap_err();
        assert!(
            err.contains("step 'w' waits for https://example.com/ready, which a test cannot reach"),
            "{err}"
        );
    }

    #[test]
    fn a_condition_reading_a_url_refuses_the_test() {
        let err = plan(
            "  - name: gate\n    only_if: \"SELECT count(*) > 0 FROM read_csv('https://x.org/a.csv')\"\n    steps:\n      - name: s\n        command: \"true\"\n",
            &[],
            &test_with(&[], &[]),
        )
        .unwrap_err();
        assert!(
            err.contains("block 'gate' reads https://x.org/a.csv"),
            "{err}"
        );
        assert!(err.contains("a test cannot reach"), "{err}");
    }

    #[test]
    fn a_list_over_a_table_on_a_remote_connection_refuses_the_test() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: db.internal\nsteps:\n  - name: b\n    for_each: { table: app_db.public.orders, key: id }\n    steps:\n      - name: s\n        command: \"true\"\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let err = plan_test(&manifest, &graph, dir.path(), &test_with(&[], &[]))
            .map(|_| ())
            .unwrap_err();
        assert!(
            err.contains("block 'b' reads app_db.public.orders on connection 'app_db'"),
            "{err}"
        );
        assert!(err.contains("a test cannot reach"), "{err}");

        // A wait's query on that connection is refused too, and told nothing stands in for it.
        let waits = Manifest::from_yaml_str(
            "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: db.internal\nsteps:\n  - name: w\n    wait:\n      for:\n        query: \"SELECT count(*) > 0 FROM app_db.public.orders\"\n      at_most_sec: 60\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&waits, dir.path());
        let err = plan_test(&waits, &graph, dir.path(), &test_with(&[], &[]))
            .map(|_| ())
            .unwrap_err();
        assert!(
            err.contains("step 'w' reads app_db.public.orders on connection 'app_db'"),
            "{err}"
        );
        assert!(
            err.ends_with("a fixture cannot stand in for a wait"),
            "{err}"
        );

        // A list over a table of the Protocol's own is not the network.
        let local = Manifest::from_yaml_str(
            "name: t\nsteps:\n  - name: b\n    for_each: { table: listed, key: id }\n    steps:\n      - name: s\n        command: \"true\"\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&local, dir.path());
        plan_test(&local, &graph, dir.path(), &test_with(&[], &[])).expect("a local list");
    }

    #[test]
    fn a_sql_step_reading_a_url_refuses_the_test() {
        use crate::introspect::test_reading;
        // DuckDB v2.0.1's reading of this exact SQL is recorded, so no DuckDB starts.
        let sql = crate::duckdb_lineage::recorded_steps::URL_BARE;
        let err = test_reading::with(test_reading::recorded, || {
            plan(
                "  - name: load\n    sql: load.sql\n",
                &[("load.sql", sql)],
                &test_with(&[], &[]),
            )
        })
        .unwrap_err();
        assert!(err.contains("step 'load'"), "{err}");
        assert!(err.contains("https://x.org/a.csv"), "{err}");
        assert!(err.contains("a test cannot reach"), "{err}");
    }

    #[test]
    fn a_sql_step_writing_a_url_refuses_the_test() {
        use crate::introspect::test_reading;
        let sql = crate::duckdb_lineage::recorded_steps::URL_COPY;
        let err = test_reading::with(test_reading::recorded, || {
            plan(
                "  - name: export\n    sql: export.sql\n",
                &[("export.sql", sql)],
                &test_with(&[], &[]),
            )
        })
        .unwrap_err();
        assert_eq!(
            err,
            "step 'export' writes s3://b/out.parquet, which a test must not reach"
        );
    }

    #[test]
    fn a_sql_hook_reading_or_writing_a_url_refuses_the_test() {
        use crate::duckdb_lineage::recorded_steps::{CALL_REMOTE, URL_BARE, URL_COPY};
        use crate::introspect::test_reading;
        for (hook, sql, said) in [
            ("on_init", URL_BARE, "reads https://x.org/a.csv"),
            ("on_init", CALL_REMOTE, "reads https://example.com/a.csv"),
            ("on_exit", URL_COPY, "writes s3://b/out.parquet"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("hook.sql"), sql).unwrap();
            let manifest = Manifest::from_yaml_str(&format!(
                "name: t\nhooks:\n  {hook}:\n    name: setup\n    sql: hook.sql\nsteps:\n  - name: s\n    command: \"true\"\n"
            ))
            .unwrap();
            let err = test_reading::with(test_reading::recorded, || {
                let graph = AssetGraph::build(&manifest, dir.path());
                plan_test(&manifest, &graph, dir.path(), &test_with(&[], &[]))
            })
            .unwrap_err();
            assert!(err.starts_with(&format!("hook '{hook}' {said}")), "{err}");
        }
    }

    // A hook and a break of a Protocol whose engine arc only reads are read in that engine's
    // dialect, and DuckDB is not asked.
    #[test]
    fn a_non_duckdb_protocols_hook_and_break_are_read_without_duckdb() {
        use crate::introspect::test_reading;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("hook.sql"),
            "CREATE TABLE h AS SELECT DISTINCT ON (k) k, data\n#>> '{a}' AS a FROM raw;\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("make.sql"),
            "CREATE TABLE t AS SELECT 1 AS k;\n",
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(&format!(
            "name: t\nengine: custom\nhooks:\n  on_init:\n    name: setup\n    sql: hook.sql\nsteps:\n{MAKES_TABLE}"
        ))
        .unwrap();
        let test = test_with(&[], &[("t", "DELETE FROM t WHERE k::text ~ '^1';")]);
        let planned = test_reading::with(
            |sql| {
                panic!(
                    "a step of another engine must not be read by DuckDB: {sql:?}\n{}",
                    std::backtrace::Backtrace::force_capture()
                )
            },
            || {
                let graph = AssetGraph::build(&manifest, dir.path());
                plan_test(&manifest, &graph, dir.path(), &test)
            },
        );
        assert!(planned.is_ok(), "{:?}", planned.err());
    }

    // What a hook of another engine's Protocol reads is refused by the same rules.
    #[test]
    fn a_remote_read_in_a_non_duckdb_hook_is_still_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("hook.sql"),
            "CREATE TABLE h AS SELECT DISTINCT ON (k) k FROM read_csv('https://example.com/a.csv');\n",
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: t\nengine: postgres\nhooks:\n  on_init:\n    name: setup\n    sql: hook.sql\nsteps:\n  - name: s\n    command: \"true\"\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let err = plan_test(&manifest, &graph, dir.path(), &test_with(&[], &[])).unwrap_err();
        assert!(err.starts_with("hook 'on_init' "), "{err}");
    }

    #[test]
    fn an_op_hook_that_fetches_refuses_the_test() {
        let yaml = "name: t\nhooks:\n  on_init:\n    name: get\n    op: http_fetch@1\n    with:\n      url: https://example.com/a.csv\n      out: build/raw/a.csv\nsteps:\n  - name: s\n    command: \"true\"\n";
        // The loader refuses an `op:` hook today; the plan refuses a fetching one as well,
        // so a test never fetches if the loader comes to allow them.
        let refused = Manifest::from_yaml_str(yaml).unwrap_err().to_string();
        assert!(refused.contains("hooks.on_init"), "{refused}");
        let manifest: Manifest = serde_yaml::from_str(yaml).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let err = plan_test(&manifest, &graph, dir.path(), &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "hook 'on_init' fetches data (http_fetch) and a test cannot give a hook a fixture"
        );
    }

    #[test]
    fn a_fixture_or_a_kept_step_writing_outside_the_folder_is_refused() {
        // A fetch refuses such a path when the manifest is read; a command's `produces:` does not.
        let steps =
            "  - name: fetch\n    command: \"true\"\n    produces: [./raw/../../raw/a.csv]\n";
        let err = plan(steps, &[], &test_with(&[("fetch", "a.csv")], &[])).unwrap_err();
        assert_eq!(
            err,
            "fixture 'fetch' lands at ./raw/../../raw/a.csv, outside the Protocol's folder; a \
             test writes only inside its copy"
        );

        let export = "  - name: export\n    op: parquet_export@1\n    with:\n      input: t\n      dest: /tmp/t.parquet\n";
        let err = plan(
            &format!("{FETCH}{export}"),
            &[],
            &test_with(&[("fetch", "a.csv")], &[]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "step 'export' writes /tmp/t.parquet, outside the Protocol's folder, which a test \
             must not change"
        );

        let inside = export.replace("/tmp/t.parquet", "build/../t.parquet");
        let plan = plan(
            &format!("{FETCH}{inside}"),
            &[],
            &test_with(&[("fetch", "a.csv")], &[]),
        )
        .unwrap();
        assert_eq!(
            plan.writes,
            [Write {
                who: "step 'export'".into(),
                path: "build/../t.parquet".into()
            }]
        );
    }

    #[test]
    fn publishing_steps_are_removed() {
        let test = test_with(&[("fetch", "testdata/a.csv")], &[]);
        let plan = plan(&format!("{FETCH}{PUBLISH}"), &[], &test).unwrap();
        assert_eq!(plan.removed_steps, ["fetch", "publish"]);
        assert_eq!(plan.placements.len(), 1);
    }

    #[test]
    fn a_step_with_two_file_outputs_needs_each_keyed_by_path() {
        let by_name = plan(TWO_FILES, &[], &test_with(&[("split", "x.csv")], &[])).unwrap_err();
        assert!(by_name.contains("step 'split'"), "{by_name}");
        assert!(by_name.contains("build/raw/a.csv"), "{by_name}");
        assert!(by_name.contains("build/raw/b.csv"), "{by_name}");

        let one = test_with(&[("build/raw/a.csv", "x.csv")], &[]);
        let err = plan(TWO_FILES, &[], &one).unwrap_err();
        assert!(err.contains("build/raw/b.csv"), "{err}");
        assert!(!err.contains("build/raw/a.csv"), "{err}");

        let both = test_with(
            &[("build/raw/a.csv", "x.csv"), ("build/raw/b.csv", "y.csv")],
            &[],
        );
        let plan = plan(TWO_FILES, &[], &both).unwrap();
        assert_eq!(plan.removed_steps, ["split"]);
        assert_eq!(
            plan.placements,
            [
                placement("split", "build/raw/a.csv", "x.csv", "build/raw/a.csv", None),
                placement("split", "build/raw/b.csv", "y.csv", "build/raw/b.csv", None)
            ]
        );
    }

    #[test]
    fn a_fixture_for_a_step_that_makes_a_table_is_refused() {
        let files = [("make.sql", "CREATE TABLE t AS SELECT 1 AS n;")];
        let err = plan(MAKES_TABLE, &files, &test_with(&[("make", "x.csv")], &[])).unwrap_err();
        assert!(err.contains("step 'make'"), "{err}");
        assert!(err.contains("table"), "{err}");
        let err = plan(MAKES_TABLE, &files, &test_with(&[("t", "x.csv")], &[])).unwrap_err();
        assert!(err.contains("table"), "{err}");
    }

    #[test]
    fn a_fixture_key_naming_nothing_is_refused() {
        let test = test_with(&[("fetch", "a.csv"), ("nowhere.csv", "b.csv")], &[]);
        let err = plan(FETCH, &[], &test).unwrap_err();
        assert!(err.contains("'nowhere.csv'"), "{err}");
        assert!(err.contains("neither a step nor"), "{err}");
    }

    #[test]
    fn a_fixtured_publish_step_is_refused() {
        let test = test_with(&[("fetch", "a.csv"), ("publish", "b.csv")], &[]);
        let err = plan(&format!("{FETCH}{PUBLISH}"), &[], &test).unwrap_err();
        assert!(err.contains("step 'publish'"), "{err}");
        assert!(err.contains("publishes"), "{err}");
    }

    #[test]
    fn a_break_reading_or_writing_a_url_refuses_the_test() {
        use crate::duckdb_lineage::recorded_steps::{URL_BARE, URL_COPY};
        use crate::introspect::test_reading;
        for (sql, said) in [
            (
                URL_BARE,
                "the break of fetch reads https://x.org/a.csv, which a test cannot reach",
            ),
            (
                URL_COPY,
                "the break of fetch writes s3://b/out.parquet, which a test must not reach",
            ),
        ] {
            let test = test_with(&[("fetch", "testdata/a.csv")], &[("fetch", sql)]);
            let err =
                test_reading::with(test_reading::recorded, || plan(FETCH, &[], &test)).unwrap_err();
            assert!(err.starts_with(said), "{err}");
        }
    }

    #[test]
    fn the_break_travels_with_its_placement() {
        let test = test_with(
            &[("fetch", "testdata/a.csv")],
            &[("fetch", "DELETE FROM fixture WHERE row = 1")],
        );
        let plan = plan(FETCH, &[], &test).unwrap();
        assert_eq!(
            plan.placements,
            [placement(
                "fetch",
                "fetch",
                "testdata/a.csv",
                "build/raw/a.csv",
                Some("DELETE FROM fixture WHERE row = 1")
            )]
        );
    }

    #[test]
    fn plan_test_fixtures_manifest_input_by_slot_name_or_path() {
        let yaml = "\
name: consumer
inputs:
  raw_orders:
    path: build/in/Orders.csv
  parts_dir:
    path: build/parts
    kind: directory
steps:
  - name: transform
    command: \"true\"
";
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());

        // 1. Match by exact input slot name.
        let by_slot = test_with(
            &[("raw_orders", "testdata/orders.csv")],
            &[("raw_orders", "DELETE FROM fixture WHERE id = 1;")],
        );
        let p = plan_test(&manifest, &graph, dir.path(), &by_slot).unwrap();
        assert!(p.removed_steps.is_empty(), "{:?}", p.removed_steps);
        assert_eq!(
            p.placements,
            [placement(
                "",
                "raw_orders",
                "testdata/orders.csv",
                "build/in/Orders.csv",
                Some("DELETE FROM fixture WHERE id = 1;")
            )]
        );

        // 2. Match by case-insensitive normalised input path.
        let by_path = test_with(&[("./build/in/orders.csv", "testdata/orders.csv")], &[]);
        let p = plan_test(&manifest, &graph, dir.path(), &by_path).unwrap();
        assert!(p.removed_steps.is_empty(), "{:?}", p.removed_steps);
        assert_eq!(
            p.placements,
            [placement(
                "",
                "./build/in/orders.csv",
                "testdata/orders.csv",
                "build/in/Orders.csv",
                None
            )]
        );

        // 3. Duplicate placement targeting the same input slot (slot name + path) is refused.
        let dup = test_with(
            &[
                ("raw_orders", "testdata/a.csv"),
                ("build/in/orders.csv", "testdata/b.csv"),
            ],
            &[],
        );
        let err = plan_test(&manifest, &graph, dir.path(), &dup).unwrap_err();
        assert!(
            err.contains("raw_orders") && err.contains("already has a fixture"),
            "{err}"
        );

        // 4. Directory input slot is refused for file fixtures.
        let dir_input = test_with(&[("parts_dir", "testdata/part.parquet")], &[]);
        let err = plan_test(&manifest, &graph, dir.path(), &dir_input).unwrap_err();
        assert!(
            err.contains("parts_dir") && err.contains("directory"),
            "{err}"
        );
    }

    fn write_protocol(dir: &Path, yaml: &str, files: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("arcform.yaml"), yaml).unwrap();
        for (rel, body) in files {
            let full = dir.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
    }

    #[test]
    fn plan_test_live_child_refuses_ingress_remote_sql_remote_hooks_and_escape_writes() {
        use crate::duckdb_lineage::recorded_steps::{RANGE, URL_BARE, URL_COPY};
        use crate::introspect::test_reading;

        // 1. Child with op.ingress() is refused.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let child = root.path().join("child");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: call_child\n    op: run_protocol@1\n    with:\n      protocol: ../child\n",
                &[],
            );
            write_protocol(&child, &format!("name: child\nsteps:\n{FETCH}"), &[]);
            let manifest = Manifest::load(&parent).unwrap();
            let graph = AssetGraph::build(&manifest, &parent);
            let err = plan_test(&manifest, &graph, &parent, &test_with(&[], &[])).unwrap_err();
            assert!(
                err.contains("call_child") && err.contains("http_fetch"),
                "{err}"
            );
        }

        // 2. Child SQL step reading remote URL is refused.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let child = root.path().join("child");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: call_child\n    op: run_protocol@1\n    with:\n      protocol: ../child\n",
                &[],
            );
            write_protocol(
                &child,
                "name: child\nsteps:\n  - name: load\n    sql: load.sql\n",
                &[("load.sql", URL_BARE)],
            );
            let err = test_reading::with(test_reading::recorded, || {
                let manifest = Manifest::load(&parent).unwrap();
                let graph = AssetGraph::build(&manifest, &parent);
                plan_test(&manifest, &graph, &parent, &test_with(&[], &[]))
            })
            .unwrap_err();
            assert!(err.contains("https://x.org/a.csv"), "{err}");
        }

        // 3. Child SQL step writing remote URL is refused.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let child = root.path().join("child");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: call_child\n    op: run_protocol@1\n    with:\n      protocol: ../child\n",
                &[],
            );
            write_protocol(
                &child,
                "name: child\nsteps:\n  - name: export\n    sql: export.sql\n",
                &[("export.sql", URL_COPY)],
            );
            let err = test_reading::with(test_reading::recorded, || {
                let manifest = Manifest::load(&parent).unwrap();
                let graph = AssetGraph::build(&manifest, &parent);
                plan_test(&manifest, &graph, &parent, &test_with(&[], &[]))
            })
            .unwrap_err();
            assert!(err.contains("s3://b/out.parquet"), "{err}");
        }

        // 4. Child sql: hook reading/writing remote URL is refused.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let child = root.path().join("child");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: call_child\n    op: run_protocol@1\n    with:\n      protocol: ../child\n",
                &[],
            );
            write_protocol(
                &child,
                "name: child\nhooks:\n  on_init:\n    name: setup\n    sql: hook.sql\nsteps:\n  - name: s\n    command: \"true\"\n",
                &[("hook.sql", URL_BARE)],
            );
            let err = test_reading::with(test_reading::recorded, || {
                let manifest = Manifest::load(&parent).unwrap();
                let graph = AssetGraph::build(&manifest, &parent);
                plan_test(&manifest, &graph, &parent, &test_with(&[], &[]))
            })
            .unwrap_err();
            assert!(
                err.contains("hook 'on_init'") && err.contains("https://x.org/a.csv"),
                "{err}"
            );
        }

        // 5. Child sql: hook writing outside child folder is refused.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let child = root.path().join("child");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: call_child\n    op: run_protocol@1\n    with:\n      protocol: ../child\n",
                &[],
            );
            write_protocol(
                &child,
                "name: child\nhooks:\n  on_exit:\n    name: dump\n    sql: hook.sql\nsteps:\n  - name: s\n    command: \"true\"\n",
                &[("hook.sql", "COPY (SELECT 1 AS x) TO '../escape.csv';")],
            );
            let manifest = Manifest::load(&parent).unwrap();
            let graph = AssetGraph::build(&manifest, &parent);
            let err = plan_test(&manifest, &graph, &parent, &test_with(&[], &[])).unwrap_err();
            assert!(
                err.contains("hook 'on_exit'") && err.contains("../escape.csv"),
                "{err}"
            );
        }

        // 6. Child kept step produces: outside child folder is refused.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let child = root.path().join("child");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: call_child\n    op: run_protocol@1\n    with:\n      protocol: ../child\n",
                &[],
            );
            write_protocol(
                &child,
                "name: child\nsteps:\n  - name: export\n    op: parquet_export@1\n    with:\n      input: t\n      dest: ../escape.parquet\n",
                &[],
            );
            let manifest = Manifest::load(&parent).unwrap();
            let graph = AssetGraph::build(&manifest, &parent);
            let err = plan_test(&manifest, &graph, &parent, &test_with(&[], &[])).unwrap_err();
            assert!(
                err.contains("step 'export'") && err.contains("../escape.parquet"),
                "{err}"
            );
        }

        // 7. Child non-DuckDB engine holding SQL is refused.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let child = root.path().join("child");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: call_child\n    op: run_protocol@1\n    with:\n      protocol: ../child\n",
                &[],
            );
            write_protocol(
                &child,
                "name: child\nengine: postgres\nsteps:\n  - name: m\n    sql: m.sql\n",
                &[("m.sql", "CREATE TABLE t AS SELECT 1 AS k;")],
            );
            let manifest = Manifest::load(&parent).unwrap();
            let graph = AssetGraph::build(&manifest, &parent);
            let err = plan_test(&manifest, &graph, &parent, &test_with(&[], &[])).unwrap_err();
            assert!(err.contains("postgres"), "{err}");
        }

        // 8. Cycle detection refuses A -> B -> A, while diamond calls to the same child succeed.
        {
            let root = tempfile::tempdir().unwrap();
            let a = root.path().join("a");
            let b = root.path().join("b");
            write_protocol(
                &a,
                "name: a\nsteps:\n  - name: call_b\n    op: run_protocol@1\n    with:\n      protocol: ../b\n",
                &[],
            );
            write_protocol(
                &b,
                "name: b\nsteps:\n  - name: call_a\n    op: run_protocol@1\n    with:\n      protocol: ../a\n",
                &[],
            );
            let manifest = Manifest::load(&a).unwrap();
            let graph = AssetGraph::build(&manifest, &a);
            let err = plan_test(&manifest, &graph, &a, &test_with(&[], &[])).unwrap_err();
            assert!(err.contains("cycle"), "{err}");
        }
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            let left = root.path().join("left");
            let right = root.path().join("right");
            let shared = root.path().join("shared");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: l\n    op: run_protocol@1\n    with:\n      protocol: ../left\n  - name: r\n    op: run_protocol@1\n    with:\n      protocol: ../right\n",
                &[],
            );
            write_protocol(
                &left,
                "name: left\nsteps:\n  - name: s\n    op: run_protocol@1\n    with:\n      protocol: ../shared\n",
                &[],
            );
            write_protocol(
                &right,
                "name: right\nsteps:\n  - name: s\n    op: run_protocol@1\n    with:\n      protocol: ../shared\n",
                &[],
            );
            write_protocol(
                &shared,
                &format!("name: shared\nsteps:\n  - name: gen\n    sql: gen.sql\n{PUBLISH}"),
                &[("gen.sql", RANGE)],
            );
            let plan = test_reading::with(test_reading::recorded, || {
                let manifest = Manifest::load(&parent).unwrap();
                let graph = AssetGraph::build(&manifest, &parent);
                plan_test(&manifest, &graph, &parent, &test_with(&[], &[]))
            })
            .unwrap();
            assert!(plan.removed_steps.is_empty());
        }

        // 9. Unfixtured registry ref is refused cleanly with suggestion to fixture the step.
        {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("parent");
            write_protocol(
                &parent,
                "name: parent\nsteps:\n  - name: reg\n    op: run_protocol@1\n    with:\n      protocol: org/child@v1\n",
                &[],
            );
            let manifest = Manifest::load(&parent).unwrap();
            let graph = AssetGraph::build(&manifest, &parent);
            let err = plan_test(&manifest, &graph, &parent, &test_with(&[], &[])).unwrap_err();
            assert!(err.contains("registry") && err.contains("fixture"), "{err}");
        }

        // 10. Nested child (A -> B -> C) recursively inspects C and refuses C's http_fetch.
        {
            let root = tempfile::tempdir().unwrap();
            let a = root.path().join("a");
            let b = root.path().join("b");
            let c = root.path().join("c");
            write_protocol(
                &a,
                "name: a\nsteps:\n  - name: call_b\n    op: run_protocol@1\n    with:\n      protocol: ../b\n",
                &[],
            );
            write_protocol(
                &b,
                "name: b\nsteps:\n  - name: call_c\n    op: run_protocol@1\n    with:\n      protocol: ../c\n",
                &[],
            );
            write_protocol(&c, &format!("name: c\nsteps:\n{FETCH}"), &[]);
            let manifest = Manifest::load(&a).unwrap();
            let graph = AssetGraph::build(&manifest, &a);
            let err = plan_test(&manifest, &graph, &a, &test_with(&[], &[])).unwrap_err();
            assert!(
                err.contains("call_b") && err.contains("call_c") && err.contains("http_fetch"),
                "{err}"
            );
        }
    }

    #[test]
    fn plan_test_fixtured_run_protocol_step_removes_step_and_allows_ingress_in_child() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("parent");
        let child = root.path().join("child");
        write_protocol(
            &parent,
            "\
name: parent
steps:
  - name: sub
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/raw/a.csv: build/child_a.csv
  - name: reg
    op: run_protocol@1
    with:
      protocol: org/remote_child@v1
      outputs:
        build/a.csv: build/reg_a.csv
",
            &[],
        );
        // Child uses http_fetch@1, which would fail live child inspection if not fixtured.
        write_protocol(
            &child,
            &format!("name: child\noutputs: [build/raw/a.csv]\nsteps:\n{FETCH}"),
            &[],
        );

        let manifest = Manifest::load(&parent).unwrap();
        let graph = AssetGraph::build(&manifest, &parent);
        let test = test_with(
            &[
                ("sub", "testdata/child_a.csv"),
                ("reg", "testdata/reg_a.csv"),
            ],
            &[],
        );
        let plan = plan_test(&manifest, &graph, &parent, &test).unwrap();
        assert_eq!(plan.removed_steps, ["sub", "reg"]);
        assert_eq!(
            plan.placements,
            [
                placement(
                    "sub",
                    "sub",
                    "testdata/child_a.csv",
                    "build/child_a.csv",
                    None
                ),
                placement("reg", "reg", "testdata/reg_a.csv", "build/reg_a.csv", None),
            ]
        );

        // Multi-output run_protocol@1 requires each output path keyed before skipping child.
        let multi_parent = root.path().join("multi_parent");
        write_protocol(
            &multi_parent,
            "\
name: multi_parent
steps:
  - name: sub
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/a.csv: build/out_a.csv
        build/b.csv: build/out_b.csv
",
            &[],
        );
        let multi_manifest = Manifest::load(&multi_parent).unwrap();
        let multi_graph = AssetGraph::build(&multi_manifest, &multi_parent);
        let partial = test_with(&[("build/out_a.csv", "testdata/a.csv")], &[]);
        let err = plan_test(&multi_manifest, &multi_graph, &multi_parent, &partial).unwrap_err();
        assert!(err.contains("build/out_b.csv"), "{err}");

        let complete = test_with(
            &[
                ("build/out_a.csv", "testdata/a.csv"),
                ("build/out_b.csv", "testdata/b.csv"),
            ],
            &[],
        );
        let multi_plan =
            plan_test(&multi_manifest, &multi_graph, &multi_parent, &complete).unwrap();
        assert_eq!(multi_plan.removed_steps, ["sub"]);
    }

    #[test]
    fn plan_test_input_slot_is_not_shadowed_by_table_of_same_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("load.sql"),
            "CREATE TABLE codes AS SELECT * FROM read_csv('build/in/codes.csv');\n",
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(
            "\
name: consumer
inputs:
  codes:
    path: build/in/codes.csv
steps:
  - name: load
    sql: load.sql
",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let test = test_with(&[("codes", "fixtures/codes.csv")], &[]);
        let p = plan_test(&manifest, &graph, dir.path(), &test).unwrap();
        assert!(p.removed_steps.is_empty(), "{:?}", p.removed_steps);
        assert_eq!(
            p.placements,
            [placement(
                "",
                "codes",
                "fixtures/codes.csv",
                "build/in/codes.csv",
                None
            )]
        );
    }

    // A hook and a break of a Protocol arc runs on another engine are DuckDB SQL: they run
    // on the Protocol's own DuckDB database, so DuckDB is asked how to read them.
    #[test]
    fn a_runnable_non_duckdb_protocols_hook_and_break_are_read_as_duckdb() {
        use crate::duckdb_lineage::Refusal;
        use crate::introspect::test_reading;
        use std::cell::RefCell;
        use std::rc::Rc;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("hook.sql"),
            "CREATE TABLE h AS SELECT 1 AS k;\n",
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: t\nengine: postgres\nhooks:\n  on_init:\n    name: setup\n    sql: hook.sql\nsteps:\n  - name: s\n    command: \"true\"\n",
        )
        .unwrap();
        let test = test_with(&[], &[("s", "DELETE FROM fixture WHERE row = 1;")]);
        let asked = Rc::new(RefCell::new(Vec::<String>::new()));
        let seen = Rc::clone(&asked);
        let planned = test_reading::with(
            move |sql| {
                seen.borrow_mut().push(sql.to_string());
                Err(Refusal::NotStarted {
                    program: "duckdb".into(),
                    reason: "not in this test".into(),
                })
            },
            || {
                let graph = AssetGraph::build(&manifest, dir.path());
                plan_test(&manifest, &graph, dir.path(), &test)
            },
        );
        assert!(planned.is_ok(), "{:?}", planned.err());
        let asked = asked.borrow();
        assert!(
            asked.iter().any(|sql| sql.contains("CREATE TABLE h")),
            "the hook was not read as DuckDB SQL: {asked:?}"
        );
        assert!(
            asked.iter().any(|sql| sql.contains("DELETE FROM fixture")),
            "the break was not read as DuckDB SQL: {asked:?}"
        );
    }

    const APP_DB: &str =
        "connections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    port: 9\n";
    const RECENT: &str = "  - name: recent_orders\n    sql: recent.sql\n    connection: app_db\n";
    const RECENT_SQL: &str = "SELECT id, amount FROM public.orders WHERE amount > 0";

    /// Plan `test` against `manifest` (a whole `arcform.yaml`), with `files` beside it.
    fn plan_manifest(
        manifest: &str,
        files: &[(&str, &str)],
        test: &ProtocolTest,
    ) -> std::result::Result<TestPlan, String> {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        let manifest = Manifest::from_yaml_str(manifest).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        plan_test(&manifest, &graph, dir.path(), test)
    }

    fn table_placement(step: &str, key: &str, fixture: &str, dest: &str, table: &str) -> Placement {
        Placement {
            table_target: Some(table.into()),
            ..placement(step, key, fixture, dest, None)
        }
    }

    #[test]
    fn unfixtured_remote_connection_step_refuses_test() {
        let yaml = format!("name: t\n{APP_DB}steps:\n{RECENT}");
        let err =
            plan_manifest(&yaml, &[("recent.sql", RECENT_SQL)], &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "step 'recent_orders' runs its query on connection 'app_db', which a test cannot \
             reach; give the step a table fixture under fixtures:"
        );

        // The implicit connection of a top-level engine: is named by that engine.
        let yaml =
            "name: t\nengine: postgres\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n";
        let err =
            plan_manifest(yaml, &[("recent.sql", RECENT_SQL)], &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "step 'recent_orders' runs its query on the engine: postgres database, which a test \
             cannot reach; give the step a table fixture under fixtures:"
        );
    }

    #[test]
    fn a_duckdb_step_reading_a_remote_connection_without_a_fixture_refuses_test() {
        let yaml = format!("name: t\n{APP_DB}steps:\n  - name: copy\n    sql: copy.sql\n");
        let sql = "CREATE TABLE local_orders AS SELECT * FROM app_db.public.orders;\n";
        let err = plan_manifest(&yaml, &[("copy.sql", sql)], &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "step 'copy' reads app_db.public.orders on connection 'app_db', which a test cannot \
             reach; give the step a table fixture under fixtures:"
        );
        // It makes one table from the connection, so a table fixture stands in for it.
        let plan = plan_manifest(
            &yaml,
            &[("copy.sql", sql)],
            &test_with(&[("copy", "testdata/orders.csv")], &[]),
        )
        .unwrap();
        assert_eq!(
            plan.placements,
            [table_placement(
                "copy",
                "copy",
                "testdata/orders.csv",
                ".arc-test/fixtures/copy.csv",
                "local_orders"
            )]
        );
    }

    #[test]
    fn plan_test_live_child_refuses_exceeding_max_subflow_depth() {
        let root = tempfile::tempdir().unwrap();
        // Build a chain p0 -> p1 -> ... -> p17 (17 nested hops exceeds MAX_SUBFLOW_DEPTH = 16).
        let total_hops = MAX_SUBFLOW_DEPTH + 1;
        for i in 0..total_hops {
            let dir = root.path().join(format!("p{i}"));
            let next = format!("../p{}", i + 1);
            write_protocol(
                &dir,
                &format!(
                    "name: p{i}\nsteps:\n  - name: next\n    op: run_protocol@1\n    with:\n      protocol: {next}\n"
                ),
                &[],
            );
        }
        let leaf = root.path().join(format!("p{total_hops}"));
        write_protocol(
            &leaf,
            &format!("name: p{total_hops}\nsteps:\n  - name: ok\n    command: \"true\"\n"),
            &[],
        );

        let p0 = root.path().join("p0");
        let manifest = Manifest::load(&p0).unwrap();
        let graph = AssetGraph::build(&manifest, &p0);
        let err = plan_test(&manifest, &graph, &p0, &test_with(&[], &[])).unwrap_err();
        assert!(
            err.contains("maximum subflow nesting depth") && err.contains("16"),
            "{err}"
        );

        // Starting from p1 (16 hops to p17) stays within MAX_SUBFLOW_DEPTH and succeeds.
        let p1 = root.path().join("p1");
        let m1 = Manifest::load(&p1).unwrap();
        let g1 = AssetGraph::build(&m1, &p1);
        let ok_plan = plan_test(&m1, &g1, &p1, &test_with(&[], &[])).unwrap();
        assert!(ok_plan.removed_steps.is_empty());
    }

    #[test]
    fn a_duckdb_step_writing_a_remote_connection_refuses_test() {
        let yaml = format!(
            "name: t\n{}steps:\n  - name: push\n    sql: push.sql\n",
            APP_DB.replace("port: 9\n", "port: 9\n    read_only: false\n")
        );
        let sql = "INSERT INTO app_db.public.orders SELECT 1 AS id;\n";
        let err = plan_manifest(&yaml, &[("push.sql", sql)], &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "step 'push' writes app_db.public.orders on connection 'app_db', which a test must \
             not reach"
        );
        // A fixture cannot stand in for a step that writes to the connection.
        let err = plan_manifest(
            &yaml,
            &[("push.sql", sql)],
            &test_with(&[("push", "x.csv")], &[]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "fixture 'push': step 'push' writes app_db.public.orders on connection 'app_db', and \
             a fixture cannot stand in for a step that writes to a connection"
        );
    }

    #[test]
    fn a_check_or_measure_on_a_remote_connection_refuses_test() {
        for kind in ["check: q.sql\n    risk: r", "measure: q.sql"] {
            let yaml = format!(
                "name: t\n{APP_DB}steps:\n  - name: q\n    {kind}\n    connection: app_db\n"
            );
            let files = [("q.sql", "SELECT id FROM orders WHERE amount < 0")];
            let err = plan_manifest(&yaml, &files, &test_with(&[], &[])).unwrap_err();
            assert_eq!(
                err,
                "step 'q' runs its query on connection 'app_db', which a test cannot reach; a \
                 fixture cannot stand in for a check or a measure",
                "{kind}"
            );
        }
        // A check in DuckDB SQL naming a table on the connection is refused the same way.
        let yaml = format!("name: t\n{APP_DB}steps:\n  - name: q\n    check: q.sql\n    risk: r\n");
        let files = [("q.sql", "SELECT id FROM app_db.orders WHERE amount < 0")];
        let err = plan_manifest(&yaml, &files, &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "step 'q' reads app_db.orders on connection 'app_db', which a test cannot reach; a \
             fixture cannot stand in for a check or a measure"
        );
    }

    #[test]
    fn remote_connection_hook_always_refuses_test() {
        let yaml = format!(
            "name: t\n{APP_DB}hooks:\n  on_init:\n    name: setup\n    sql: hook.sql\nsteps:\n{RECENT}"
        );
        let files = [
            (
                "hook.sql",
                "CREATE TABLE seen AS SELECT count(*) AS n FROM app_db.orders;\n",
            ),
            ("recent.sql", RECENT_SQL),
        ];
        // Even with every step on the connection fixtured, the hook still reaches it.
        let test = test_with(&[("recent_orders", "testdata/recent.csv")], &[]);
        let err = plan_manifest(&yaml, &files, &test).unwrap_err();
        assert_eq!(
            err,
            "hook 'on_init' reads app_db.orders on connection 'app_db', which a test cannot \
             reach; a test cannot give a hook a fixture"
        );
    }

    #[test]
    fn local_sqlite_connection_outside_folder_refuses_test() {
        let step = "steps:\n  - name: s\n    command: \"true\"\n";
        for path in ["../outside.sqlite", "/var/outside.sqlite"] {
            let yaml = format!(
                "name: t\nconnections:\n  ext:\n    type: sqlite\n    path: {path}\n{step}"
            );
            let err = plan_manifest(&yaml, &[], &test_with(&[], &[])).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "connection 'ext' opens {path}, outside the Protocol's folder, which a test \
                     must not reach; keep its files inside the folder"
                )
            );
        }
        let yaml = format!(
            "name: t\nconnections:\n  ext:\n    type: sqlite\n    path: data/crm.sqlite\n{step}"
        );
        let plan = plan_manifest(&yaml, &[], &test_with(&[], &[])).unwrap();
        assert!(plan.removed_connections.is_empty());
        assert!(plan.writes.is_empty());
        // One written to is a path the run checks again in the copy.
        let yaml = yaml.replace(
            "path: data/crm.sqlite\n",
            "path: data/crm.sqlite\n    read_only: false\n",
        );
        let plan = plan_manifest(&yaml, &[], &test_with(&[], &[])).unwrap();
        assert_eq!(
            plan.writes,
            [Write {
                who: "connection 'ext'".into(),
                path: "data/crm.sqlite".into()
            }]
        );
    }

    #[test]
    fn a_ducklake_catalogue_with_its_prefix_stays_in_the_copy() {
        let step = "steps:\n  - name: s\n    command: \"true\"\n";
        for path in [
            "ducklake:meta.ducklake",
            "DuckLake:meta.ducklake",
            "meta.ducklake",
        ] {
            let yaml = format!(
                "name: t\nconnections:\n  lake:\n    type: ducklake\n    path: {path}\n{step}"
            );
            let plan = plan_manifest(&yaml, &[], &test_with(&[], &[])).unwrap();
            assert!(plan.removed_connections.is_empty(), "{path}");
        }
        let yaml = format!(
            "name: t\nconnections:\n  lake:\n    type: ducklake\n    path: ducklake:../meta.ducklake\n{step}"
        );
        let err = plan_manifest(&yaml, &[], &test_with(&[], &[])).unwrap_err();
        assert!(err.contains("outside the Protocol's folder"), "{err}");
    }

    #[test]
    fn table_fixture_replaces_single_table_remote_step() {
        let files = [("recent.sql", RECENT_SQL)];
        let yaml = format!("name: t\n{APP_DB}steps:\n{RECENT}");
        let plan = plan_manifest(
            &yaml,
            &files,
            &test_with(&[("recent_orders", "testdata/Recent.CSV")], &[]),
        )
        .unwrap();
        assert_eq!(plan.removed_steps, Vec::<String>::new());
        assert_eq!(
            plan.placements,
            [table_placement(
                "recent_orders",
                "recent_orders",
                "testdata/Recent.CSV",
                ".arc-test/fixtures/recent_orders.csv",
                "recent_orders"
            )]
        );
        assert_eq!(plan.removed_connections, ["app_db"]);
        assert!(!plan.engine_to_duckdb);

        // Keyed by the table it makes, spelt as the step writes it, under engine: postgres.
        let yaml = "name: t\nengine: postgres\nsteps:\n  - name: recent\n    sql: recent.sql\n";
        let files = [(
            "recent.sql",
            "-- the last week\nCREATE OR REPLACE TABLE analytics.Recent_Orders AS SELECT id FROM orders;\n",
        )];
        let plan = plan_manifest(
            yaml,
            &files,
            &test_with(&[("recent_orders", "testdata/recent.parquet")], &[]),
        )
        .unwrap();
        assert_eq!(
            plan.placements,
            [table_placement(
                "recent",
                "recent_orders",
                "testdata/recent.parquet",
                ".arc-test/fixtures/recent.parquet",
                "Recent_Orders"
            )]
        );
        assert!(plan.engine_to_duckdb);
        assert!(plan.removed_connections.is_empty());
    }

    #[test]
    fn the_engine_stays_while_a_step_runs_on_its_local_database() {
        // engine: sqlite with its file declared runs a kept step on that file, so the copy
        // keeps the engine.
        let yaml = "name: t\nengine: sqlite\nconnections:\n  sqlite:\n    type: sqlite\n    path: data/crm.sqlite\nsteps:\n  - name: people\n    sql: people.sql\n";
        let plan = plan_manifest(
            yaml,
            &[("people.sql", "SELECT name FROM people")],
            &test_with(&[], &[]),
        )
        .unwrap();
        assert!(!plan.engine_to_duckdb);
        assert!(plan.removed_connections.is_empty());
    }

    #[test]
    fn a_table_fixture_must_be_a_file_a_table_loads_from() {
        let yaml = format!("name: t\n{APP_DB}steps:\n{RECENT}");
        let err = plan_manifest(
            &yaml,
            &[("recent.sql", RECENT_SQL)],
            &test_with(&[("recent_orders", "testdata/recent.txt")], &[]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "fixture 'recent_orders': testdata/recent.txt is not a file a table can be loaded \
             from; a table fixture is a .csv, .tsv, .parquet, .json, .jsonl, .ndjson, .xlsx file"
        );
    }

    #[test]
    fn a_step_name_that_cannot_be_a_file_name_cannot_take_a_table_fixture() {
        let mut tried = Vec::new();
        for name in ["a/b", "..", ".", "a\\b"] {
            let yaml = format!(
                "name: t\n{APP_DB}steps:\n  - name: '{name}'\n    sql: recent.sql\n    connection: app_db\n"
            );
            // A name the manifest itself refuses never reaches a test.
            let Ok(manifest) = Manifest::from_yaml_str(&yaml) else {
                continue;
            };
            tried.push(name);
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("recent.sql"), RECENT_SQL).unwrap();
            let graph = AssetGraph::build(&manifest, dir.path());
            let test = test_with(&[(name, "x.csv")], &[]);
            let err = plan_test(&manifest, &graph, dir.path(), &test).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "fixture '{name}': the step name '{name}' cannot name a file in the test's \
                     copy; rename the step"
                )
            );
        }
        assert!(!tried.is_empty(), "the manifest refused every name");
        for name in ["", ".", "..", "a/b", "a\\b", "a\0b", "a\nb"] {
            assert!(!is_file_name(name), "{name:?}");
        }
        assert!(is_file_name("recent_orders"));
        assert!(is_file_name("it's"));
    }

    #[test]
    fn a_remote_step_making_more_than_one_table_cannot_take_a_fixture() {
        let yaml = format!("name: t\n{APP_DB}steps:\n  - name: copy\n    sql: copy.sql\n");
        let sql = "CREATE TABLE a AS SELECT * FROM app_db.orders;\nCREATE TABLE b AS SELECT * FROM app_db.customers;\n";
        let err = plan_manifest(
            &yaml,
            &[("copy.sql", sql)],
            &test_with(&[("copy", "x.csv")], &[]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "fixture 'copy': step 'copy' reads connection 'app_db', and a fixture stands in for \
             such a step only when it is a sql: step that makes exactly one table and writes \
             nothing else"
        );
    }

    #[test]
    fn table_fixture_refused_for_local_duckdb_table_step() {
        let yaml = "name: t\nsteps:\n  - name: make\n    sql: make.sql\n";
        let files = [("make.sql", "CREATE TABLE t AS SELECT * FROM local_orders;")];
        for key in ["make", "t"] {
            let err = plan_manifest(yaml, &files, &test_with(&[(key, "x.csv")], &[])).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "fixture '{key}': step 'make' makes the table t, and a fixture stands in for \
                     a file; give the fixture to the step that writes the file it reads"
                )
            );
        }
    }

    /// An operator that fetches and makes tables: one, and one with a second table.
    #[test]
    fn a_table_fixture_stands_in_for_each_table_of_a_fetching_operator() {
        let one = "name: t\nsteps:\n  - name: match\n    op: reconcile@1\n    with:\n      \
                   input: banks\n      output: ref.Matched\n      column: bank\n      \
                   service: https://names.example/api\n      threshold: 90\n";
        let two = format!("{one}      candidates: found\n");
        for key in ["match", "ref.matched"] {
            let plan =
                plan_manifest(one, &[], &test_with(&[(key, "testdata/m.csv")], &[])).unwrap();
            assert_eq!(plan.removed_steps, Vec::<String>::new());
            let placed = &plan.placements[0];
            assert_eq!(placed.dest, ".arc-test/fixtures/match.csv");
            assert_eq!(placed.table_target.as_deref(), Some("Matched"));
            assert_eq!(placed.table_schema, ["ref"]);
        }

        let both = [
            ("found", "testdata/f.csv"),
            ("ref.matched", "testdata/m.csv"),
        ];
        let plan = plan_manifest(&two, &[], &test_with(&both, &[])).unwrap();
        // In the fixtures' order, each numbered by its own table's place among the step's.
        let dests: Vec<&str> = plan.placements.iter().map(|p| p.dest.as_str()).collect();
        assert_eq!(
            dests,
            [
                ".arc-test/fixtures/match.1.csv",
                ".arc-test/fixtures/match.2.csv"
            ]
        );

        let refused = |fixtures: &[(&str, &str)]| {
            plan_manifest(&two, &[], &test_with(fixtures, &[])).unwrap_err()
        };
        let err = refused(&[("match", "testdata/m.csv")]);
        assert!(err.contains("makes 2 tables"), "{err}");
        assert!(err.contains("key a fixture by each table"), "{err}");
        let err = refused(&both[..1]);
        assert!(err.contains("but not for ref.Matched"), "{err}");
        let err = refused(&[]);
        assert!(err.contains("fetches data (reconcile)"), "{err}");

        // A step named after one of its tables: the name is that table's key.
        let plan = plan_manifest(
            &two.replace("name: match", "name: found"),
            &[],
            &test_with(&both, &[]),
        )
        .unwrap();
        let tables: Vec<Option<&str>> = plan
            .placements
            .iter()
            .map(|p| p.table_target.as_deref())
            .collect();
        assert_eq!(tables, [Some("found"), Some("Matched")]);
    }

    #[test]
    fn a_fixtured_step_naming_a_connection_runs_on_duckdb_under_another_engine() {
        // Every step names its connection, so none runs on the engine; the fixtured step
        // loses its connection: in the copy and would fall onto the engine's database.
        let yaml = format!(
            "name: t\nengine: postgres\n{APP_DB}steps:\n{RECENT}  - name: ids\n    check: ids.sql\n    risk: r\n"
        );
        let files = [
            ("recent.sql", RECENT_SQL),
            ("ids.sql", "SELECT * FROM recent_orders WHERE id IS NULL"),
        ];
        let plan = plan_manifest(
            &yaml,
            &files,
            &test_with(&[("recent_orders", "testdata/recent.csv")], &[]),
        )
        .unwrap();
        assert!(plan.engine_to_duckdb);
        assert_eq!(plan.removed_connections, ["app_db"]);
    }

    #[test]
    fn a_table_fixture_is_refused_when_a_kept_step_runs_on_a_local_engine() {
        let yaml = format!(
            "name: t\nengine: sqlite\nconnections:\n  sqlite:\n    type: sqlite\n    path: data/crm.sqlite\n  \
             app_db:\n    type: postgres\n    host: 127.0.0.1\n    port: 9\nsteps:\n  \
             - name: people\n    sql: people.sql\n{RECENT}"
        );
        let files = [
            ("people.sql", "SELECT name FROM people"),
            ("recent.sql", RECENT_SQL),
        ];
        let err = plan_manifest(
            &yaml,
            &files,
            &test_with(&[("recent_orders", "testdata/recent.csv")], &[]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "step 'recent_orders' has a table fixture, and in the test's copy it would run on \
             the engine: sqlite database, which step 'people' still runs on; name that step's \
             connection under connection: so the copy can run on DuckDB"
        );
        // With the local step naming its connection, the copy runs on DuckDB.
        let yaml = yaml.replace(
            "sql: people.sql\n",
            "sql: people.sql\n    connection: sqlite\n",
        );
        let plan = plan_manifest(
            &yaml,
            &files,
            &test_with(&[("recent_orders", "testdata/recent.csv")], &[]),
        )
        .unwrap();
        assert!(plan.engine_to_duckdb);
        assert_eq!(plan.removed_connections, ["app_db"]);
    }

    const REMOTE_LAKE: &str = "connections:\n  lake:\n    type: ducklake\n    path: lake/cat.ducklake\n    options:\n      data_path: s3://bucket/lake/\n";

    #[test]
    fn a_ducklake_with_remote_data_is_remote_to_a_test() {
        let yaml = format!("name: t\n{REMOTE_LAKE}steps:\n  - name: copy\n    sql: copy.sql\n");
        let sql = "CREATE TABLE local_t AS SELECT * FROM lake.t;\n";
        let err = plan_manifest(&yaml, &[("copy.sql", sql)], &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "step 'copy' reads lake/cat.ducklake on connection 'lake', which a test cannot \
             reach; give the step a table fixture under fixtures:"
        );
        // A table fixture stands in for it, and the copy leaves the connection out.
        let plan = plan_manifest(
            &yaml,
            &[("copy.sql", sql)],
            &test_with(&[("copy", "testdata/t.csv")], &[]),
        )
        .unwrap();
        assert_eq!(plan.removed_connections, ["lake"]);
        assert_eq!(plan.placements[0].table_target.as_deref(), Some("local_t"));
        // A hook reading it is refused.
        let yaml = format!(
            "name: t\n{REMOTE_LAKE}hooks:\n  on_exit:\n    name: count\n    sql: hook.sql\nsteps:\n  - name: s\n    command: \"true\"\n"
        );
        let err = plan_manifest(
            &yaml,
            &[("hook.sql", "SELECT count(*) FROM lake.t;\n")],
            &test_with(&[], &[]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "hook 'on_exit' reads lake.t on connection 'lake', which a test cannot reach; a test \
             cannot give a hook a fixture"
        );
    }

    #[test]
    fn a_ducklakes_local_data_path_is_held_inside_the_folder() {
        let lake = |data: &str, extra: &str| {
            format!(
                "name: t\nconnections:\n  lake:\n    type: ducklake\n    path: lake/cat.ducklake\n{extra}    \
                 options:\n      data_path: {data}\nsteps:\n  - name: s\n    command: \"true\"\n"
            )
        };
        let err = plan_manifest(&lake("../shared/", ""), &[], &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "connection 'lake' opens ../shared/, outside the Protocol's folder, which a test \
             must not reach; keep its files inside the folder"
        );
        let plan = plan_manifest(
            &lake("lake/data/", "    read_only: false\n"),
            &[],
            &test_with(&[], &[]),
        )
        .unwrap();
        assert!(plan.removed_connections.is_empty());
        let written: Vec<&str> = plan.writes.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(written, ["lake/cat.ducklake", "lake/data/"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_local_connection_file_linked_out_of_the_folder_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("crm.sqlite"), "").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("crm.sqlite"),
            dir.path().join("data/crm.sqlite"),
        )
        .unwrap();
        let manifest = Manifest::from_yaml_str(
            "name: t\nconnections:\n  crm:\n    type: sqlite\n    path: data/crm.sqlite\nsteps:\n  - name: s\n    command: \"true\"\n",
        )
        .unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let err = plan_test(&manifest, &graph, dir.path(), &test_with(&[], &[])).unwrap_err();
        assert_eq!(
            err,
            "connection 'crm' opens data/crm.sqlite, outside the Protocol's folder, which a \
             test must not reach; keep its files inside the folder"
        );
    }

    #[test]
    fn table_fixtures_landing_at_names_differing_only_in_case_are_refused() {
        let yaml = format!(
            "name: t\n{APP_DB}steps:\n  - name: Recent\n    sql: a.sql\n    connection: app_db\n  \
             - name: recent\n    sql: b.sql\n    connection: app_db\n"
        );
        let files = [
            ("a.sql", "CREATE TABLE first AS SELECT 1 AS id"),
            ("b.sql", "CREATE TABLE second AS SELECT 2 AS id"),
        ];
        // Different file types still share `.arc-test/steps/<step>.sql`.
        for second in ["b.csv", "b.parquet"] {
            let test = test_with(&[("Recent", "a.csv"), ("recent", second)], &[]);
            let err = plan_manifest(&yaml, &files, &test).unwrap_err();
            assert_eq!(
                err,
                "fixture 'recent': steps 'Recent' and 'recent' both have a table fixture, and \
                 their files in the test's copy would be the same on a disk that ignores case; \
                 rename one of the steps",
                "{second}"
            );
        }
        // Fixtures for files are held to the manifest's own case rules, as before.
        let steps = "  - name: Split\n    command: \"true\"\n    produces: [build/raw/a.csv]\n  \
                     - name: split\n    command: \"true\"\n    produces: [build/raw/b.csv]\n";
        let test = test_with(&[("Split", "a.csv"), ("split", "b.csv")], &[]);
        assert!(plan(steps, &[], &test).is_ok());

        // Two fixtures for files landing at paths that differ only in case are refused,
        // with advice that fits a file a step writes.
        let steps = "  - name: upper\n    command: \"true\"\n    produces: [build/raw/Data.csv]\n  \
                     - name: lower\n    command: \"true\"\n    produces: [build/raw/data.csv]\n";
        let test = test_with(&[("upper", "a.csv"), ("lower", "b.csv")], &[]);
        let err = plan(steps, &[], &test).unwrap_err();
        assert_eq!(
            err,
            "fixture 'lower' lands at build/raw/data.csv, the same file as fixture 'upper' on \
             a disk that ignores case; have the two steps write files whose names differ in \
             more than case"
        );

        // Two spellings of one path that also differ in case are the same file.
        let steps = "  - name: upper\n    command: \"true\"\n    produces: [./build/raw/Data.csv]\n  \
                     - name: lower\n    command: \"true\"\n    produces: [build/raw/data.csv]\n";
        let err = plan(steps, &[], &test).unwrap_err();
        assert_eq!(
            err,
            "fixture 'lower' lands at build/raw/data.csv, the same file as fixture 'upper' on \
             a disk that ignores case; have the two steps write files whose names differ in \
             more than case"
        );
    }

    #[test]
    fn a_schema_qualified_target_keeps_its_schema() {
        // A DuckDB step names the table with its schema; a passthrough step lands as the
        // last part of its target, as arc run lands it.
        let yaml = format!("name: t\n{APP_DB}steps:\n  - name: copy\n    sql: copy.sql\n");
        let sql = "CREATE TABLE analytics.Orders AS SELECT * FROM app_db.public.orders;\n";
        let plan = plan_manifest(
            &yaml,
            &[("copy.sql", sql)],
            &test_with(&[("copy", "t.csv")], &[]),
        )
        .unwrap();
        assert_eq!(plan.placements[0].table_target.as_deref(), Some("Orders"));
        assert_eq!(plan.placements[0].table_schema, ["analytics"]);

        // A quoted name holding a dot is one table, unqualified.
        let sql = "CREATE TABLE \"my.table\" AS SELECT * FROM app_db.public.orders;\n";
        let plan = plan_manifest(
            &yaml,
            &[("copy.sql", sql)],
            &test_with(&[("copy", "t.csv")], &[]),
        )
        .unwrap();
        assert_eq!(plan.placements[0].table_target.as_deref(), Some("my.table"));
        assert!(plan.placements[0].table_schema.is_empty());

        let yaml = format!("name: t\n{APP_DB}steps:\n{RECENT}");
        let sql = "CREATE TABLE analytics.recent AS SELECT id FROM orders";
        let plan = plan_manifest(
            &yaml,
            &[("recent.sql", sql)],
            &test_with(&[("recent_orders", "t.csv")], &[]),
        )
        .unwrap();
        assert_eq!(plan.placements[0].table_target.as_deref(), Some("recent"));
        assert!(plan.placements[0].table_schema.is_empty());

        // A bare query lands as its step's name, dots and all.
        let yaml = format!(
            "name: t\n{APP_DB}steps:\n  - name: orders.v2\n    sql: recent.sql\n    connection: app_db\n"
        );
        let plan = plan_manifest(
            &yaml,
            &[("recent.sql", RECENT_SQL)],
            &test_with(&[("orders.v2", "t.csv")], &[]),
        )
        .unwrap();
        assert_eq!(
            plan.placements[0].table_target.as_deref(),
            Some("orders.v2")
        );
        assert!(plan.placements[0].table_schema.is_empty());
        assert_eq!(plan.placements[0].dest, ".arc-test/fixtures/orders.v2.csv");
    }

    #[test]
    fn plan_refuses_unresolved_file_writes_in_break_and_hook_and_escaping_hook_paths() {
        let break_yaml = "\
name: t
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.org/a.csv
      out: data/a.csv
  - name: load
    sql: load.sql
";
        let load_sql = "CREATE TABLE orders AS SELECT * FROM read_csv('data/a.csv');\n";

        let break_err = plan_manifest(
            break_yaml,
            &[("load.sql", load_sql)],
            &test_with(
                &[("fetch", "t.csv")],
                &[("fetch", "COPY orders TO PROGRAM 'cat';")],
            ),
        )
        .expect_err("break with unresolved file write must be refused");
        assert!(
            break_err.contains("the break of fetch") && break_err.contains("statically"),
            "{break_err}"
        );

        let hook_write_yaml = "\
name: t
hooks:
  on_success:
    name: after
    sql: hooks/after.sql
steps:
  - name: load
    sql: load.sql
";
        let hook_write_err = plan_manifest(
            hook_write_yaml,
            &[
                ("load.sql", load_sql),
                ("hooks/after.sql", "COPY orders TO PROGRAM 'cat';\n"),
            ],
            &test_with(&[], &[]),
        )
        .expect_err("hook with unresolved file write must be refused");
        assert!(
            hook_write_err.contains("hook 'on_success'") && hook_write_err.contains("statically"),
            "{hook_write_err}"
        );

        let hook_escape_yaml = "\
name: t
hooks:
  on_init:
    name: init
    sql: ../outside.sql
steps:
  - name: load
    sql: load.sql
";
        let hook_escape_err = plan_manifest(
            hook_escape_yaml,
            &[("load.sql", load_sql)],
            &test_with(&[], &[]),
        )
        .expect_err("hook with escaping SQL path must be refused");
        assert!(
            hook_escape_err.contains("hook 'on_init'") && hook_escape_err.contains("outside"),
            "{hook_escape_err}"
        );
    }

    #[test]
    fn mongodb_read_requires_and_accepts_a_table_fixture() {
        let yaml = "\
name: t
connections:
  docs:
    type: mongodb
    host: db.example
    database: app
steps:
  - name: read_orders
    op: mongodb_read@1
    with:
      connection: docs
      collection: orders
      output: analytics.raw_orders
  - name: summarize
    sql: summarize.sql
";
        let files = &[(
            "summarize.sql",
            "CREATE TABLE summary AS SELECT count(*) AS n FROM analytics.raw_orders;\n",
        )];

        // Without a fixture, the step reading a remote MongoDB connection is refused.
        let err = plan_manifest(yaml, files, &test_with(&[], &[]))
            .expect_err("unfixtured mongodb_read step must be refused");
        assert!(
            err.contains("read_orders")
                && err.contains("connection 'docs'")
                && err.contains("fixtures:"),
            "{err}"
        );

        // With a fixture keyed by step name, it plans a table placement and drops `docs`.
        let by_step = plan_manifest(
            yaml,
            files,
            &test_with(&[("read_orders", "orders.csv")], &[]),
        )
        .unwrap();
        assert_eq!(by_step.removed_connections, ["docs"]);
        assert_eq!(by_step.placements.len(), 1);
        assert_eq!(
            by_step.placements[0].table_target.as_deref(),
            Some("raw_orders")
        );
        assert_eq!(by_step.placements[0].table_schema, ["analytics"]);
        assert_eq!(
            by_step.placements[0].dest,
            ".arc-test/fixtures/read_orders.csv"
        );

        // Keying by the declared output table name also works.
        let by_table = plan_manifest(
            yaml,
            files,
            &test_with(&[("analytics.raw_orders", "orders.parquet")], &[]),
        )
        .unwrap();
        assert_eq!(by_table.removed_connections, ["docs"]);
        assert_eq!(
            by_table.placements[0].table_target.as_deref(),
            Some("raw_orders")
        );
        assert_eq!(by_table.placements[0].table_schema, ["analytics"]);
    }
}
