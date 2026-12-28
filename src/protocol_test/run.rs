//! Running one test: a copy of the Protocol beside it, its manifest rewritten, its fixtures
//! placed, `arc run` on the copy as a child of this process, and the outcome read from the
//! child's exit, its `error:` line and the copy's run log.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_yaml::Value;

use crate::asset::AssetGraph;
use crate::asset_kind::AssetKind;
use crate::check::{BLOCK_ASSETS_FILE_ENV, ERROR_FILE_ENV, MEASURE_HISTORY_ENV};
use crate::contract::{CheckSection, Contract};
use crate::engine::Engine;
use crate::manifest::{MANIFEST_FILENAME, Manifest};
use crate::runner::{PUBLISH_ENV, strip_ansi};

use super::ProtocolTest;
use super::fixture::{RoundTrip, place};
use super::plan::{TestPlan, fixture_outside, plan_test, write_outside};

/// How one test came out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    Passed,
    /// `what` says what happened against what was expected; it may run to several lines.
    Failed {
        what: String,
    },
}

/// One test's name, risk and outcome, and how long it took.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TestResult {
    pub name: String,
    pub risk: String,
    pub outcome: Outcome,
    pub seconds: f64,
}

/// The name a test's inline check `n` (1-based) has as a step in the copy's manifest.
const CHECK_STEP_PREFIX: &str = "arc-test-check-";

/// Where in the copy the child `arc run` writes its error, through [`ERROR_FILE_ENV`].
const ERROR_FILE: &str = ".arc-test/error.txt";

/// Where in the copy the placed conditional-block assets map is written for
/// [`BLOCK_ASSETS_FILE_ENV`].
const BLOCK_ASSETS_FILE: &str = ".arc-test/block-assets.json";

/// The folder in the copy that holds the test's inline checks as files.
const CHECKS_DIR: &str = ".arc-test/checks";

/// The folder in the copy that holds the SQL of each step a table fixture stands in for.
const STEPS_DIR: &str = ".arc-test/steps";

/// The database a copy runs with when the manifest names none, so a test leaves nothing
/// in arc's data folder.
const TEST_DB: &str = "build/arc-test.duckdb";

/// How many of a failing test check's rows the failure shows.
const SAMPLE_LINES: usize = 5;

/// How long to wait, once the child `arc run` has exited, for the rest of what it printed.
const READER_GRACE: Duration = Duration::from_secs(2);

/// Run `test` against the Protocol in `dir`, whose manifest and asset graph are given, and
/// say whether it passed. Never panics on a run that failed early: a refusal, a copy that
/// could not be made and a run with no record are all failing outcomes.
pub(crate) fn run_test(
    dir: &Path,
    manifest: &Manifest,
    graph: &AssetGraph,
    test: &ProtocolTest,
    engine: &dyn Engine,
) -> TestResult {
    let started = Instant::now();
    let outcome = match judge(dir, manifest, graph, test, engine) {
        Ok(()) => Outcome::Passed,
        Err(what) => Outcome::Failed { what },
    };
    TestResult {
        name: test.name.clone(),
        risk: test.risk.clone(),
        outcome,
        seconds: started.elapsed().as_secs_f64(),
    }
}

