//! A step that names a value an earlier command captured with `output:`.

use super::*;

/// `label` names the value `get_tag` captures and shares no file or table with it.
/// `after` reads the table `label` makes; `other` has nothing to do with either.
const UNGATED: &str = "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: get_tag\n    command: \"echo tag\"\n    output: tag\n\
         \x20 - name: label\n    sql: label.sql\n\
         \x20 - name: after\n    sql: after.sql\n\
         \x20 - name: other\n    sql: other.sql\n";

/// As [`UNGATED`], with a command that is skipped while its precondition holds.
const GATED: &str = "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: get_tag\n    command: \"echo tag\"\n    output: tag\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: label\n    sql: label.sql\n\
         \x20 - name: after\n    sql: after.sql\n\
         \x20 - name: other\n    sql: other.sql\n";

const LABEL: &str = "CREATE OR REPLACE TABLE labels AS SELECT getenv('ARC_PARAM_TAG') AS tag;";

const FILES: &[(&str, &str)] = &[
    ("fresh.txt", "ok"),
    ("label.sql", LABEL),
    (
        "after.sql",
        "CREATE OR REPLACE TABLE after AS SELECT * FROM labels;",
    ),
    (
        "other.sql",
        "-- ARC_PARAM_TAG is not read here.\nCREATE OR REPLACE TABLE other AS SELECT 1 AS x;",
    ),
];

fn project(yaml: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    setup_project(dir.path(), yaml, FILES);
    dir
}

/// Run once with the command printing `tag`.
fn run_printing(dir: &Path, state: &MockStateBackend, tag: &str) {
    let engine = MockEngine::new();
    engine.set_simulated_stdout(tag);
    run(dir, &engine, state, false).unwrap();
}

/// The steps the newest run in `dir` executed, in the Protocol's order.
fn executed(dir: &Path) -> Vec<String> {
    let mut found: Vec<PathBuf> = fs::read_dir(contract::runs_dir(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    assert_eq!(found.len(), 1, "one record: {found:?}");
    let path = found.pop().unwrap();
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    // Leave the folder ready for the next run's record.
    fs::remove_file(&path).unwrap();
    record["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("steps in {record}"))
        .iter()
        .filter(|s| s["status"]["state"] != "skipped")
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect()
}

/// A changed value runs the step that names it and the steps after that one; the same
/// value leaves them skipped, though the command itself runs every time.
#[test]
fn a_changed_captured_value_reruns_the_step_that_names_it() {
    let dir = project(UNGATED);
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["get_tag", "label", "after", "other"]);

    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["get_tag"]);

    run_printing(dir.path(), &state, "two");
    assert_eq!(executed(dir.path()), ["get_tag", "label", "after"]);

    run_printing(dir.path(), &state, "two");
    assert_eq!(executed(dir.path()), ["get_tag"]);
}

/// A run that captured a new value and stopped before the step that names it leaves that
/// step to run next time, and the skippable command runs with it: the value is not kept,
/// so without the command the step would read nothing.
#[test]
fn a_run_stopped_after_the_capture_leaves_the_step_to_run_with_its_value() {
    let dir = project(GATED);
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    run_printing(dir.path(), &state, "unused");
    assert!(executed(dir.path()).is_empty());

    // The command's precondition lapses, it captures "two", and the run dies before
    // `label`, whose row still says it succeeded on "one".
    let label_before = state.states.borrow().get("label").cloned().unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(48 * 3600);
    let fresh = fs::File::options()
        .write(true)
        .open(dir.path().join("fresh.txt"))
        .unwrap();
    fresh.set_modified(old).unwrap();
    let dying = MockEngine::new();
    dying.set_simulated_stdout("two");
    dying.set_fail_on_call(1, 99, "killed");
    assert!(run(dir.path(), &dying, &state, false).is_err());
    executed(dir.path());
    state
        .states
        .borrow_mut()
        .insert("label".to_string(), label_before);
    fresh.set_modified(std::time::SystemTime::now()).unwrap();

    let engine = MockEngine::new();
    engine.set_simulated_stdout("two");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_tag", "label", "after"]);
    assert!(
        engine.calls.borrow().iter().any(|c| matches!(
            c,
            MockCall::Sql { sql_content, env, .. }
                if sql_content == LABEL && env.get("ARC_PARAM_TAG").is_some_and(|v| v == "two")
        )),
        "label ran without the captured value"
    );

    run_printing(dir.path(), &state, "unused");
    assert!(executed(dir.path()).is_empty());
}

/// Editing the step brings the skippable command it reads from with it.
#[test]
fn an_edited_step_brings_the_command_whose_value_it_names() {
    let dir = project(GATED);
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());

    fs::write(dir.path().join("label.sql"), format!("{LABEL}\n-- edited")).unwrap();
    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["get_tag", "label", "after"]);

    // A step that names no captured value brings nothing with it.
    fs::write(
        dir.path().join("other.sql"),
        "CREATE OR REPLACE TABLE other AS SELECT 2 AS x;",
    )
    .unwrap();
    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["other"]);
}

