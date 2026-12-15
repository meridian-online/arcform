//! Planning one test against the manifest: which steps its fixtures replace, which
//! steps never run, and whether anything left would reach the network.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::asset::{AssetGraph, StepAssets};
use crate::asset_kind::{AssetKind, is_remote};
use crate::manifest::{InputKind, Manifest, Step, normalize_declared_path};
use crate::operator::{Operator, RunProtocolConfig};
use crate::record::leaves_the_folder;
use crate::subflow::{MAX_SUBFLOW_DEPTH, ProtocolRef, parse_protocol_ref};

use super::ProtocolTest;

/// What a test changes in its copy of the Protocol before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TestPlan {
    /// Steps taken out of the copy's manifest, in manifest order: every fixtured step
    /// and every publishing step.
    pub removed_steps: Vec<String>,
    /// Fixture files to copy into place, in `fixtures:` order.
    pub placements: Vec<Placement>,
    /// Every path a kept step, a `sql:` hook or a break writes, relative to the Protocol's
    /// folder, with who writes it (`step 'x'`, `hook 'on_init'`, `the break of x`). Each
    /// is inside the folder as written; the run checks it again in the copy, where a
    /// copied link could still lead out.
    pub writes: Vec<Write>,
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
    /// The output it stands in for, relative to the Protocol's folder, spelt as the
    /// manifest declares it so the file lands where the step reading it looks.
    pub dest: String,
    /// The `break:` statements to run on it once placed, if any.
    pub statements: Option<String>,
}