/// `Ok` when `test` passes, else what went wrong.
fn judge(
    dir: &Path,
    manifest: &Manifest,
    graph: &AssetGraph,
    test: &ProtocolTest,
    engine: &dyn Engine,
) -> std::result::Result<(), String> {
    let plan = plan_test(manifest, graph, dir, test)?;
    let run = run_in_copy(dir, test, &plan, engine, false)?;
    let Some(expect) = &test.expect else {
        if let Some((n, check)) = &run.failed_check {
            return Err(check_failure(test, *n, check));
        }
        if let Some(message) = &run.failure {
            return Err(format!(
                "expected the run to succeed; it failed with: {message}"
            ));
        }
        if let Some((n, reason)) = &run.skipped_check {
            let query = test
                .checks
                .get(n - 1)
                .map(|q| q.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            return Err(format!("check {n} did not run ({reason}): {query}"));
        }
        return Ok(());
    };
    let text = &expect.fails_with;
    match &run.failure {
        None => Err(format!(
            "expected the run to fail with \"{text}\"; it succeeded"
        )),
        Some(message) if !message.contains(text.as_str()) => Err(format!(
            "expected the run to fail with \"{text}\"; it failed with: {message}"
        )),
        Some(_) => {
            // The break must be what makes the run fail: the same rewrite with no
            // statements must not fail with the same message.
            if plan.placements.iter().any(|p| p.statements.is_some()) {
                let control = run_in_copy(dir, test, &plan, engine, true)?;
                if control
                    .failure
                    .is_some_and(|message| message.contains(text.as_str()))
                {
                    return Err(format!(
                        "the control run, with the fixtures rewritten and no break, also \
                         failed with \"{text}\", so the failure does not come from the break"
                    ));
                }
            }
            Ok(())
        }
    }
}

/// `check <n> returned <k> rows: <query>`, then up to [`SAMPLE_LINES`] of its rows, one
/// per line and indented, cells joined by ` | `.
fn check_failure(test: &ProtocolTest, n: usize, check: &CheckSection) -> String {
    let query = test
        .checks
        .get(n - 1)
        .map(|q| q.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let mut what = format!("check {n} returned {} rows: {query}", check.rows_returned);
    for row in check.sample.iter().take(SAMPLE_LINES) {
        let cells: Vec<&str> = row.iter().map(|c| c.as_deref().unwrap_or("null")).collect();
        what.push_str("\n  ");
        what.push_str(&cells.join(" | "));
    }
    what
}

/// What one child run left.
struct ChildOutcome {
    /// arc's error, when it failed: the text of the file `ARC_TEST_ERROR_FILE` names, or,
    /// from a child that wrote none, the text after `error: ` on its standard error.
    failure: Option<String>,
    /// The first of the test's own checks that returned rows, with its number.
    failed_check: Option<(usize, CheckSection)>,
    /// The first of the test's own inline checks that was skipped instead of running,
    /// with its number and reason (naming the block whose condition said no when present).
    skipped_check: Option<(usize, String)>,
}

/// Make a fresh copy of the Protocol, set it up for `test` as `plan` says, run it, and
/// remove the copy. `control` places each broken fixture through the round trip with no
/// statements, as the control run does. `Err` is a refusal that fails the test.
fn run_in_copy(
    dir: &Path,
    test: &ProtocolTest,
    plan: &TestPlan,
    engine: &dyn Engine,
    control: bool,
) -> std::result::Result<ChildOutcome, String> {
    in_copy(
        dir,
        test,
        plan,
        engine,
        control,
        &|_| Ok(()),
        |copy, failure| ChildOutcome {
            failure,
            failed_check: failed_test_check(copy),
            skipped_check: skipped_test_check(copy),
        },
    )
}

/// [`run_in_copy`]'s work, for a caller that reads something else from the copy: `prepare`
/// changes the copy once its manifest is rewritten and its files are placed, and `read`
/// takes what it wants from the copy and the run's error before the copy is removed.
fn in_copy<T>(
    dir: &Path,
    test: &ProtocolTest,
    plan: &TestPlan,
    engine: &dyn Engine,
    control: bool,
    prepare: &dyn Fn(&Path) -> std::result::Result<(), String>,
    read: impl FnOnce(&Path, Option<String>) -> T,
) -> std::result::Result<T, String> {
    let dir = std::fs::canonicalize(dir)
        .map_err(|e| format!("the Protocol folder {} cannot be read: {e}", dir.display()))?;
    let copy = ProtocolCopy::make(&dir)?;
    // The plan refused a path written above the folder; a copied link can still lead out.
    for placement in &plan.placements {
        if !inside_copy(copy.path(), Path::new(&placement.dest)) {
            return Err(fixture_outside(&placement.key, &placement.dest));
        }
    }
    for write in &plan.writes {
        if !inside_copy(copy.path(), Path::new(&write.path)) {
            return Err(write_outside(&write.who, &write.path));
        }
    }
    rewrite_manifest(copy.path(), test, plan)?;
    for placement in &plan.placements {
        let round_trip = match (&placement.statements, control) {
            (None, _) => RoundTrip::None,
            (Some(_), false) => RoundTrip::Break,
            (Some(_), true) => RoundTrip::Control,
        };
        place(copy.path(), placement, &dir, engine, round_trip)?;
    }
    prepare(copy.path())?;
    let block_assets_file = if plan.placed_block_assets.is_empty() {
        None
    } else {
        let file = copy.path().join(BLOCK_ASSETS_FILE);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not write {BLOCK_ASSETS_FILE}: {e}"))?;
        }
        let encoded: std::collections::BTreeMap<&str, serde_json::Value> = plan
            .placed_block_assets
            .iter()
            .map(|(block, entry)| {
                let creates: Vec<(&str, &str)> = entry
                    .creates
                    .iter()
                    .map(|(name, kind)| {
                        let kind_str = match kind {
                            AssetKind::File => "file",
                            AssetKind::Directory => "directory",
                            AssetKind::Pattern => "pattern",
                            AssetKind::Table => "table",
                            AssetKind::Remote => "remote",
                        };
                        (name.as_str(), kind_str)
                    })
                    .collect();
                (
                    block.as_str(),
                    serde_json::json!({
                        "creates": creates,
                        "through_creates": &entry.through_creates,
                    }),
                )
            })
            .collect();
        let payload = serde_json::json!({
            "blocks": encoded,
            "drive_skips": plan.placed_assets_drive_skips,
        });
        let json = serde_json::to_string(&payload)
            .map_err(|e| format!("could not encode {BLOCK_ASSETS_FILE}: {e}"))?;
        std::fs::write(&file, json)
            .map_err(|e| format!("could not write {BLOCK_ASSETS_FILE}: {e}"))?;
        Some(file)
    };
    let history = test.measure_history.as_ref().map(|h| dir.join(h));
    let failure = run_child(
        copy.path(),
        &dir,
        test,
        history.as_deref(),
        block_assets_file.as_deref(),
    )?;
    Ok(read(copy.path(), failure))
}

/// What a run of some of a Protocol's steps over files put in their place left.
pub(super) struct KeptRun {
    /// arc's error, when the run failed.
    pub failure: Option<String>,
    /// The run's log; `None` when the run was refused before any step.
    pub log: Option<Contract>,
}

/// Run the steps `plan` leaves in a copy of the Protocol in `dir`, with its placements in
/// place. Every `check:` step warns in the copy, so one that returns rows does not stop
/// those after it; the hooks that follow a run, and the declared `outputs:` a run of some
/// steps does not make, are taken out. `params` are given to the run as `--param`. A path in the copy is given relative to the
/// Protocol's folder in what comes back.
pub(super) fn run_kept(
    dir: &Path,
    plan: &TestPlan,
    params: &IndexMap<String, String>,
    engine: &dyn Engine,
) -> std::result::Result<KeptRun, String> {
    let plain = ProtocolTest {
        name: String::new(),
        risk: String::new(),
        fixtures: Default::default(),
        breaks: Default::default(),
        expect: None,
        checks: Vec::new(),
        params: params.clone(),
        measure_history: None,
    };
    in_copy(
        dir,
        &plain,
        plan,
        engine,
        false,
        &only_checks,
        |copy, failure| {
            let inside = |text: String| text.replace(&format!("{}/", copy.display()), "");
            let log = crate::contract::newest_contract(&crate::contract::runs_dir(copy))
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|text| serde_json::from_str::<Contract>(&text).ok())
                .map(|mut log| {
                    for step in &mut log.steps {
                        step.status.error = step.status.error.take().map(inside);
                    }
                    log
                });
            KeptRun {
                failure: failure.map(inside),
                log,
            }
        },
    )
}

/// Rewrite the manifest in `copy` as [`run_kept`] runs it.
fn only_checks(copy: &Path) -> std::result::Result<(), String> {
    let cannot = |e: String| format!("the copy's {MANIFEST_FILENAME} could not be rewritten: {e}");
    let path = copy.join(MANIFEST_FILENAME);
    let text = std::fs::read_to_string(&path).map_err(|e| cannot(e.to_string()))?;
    let mut doc: Value = serde_yaml::from_str(&text).map_err(|e| cannot(e.to_string()))?;
    let map = doc
        .as_mapping_mut()
        .ok_or_else(|| cannot("it is not a mapping".into()))?;
    map.remove("outputs");
    if let Some(hooks) = map.get_mut("hooks").and_then(Value::as_mapping_mut) {
        for after in ["on_success", "on_failure", "on_exit"] {
            hooks.remove(after);
        }
    }
    let steps = map.get_mut("steps").and_then(Value::as_sequence_mut);
    for step in steps.map(|steps| each_leaf(steps)).into_iter().flatten() {
        if step.contains_key("check") {
            step.insert("severity".into(), "warn".into());
        }
    }
    let text = serde_yaml::to_string(&doc).map_err(|e| cannot(e.to_string()))?;
    std::fs::write(&path, text).map_err(|e| cannot(e.to_string()))
}

/// Each step of a manifest's `steps:` that runs something, as written: an entry that holds
/// no steps of its own, and each step a block holds.
fn each_leaf(steps: &mut [Value]) -> Vec<&mut serde_yaml::Mapping> {
    let mut out = Vec::new();
    for entry in steps.iter_mut() {
        let Some(map) = entry.as_mapping_mut() else {
            continue;
        };
        if map.get("steps").is_some_and(Value::is_sequence) {
            let inner = map.get_mut("steps").and_then(Value::as_sequence_mut);
            out.extend(
                inner
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_mapping_mut),
            );
        } else {
            out.push(map);
        }
    }
    out
}