/// A step that runs only because something upstream changed also finds every captured value
/// it names, and a command brought in for it does not make it run when nothing changed.
#[test]
fn a_step_made_stale_from_upstream_finds_every_value_it_names() {
    const GATED_OTHER: &str = "  - name: get_other\n    command: \"echo other\"\n    output: other\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n";
    let both = "CREATE OR REPLACE TABLE labels AS \
        SELECT getenv('ARC_PARAM_TAG') || getenv('ARC_PARAM_OTHER') AS tag;";
    let reads_other = "CREATE OR REPLACE TABLE labels AS \
        SELECT x, getenv('ARC_PARAM_OTHER') AS tag FROM base;";
    let label_env = |engine: &MockEngine, sql: &str| -> HashMap<String, String> {
        engine
            .calls
            .borrow()
            .iter()
            .find_map(|c| match c {
                MockCall::Sql {
                    sql_content, env, ..
                } if sql_content == sql => Some(env.clone()),
                _ => None,
            })
            .expect("label ran")
    };

    // One value from a command that runs every time, one from a command that is skipped.
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: t\nengine: duckdb\nsteps:\n  - name: get_tag\n    command: \"echo tag\"\n    \
         output: tag\n{GATED_OTHER}  - name: label\n    sql: label.sql\n"
    );
    setup_project(
        dir.path(),
        &yaml,
        &[("fresh.txt", "ok"), ("label.sql", both)],
    );
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    let engine = MockEngine::new();
    engine.set_simulated_stdout("two");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_tag", "get_other", "label"]);
    let env = label_env(&engine, both);
    assert_eq!(env.get("ARC_PARAM_TAG").map(String::as_str), Some("two"));
    assert_eq!(env.get("ARC_PARAM_OTHER").map(String::as_str), Some("two"));
    run_printing(dir.path(), &state, "two");
    assert_eq!(executed(dir.path()), ["get_tag", "get_other"]);

    // A table the step reads is rebuilt while the command would have been skipped.
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: t\nengine: duckdb\nsteps:\n  - name: base\n    sql: base.sql\n\
         {GATED_OTHER}  - name: label\n    sql: label.sql\n"
    );
    setup_project(
        dir.path(),
        &yaml,
        &[
            ("fresh.txt", "ok"),
            ("base.sql", "CREATE OR REPLACE TABLE base AS SELECT 1 AS x;"),
            ("label.sql", reads_other),
        ],
    );
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    fs::write(
        dir.path().join("base.sql"),
        "CREATE OR REPLACE TABLE base AS SELECT 2 AS x;",
    )
    .unwrap();
    let engine = MockEngine::new();
    engine.set_simulated_stdout("one");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["base", "get_other", "label"]);
    let env = label_env(&engine, reads_other);
    assert_eq!(env.get("ARC_PARAM_OTHER").map(String::as_str), Some("one"));
}

/// A step that reads a file from the command as well as its value is held to both, and not to
/// whether the command ran: it stays skipped while they are the same, however often a step
/// before it brings the command in.
#[test]
fn a_step_that_reads_a_file_and_a_value_from_a_command_is_held_to_both() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
         \x20 - name: get_tag\n    command: \"echo tag\"\n    output: tag\n    produces: [build/b.txt]\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: label\n    sql: label.sql\n    depends_on: [build/a.txt, build/b.txt]\n",
        &[
            ("fresh.txt", "ok"),
            ("build/a.txt", "a\n"),
            ("build/b.txt", "b\n"),
            ("label.sql", LABEL),
        ],
    );
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    for _ in 0..2 {
        run_printing(dir.path(), &state, "one");
        assert_eq!(executed(dir.path()), ["fetch", "get_tag"]);
    }

    run_printing(dir.path(), &state, "two");
    assert_eq!(executed(dir.path()), ["fetch", "get_tag", "label"]);

    let engine = MockEngine::new();
    engine.set_simulated_stdout("two");
    engine.set_command_writes("echo tag", &dir.path().join("build/b.txt"), b"new\n");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["fetch", "get_tag", "label"]);
}

/// A step whose value is no longer captured, or is captured under another name, runs once
/// without it rather than keeping what it built from the old value.
#[test]
fn a_step_whose_value_is_no_longer_captured_runs_once() {
    for output in ["", "    output: renamed\n"] {
        let dir = project(UNGATED);
        let state = MockStateBackend::new();
        run_printing(dir.path(), &state, "one");
        executed(dir.path());

        let yaml = UNGATED.replace("    output: tag\n", output);
        assert_ne!(yaml, UNGATED);
        fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
        run_printing(dir.path(), &state, "one");
        assert_eq!(executed(dir.path()), ["get_tag", "label", "after"]);
        run_printing(dir.path(), &state, "one");
        assert_eq!(executed(dir.path()), ["get_tag"]);
    }
}