/// What a `fixtures:` key resolved to.
enum FixtureTarget<'a> {
    Step {
        step: &'a Step,
        output: String,
        dest: String,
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
/// step with no fixture, a SQL step reading or writing a URL, or an unfixtured
/// `run_protocol` step whose local child (recursively) fails those invariants or is a
/// registry reference refuses the test.
///
/// Nothing a fixture or a step arc runs writes may land outside the folder: a fixture
/// whose output path, or a path a kept `sql:`, `check:`, `measure:` or `op:` step, a
/// `sql:` hook or a break writes, that is absolute or climbs above the folder refuses
/// the test. A `command:` step's writes are not seen.
///
/// `dir` is the Protocol's folder; every path in the plan is relative to it. Hooks are
/// not in the graph, so a `sql:` hook's file is read from it and refused the same way
/// when it reads or writes a URL; any other hook runs as written. A test's `break:`
/// statements are read and refused the same way.
pub(crate) fn plan_test(
    manifest: &Manifest,
    graph: &AssetGraph,
    dir: &Path,
    test: &ProtocolTest,
) -> std::result::Result<TestPlan, String> {
    let no_assets = StepAssets::default();
    let assets = |step: &Step| step_assets(graph, step, &no_assets);
    let file_outputs = |step: &Step| -> Vec<String> {
        let a = assets(step);
        a.produces
            .iter()
            .filter(|p| a.declared_kind.get(*p) == Some(&AssetKind::File))
            .cloned()
            .collect()
    };
    // A fixture cannot stand in for a publishing step, nor for one that makes a table.
    let refuse_unfixturable = |key: &str, step: &Step| -> std::result::Result<(), String> {
        if operator(step).is_some_and(|op| op.publishes()) {
            return Err(format!(
                "fixture '{key}': step '{}' publishes, and a publishing step never runs in a \
                 test; remove the fixture",
                step.name
            ));
        }
        let a = assets(step);
        if let Some(table) = a
            .produces
            .iter()
            .find(|p| a.declared_kind.get(*p) == Some(&AssetKind::Table))
        {
            return Err(format!(
                "fixture '{key}': step '{}' makes the table {}, and a fixture stands in for a \
                 file; give the fixture to the step that writes the file it reads",
                step.name,
                declared_case(a, table)
            ));
        }
        Ok(())
    };

    // Each fixtured step (with the lowercased outputs its fixtures stand in for) and each
    // fixtured input slot.
    let mut keyed: IndexMap<&str, BTreeSet<String>> = IndexMap::new();
    let mut keyed_inputs: BTreeSet<&str> = BTreeSet::new();
    let mut placements = Vec::new();
    for (key, fixture) in &test.fixtures {
        let target = if let Some(step) = manifest.steps.iter().find(|s| s.name == *key) {
            refuse_unfixturable(key, step)?;
            let output = match file_outputs(step).as_slice() {
                [one] => one.clone(),
                [] => {
                    return Err(format!(
                        "fixture '{key}': step '{key}' writes no file for a fixture to stand in for"
                    ));
                }
                many => {
                    let list: Vec<String> = many
                        .iter()
                        .map(|p| declared_case(assets(step), p))
                        .collect();
                    return Err(format!(
                        "fixture '{key}': step '{key}' writes {} files ({}); key a fixture by \
                         each output path instead",
                        many.len(),
                        list.join(", ")
                    ));
                }
            };
            let dest = declared_case(assets(step), &output);
            FixtureTarget::Step { step, output, dest }
        } else {
            let lowered = key.to_lowercase();
            let non_table_step = manifest.steps.iter().find(|s| {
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
                let dest = declared_case(a, &lowered);
                FixtureTarget::Step {
                    step,
                    output: lowered,
                    dest,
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
                .steps
                .iter()
                .find(|s| assets(s).produces.contains(&lowered))
            {
                refuse_unfixturable(key, step)?;
                return Err(format!(
                    "fixture '{key}': step '{}' makes the table {}, and a fixture stands in for a \
                     file; give the fixture to the step that writes the file it reads",
                    step.name,
                    declared_case(assets(step), &lowered)
                ));
            } else {
                return Err(format!(
                    "fixture '{key}' is neither a step nor a file a step writes or a declared input"
                ));
            }
        };

        let dest = match target {
            FixtureTarget::Step { step, output, dest } => {
                if leaves_the_folder(&dest) {
                    return Err(fixture_outside(key, &dest));
                }
                if !keyed.entry(&step.name).or_default().insert(output) {
                    return Err(format!(
                        "fixture '{key}': {dest} of step '{}' already has a fixture",
                        step.name
                    ));
                }
                dest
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
                dest
            }
        };
        placements.push(Placement {
            key: key.clone(),
            fixture: fixture.clone(),
            dest,
            statements: test.breaks.get(key).cloned(),
        });
    }

    // A fixtured step does not run, so every file it writes has to come from a fixture.
    for step in &manifest.steps {
        let Some(outputs) = keyed.get(step.name.as_str()) else {
            continue;
        };
        let a = assets(step);
        let missing: Vec<String> = file_outputs(step)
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
    inspect_protocol(
        manifest,
        graph,
        dir,
        Some(RemovalTracker {
            fixtured: &keyed,
            removed_steps: &mut removed_steps,
        }),
        &mut writes,
        &mut active_path,
        0,
    )?;

    // A break is SQL the engine runs too, so it is read and refused the same way.
    for (key, statements) in &test.breaks {
        let read = crate::introspect::read_sql_for_engine(statements, &manifest.engine);
        let assets = read.merged();
        let who = format!("the break of {key}");
        refuse_remote(
            &who,
            assets.inputs.into_iter(),
            assets.outputs.iter().cloned(),
        )?;
        for path in assets
            .outputs
            .iter()
            .filter(|p| is_path(assets.kinds.get(*p)))
        {
            keep_inside(&mut writes, &who, path.clone())?;
        }
    }

    Ok(TestPlan {
        removed_steps,
        placements,
        writes,
    })
}

fn step_assets<'a>(graph: &'a AssetGraph, step: &Step, empty: &'a StepAssets) -> &'a StepAssets {
    graph.steps.get(&step.name).unwrap_or(empty)
}

fn declared_case(assets: &StepAssets, lowered: &str) -> String {
    assets
        .declared_case
        .get(lowered)
        .and_then(|spellings| spellings.iter().next())
        .cloned()
        .unwrap_or_else(|| lowered.to_string())
}

struct RemovalTracker<'a> {
    fixtured: &'a IndexMap<&'a str, BTreeSet<String>>,
    removed_steps: &'a mut Vec<String>,
}

/// Inspect a Protocol's kept steps, `run_protocol` children (recursively), and `sql:` hooks
/// for offline and write-containment invariants.
fn inspect_protocol(
    manifest: &Manifest,
    graph: &AssetGraph,
    dir: &Path,
    mut removed: Option<RemovalTracker<'_>>,
    writes: &mut Vec<Write>,
    active_path: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> std::result::Result<(), String> {
    let empty_assets = StepAssets::default();
    for step in &manifest.steps {
        let op = operator(step);
        let is_fixtured = removed
            .as_ref()
            .is_some_and(|tracker| tracker.fixtured.contains_key(step.name.as_str()));
        if is_fixtured || op.is_some_and(|op| op.publishes()) {
            if let Some(tracker) = removed.as_mut() {
                tracker.removed_steps.push(step.name.clone());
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
        // A step DuckDB runs reads and writes what its SQL names; a URL there is the
        // network.
        let who = format!("step '{}'", step.name);
        let a = step_assets(graph, step, &empty_assets);
        if step.sql.is_some() || step.is_check() || step.is_measure() {
            refuse_remote(
                &who,
                a.reads.iter().map(|r| declared_case(a, r)),
                a.produces.iter().map(|p| declared_case(a, p)),
            )?;
        }
        // A path a step arc runs writes must stay in the copy. A `command:` step's writes
        // are its own: arc cannot see them, so what it declares is not held to this.
        if step.sql.is_some() || step.is_check() || step.is_measure() || step.op.is_some() {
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
        // A file that cannot be read is the run's to report, not the plan's.
        let Ok(sql) = std::fs::read_to_string(dir.join(path)) else {
            continue;
        };
        let read = crate::introspect::read_sql_for_engine(&sql, &manifest.engine);
        let assets = read.merged();
        let who = format!("hook '{slot}'");
        refuse_remote(
            &who,
            assets.inputs.into_iter(),
            assets.outputs.iter().cloned(),
        )?;
        for path in assets
            .outputs
            .iter()
            .filter(|p| is_path(assets.kinds.get(*p)))
        {
            keep_inside(writes, &who, path.clone())?;
        }
    }

    Ok(())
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
    child_manifest
        .refuse_engine_arc_cannot_run(false)
        .map_err(|e| {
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
    child_res.map_err(|e| {
        format!(
            "step '{}' (child protocol '{}'): {e}",
            step.name, child_manifest.name
        )
    })
}

/// Refuse the first URL in what `who` (`step 'x'`, `hook 'on_init'` or `the break of x`) reads, then in
/// what it writes.
fn refuse_remote(
    who: &str,
    mut reads: impl Iterator<Item = String>,
    mut writes: impl Iterator<Item = String>,
) -> std::result::Result<(), String> {
    if let Some(url) = reads.find(|r| is_remote(r)) {
        return Err(format!(
            "{who} reads {url}, which a test cannot reach; read it through a fetch step and \
             give that a fixture"
        ));
    }
    if let Some(url) = writes.find(|w| is_remote(w)) {
        return Err(format!("{who} writes {url}, which a test must not reach"));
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
fn operator(step: &Step) -> Option<&'static dyn Operator> {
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

    fn placement(key: &str, fixture: &str, dest: &str, statements: Option<&str>) -> Placement {
        Placement {
            key: key.into(),
            fixture: fixture.into(),
            dest: dest.into(),
            statements: statements.map(str::to_string),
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

    // A hook and a break of another engine's Protocol are read in that engine's dialect, and
    // DuckDB is not asked.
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
            "name: t\nengine: postgres\nhooks:\n  on_init:\n    name: setup\n    sql: hook.sql\nsteps:\n{MAKES_TABLE}"
        ))
        .unwrap();
        let test = test_with(&[], &[("t", "DELETE FROM t WHERE k::text ~ '^1';")]);
        let planned = test_reading::with(
            |_| panic!("a step of another engine must not be read by DuckDB"),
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
        let steps = FETCH.replace("build/raw/a.csv", "./raw/../../raw/a.csv");
        let err = plan(&steps, &[], &test_with(&[("fetch", "a.csv")], &[])).unwrap_err();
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
                placement("build/raw/a.csv", "x.csv", "build/raw/a.csv", None),
                placement("build/raw/b.csv", "y.csv", "build/raw/b.csv", None)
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
                placement("sub", "testdata/child_a.csv", "build/child_a.csv", None),
                placement("reg", "testdata/reg_a.csv", "build/reg_a.csv", None),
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
                "codes",
                "fixtures/codes.csv",
                "build/in/codes.csv",
                None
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
}