/// A copy of a Protocol folder, removed when dropped, on every return path.
struct ProtocolCopy(PathBuf);

impl ProtocolCopy {
    /// Copy `dir` (absolute) into a new hidden sibling `.<folder>.arc-test-<random>`, so a
    /// path the Protocol reaches with `..` resolves to the same file from the copy. Leaves
    /// out `build/` and every database the manifest names (its `db:` and each target's
    /// `db:`), each with its `.wal`, so the copy starts with no state and no earlier run
    /// logs.
    fn make(dir: &Path) -> std::result::Result<ProtocolCopy, String> {
        let cannot = |e: std::io::Error| {
            format!(
                "a copy of the Protocol could not be made beside {}: {e}",
                dir.display()
            )
        };
        let (Some(parent), Some(folder)) = (dir.parent(), dir.file_name()) else {
            return Err(format!(
                "a copy of the Protocol could not be made: {} has no parent folder",
                dir.display()
            ));
        };
        let folder = folder.to_string_lossy();
        let mut attempt = 0u32;
        let copy = loop {
            let candidate = parent.join(format!(".{folder}.arc-test-{}", random_suffix(attempt)));
            match std::fs::create_dir(&candidate) {
                Ok(()) => break ProtocolCopy(candidate),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 16 => {
                    attempt += 1;
                }
                Err(e) => return Err(cannot(e)),
            }
        };
        let mut skip = vec![PathBuf::from("build")];
        // Every database the manifest names, its targets' included: a test runs on its own.
        // Also leave out arc-staged input entries recorded by prior `arc run --input` runs
        // (their metadata in `build/` is excluded too, so copying them would leave unrecorded
        // symlinks or stale external files inside the test copy).
        if let Ok(m) = Manifest::load(dir) {
            // The folders its recorded steps wrote, whose record is in `build/`: the
            // copy's own steps write them again.
            skip.extend(
                crate::owned_folder::unchanged_folders(dir, &m)
                    .iter()
                    .filter_map(|folder| normalise(folder)),
            );
            let dbs =
                m.db.iter()
                    .chain(m.targets.values().filter_map(|t| t.db.as_ref()));
            for db in dbs.filter_map(|db| normalise(Path::new(db))) {
                let mut wal = db.clone().into_os_string();
                wal.push(".wal");
                skip.push(PathBuf::from(wal));
                skip.push(db);
            }
            let staged = crate::subflow::recorded_staged_input_paths(dir, &m).map_err(|e| {
                format!(
                    "a copy of the Protocol could not be made beside {}: {e}",
                    dir.display()
                )
            })?;
            for rel in staged.into_iter().filter_map(|p| normalise(Path::new(&p))) {
                skip.push(rel);
            }
        }
        copy_tree(dir, copy.path(), Path::new(""), &skip).map_err(cannot)?;
        Ok(copy)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ProtocolCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A name part no other copy is likely to hold: this process, the clock and `attempt`.
fn random_suffix(attempt: u32) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{:x}{:x}{attempt}", std::process::id(), nanos & 0xffff_ffff)
}

/// Whether the relative `path` stays inside `copy`: not absolute, not reaching above it
/// with `..` (each `..` taking back the name before it, as `leaves_the_folder` reads a
/// path, so `models/../out.csv` stays inside), and not through a linked folder that
/// leads out of it. The deepest part of the path as written that exists (a dangling link
/// counts, and refuses) is resolved, links and `..` the way the system follows them, and
/// must lie under the copy.
pub(super) fn inside_copy(copy: &Path, path: &Path) -> bool {
    if normalise(path).is_none() {
        return false;
    }
    let path = clean(path);
    let Ok(root) = std::fs::canonicalize(copy) else {
        return false;
    };
    let full = root.join(&path);
    let Some(existing) = full.ancestors().find(|a| a.symlink_metadata().is_ok()) else {
        return false;
    };
    std::fs::canonicalize(existing).is_ok_and(|resolved| resolved.starts_with(&root))
}

/// The relative `path` read without the file system: each `.` dropped and each `..`
/// taking back the name before it, so `./models/../data.duckdb` is `data.duckdb`. `None`
/// when it is absolute, opens with `~`, or a `..` has nothing to take back, since it
/// then leaves the folder.
pub(super) fn normalise(path: &Path) -> Option<PathBuf> {
    if path.to_str().is_some_and(|s| s.starts_with('~')) {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// `path` without its `.` components, so `./data.duckdb` and `data.duckdb` compare equal.
fn clean(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

/// Copy everything under `from/relative` to `to/relative`, leaving out each path in
/// `skip` (relative to `from`). A symbolic link is copied as a link where the platform
/// has them, so a link to a folder above is not followed.
fn copy_tree(from: &Path, to: &Path, relative: &Path, skip: &[PathBuf]) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from.join(relative))? {
        let entry = entry?;
        let rel = relative.join(entry.file_name());
        if skip.contains(&rel) {
            continue;
        }
        let source = entry.path();
        let dest = to.join(&rel);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            std::fs::create_dir(&dest)?;
            copy_tree(from, to, &rel, skip)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(&source)?, &dest)?;
            #[cfg(not(unix))]
            std::fs::copy(&source, &dest).map(|_| ())?;
        } else {
            std::fs::copy(&source, &dest)?;
        }
    }
    Ok(())
}