/// A command that is stale only because of a step before it runs for the step that names its
/// value, even when what the command reads proves the same.
#[test]
fn a_command_stale_from_upstream_still_runs_for_the_step_that_names_its_value() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
         \x20 - name: get_tag\n    command: \"echo tag\"\n    output: tag\n    depends_on: [build/a.txt]\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: label\n    sql: label.sql\n",
        &[
            ("fresh.txt", "ok"),
            ("build/a.txt", "a\n"),
            ("label.sql", LABEL),
        ],
    );
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    fs::write(dir.path().join("label.sql"), format!("{LABEL}\n-- edited")).unwrap();
    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["fetch", "get_tag", "label"]);
}

/// A state in which the row of the step called `unreadable` cannot be read.
struct UnreadableRow<'a> {
    state: &'a MockStateBackend,
    unreadable: &'a str,
}

impl StateBackend for UnreadableRow<'_> {
    fn init(&self) -> Result<()> {
        self.state.init()
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<state::StepState>> {
        if step_name == self.unreadable {
            return Err(std::io::Error::other("the row cannot be read").into());
        }
        self.state.get_step_state(step_name)
    }

    fn record_step(
        &self,
        step_name: &str,
        ran_with: RanWith<'_>,
        status: StepStatus,
    ) -> Result<()> {
        self.state.record_step(step_name, ran_with, status)
    }

    fn start_run(&self) -> Result<String> {
        self.state.start_run()
    }

    fn finish_run(&self, id: &str, executed: usize, outcome: &str, retries: usize) -> Result<()> {
        self.state.finish_run(id, executed, outcome, retries)
    }
}

/// A row that cannot be read is an error, not a value that has not changed.
#[test]
fn an_unreadable_row_is_not_read_as_an_unchanged_value() {
    let dir = project(UNGATED);
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    let manifest = Manifest::load(dir.path()).unwrap();
    let steps = manifest.leaves();
    let label = steps.iter().copied().find(|s| s.name == "label").unwrap();
    let staleness = |unreadable: &str| {
        let state = UnreadableRow {
            state: &state,
            unreadable,
        };
        capture_staleness(label, &steps, dir.path(), &state)
    };
    assert_eq!(staleness("other").unwrap(), None);
    assert!(staleness("label").is_err());
    assert!(staleness("get_tag").is_err());
}

/// State written before captured values were recorded says nothing either way: a skipped
/// command leaves the step skipped, and the next capture runs it once.
#[test]
fn state_from_before_captures_were_recorded_waits_for_the_next_capture() {
    let forget = |state: &MockStateBackend| {
        for row in state.states.borrow_mut().values_mut() {
            row.param_hash.clear();
        }
    };
    let dir = project(GATED);
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    forget(&state);
    run_printing(dir.path(), &state, "one");
    assert!(executed(dir.path()).is_empty());

    let dir = project(UNGATED);
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    forget(&state);
    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["get_tag", "label", "after"]);
    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["get_tag"]);
}

/// Neither the value nor a hash of a declared secret inside it is kept in the state.
#[test]
fn a_secret_in_a_captured_value_is_not_hashed_into_the_state() {
    let secret = "s3cret-token-value";
    let scrubber = crate::secrets::SecretScrubber::new(vec![secret.to_string()]);
    assert_eq!(
        captured_hash(secret, &scrubber),
        captured_hash(crate::secrets::REDACTED, &scrubber)
    );
    assert_ne!(
        captured_hash("one", &scrubber),
        captured_hash("two", &scrubber)
    );
}

/// A run that rebuilt a table and failed before the step that reads it leaves that step to
/// run next time, though the table is then up to date. The command whose value the step
/// names runs with it, though its precondition holds.
#[test]
fn a_reader_an_interrupted_run_never_reached_runs_with_the_value_it_names() {
    let label = "CREATE OR REPLACE TABLE labels AS \
        SELECT x, getenv('ARC_PARAM_OTHER') AS tag FROM base;";
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: base\n    sql: base.sql\n\
         \x20 - name: stop\n    command: \"echo stop\"\n\
         \x20 - name: get_other\n    command: \"echo other\"\n    output: other\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: label\n    sql: label.sql\n",
        &[
            ("fresh.txt", "ok"),
            ("base.sql", "CREATE OR REPLACE TABLE base AS SELECT 1 AS x;"),
            ("label.sql", label),
        ],
    );
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "one");
    executed(dir.path());
    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["stop"]);

    fs::write(
        dir.path().join("base.sql"),
        "CREATE OR REPLACE TABLE base AS SELECT 2 AS x;",
    )
    .unwrap();
    let interrupted = MockEngine::new();
    interrupted.set_fail_on_call(1, 1, "stop failed");
    assert!(run(dir.path(), &interrupted, &state, false).is_err());
    executed(dir.path());

    let engine = MockEngine::new();
    engine.set_simulated_stdout("one");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["stop", "get_other", "label"]);
    assert!(
        engine.calls.borrow().iter().any(|c| matches!(
            c,
            MockCall::Sql { sql_content, env, .. }
                if sql_content == label && env.get("ARC_PARAM_OTHER").is_some_and(|v| v == "one")
        )),
        "label ran without the value it names"
    );

    run_printing(dir.path(), &state, "one");
    assert_eq!(executed(dir.path()), ["stop"]);
}