/// Rewrite the copy's `arcform.yaml` as a YAML value, so every key it does not touch is
/// kept: take out the steps `plan` removes, append the test's inline checks as `error`
/// check steps carrying its risk, and give it a database of its own unless it names one
/// inside its folder: a `db:` that is absent, null, absolute or reaching above the folder
/// would be a database outside the copy, the user's own or one in arc's data folder.
///
/// A step a table fixture stands in for keeps its place, with its `sql:` swapped for
/// `.arc-test/steps/<step>.sql`, which loads each placed fixture into its table, and its
/// `connection:`, or its `op:` and `with:`, taken out. The remote connections `plan` names are taken out of
/// `connections:` (the key goes when none is left), and `engine:` becomes `duckdb` when
/// `plan` says so. A manifest with neither table fixtures nor connections is written as
/// it was before either existed.
fn rewrite_manifest(
    copy: &Path,
    test: &ProtocolTest,
    plan: &TestPlan,
) -> std::result::Result<(), String> {
    let cannot = |e: String| format!("the copy's {MANIFEST_FILENAME} could not be rewritten: {e}");
    let path = copy.join(MANIFEST_FILENAME);
    let text = std::fs::read_to_string(&path).map_err(|e| cannot(e.to_string()))?;
    let mut doc: Value = serde_yaml::from_str(&text).map_err(|e| cannot(e.to_string()))?;
    let Some(map) = doc.as_mapping_mut() else {
        return Err(cannot("it is not a mapping".into()));
    };
    // The database kept is named as `normalise` reads it, the same file the copy left out.
    // Both spellings must stay inside: a link before a `..` makes them differ.
    let own_db = map
        .get("db")
        .and_then(Value::as_str)
        .filter(|db| !db.trim().is_empty() && inside_copy(copy, Path::new(db)))
        .and_then(|db| normalise(Path::new(db)))
        .filter(|db| !db.as_os_str().is_empty() && inside_copy(copy, db));
    let db = own_db.map_or_else(
        || TEST_DB.to_string(),
        |db| db.to_string_lossy().into_owned(),
    );
    map.insert("db".into(), db.into());
    // A test never tells anyone: its webhook would report a run on fixtures as the real one.
    map.remove("notify");
    // A test runs on the copy's own database and the top-level settings: a target could
    // name a database outside the copy, require publishing, or share the test database
    // with the run on no target, which arc refuses.
    map.remove("targets");
    let Some(steps) = map.get_mut("steps").and_then(Value::as_sequence_mut) else {
        return Err(cannot("it has no list of steps".into()));
    };
    // A removed step goes wherever it is written, and a block left with no step goes too,
    // except a conditional (`only_if:`) block whose steps were replaced by fixtures: keep
    // it with a no-op placeholder step so its `only_if:` still runs in place, driving
    // `upstream_skipped` on a `false` answer and `yes_blocks` collision checks on `true`.
    let removed = |step: &Value| {
        let name = step.get("name").and_then(Value::as_str);
        name.is_some_and(|name| plan.removed_steps.iter().any(|r| r == name))
    };
    let mut existing_names: std::collections::HashSet<String> = steps
        .iter()
        .flat_map(|entry| {
            let inner = entry.get("steps").and_then(Value::as_sequence);
            std::iter::once(entry).chain(inner.into_iter().flatten())
        })
        .filter_map(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut placeholder_seq = 0usize;
    let emptied = |entry: &Value| {
        entry
            .get("steps")
            .and_then(Value::as_sequence)
            .is_some_and(|inner| inner.is_empty())
    };
    for entry in steps.iter_mut() {
        let block_name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let retain_placed_cond = entry.get("only_if").is_some()
            && entry.get("for_each").is_none()
            && block_name
                .as_deref()
                .is_some_and(|name| plan.placed_block_assets.contains_key(name));
        if let Some(inner) = entry.get_mut("steps").and_then(Value::as_sequence_mut) {
            inner.retain(|step| !removed(step));
            if inner.is_empty() && retain_placed_cond {
                let placeholder_name = loop {
                    placeholder_seq += 1;
                    let candidate = format!("arc-test-placed-{placeholder_seq}");
                    if existing_names.insert(candidate.clone()) {
                        break candidate;
                    }
                };
                let mut placeholder = serde_yaml::Mapping::new();
                placeholder.insert("name".into(), placeholder_name.into());
                placeholder.insert("command".into(), "true".into());
                inner.push(Value::Mapping(placeholder));
            }
        }
    }
    steps.retain(|entry| !removed(entry) && !emptied(entry));
    let mut loads: IndexMap<&str, String> = IndexMap::new();
    for placement in &plan.placements {
        let Some(target) = &placement.table_target else {
            continue;
        };
        let file = format!("{STEPS_DIR}/{}.sql", placement.step_name);
        if !inside_copy(copy, Path::new(&file)) {
            return Err(write_outside(
                &format!("the test's load of step '{}'", placement.step_name),
                &file,
            ));
        }
        std::fs::create_dir_all(copy.join(STEPS_DIR)).map_err(|e| cannot(e.to_string()))?;
        // A step that makes several tables has a fixture for each, loaded by the one file.
        let sql = loads.entry(&placement.step_name).or_default();
        sql.push_str(&table_fixture_sql(
            &placement.table_schema,
            target,
            &placement.dest,
        ));
        std::fs::write(copy.join(&file), &*sql).map_err(|e| cannot(e.to_string()))?;
        let Some(step) = each_leaf(steps)
            .into_iter()
            .find(|step| step.get("name").and_then(Value::as_str) == Some(&placement.step_name))
        else {
            return Err(cannot(format!("it has no step '{}'", placement.step_name)));
        };
        step.insert("sql".into(), file.into());
        for key in ["connection", "op", "with"] {
            step.remove(key);
        }
    }
    if !test.checks.is_empty() {
        std::fs::create_dir_all(copy.join(CHECKS_DIR)).map_err(|e| cannot(e.to_string()))?;
    }
    for (i, query) in test.checks.iter().enumerate() {
        let n = i + 1;
        let file = format!("{CHECKS_DIR}/check-{n}.sql");
        std::fs::write(copy.join(&file), query).map_err(|e| cannot(e.to_string()))?;
        let mut step = serde_yaml::Mapping::new();
        step.insert("name".into(), format!("{CHECK_STEP_PREFIX}{n}").into());
        step.insert("check".into(), file.into());
        step.insert("risk".into(), test.risk.clone().into());
        step.insert("severity".into(), "error".into());
        steps.push(Value::Mapping(step));
    }
    if !plan.removed_connections.is_empty() {
        let emptied = match map.get_mut("connections").and_then(Value::as_mapping_mut) {
            Some(connections) => {
                for name in &plan.removed_connections {
                    connections.remove(name.as_str());
                }
                connections.is_empty()
            }
            None => false,
        };
        if emptied {
            map.remove("connections");
        }
    }
    if plan.engine_to_duckdb {
        map.insert("engine".into(), "duckdb".into());
    }
    let text = serde_yaml::to_string(&doc).map_err(|e| cannot(e.to_string()))?;
    std::fs::write(&path, text).map_err(|e| cannot(e.to_string()))
}

/// The SQL that loads the placed table fixture `dest` (relative to the copy) into the
/// table `table`, qualified by `schema` when it is not empty: DuckDB reads the file by
/// its extension, and an `.xlsx` through `read_xlsx`. Every name part is quoted as one
/// identifier and the path as a literal, so neither can end the statement, and a table
/// named `orders.v2` stays one table. A qualified table's schema is made first if it is
/// not there, as the step the load replaces may have made it itself.
fn table_fixture_sql(schema: &[String], table: &str, dest: &str) -> String {
    let quote = |part: &String| format!("\"{}\"", part.replace('"', "\"\""));
    let mut sql = String::new();
    let mut name: Vec<String> = schema.iter().map(quote).collect();
    if !name.is_empty() {
        sql.push_str(&format!(
            "CREATE SCHEMA IF NOT EXISTS {};\n",
            name.join(".")
        ));
    }
    name.push(quote(&table.to_string()));
    let file = format!("'{}'", dest.replace('\'', "''"));
    let is_xlsx = Path::new(dest)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
    let from = if is_xlsx {
        format!("read_xlsx({file})")
    } else {
        file
    };
    sql.push_str(&format!(
        "CREATE OR REPLACE TABLE {} AS SELECT * FROM {from};\n",
        name.join(".")
    ));
    sql
}

/// Build the `arc run --force --no-publish --no-notify --source-dir <protocol_dir>` command
/// for `copy`, with `--param` overrides, `history`, and `error_file`. Without forcing
/// `ARCFORM_OFFLINE`, declared vetted DuckDB extensions and asset packs install as in
/// `arc run`, while `plan_test` enforces the offline data-fetch boundary statically and any
/// outer `ARCFORM_OFFLINE` setting still inherits naturally. Its failure is the text of
/// the file `ARC_TEST_ERROR_FILE` names, and its standard error is read only as the
/// fallback for a child that wrote no such file.
fn build_child_command(
    executable: &Path,
    copy: &Path,
    protocol_dir: &Path,
    test: &ProtocolTest,
    history: Option<&Path>,
    block_assets: Option<&Path>,
    error_file: &Path,
) -> std::process::Command {
    use std::process::{Command, Stdio};

    let mut command = Command::new(executable);
    command
        .args([
            "run",
            "--force",
            "--no-publish",
            "--no-notify",
            "--source-dir",
        ])
        .arg(protocol_dir);
    for (key, value) in &test.params {
        command.arg(format!("--param={key}={value}"));
    }
    command
        .current_dir(copy)
        .env("NO_COLOR", "1")
        .env(ERROR_FILE_ENV, error_file)
        .env_remove(PUBLISH_ENV)
        .env_remove(crate::manifest::TARGET_ENV)
        .env_remove(MEASURE_HISTORY_ENV)
        .env_remove(BLOCK_ASSETS_FILE_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(history) = history {
        command.env(MEASURE_HISTORY_ENV, history);
    }
    if let Some(block_assets) = block_assets {
        command.env(BLOCK_ASSETS_FILE_ENV, block_assets);
    }
    command
}

/// Spawn `arc run` on `copy` and report its failure from `ARC_TEST_ERROR_FILE` (falling back
/// to `error:` on stderr when that file is missing). Returns `Ok(None)` on exit 0,
/// `Ok(Some(message))` on non-zero exit, and `Err` when the child process could not start.
fn run_child(
    copy: &Path,
    protocol_dir: &Path,
    test: &ProtocolTest,
    history: Option<&Path>,
    block_assets: Option<&Path>,
) -> std::result::Result<Option<String>, String> {
    use std::io::Read;

    let cannot = |e: std::io::Error| format!("arc run could not start: {e}");
    let error_file = copy.join(ERROR_FILE);
    if let Some(parent) = error_file.parent() {
        std::fs::create_dir_all(parent).map_err(cannot)?;
    }
    let _ = std::fs::remove_file(&error_file);
    let executable = crate::shell::arc_executable();
    let mut command = build_child_command(
        &executable,
        copy,
        protocol_dir,
        test,
        history,
        block_assets,
        &error_file,
    );
    let mut child = command.spawn().map_err(cannot)?;

    // A process the run left behind, such as a step's `sleep 30 &`, inherits the pipe and
    // holds it open after `arc run` exits; read on a thread and wait for it a short while.
    let stderr = Arc::new(Mutex::new(Vec::<u8>::new()));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    if let Some(mut pipe) = child.stderr.take() {
        let stderr = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => stderr
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend_from_slice(&chunk[..n]),
                }
            }
            let _ = done_tx.send(());
        });
    }
    let status = child.wait().map_err(cannot)?;
    let _ = done_rx.recv_timeout(READER_GRACE);
    if status.success() {
        return Ok(None);
    }
    let bytes = stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let text = strip_ansi(&String::from_utf8_lossy(&bytes));
    // arc wrote its own error to the file; only a child that crashed or was killed did not,
    // and then the error is looked for on its standard error.
    if let Ok(file) = std::fs::read_to_string(&error_file) {
        return Ok(Some(error_from_file(&file)));
    }
    let message = error_message(&text)
        .unwrap_or_else(|| format!("arc run exited with {status} and printed no error"));
    Ok(Some(message))
}

/// The error text arc wrote to the error file, with any colour codes and DuckDB's context
/// lines taken out.
fn error_from_file(text: &str) -> String {
    without_duckdb_context(&strip_ansi(text))
}

/// `text` without DuckDB's echo of the failing SQL: each `LINE <n>: …` line and the caret
/// line under it. The echo holds the SQL's own text, an `error('…')` message included, so
/// it is not part of the message a test matches.
fn without_duckdb_context(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !is_duckdb_context(line))
        .collect();
    kept.join("\n").trim().to_string()
}

/// The error a child that wrote no error file printed: from the last line of standard
/// error that starts with `error: ` to the end, trimmed, with DuckDB's context lines taken
/// out. Only a fallback: a step's own output may hold such a line too.
fn error_message(stderr: &str) -> Option<String> {
    let at = stderr
        .match_indices("error: ")
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || stderr[..i].ends_with('\n'))
        .last()?;
    Some(without_duckdb_context(&stderr[at + "error: ".len()..]))
}

/// Whether `line` is DuckDB's echo of the SQL (`LINE 3: SELECT …`) or the caret line
/// pointing into it (only spaces and `^`).
fn is_duckdb_context(line: &str) -> bool {
    let echo = line
        .strip_prefix("LINE ")
        .and_then(|rest| rest.split_once(": "))
        .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let caret = line.contains('^') && line.chars().all(|c| c == ' ' || c == '^');
    echo || caret
}

/// The first of the test's own checks the copy's run log shows returning rows, with
/// its number. `None` when the run left no record, as a run refused before any step does.
fn failed_test_check(copy: &Path) -> Option<(usize, CheckSection)> {
    let path = crate::contract::newest_contract(&crate::contract::runs_dir(copy))?;
    let record: Contract = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    record.steps.into_iter().find_map(|step| {
        let n = step.name.strip_prefix(CHECK_STEP_PREFIX)?.parse().ok()?;
        let check = step.check?;
        (!check.success && check.error.is_none() && check.rows_returned > 0).then_some((n, check))
    })
}

/// The first of the test's own inline checks the copy's run log shows skipped instead of
/// running, with its number and a reason naming the skipped conditional block(s).
fn skipped_test_check(copy: &Path) -> Option<(usize, String)> {
    let path = crate::contract::newest_contract(&crate::contract::runs_dir(copy))?;
    let record: Contract = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let skipped_blocks: Vec<String> = record
        .steps
        .iter()
        .filter(|s| {
            s.kind == crate::contract::StepKind::Block
                && s.status.skip_reason == Some(crate::state::SkipReason::ConditionNo)
        })
        .map(|s| format!("'{}'", s.name))
        .collect();
    record.steps.iter().find_map(|step| {
        let n = step.name.strip_prefix(CHECK_STEP_PREFIX)?.parse().ok()?;
        if step.status.state != "skipped"
            || !matches!(
                step.status.skip_reason,
                Some(
                    crate::state::SkipReason::ConditionNo
                        | crate::state::SkipReason::UpstreamSkipped
                )
            )
        {
            return None;
        }
        let why = match skipped_blocks.as_slice() {
            [one] => format!("skipped because block {one} answered no"),
            many if !many.is_empty() => {
                format!("skipped because blocks {} answered no", many.join(", "))
            }
            _ => match step.status.skip_reason {
                Some(reason) => format!("skipped ({})", reason.as_str()),
                None => "skipped".to_string(),
            },
        };
        Some((n, why))
    })
}

#[cfg(test)]
mod tests {
    use super::super::plan::Placement;
    use super::*;

    #[test]
    fn the_error_message_is_arcs_last_error_without_duckdbs_context() {
        let stderr = "error: retrying\nwarning: a thing\nnot an error: here\n\
Binder Error: Referenced column \"code\" not found\n\
LINE 1: SELECT CASE WHEN code IS NULL THEN error('codes header has moved') END FROM codes;\n\
                         ^\n\
error: step 'load' failed (exit code 1):\n\
Binder Error: Referenced column \"code\" not found\n\
LINE 1: SELECT CASE WHEN code IS NULL THEN error('codes header has moved') END FROM codes;\n\
                         ^\n";
        assert_eq!(
            error_message(stderr).as_deref(),
            Some(
                "step 'load' failed (exit code 1):\nBinder Error: Referenced column \"code\" not found"
            )
        );
        assert_eq!(error_message("nothing went wrong\n"), None);
    }

    #[test]
    fn an_error_file_with_colour_codes_matches_as_plain_text() {
        let text = "\x1b[31merror\x1b[0m: step 'load' failed:\n\x1b[1mcodes header has moved\x1b[0m\n\
LINE 1: SELECT error('x')\n         ^\n";
        assert_eq!(
            error_from_file(text),
            "error: step 'load' failed:\ncodes header has moved"
        );
    }

    #[test]
    fn the_copy_leaves_out_build_and_the_database() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("p");
        for (path, text) in [
            (
                "arcform.yaml",
                "name: t\ndb: ./data.duckdb\ntargets:\n  prod:\n    db: prod.duckdb\nsteps:\n  - name: s\n    command: \"true\"\n",
            ),
            ("data.duckdb", "db"),
            ("data.duckdb.wal", "wal"),
            ("prod.duckdb", "db"),
            ("prod.duckdb.wal", "wal"),
            ("build/.arcform/runs/r.json", "{}"),
            ("models/m.sql", "SELECT 1;"),
        ] {
            let full = p.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        let p = std::fs::canonicalize(&p).unwrap();
        let copy = ProtocolCopy::make(&p).unwrap();
        let path = copy.path().to_path_buf();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".p.arc-test-"), "{name}");
        assert_eq!(path.parent(), p.parent());
        assert!(path.join("models/m.sql").is_file());
        assert!(path.join("arcform.yaml").is_file());
        assert!(!path.join("build").exists());
        assert!(!path.join("data.duckdb").exists());
        assert!(!path.join("data.duckdb.wal").exists());
        assert!(!path.join("prod.duckdb").exists());
        assert!(!path.join("prod.duckdb.wal").exists());
        drop(copy);
        assert!(!path.exists(), "the copy outlived its guard");

        // A `db:` whose `..` stays inside names the same file, which is left out too.
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("p");
        for (path, text) in [
            (
                "arcform.yaml",
                "name: t\ndb: models/../data.duckdb\nsteps:\n  - name: s\n    command: \"true\"\n",
            ),
            ("data.duckdb", "db"),
            ("data.duckdb.wal", "wal"),
            ("models/m.sql", "SELECT 1;"),
        ] {
            let full = p.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        let p = std::fs::canonicalize(&p).unwrap();
        let copy = ProtocolCopy::make(&p).unwrap();
        assert!(copy.path().join("models/m.sql").is_file());
        assert!(!copy.path().join("data.duckdb").exists());
        assert!(!copy.path().join("data.duckdb.wal").exists());
    }

    #[test]
    fn only_a_database_inside_the_folder_is_kept() {
        let plan = TestPlan {
            removed_steps: Vec::new(),
            placements: Vec::new(),
            writes: Vec::new(),
            removed_connections: Vec::new(),
            engine_to_duckdb: false,
            placed_block_assets: Default::default(),
            placed_assets_drive_skips: false,
        };
        let test = ProtocolTest {
            name: "n".into(),
            risk: "r".into(),
            fixtures: Default::default(),
            breaks: Default::default(),
            expect: None,
            checks: Vec::new(),
            params: Default::default(),
            measure_history: None,
        };
        for (db, kept) in [
            ("data.duckdb", "data.duckdb"),
            ("./build/x.duckdb", "build/x.duckdb"),
            ("null", TEST_DB),
            ("\"\"", TEST_DB),
            ("/var/x.duckdb", TEST_DB),
            ("../shared.duckdb", TEST_DB),
            ("data/../../x.duckdb", TEST_DB),
            ("models/../data.duckdb", "data.duckdb"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join(MANIFEST_FILENAME),
                format!("name: t\ndb: {db}\nsteps:\n  - name: s\n    command: \"true\"\n"),
            )
            .unwrap();
            rewrite_manifest(dir.path(), &test, &plan).unwrap();
            let manifest = Manifest::load(dir.path()).unwrap();
            assert_eq!(manifest.db.as_deref(), Some(kept), "db: {db}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_database_whose_written_and_normalised_paths_differ_is_replaced() {
        // `inner/..` is `a` to the system, so the path as written stays inside, but the
        // normalised `out/x.duckdb` leads out through the `out` link.
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("a/b"), dir.path().join("inner")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: t\ndb: inner/../out/x.duckdb\nsteps:\n  - name: s\n    command: \"true\"\n",
        )
        .unwrap();
        let plan = TestPlan {
            removed_steps: Vec::new(),
            placements: Vec::new(),
            writes: Vec::new(),
            removed_connections: Vec::new(),
            engine_to_duckdb: false,
            placed_block_assets: Default::default(),
            placed_assets_drive_skips: false,
        };
        let test = ProtocolTest {
            name: "n".into(),
            risk: "r".into(),
            fixtures: Default::default(),
            breaks: Default::default(),
            expect: None,
            checks: Vec::new(),
            params: Default::default(),
            measure_history: None,
        };
        rewrite_manifest(dir.path(), &test, &plan).unwrap();
        let manifest = Manifest::load(dir.path()).unwrap();
        assert_eq!(manifest.db.as_deref(), Some(TEST_DB));
    }

    #[test]
    fn the_manifest_rewrite_keeps_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: t\ncheck_samples: false\nsteps:\n  - name: fetch\n    command: \"true\"\n  - name: load\n    command: \"true\"\n",
        )
        .unwrap();
        let test = ProtocolTest {
            name: "n".into(),
            risk: "a wrong table".into(),
            fixtures: Default::default(),
            breaks: Default::default(),
            expect: None,
            checks: vec!["SELECT 1".into()],
            params: Default::default(),
            measure_history: None,
        };
        let plan = TestPlan {
            removed_steps: vec!["fetch".into()],
            placements: Vec::new(),
            writes: Vec::new(),
            removed_connections: Vec::new(),
            engine_to_duckdb: false,
            placed_block_assets: Default::default(),
            placed_assets_drive_skips: false,
        };
        rewrite_manifest(dir.path(), &test, &plan).unwrap();
        let manifest = Manifest::load(dir.path()).unwrap();
        assert_eq!(manifest.db.as_deref(), Some(TEST_DB));
        assert!(!manifest.check_samples);
        let names: Vec<&str> = manifest
            .top_level_steps()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["load", "arc-test-check-1"]);
        let check = &manifest.top_level_steps()[1];
        assert_eq!(check.check.as_deref(), Some(".arc-test/checks/check-1.sql"));
        assert_eq!(check.risk.as_deref(), Some("a wrong table"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".arc-test/checks/check-1.sql")).unwrap(),
            "SELECT 1"
        );
    }

    #[test]
    fn child_command_passes_force_source_dir_no_publish_no_notify_without_forcing_offline() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy");
        let protocol_dir = dir.path().join("protocol");
        let error_file = copy.join(ERROR_FILE);
        let test = ProtocolTest {
            name: "n".into(),
            risk: "r".into(),
            fixtures: Default::default(),
            breaks: Default::default(),
            expect: None,
            checks: Vec::new(),
            params: [("release".into(), "2026".into())].into_iter().collect(),
            measure_history: None,
        };
        let cmd = build_child_command(
            Path::new("/usr/local/bin/arc"),
            &copy,
            &protocol_dir,
            &test,
            None,
            None,
            &error_file,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--force".to_string()), "{args:?}");
        assert!(args.contains(&"--no-publish".to_string()), "{args:?}");
        assert!(args.contains(&"--no-notify".to_string()), "{args:?}");
        let pos = args
            .iter()
            .position(|a| a == "--source-dir")
            .unwrap_or_else(|| panic!("missing --source-dir in {args:?}"));
        assert_eq!(
            args.get(pos + 1).map(String::as_str),
            Some(protocol_dir.to_string_lossy().as_ref())
        );
        assert!(
            args.contains(&"--param=release=2026".to_string()),
            "{args:?}"
        );
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            !envs.iter().any(|(k, _)| k == "ARCFORM_OFFLINE"),
            "arc test must not inject or strip ARCFORM_OFFLINE: {envs:?}"
        );
        assert!(
            envs.contains(&("NO_COLOR".into(), Some("1".into()))),
            "{envs:?}"
        );
        assert!(envs.contains(&(PUBLISH_ENV.into(), None)), "{envs:?}");
        assert!(
            envs.contains(&(crate::manifest::TARGET_ENV.into(), None)),
            "{envs:?}"
        );
        assert!(
            envs.contains(&(MEASURE_HISTORY_ENV.into(), None)),
            "{envs:?}"
        );
    }

    fn plain_test(checks: Vec<String>) -> ProtocolTest {
        ProtocolTest {
            name: "n".into(),
            risk: "a wrong table".into(),
            fixtures: Default::default(),
            breaks: Default::default(),
            expect: None,
            checks,
            params: Default::default(),
            measure_history: None,
        }
    }

    // A Protocol with no connections is written exactly as `arc test` wrote it before
    // connections existed: the text below is that rewrite's output, kept byte for byte.
    #[test]
    fn a_manifest_without_connections_is_rewritten_as_before() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "# a comment\nname: t\nengine: duckdb\ndb: data.duckdb\nparams:\n  year: 2024\n\
             notify:\n  webhook: https://example.com/hook\ntargets:\n  prod:\n    db: prod.duckdb\n\
             hooks:\n  on_init:\n    name: setup\n    sql: hooks/init.sql\nsteps:\n  \
             - name: fetch\n    command: \"true\"\n    produces: [build/raw/a.csv]\n  \
             - name: load\n    sql: models/load.sql\n    depends_on: [build/raw/a.csv]\n  \
             - name: tidy\n    command: 'echo \"it''s done\"'\n",
        )
        .unwrap();
        let plan = TestPlan {
            removed_steps: vec!["fetch".into()],
            placements: Vec::new(),
            writes: Vec::new(),
            removed_connections: Vec::new(),
            engine_to_duckdb: false,
            placed_block_assets: Default::default(),
            placed_assets_drive_skips: false,
        };
        rewrite_manifest(dir.path(), &plain_test(vec!["SELECT 1".into()]), &plan).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(MANIFEST_FILENAME)).unwrap(),
            "name: t\nengine: duckdb\ndb: data.duckdb\nparams:\n  year: 2024\nsteps:\n\
             - name: load\n  sql: models/load.sql\n  depends_on:\n  - build/raw/a.csv\n\
             - name: tidy\n  command: echo \"it's done\"\n\
             - name: arc-test-check-1\n  check: .arc-test/checks/check-1.sql\n  \
             risk: a wrong table\n  severity: error\nhooks:\n  on_init:\n    name: setup\n    \
             sql: hooks/init.sql\n"
        );
        assert!(!dir.path().join(STEPS_DIR).exists());
    }

    #[test]
    fn table_fixture_replaces_single_table_remote_step() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: t\nengine: postgres\nconnections:\n  app_db:\n    type: postgres\n    \
             host: 127.0.0.1\n  crm:\n    type: sqlite\n    path: data/crm.sqlite\nsteps:\n  \
             - name: recent_orders\n    sql: recent.sql\n    connection: app_db\n    \
             description: the last week of orders\n  \
             - name: people\n    sql: people.sql\n    connection: crm\n",
        )
        .unwrap();
        let plan = TestPlan {
            removed_steps: Vec::new(),
            placements: vec![Placement {
                key: "recent_orders".into(),
                fixture: "testdata/recent.csv".into(),
                dest: ".arc-test/fixtures/recent_orders.csv".into(),
                statements: None,
                step_name: "recent_orders".into(),
                table_target: Some("recent_orders".into()),
                table_schema: Vec::new(),
            }],
            writes: Vec::new(),
            removed_connections: vec!["app_db".into()],
            engine_to_duckdb: true,
            placed_block_assets: Default::default(),
            placed_assets_drive_skips: false,
        };
        rewrite_manifest(dir.path(), &plain_test(Vec::new()), &plan).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".arc-test/steps/recent_orders.sql")).unwrap(),
            "CREATE OR REPLACE TABLE \"recent_orders\" AS SELECT * FROM \
             '.arc-test/fixtures/recent_orders.csv';\n"
        );
        let manifest = Manifest::load(dir.path()).unwrap();
        assert_eq!(manifest.engine, "duckdb");
        let connections: Vec<&str> = manifest.connections.keys().map(String::as_str).collect();
        assert_eq!(connections, ["crm"]);
        let recent = &manifest.top_level_steps()[0];
        assert_eq!(recent.name, "recent_orders");
        assert_eq!(
            recent.sql.as_deref(),
            Some(".arc-test/steps/recent_orders.sql")
        );
        assert_eq!(recent.connection, None);
        assert_eq!(
            recent.description.as_deref(),
            Some("the last week of orders")
        );
        let people = &manifest.top_level_steps()[1];
        assert_eq!(people.sql.as_deref(), Some("people.sql"));
        assert_eq!(people.connection.as_deref(), Some("crm"));

        // With its last connection taken out, the copy has no connections: key at all.
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: t\nconnections:\n  app_db:\n    type: postgres\nsteps:\n  \
             - name: recent_orders\n    sql: recent.sql\n    connection: app_db\n",
        )
        .unwrap();
        let plan = TestPlan {
            engine_to_duckdb: false,
            ..plan
        };
        rewrite_manifest(dir.path(), &plain_test(Vec::new()), &plan).unwrap();
        let text = std::fs::read_to_string(dir.path().join(MANIFEST_FILENAME)).unwrap();
        assert!(!text.contains("connections"), "{text}");
        assert!(!text.contains("engine"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_table_fixtures_load_is_not_written_through_a_link_out_of_the_copy() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".arc-test")).unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: t\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n",
        )
        .unwrap();
        let plan = TestPlan {
            removed_steps: Vec::new(),
            placements: vec![Placement {
                key: "recent_orders".into(),
                fixture: "testdata/recent.csv".into(),
                dest: ".arc-test/fixtures/recent_orders.csv".into(),
                statements: None,
                step_name: "recent_orders".into(),
                table_target: Some("recent_orders".into()),
                table_schema: Vec::new(),
            }],
            writes: Vec::new(),
            removed_connections: Vec::new(),
            engine_to_duckdb: false,
            placed_block_assets: Default::default(),
            placed_assets_drive_skips: false,
        };
        let err = rewrite_manifest(dir.path(), &plain_test(Vec::new()), &plan).unwrap_err();
        assert_eq!(
            err,
            "the test's load of step 'recent_orders' writes .arc-test/steps/recent_orders.sql, \
             outside the Protocol's folder, which a test must not change"
        );
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn a_table_fixtures_load_that_cannot_be_written_stops_the_test() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: t\nsteps:\n  - name: match\n    sql: match.sql\n",
        )
        .unwrap();
        // A folder where the file would go.
        std::fs::create_dir_all(dir.path().join(STEPS_DIR).join("match.sql")).unwrap();
        let plan = TestPlan {
            removed_steps: Vec::new(),
            placements: vec![Placement {
                key: "match".into(),
                fixture: "testdata/m.csv".into(),
                dest: ".arc-test/fixtures/match.csv".into(),
                statements: None,
                step_name: "match".into(),
                table_target: Some("matched".into()),
                table_schema: Vec::new(),
            }],
            writes: Vec::new(),
            removed_connections: Vec::new(),
            engine_to_duckdb: false,
            placed_block_assets: Default::default(),
            placed_assets_drive_skips: false,
        };
        let err = rewrite_manifest(dir.path(), &plain_test(Vec::new()), &plan).unwrap_err();
        assert!(err.contains("could not be rewritten"), "{err}");
    }

    #[test]
    fn a_table_fixtures_load_quotes_its_table_and_path() {
        assert_eq!(
            table_fixture_sql(&[], "we\"ird", ".arc-test/fixtures/it's.json"),
            "CREATE OR REPLACE TABLE \"we\"\"ird\" AS SELECT * FROM \
             '.arc-test/fixtures/it''s.json';\n"
        );
        // A table whose own name holds a dot is one identifier, as arc run lands it.
        assert_eq!(
            table_fixture_sql(&[], "orders.v2", ".arc-test/fixtures/orders.v2.csv"),
            "CREATE OR REPLACE TABLE \"orders.v2\" AS SELECT * FROM \
             '.arc-test/fixtures/orders.v2.csv';\n"
        );
        // A qualified one makes its schema first, catalogue included.
        assert_eq!(
            table_fixture_sql(
                &["analytics".into()],
                "Orders",
                ".arc-test/fixtures/copy.csv"
            ),
            "CREATE SCHEMA IF NOT EXISTS \"analytics\";\nCREATE OR REPLACE TABLE \
             \"analytics\".\"Orders\" AS SELECT * FROM '.arc-test/fixtures/copy.csv';\n"
        );
        assert_eq!(
            table_fixture_sql(
                &["db".into(), "analytics".into()],
                "Orders",
                ".arc-test/fixtures/copy.csv"
            ),
            "CREATE SCHEMA IF NOT EXISTS \"db\".\"analytics\";\nCREATE OR REPLACE TABLE \
             \"db\".\"analytics\".\"Orders\" AS SELECT * FROM '.arc-test/fixtures/copy.csv';\n"
        );
        assert_eq!(
            table_fixture_sql(&[], "t", ".arc-test/fixtures/t.xlsx"),
            "CREATE OR REPLACE TABLE \"t\" AS SELECT * FROM \
             read_xlsx('.arc-test/fixtures/t.xlsx');\n"
        );
    }

    #[test]
    fn normalise_rejects_home_relative_paths() {
        for outside in ["~", "~/out.csv", "~\\out.csv", "~draft.csv"] {
            assert_eq!(normalise(Path::new(outside)), None, "{outside}");
        }
        assert_eq!(
            normalise(Path::new("exports/out.csv")),
            Some(PathBuf::from("exports/out.csv"))
        );
        assert_eq!(
            normalise(Path::new("exports/~draft.csv")),
            Some(PathBuf::from("exports/~draft.csv"))
        );
    }
}
