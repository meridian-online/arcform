//! A step whose upstream ran again and wrote the same bytes, or different ones.

use super::*;

// ---- A step whose upstream re-ran and rewrote the same bytes ----

/// The SQL each step a run executed sent to the engine, as its file's text.
fn sql_run(engine: &MockEngine) -> Vec<String> {
    engine
        .calls
        .borrow()
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { sql_content, .. } => Some(sql_content.trim().to_string()),
            _ => None,
        })
        .collect()
}

const ALWAYS_FETCHES: &str = "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
         \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n    produces: [build/b.txt]\n\
         \x20 - name: shape\n    sql: models/shape.sql\n    depends_on: [build/b.txt]\n    produces: [build/c.txt]\n";

/// A step that runs on every run and writes the same bytes leaves the steps after it
/// skipped, as they would be with nothing upstream re-running, and different bytes
/// make them run.
#[test]
fn an_upstream_rewrite_of_the_same_bytes_leaves_its_dependents_skipped() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        ALWAYS_FETCHES,
        &[
            ("build/a.txt", "one\n"),
            ("build/b.txt", "loaded\n"),
            ("build/c.txt", "shaped\n"),
            ("models/load.sql", "SELECT 1;\n"),
            ("models/shape.sql", "SELECT 2;\n"),
        ],
    );
    let state = MockStateBackend::new();

    let first = MockEngine::new();
    run(dir.path(), &first, &state, false).unwrap();
    assert_eq!(sql_run(&first), ["SELECT 1;", "SELECT 2;"]);

    // `fetch` runs again and the file holds the same bytes: nothing after it runs.
    let unchanged = MockEngine::new();
    run(dir.path(), &unchanged, &state, false).unwrap();
    assert!(sql_run(&unchanged).is_empty(), "{:?}", sql_run(&unchanged));

    // Rewritten with the same bytes, as a fetch does, the same holds.
    fs::write(dir.path().join("build/a.txt"), "one\n").unwrap();
    let rewritten = MockEngine::new();
    run(dir.path(), &rewritten, &state, false).unwrap();
    assert!(sql_run(&rewritten).is_empty(), "{:?}", sql_run(&rewritten));

    // Different bytes: `load` runs. It wrote `build/b.txt` with the same bytes (the
    // mock engine writes nothing), so `shape`, which reads only that, stays skipped.
    fs::write(dir.path().join("build/a.txt"), "two\n").unwrap();
    let changed = MockEngine::new();
    run(dir.path(), &changed, &state, false).unwrap();
    assert_eq!(sql_run(&changed), ["SELECT 1;"]);

    // A change two steps up reaches `shape` through the file `load` writes.
    fs::write(dir.path().join("build/a.txt"), "three\n").unwrap();
    fs::write(dir.path().join("build/b.txt"), "loaded three\n").unwrap();
    let both = MockEngine::new();
    run(dir.path(), &both, &state, false).unwrap();
    assert_eq!(sql_run(&both), ["SELECT 1;", "SELECT 2;"]);

    // And the next unchanged run skips both again.
    let after = MockEngine::new();
    run(dir.path(), &after, &state, false).unwrap();
    assert!(sql_run(&after).is_empty(), "{:?}", sql_run(&after));
}

/// A step that last ran before arc recorded what it read has nothing to compare, so
/// an upstream re-run makes it run once, and from then on it is held to its inputs.
#[test]
fn a_step_with_no_recorded_inputs_runs_once_when_upstream_re_runs() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        ALWAYS_FETCHES,
        &[
            ("build/a.txt", "one\n"),
            ("build/b.txt", "loaded\n"),
            ("build/c.txt", "shaped\n"),
            ("models/load.sql", "SELECT 1;\n"),
            ("models/shape.sql", "SELECT 2;\n"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    // As a state row written before the column existed reads.
    for name in ["load", "shape"] {
        state
            .states
            .borrow_mut()
            .get_mut(name)
            .unwrap()
            .input_hash
            .clear();
    }

    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_run(&engine), ["SELECT 1;", "SELECT 2;"]);
    let next = MockEngine::new();
    run(dir.path(), &next, &state, false).unwrap();
    assert!(sql_run(&next).is_empty(), "{:?}", sql_run(&next));
}

/// The comparison is with what the step itself last read, not with the upstream
/// step's previous output: when a run rewrote the file and stopped before the step,
/// a later run that writes the same new bytes still runs it.
#[test]
fn a_step_is_held_to_what_it_read_not_to_its_upstreams_last_output() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        ALWAYS_FETCHES,
        &[
            ("build/a.txt", "one\n"),
            ("build/b.txt", "loaded\n"),
            ("build/c.txt", "shaped\n"),
            ("models/load.sql", "SELECT 1;\n"),
            ("models/shape.sql", "SELECT 2;\n"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();

    // A run in which `fetch` wrote new bytes and that stopped before `load` ran,
    // killed say, so `load`'s row still says it succeeded on "one".
    let load_before = state.states.borrow().get("load").cloned().unwrap();
    assert!(!load_before.input_hash.is_empty());
    fs::write(dir.path().join("build/a.txt"), "two\n").unwrap();
    let failing = MockEngine::new();
    failing.set_fail_on_call(1, 99, "killed");
    assert!(run(dir.path(), &failing, &state, false).is_err());
    state
        .states
        .borrow_mut()
        .insert("load".to_string(), load_before);

    // `fetch` writes "two" again, the same as its last output, but not what `load`
    // read. (`shape` reads `build/b.txt`, which the mock engine leaves as it was.)
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_run(&engine), ["SELECT 1;"]);
}

/// A step reading a table a step that ran rewrote has no bytes arc can compare, so it
/// runs: only files, directories and patterns can show an upstream re-run changed
/// nothing.
#[test]
fn a_table_from_a_step_that_ran_makes_its_reader_run() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: emit\n    sql: models/emit.sql\n\
             \x20   preconditions:\n      - command: \"false\"\n\
             \x20 - name: consume\n    sql: models/consume.sql\n",
        &[
            ("models/emit.sql", "CREATE TABLE customers (id INT);\n"),
            (
                "models/consume.sql",
                "CREATE TABLE summary AS SELECT count(*) FROM customers;\n",
            ),
        ],
    );
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    assert_eq!(
        declared_kind_of(&graph.steps["consume"], "customers"),
        AssetKind::Table
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    for _ in 0..2 {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            sql_run(&engine),
            [
                "CREATE TABLE customers (id INT);",
                "CREATE TABLE summary AS SELECT count(*) FROM customers;"
            ]
        );
    }
}

/// A table has no bytes to compare, so a reader of one is held to its producer's
/// last execution. A run that rebuilt the table and stopped before the reader leaves
/// the reader to run in the next run, even though the producer, its input now
/// unchanged, is skipped there.
#[test]
fn a_table_rebuilt_in_a_stopped_run_makes_its_reader_run_next_time() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n\
             \x20 - name: export\n    sql: models/export.sql\n",
        &[
            ("build/a.txt", "one\n"),
            ("models/load.sql", "CREATE TABLE customers (id INT);\n"),
            (
                "models/export.sql",
                "CREATE TABLE summary AS SELECT count(*) FROM customers;\n",
            ),
        ],
    );
    let load = "CREATE TABLE customers (id INT);";
    let export = "CREATE TABLE summary AS SELECT count(*) FROM customers;";
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    let settled = MockEngine::new();
    run(dir.path(), &settled, &state, false).unwrap();
    assert!(sql_run(&settled).is_empty(), "{:?}", sql_run(&settled));

    // New bytes; `load` rebuilds the table and the run is killed before `export`.
    let export_before = state.states.borrow().get("export").cloned().unwrap();
    fs::write(dir.path().join("build/a.txt"), "two\n").unwrap();
    let killed = MockEngine::new();
    killed.set_fail_on_call(2, 99, "killed");
    assert!(run(dir.path(), &killed, &state, false).is_err());
    assert_eq!(sql_run(&killed), [load, export]);
    state
        .states
        .borrow_mut()
        .insert("export".to_string(), export_before);

    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_run(&engine), [export]);
}

/// What a step captures with `output:` reaches later steps outside any asset, so a
/// step reading a file from such a step runs whenever it does, as before.
#[test]
fn a_step_after_one_that_captures_its_output_runs_when_that_one_does() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    output: tag\n    produces: [build/a.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n",
        &[("build/a.txt", "one\n"), ("models/load.sql", "SELECT 1;\n")],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    for _ in 0..2 {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_run(&engine), ["SELECT 1;"]);
    }
}

/// A captured value reaches every later step, so a step two hops after a capturing
/// step runs whenever that step does, even when the files between them are the same.
#[test]
fn a_captured_output_two_steps_up_makes_a_step_run() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: tag\n    command: \"echo tag\"\n    output: tag\n    produces: [build/b.txt]\n\
             \x20 - name: copy\n    command: \"echo copy\"\n    depends_on: [build/b.txt]\n    produces: [build/a.txt]\n\
             \x20   preconditions:\n      - command: \"true\"\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n",
        &[
            ("build/a.txt", "a\n"),
            ("build/b.txt", "b\n"),
            ("models/load.sql", "SELECT 1;\n"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    for _ in 0..2 {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_run(&engine), ["SELECT 1;"]);
    }
}

/// A step earlier in the run can write a file a propagated step reads that no step
/// declares; the step's own artifact hash is checked again at its turn, so it runs.
#[test]
fn an_undeclared_write_earlier_in_the_run_makes_a_step_run() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt, build/side.txt]\n",
        &[
            ("build/a.txt", "a\n"),
            ("build/side.txt", "one\n"),
            ("models/load.sql", "SELECT 1;\n"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    let settled = MockEngine::new();
    run(dir.path(), &settled, &state, false).unwrap();
    assert!(sql_run(&settled).is_empty(), "{:?}", sql_run(&settled));

    let engine = MockEngine::new();
    engine.set_command_writes("echo fetch", &dir.path().join("build/side.txt"), b"two\n");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_run(&engine), ["SELECT 1;"]);
}

/// A file a later SQL step rewrites in place (discovered from its `COPY ... TO`,
/// not declared on both steps in `arcform.yaml`) holds the rewriter's bytes, not its
/// producer's, so it is compared by the producer's last execution: the rewriter runs
/// whenever the producer does.
#[test]
fn a_file_rewritten_in_place_makes_its_rewriter_run_after_its_producer() {
    let dir = tempfile::tempdir().unwrap();
    let sql = "COPY (SELECT 1) TO 'out.parquet';\n";
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [out.parquet]\n\
             \x20 - name: tidy\n    sql: models/tidy.sql\n    depends_on: [out.parquet]\n",
        &[("out.parquet", "a\n"), ("models/tidy.sql", sql)],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    for _ in 0..2 {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(sql_run(&engine), [sql.trim()]);
    }
}

/// A reader may spell a file differently from its producer; the bytes on disk are
/// found under the producer's spelling, so an unchanged file still skips the reader
/// on a case-sensitive filesystem.
#[test]
fn a_reader_spelling_its_input_differently_still_skips_on_the_same_bytes() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/Data.txt]\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/data.txt]\n",
        &[
            ("build/Data.txt", "a\n"),
            ("models/load.sql", "SELECT 1;\n"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
}

/// A backend whose record of `load` cannot be read once `fetch` has been recorded.
struct LosesLoadAfterFetch {
    inner: MockStateBackend,
    fetched: std::cell::Cell<bool>,
}

impl StateBackend for LosesLoadAfterFetch {
    fn init(&self) -> Result<()> {
        self.inner.init()
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
        if self.fetched.get() && step_name == "load" {
            return Err(Error::StateBackend("the state cannot be read".to_string()));
        }
        self.inner.get_step_state(step_name)
    }

    fn record_step(
        &self,
        step_name: &str,
        ran_with: RanWith<'_>,
        status: StepStatus,
    ) -> Result<()> {
        if step_name == "fetch" {
            self.fetched.set(true);
        }
        self.inner.record_step(step_name, ran_with, status)
    }

    fn start_run(&self) -> Result<String> {
        self.inner.start_run()
    }

    fn finish_run(
        &self,
        run_id: &str,
        steps_executed: usize,
        outcome: &str,
        total_retries: usize,
    ) -> Result<()> {
        self.inner
            .finish_run(run_id, steps_executed, outcome, total_retries)
    }
}

/// When arc cannot read what a step last read, the run ends there: the step does not run
/// as though its inputs had changed. The state row is closed as `error`; the run log and
/// the status stream say `partial`, as for any run that fails after a step succeeded.
#[test]
fn a_run_that_cannot_read_what_a_step_last_read_ends_in_error() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        ALWAYS_FETCHES,
        &[
            ("build/a.txt", "one\n"),
            ("build/b.txt", "loaded\n"),
            ("build/c.txt", "shaped\n"),
            ("models/load.sql", "SELECT 1;\n"),
            ("models/shape.sql", "SELECT 2;\n"),
        ],
    );
    let inner = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &inner, false).unwrap();

    let state = LosesLoadAfterFetch {
        inner,
        fetched: std::cell::Cell::new(false),
    };
    let engine = MockEngine::new();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(matches!(err, Error::StateBackend(_)), "{err:?}");
    assert!(state.fetched.get(), "the run got as far as `fetch`");
    assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));

    let runs = state.inner.runs.borrow();
    assert_eq!(runs[1].1, Some((1, "error".to_string())));
    let log = dir.path().join("build/.arcform/runs");
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(log.join("run-2.json")).unwrap()).unwrap();
    assert_eq!(record["run"]["outcome"], "partial");
    let error = record["run"]["error"].as_str().unwrap();
    assert!(error.contains("the state cannot be read"), "{error}");
    let load_step = record["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "load")
        .unwrap();
    assert_eq!(load_step["status"]["state"], "failed");
    assert_eq!(load_step["attempts"], 0);
    assert!(
        load_step["status"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("the state cannot be read")),
        "{load_step:?}"
    );
    let stream = fs::read_to_string(log.join("run-2.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = stream
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["step"] == "load" && l["state"] == "failed"),
        "{lines:?}"
    );
    let last = lines.last().unwrap();
    assert_eq!(last["event"], "run_complete");
    assert_eq!(last["outcome"], "partial");
}

/// A backend whose `get_step_state` for `target` fails once, on the first read after
/// `engine` has executed at least `after_sql_calls` SQL steps.
struct FailsReadAfterSqlRun<'a> {
    inner: MockStateBackend,
    engine: &'a MockEngine,
    target: &'static str,
    after_sql_calls: usize,
    failed: std::cell::Cell<bool>,
}

impl StateBackend for FailsReadAfterSqlRun<'_> {
    fn init(&self) -> Result<()> {
        self.inner.init()
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
        if !self.failed.get()
            && step_name == self.target
            && sql_run(self.engine).len() >= self.after_sql_calls
        {
            self.failed.set(true);
            return Err(Error::StateBackend(
                "the upstream state cannot be read".to_string(),
            ));
        }
        self.inner.get_step_state(step_name)
    }

    fn record_step(
        &self,
        step_name: &str,
        ran_with: RanWith<'_>,
        status: StepStatus,
    ) -> Result<()> {
        self.inner.record_step(step_name, ran_with, status)
    }

    fn start_run(&self) -> Result<String> {
        self.inner.start_run()
    }

    fn finish_run(
        &self,
        run_id: &str,
        steps_executed: usize,
        outcome: &str,
        total_retries: usize,
    ) -> Result<()> {
        self.inner
            .finish_run(run_id, steps_executed, outcome, total_retries)
    }
}

/// A state read failure inside `upstream_inputs` right after a step executes still finishes
/// the run row as `error`, marks that step `failed` in the run log and stream (rather than
/// leaving it `skipped`), and does not count it as succeeded.
#[test]
fn a_state_read_failure_while_recording_upstream_inputs_marks_the_step_failed() {
    let manifest = "\
name: t
engine: duckdb
steps:
  - name: load
    sql: models/load.sql
  - name: copy
    sql: models/copy.sql
    depends_on: [data/in.txt]
";
    // Case 1: `load` is skipped, `copy` runs, and reading `load` for `copy`'s `input_hash` fails.
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        manifest,
        &[
            ("data/in.txt", "v1\n"),
            ("models/load.sql", "CREATE TABLE a AS SELECT 1 AS n;\n"),
            ("models/copy.sql", "CREATE TABLE t AS SELECT * FROM a;\n"),
        ],
    );
    let inner = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &inner, false).unwrap();

    // Change `data/in.txt` so `load` stays fresh and `copy` runs; fail the read of `load`
    // inside `upstream_inputs` right after `copy` has executed.
    fs::write(dir.path().join("data/in.txt"), "v2\n").unwrap();
    let engine = MockEngine::new();
    let state = FailsReadAfterSqlRun {
        inner,
        engine: &engine,
        target: "load",
        after_sql_calls: 1,
        failed: std::cell::Cell::new(false),
    };
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(matches!(err, Error::StateBackend(_)), "{err:?}");
    assert!(state.failed.get(), "failed on the post-step upstream read");
    assert_eq!(sql_run(&engine).len(), 1, "copy executed before failing");

    assert_eq!(
        state.inner.runs.borrow()[1].1,
        Some((1, "error".to_string())),
        "state row finished as error with 1 executed step"
    );
    let log = dir.path().join("build/.arcform/runs");
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(log.join("run-2.json")).unwrap()).unwrap();
    assert_eq!(
        record["run"]["outcome"], "error",
        "no step succeeded in this run"
    );
    assert!(
        record["run"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("the upstream state cannot be read")),
        "{record:?}"
    );
    let steps = record["steps"].as_array().unwrap();
    assert_eq!(steps[0]["status"]["state"], "skipped");
    assert_eq!(steps[1]["status"]["state"], "failed");
    assert_eq!(steps[1]["attempts"], 1);
    assert!(
        steps[1]["duration_sec"].as_f64().is_some_and(|d| d > 0.0),
        "{steps:?}"
    );
    assert!(
        steps[1]["status"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("the upstream state cannot be read")),
        "{steps:?}"
    );
    let stream_lines: Vec<serde_json::Value> = fs::read_to_string(log.join("run-2.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        stream_lines
            .iter()
            .any(|l| l["step"] == "copy" && l["state"] == "failed"),
        "{stream_lines:?}"
    );
    let last = stream_lines.last().unwrap();
    assert_eq!(last["event"], "run_complete");
    assert_eq!(last["outcome"], "error");

    // Case 2: both `load` and `copy` run (`--force`), `load` succeeds, and reading `load`
    // inside `copy`'s `upstream_inputs` fails -> run log and stream say `partial`.
    let dir2 = tempfile::tempdir().unwrap();
    setup_project(
        dir2.path(),
        manifest,
        &[
            ("data/in.txt", "v1\n"),
            ("models/load.sql", "CREATE TABLE a AS SELECT 1 AS n;\n"),
            ("models/copy.sql", "CREATE TABLE t AS SELECT * FROM a;\n"),
        ],
    );
    let engine2 = MockEngine::new();
    let state2 = FailsReadAfterSqlRun {
        inner: MockStateBackend::new(),
        engine: &engine2,
        target: "load",
        after_sql_calls: 2,
        failed: std::cell::Cell::new(false),
    };
    let err2 = run(dir2.path(), &engine2, &state2, true).unwrap_err();
    assert!(matches!(err2, Error::StateBackend(_)), "{err2:?}");
    assert!(state2.failed.get());
    assert_eq!(
        state2.inner.runs.borrow()[0].1,
        Some((2, "error".to_string()))
    );
    let log2 = dir2.path().join("build/.arcform/runs");
    let record2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(log2.join("run-1.json")).unwrap()).unwrap();
    assert_eq!(record2["run"]["outcome"], "partial");
    assert_eq!(record2["steps"][0]["status"]["state"], "success");
    assert_eq!(record2["steps"][1]["status"]["state"], "failed");
    assert_eq!(record2["steps"][1]["attempts"], 1);
    let stream2: Vec<serde_json::Value> = fs::read_to_string(log2.join("run-1.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        stream2
            .iter()
            .any(|l| l["step"] == "copy" && l["state"] == "failed"),
        "{stream2:?}"
    );
    assert_eq!(stream2.last().unwrap()["outcome"], "partial");
}

// ---- An upstream asset rebuilt in a run that stopped before its reader ----

/// A run that rebuilt a table and failed at an unrelated step before the table's reader
/// leaves the reader to run next time, though its producer is then fresh and nothing
/// upstream of the reader runs. The reader's row is the one its last success wrote:
/// nothing in the failed run touched it.
#[test]
fn a_reader_an_interrupted_run_never_reached_runs_when_its_producer_is_fresh() {
    let load = "CREATE TABLE a AS SELECT 1 AS n;";
    let copy = "CREATE TABLE t AS SELECT * FROM a;";
    let append = "INSERT INTO t VALUES ('b');";
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: load\n    sql: models/load.sql\n    depends_on: [data/in.txt]\n\
         \x20 - name: other\n    command: \"echo other\"\n\
         \x20 - name: copy\n    sql: models/copy.sql\n\
         \x20 - name: append\n    sql: models/append.sql\n",
        &[
            ("data/in.txt", "one\n"),
            ("models/load.sql", load),
            ("models/copy.sql", copy),
            ("models/append.sql", append),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    let settled = MockEngine::new();
    run(dir.path(), &settled, &state, false).unwrap();
    assert!(sql_run(&settled).is_empty(), "{:?}", sql_run(&settled));

    // The file `load` reads changes, `load` rebuilds its table, then `other` fails.
    fs::write(dir.path().join("data/in.txt"), "two\n").unwrap();
    let interrupted = MockEngine::new();
    interrupted.set_fail_on_call(1, 1, "other failed");
    assert!(run(dir.path(), &interrupted, &state, false).is_err());
    assert_eq!(sql_run(&interrupted), [load]);

    // `load` is fresh. `copy` never read the rebuilt table, so it runs, and `append`,
    // which changes the table `copy` makes, runs after it.
    let resumed = MockEngine::new();
    run(dir.path(), &resumed, &state, false).unwrap();
    assert_eq!(sql_run(&resumed), [copy, append]);

    let after = MockEngine::new();
    run(dir.path(), &after, &state, false).unwrap();
    assert!(sql_run(&after).is_empty(), "{:?}", sql_run(&after));
}

/// The same for a file: the reader runs when the interrupted run left different bytes,
/// and stays skipped when it left the ones the reader last read.
#[test]
fn a_file_rewritten_in_an_interrupted_run_runs_its_reader_only_for_new_bytes() {
    for (bytes, expected) in [("two\n", vec!["SELECT 2;"]), ("one\n", vec![])] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: make\n    sql: models/make.sql\n    produces: [build/a.txt]\n\
             \x20 - name: other\n    command: \"echo other\"\n\
             \x20 - name: load\n    sql: models/load.sql\n    depends_on: [build/a.txt]\n",
            &[
                ("build/a.txt", "one\n"),
                ("models/make.sql", "SELECT 1;\n"),
                ("models/load.sql", "SELECT 2;\n"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();

        // The mock engine writes nothing, so the file is written here for `make`.
        fs::write(dir.path().join("models/make.sql"), "SELECT 3;\n").unwrap();
        fs::write(dir.path().join("build/a.txt"), bytes).unwrap();
        let interrupted = MockEngine::new();
        interrupted.set_fail_on_call(1, 1, "other failed");
        assert!(run(dir.path(), &interrupted, &state, false).is_err());
        assert_eq!(sql_run(&interrupted), ["SELECT 3;"]);

        let resumed = MockEngine::new();
        run(dir.path(), &resumed, &state, false).unwrap();
        assert_eq!(sql_run(&resumed), expected, "after {bytes:?}");
    }
}

/// A step that writes a table after another step has read it runs after that reader in
/// every run, so its own execution never counts against the reader: with nothing
/// changed, neither runs again.
#[test]
fn a_later_writer_of_a_table_does_not_make_an_earlier_reader_run_again() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: load\n    sql: models/load.sql\n\
         \x20 - name: read\n    sql: models/read.sql\n\
         \x20 - name: append\n    sql: models/append.sql\n",
        &[
            ("models/load.sql", "CREATE TABLE t AS SELECT 1;"),
            ("models/read.sql", "CREATE TABLE u AS SELECT * FROM t;"),
            ("models/append.sql", "INSERT INTO t VALUES ('b');"),
        ],
    );
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    assert!(graph.steps["read"].reads.contains("t"));
    assert!(graph.steps["append"].produces.contains("t"));
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    for _ in 0..2 {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
    }
}

/// A row an earlier arc wrote holds a fingerprint made of other entries, so it differs
/// with nothing changed. The step stays skipped: running an unchanged `INSERT` again
/// would append its rows twice.
#[test]
fn a_fingerprint_in_an_earlier_format_does_not_run_an_unchanged_step() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: load\n    sql: models/load.sql\n\
         \x20 - name: append\n    sql: models/append.sql\n",
        &[
            ("models/load.sql", "CREATE TABLE t AS SELECT 1;"),
            ("models/append.sql", "INSERT INTO t VALUES ('b');"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    // arc 0.3.0 did not count the creator of a table a step only changes: no entries.
    state
        .states
        .borrow_mut()
        .get_mut("append")
        .unwrap()
        .input_hash = crate::state::content_hash(b"");
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
}

/// A step whose fingerprint has the same entries in both formats is still skipped after
/// an upstream re-run that wrote the same bytes.
#[test]
fn a_fingerprint_arc_0_3_0_wrote_still_matches_unchanged_inputs() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        ALWAYS_FETCHES,
        &[
            ("build/a.txt", "one\n"),
            ("build/b.txt", "loaded\n"),
            ("build/c.txt", "shaped\n"),
            ("models/load.sql", "SELECT 1;\n"),
            ("models/shape.sql", "SELECT 2;\n"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    for name in ["load", "shape"] {
        let mut states = state.states.borrow_mut();
        let row = states.get_mut(name).unwrap();
        row.input_hash = UpstreamInputs::recorded(&row.input_hash).unwrap().all;
    }
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
}

/// A `command:` step may declare the table it loads by its bare name, which arc takes for
/// a file and finds none. Its reader is held to that step's last execution, so it too runs
/// after an interrupted run that ran the step and stopped before the reader.
#[test]
fn a_reader_of_a_name_with_no_file_runs_after_an_interrupted_run() {
    let read = "CREATE TABLE summary AS SELECT count(*) FROM customers;";
    // The SQL step in front keeps `fetch` from being the only kind of step there is: it
    // is `fetch` being a command that lets the name stand for its last run.
    let manifest = |line: &str| {
        format!(
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: load\n    sql: models/load.sql\n\
             \x20 - name: fetch\n    command: \"{line}\"\n    produces: [customers]\n\
             \x20   preconditions:\n      - command: \"true\"\n\
             \x20 - name: other\n    command: \"echo other\"\n\
             \x20 - name: read\n    sql: models/read.sql\n"
        )
    };
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &manifest("echo fetch"),
        &[
            ("models/load.sql", "CREATE TABLE a AS SELECT 1 AS n;"),
            ("models/read.sql", read),
        ],
    );
    let state = MockStateBackend::new();
    // Forced, since a command step that never ran is left to its precondition.
    run(dir.path(), &MockEngine::new(), &state, true).unwrap();
    let settled = MockEngine::new();
    run(dir.path(), &settled, &state, false).unwrap();
    assert!(sql_run(&settled).is_empty(), "{:?}", sql_run(&settled));

    // `fetch` runs again, for its new command line, then `other` fails.
    fs::write(dir.path().join("arcform.yaml"), manifest("echo again")).unwrap();
    let interrupted = MockEngine::new();
    interrupted.set_fail_on_call(1, 1, "other failed");
    assert!(run(dir.path(), &interrupted, &state, false).is_err());
    assert!(sql_run(&interrupted).is_empty());

    let resumed = MockEngine::new();
    run(dir.path(), &resumed, &state, false).unwrap();
    assert_eq!(sql_run(&resumed), [read]);
    let after = MockEngine::new();
    run(dir.path(), &after, &state, false).unwrap();
    assert!(sql_run(&after).is_empty(), "{:?}", sql_run(&after));
}

/// What a later step wrote to a table kept from run to run is new to an earlier reader in
/// the next run, as for a step that takes the highest value loaded so far. When a step
/// upstream makes the writer run, the reader still runs, once for each such write.
#[test]
fn an_earlier_reader_of_a_kept_table_runs_after_a_later_step_wrote_to_it() {
    let read = "CREATE TABLE u AS SELECT * FROM t;";
    let append = "INSERT INTO t VALUES ('b');";
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: create\n    sql: models/create.sql\n\
         \x20 - name: read\n    sql: models/read.sql\n\
         \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
         \x20 - name: append\n    sql: models/append.sql\n    depends_on: [build/a.txt]\n",
        &[
            ("build/a.txt", "one\n"),
            ("models/create.sql", "CREATE TABLE t (id INT);"),
            ("models/read.sql", read),
            ("models/append.sql", append),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();

    // `append` wrote after `read` read, and has new bytes to load: both run.
    fs::write(dir.path().join("build/a.txt"), "two\n").unwrap();
    let loaded = MockEngine::new();
    run(dir.path(), &loaded, &state, false).unwrap();
    assert_eq!(sql_run(&loaded), [read, append]);

    // Nothing new to load, but `read` has not seen what `append` wrote last time.
    let caught_up = MockEngine::new();
    run(dir.path(), &caught_up, &state, false).unwrap();
    assert_eq!(sql_run(&caught_up), [read]);

    let settled = MockEngine::new();
    run(dir.path(), &settled, &state, false).unwrap();
    assert!(sql_run(&settled).is_empty(), "{:?}", sql_run(&settled));
}

/// A state read that fails while arc decides what is stale fails the run. Taking it for
/// a step with nothing recorded would skip a step whose input was rebuilt.
#[test]
fn a_failed_state_read_while_deciding_what_is_stale_fails_the_run() {
    let fetch = "  - name: fetch\n    command: \"echo fetch\"\n    produces: [customers]\n\
        \x20   preconditions:\n      - command: \"true\"\n\
        \x20 - name: read\n    sql: models/read.sql\n";
    let load = "  - name: load\n    sql: models/load.sql\n    produces: [build/a.txt]\n";
    let extra = "  - name: extra\n    sql: models/extra.sql\n";
    let report = "  - name: report\n    sql: models/report.sql\n    depends_on: [build/a.txt]\n";
    let manifest = |steps: &str| format!("name: t\nengine: duckdb\nsteps:\n{steps}");
    for (first, then) in [
        // A name with no file, compared by its command's last run.
        (manifest(fetch), manifest(fetch)),
        // A file, and a table one of whose two writers has been removed.
        (
            manifest(&format!("{load}{extra}{report}")),
            manifest(&format!("{load}{report}")),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &first,
            &[
                ("build/a.txt", "one\n"),
                (
                    "models/read.sql",
                    "CREATE TABLE summary AS SELECT count(*) FROM customers;",
                ),
                ("models/load.sql", "CREATE TABLE t AS SELECT 1;"),
                ("models/extra.sql", "INSERT INTO t VALUES ('b');"),
                ("models/report.sql", "CREATE TABLE u AS SELECT * FROM t;"),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, true).unwrap();
        fs::write(dir.path().join("arcform.yaml"), &then).unwrap();

        // Nothing is stale, so every read is one that decides whether something is.
        let mut failed = 0;
        loop {
            state.reads_before_failure.set(Some(failed));
            let result = run(dir.path(), &MockEngine::new(), &state, false);
            if state.reads_before_failure.take().is_some() {
                result.unwrap();
                break;
            }
            assert!(result.is_err(), "read {failed} failed and the run did not");
            failed += 1;
        }
        assert!(failed > 0);
    }
}

/// A state read that fails is never taken for a changed input: a step whose upstream ran
/// again does not run because what it last read could not be looked up.
#[test]
fn a_failed_state_read_does_not_run_an_unchanged_step() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: load\n    sql: models/load.sql\n\
         \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [build/a.txt]\n\
         \x20 - name: copy\n    sql: models/copy.sql\n    depends_on: [build/a.txt]\n",
        &[
            ("build/a.txt", "one\n"),
            ("models/load.sql", "CREATE TABLE a AS SELECT 1 AS n;"),
            ("models/copy.sql", "CREATE TABLE t AS SELECT * FROM a;"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();

    let mut failed = 0;
    loop {
        state.reads_before_failure.set(Some(failed));
        let engine = MockEngine::new();
        let result = run(dir.path(), &engine, &state, false);
        assert!(
            sql_run(&engine).is_empty(),
            "read {failed} failed and ran {:?}",
            sql_run(&engine)
        );
        if state.reads_before_failure.take().is_some() {
            result.unwrap();
            break;
        }
        failed += 1;
    }
    assert!(failed > 0);
}

/// Taking a step out of the manifest is not new data: a step that changed the
/// table it made does not run again for it, which would append its rows twice.
#[test]
fn removing_an_upstream_step_does_not_run_an_unchanged_step() {
    let load = "  - name: load\n    sql: models/load.sql\n";
    let append = "  - name: append\n    sql: models/append.sql\n";
    let manifest = |steps: &str| format!("name: t\nengine: duckdb\nsteps:\n{steps}");
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &manifest(&format!("{load}{append}")),
        &[
            ("models/load.sql", "CREATE TABLE t AS SELECT 1;"),
            ("models/append.sql", "INSERT INTO t VALUES ('b');"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();

    // The table is loaded, so the step that loaded it goes.
    fs::write(dir.path().join("arcform.yaml"), manifest(append)).unwrap();
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
}

/// Removing the step an interrupted run failed at does not hide that the run rebuilt a
/// table: the table's reader still runs, for the inputs it had then and has now.
#[test]
fn a_reader_runs_after_the_step_an_interrupted_run_failed_at_is_removed() {
    let load = "  - name: load\n    sql: models/load.sql\n    depends_on: [data/in.txt]\n";
    let enrich = "  - name: enrich\n    sql: models/enrich.sql\n";
    let report = "  - name: report\n    sql: models/report.sql\n";
    let manifest = |steps: &str| format!("name: t\nengine: duckdb\nsteps:\n{steps}");
    let read = "CREATE TABLE u AS SELECT * FROM t;";
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &manifest(&format!("{load}{enrich}{report}")),
        &[
            ("data/in.txt", "one\n"),
            ("models/load.sql", "CREATE TABLE t AS SELECT 1;"),
            ("models/enrich.sql", "INSERT INTO t VALUES ('b');"),
            ("models/report.sql", read),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();

    fs::write(dir.path().join("data/in.txt"), "two\n").unwrap();
    let interrupted = MockEngine::new();
    interrupted.set_fail_on_call(1, 1, "enrich failed");
    assert!(run(dir.path(), &interrupted, &state, false).is_err());

    fs::write(
        dir.path().join("arcform.yaml"),
        manifest(&format!("{load}{report}")),
    )
    .unwrap();
    let resumed = MockEngine::new();
    run(dir.path(), &resumed, &state, false).unwrap();
    assert_eq!(sql_run(&resumed), [read]);
    let after = MockEngine::new();
    run(dir.path(), &after, &state, false).unwrap();
    assert!(sql_run(&after).is_empty(), "{:?}", sql_run(&after));
}

/// A step added above a reader, or renamed, that ran in an interrupted run wrote something
/// the reader has not read, though the reader's row does not name it.
#[test]
fn a_reader_runs_after_an_interrupted_run_ran_a_step_added_or_renamed_above_it() {
    let load = "  - name: load\n    sql: models/load.sql\n";
    let rest = "  - name: other\n    command: \"echo other\"\n\
        \x20 - name: report\n    sql: models/report.sql\n";
    let manifest = |steps: &str| format!("name: t\nengine: duckdb\nsteps:\n{steps}{rest}");
    let read = "CREATE TABLE u AS SELECT * FROM t;";
    let added = format!("{load}  - name: extra\n    sql: models/extra.sql\n");
    let renamed = load.replace("name: load", "name: fill");
    for edited in [added, renamed] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &manifest(load),
            &[
                ("models/load.sql", "CREATE TABLE t AS SELECT 1;"),
                ("models/extra.sql", "INSERT INTO t VALUES ('b');"),
                ("models/report.sql", read),
            ],
        );
        let state = MockStateBackend::new();
        run(dir.path(), &MockEngine::new(), &state, false).unwrap();

        fs::write(dir.path().join("arcform.yaml"), manifest(&edited)).unwrap();
        let interrupted = MockEngine::new();
        interrupted.set_fail_on_call(1, 1, "other failed");
        assert!(run(dir.path(), &interrupted, &state, false).is_err());
        assert_eq!(sql_run(&interrupted).len(), 1, "{edited}");

        let resumed = MockEngine::new();
        run(dir.path(), &resumed, &state, false).unwrap();
        assert_eq!(sql_run(&resumed), [read], "{edited}");
        let after = MockEngine::new();
        run(dir.path(), &after, &state, false).unwrap();
        assert!(sql_run(&after).is_empty(), "{:?}", sql_run(&after));
    }
}

/// What counts as something a reader that last ran at "5" has not read.
#[test]
fn an_input_is_missed_when_it_changed_or_the_step_behind_it_ran_since() {
    let map = |held: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
        held.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let at = |n: usize| format!("{n:06}");
    let read = UpstreamInputs {
        before: map(&[("ran\u{1f}load", at(3).as_str()), ("read\u{1f}a.txt", "aa")]),
        ..Default::default()
    };
    for (input, holds, ran, missed) in [
        ("ran\u{1f}load", at(3), at(3), false),
        ("ran\u{1f}load", at(6), at(6), true),
        ("read\u{1f}a.txt", "aa".to_string(), at(6), false),
        ("read\u{1f}a.txt", "bb".to_string(), at(6), true),
        ("ran\u{1f}new", at(4), at(4), false),
        ("ran\u{1f}new", at(6), at(6), true),
        (
            "ran\u{1f}new",
            "never".to_string(),
            "never".to_string(),
            false,
        ),
        ("read\u{1f}b.txt", "bb".to_string(), at(4), false),
        ("read\u{1f}b.txt", "bb".to_string(), at(6), true),
    ] {
        let now = UpstreamInputs {
            before: map(&[(input, holds.as_str())]),
            runs: map(&[(input, ran.as_str())]),
            ..Default::default()
        };
        assert_eq!(
            missed_upstream(&read, &at(5), &now),
            missed,
            "{input} holding {holds}, ran at {ran}"
        );
    }
    // An input that is gone says nothing.
    assert!(!missed_upstream(&read, &at(5), &UpstreamInputs::default()));
}

/// A step added above a reader, to make a file the reader now reads, ran in an interrupted
/// run: the reader has not read that file, though neither its own SQL nor its outputs changed.
#[test]
fn a_reader_runs_after_an_interrupted_run_made_a_file_it_now_reads() {
    let make = "  - name: make\n    sql: models/make.sql\n    produces: [build/a.txt]\n";
    let rest = "  - name: other\n    command: \"echo other\"\n\
        \x20 - name: load\n    sql: models/load.sql\n";
    let head = "name: t\nengine: duckdb\nsteps:\n";
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &format!("{head}{rest}"),
        &[
            // The mock engine writes nothing, so the file `make` makes is here already.
            ("build/a.txt", "one\n"),
            ("models/make.sql", "SELECT 1;\n"),
            ("models/load.sql", "SELECT 2;\n"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();

    let edited = format!("{head}{make}{rest}    depends_on: [build/a.txt]\n");
    fs::write(dir.path().join("arcform.yaml"), edited).unwrap();
    let interrupted = MockEngine::new();
    interrupted.set_fail_on_call(1, 1, "other failed");
    assert!(run(dir.path(), &interrupted, &state, false).is_err());
    assert_eq!(sql_run(&interrupted), ["SELECT 1;"]);

    let resumed = MockEngine::new();
    run(dir.path(), &resumed, &state, false).unwrap();
    assert_eq!(sql_run(&resumed), ["SELECT 2;"]);
    let after = MockEngine::new();
    run(dir.path(), &after, &state, false).unwrap();
    assert!(sql_run(&after).is_empty(), "{:?}", sql_run(&after));
}

/// The row keeps what each input held and the hash over them all, in the marked format, and
/// not when each step ran: that is read afresh from the steps' own rows.
#[test]
fn a_row_keeps_what_each_input_held_in_the_marked_format() {
    let one = |v: &str| std::collections::BTreeMap::from([("in".to_string(), v.to_string())]);
    let row = UpstreamInputs {
        before: one("held"),
        all: "hash".to_string(),
        runs: one("time"),
    }
    .to_row();
    assert_eq!(row, r#"v2:{"all":"hash","before":{"in":"held"}}"#);
    let read = UpstreamInputs::recorded(&row).unwrap();
    assert_eq!((read.before, read.all.as_str()), (one("held"), "hash"));
}

/// A step that stops reading what another makes is no longer held to when that one runs,
/// however often it does.
#[test]
fn a_step_that_no_longer_depends_on_a_command_does_not_run_for_it() {
    let manifest = |depends: &str| {
        format!(
            "name: t\nengine: duckdb\nsteps:\n\
             \x20 - name: fetch\n    command: \"echo fetch\"\n    produces: [customers]\n\
             \x20 - name: append\n    sql: models/append.sql\n{depends}"
        )
    };
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &manifest("    depends_on: [customers]\n"),
        &[("models/append.sql", "INSERT INTO t VALUES ('b');")],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    fs::write(dir.path().join("arcform.yaml"), manifest("")).unwrap();
    for _ in 0..3 {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
    }

    // Nor for the command going, though it ran many times since `append` last read it.
    let gone = "name: t\nengine: duckdb\nsteps:\n  - name: append\n    sql: models/append.sql\n";
    fs::write(dir.path().join("arcform.yaml"), gone).unwrap();
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
}

/// Starting to read a file is not new data when the step that makes it has not run since: a
/// step that appends does not run again for the edit.
#[test]
fn starting_to_read_an_older_file_does_not_run_an_unchanged_step() {
    let before = "name: t\nengine: duckdb\nsteps:\n\
        \x20 - name: make\n    sql: models/make.sql\n    produces: [build/a.txt]\n\
        \x20 - name: append\n    sql: models/append.sql\n";
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        before,
        &[
            ("build/a.txt", "one\n"),
            ("models/make.sql", "SELECT 1;\n"),
            ("models/append.sql", "INSERT INTO t VALUES ('b');"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();

    let after = format!("{before}    depends_on: [build/a.txt]\n");
    fs::write(dir.path().join("arcform.yaml"), after).unwrap();
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(sql_run(&engine).is_empty(), "{:?}", sql_run(&engine));
}

/// A backend that can't write the rows whose key starts with `refuses`.
struct RefusesRows {
    inner: MockStateBackend,
    refuses: &'static str,
}

impl StateBackend for RefusesRows {
    fn init(&self) -> Result<()> {
        self.inner.init()
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
        self.inner.get_step_state(step_name)
    }

    fn record_step(
        &self,
        step_name: &str,
        ran_with: RanWith<'_>,
        status: StepStatus,
    ) -> Result<()> {
        if step_name.starts_with(self.refuses) {
            return Err(Error::StateBackend("the state is locked".to_string()));
        }
        self.inner.record_step(step_name, ran_with, status)
    }

    fn start_run(&self) -> Result<String> {
        self.inner.start_run()
    }

    fn finish_run(
        &self,
        run_id: &str,
        steps_executed: usize,
        outcome: &str,
        total_retries: usize,
    ) -> Result<()> {
        self.inner
            .finish_run(run_id, steps_executed, outcome, total_retries)
    }
}

/// A conditional block whose start or finish can't be recorded reads as failed in the run
/// log and the status stream alike, with the reason. Without its start, it runs nothing.
#[test]
fn a_block_whose_start_or_finish_cant_be_recorded_reads_as_failed_everywhere() {
    let plain = "    steps:\n      - name: inner\n        sql: inner.sql\n";
    let list = "    for_each: { values: [a], key: k }\n    steps:\n      - name: inner\n        \
                command: echo \"$ARC_ITEM_K\"\n";
    for (steps, refuses, inner_runs) in [
        (plain, ":block_started:", false),
        (plain, ":block_finished:", true),
        (list, ":block_started:", false),
        (list, ":block_finished:", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: t\ndb: t.duckdb\nsteps:\n  - name: gate\n    only_if: \"SELECT true\"\n{steps}"
            ),
            &[("inner.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;")],
        );
        let state = RefusesRows {
            inner: MockStateBackend::new(),
            refuses,
        };
        let err = run(dir.path(), &crate::engine::DuckDbEngine, &state, false).unwrap_err();
        assert!(err.to_string().contains("the state is locked"), "{err}");

        let log = dir.path().join("build/.arcform/runs");
        let record: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(log.join("run-1.json")).unwrap()).unwrap();
        let step = |name: &str| {
            record["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == name)
                .unwrap()
        };
        let inner = step("inner");
        assert_eq!(inner["status"]["state"] == "success", inner_runs, "{inner}");
        let gate = step("gate");
        assert_eq!(gate["status"]["state"], "failed", "{gate}");
        assert!(
            gate["status"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("the state is locked")),
            "{gate}"
        );
        assert_eq!(gate["attempts"], 1, "{gate}");
        assert!(gate["start_sec"].as_f64().is_some(), "{gate}");
        assert!(
            gate["duration_sec"].as_f64().is_some_and(|d| d > 0.0),
            "{gate}"
        );
        let condition = &gate["block_info"]["condition"];
        assert_eq!(condition["sql_text"], "SELECT true", "{gate}");
        assert_eq!(condition["answer"], true, "{gate}");
        let stream = fs::read_to_string(log.join("run-1.jsonl")).unwrap();
        assert!(
            stream
                .lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
                .any(|l| l["step"] == "gate" && l["state"] == "failed"),
            "{stream}"
        );
    }
}

#[test]
fn a_list_check_whose_inflight_marker_cant_be_recorded_marks_check_failed() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        r#"name: t
db: t.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: check_one
        check: check_one.sql
        severity: warn
        risk: "prep error check"
"#,
        &[
            ("seed.sql", "CREATE OR REPLACE TABLE nums AS SELECT 1 AS n;"),
            ("check_one.sql", "SELECT n FROM nums WHERE n < 0"),
        ],
    );
    let state = RefusesRows {
        inner: MockStateBackend::new(),
        refuses: ":item_sql_inflight:",
    };
    let err = run(dir.path(), &crate::engine::DuckDbEngine, &state, false).unwrap_err();
    assert!(err.to_string().contains("the state is locked"), "{err}");

    let log = dir.path().join("build/.arcform/runs");
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(log.join("run-1.json")).unwrap()).unwrap();
    assert_eq!(record["run"]["checks"]["failed"], 1, "{record}");
    assert_eq!(record["run"]["checks"]["passed"], 0, "{record}");
    let step = |name: &str| {
        record["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap()
    };
    let check_one = step("check_one");
    assert_eq!(check_one["status"]["state"], "failed", "{check_one}");
    assert_eq!(check_one["check"]["success"], false, "{check_one}");
    assert!(
        check_one["check"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("the state is locked")),
        "{check_one}"
    );
    let acme_steps = step("items")["block_info"]["items"][0]["steps"]
        .as_array()
        .unwrap();
    let item_check = acme_steps
        .iter()
        .find(|s| s["step"] == "check_one")
        .expect("item must record a failed check_one ItemStep");
    assert_eq!(item_check["state"], "failed", "{item_check}");
    assert_eq!(item_check["check"]["success"], false, "{item_check}");
}

/// When a step of one conditional block is due because another may have written over what it
/// made, for each way the two blocks' last runs can stand.
#[test]
fn a_block_is_written_over_only_by_one_that_shares_its_output_and_started_later() {
    use crate::runner::block_run::remade_by_another_condition;

    let dir = tempfile::tempdir().unwrap();
    let plain = |name: &str, step: &str, condition: &str| {
        format!(
            "  - name: {name}\n{condition}    steps:\n      - name: {step}\n        sql: {step}.sql\n"
        )
    };
    let when = "    only_if: \"SELECT true\"\n";
    let list = "  - name: parts\n    only_if: \"SELECT true\"\n    for_each: { values: [a, b], key: k }\n    \
                steps:\n      - name: fill\n        op: convert_charset@1\n        \
                with: { input: raw, output: \"clean_{{k}}\", column: txt }\n";
    let manifest_text = format!(
        "name: t\ndb: t.duckdb\nsteps:\n{}{}{}{}{list}",
        plain("mine", "total", when),
        plain("same", "total_again", when),
        plain("apart", "other", when),
        plain(
            "always",
            "total_always",
            "    retry: { max_attempts: 2, backoff_sec: 1 }\n"
        ),
    );
    setup_project(
        dir.path(),
        &manifest_text,
        &[
            (
                "total.sql",
                "CREATE OR REPLACE TABLE clean_total AS SELECT 1 AS n;",
            ),
            (
                "total_again.sql",
                "CREATE OR REPLACE TABLE clean_total AS SELECT 2 AS n;",
            ),
            (
                "total_always.sql",
                "CREATE OR REPLACE TABLE clean_total AS SELECT 3 AS n;",
            ),
            (
                "other.sql",
                "CREATE OR REPLACE TABLE other AS SELECT 1 AS n;",
            ),
        ],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    let at = |hour: u32| format!("2026-01-01 {hour:02}:00:00");
    // Whether `step` of `block`, which finished in run-5 at 05:00 unless `finished` says it
    // never did, is due once `other` started in `run` at `hour`, seen from run-9.
    let asks = |block: &str, step: &str, finished: bool, other: &str, run: &str, hour: u32| {
        let state = MockStateBackend::new();
        let row = |key: String, run: &str, hour: u32| {
            let ran_with = RanWith {
                artifact_hash: run,
                ..RanWith::default()
            };
            state
                .record_step(&key, ran_with, StepStatus::Success)
                .unwrap();
            state.states.borrow_mut().get_mut(&key).unwrap().last_run_at = at(hour);
        };
        if finished {
            row(format!(":block_finished:{block}"), "run-5", 5);
        }
        row(format!(":block_started:{other}"), run, hour);
        let block = manifest.blocks().find(|b| b.name == block).unwrap();
        remade_by_another_condition(&manifest, &graph, &state, block, step, "run-9").unwrap()
    };

    assert!(asks("mine", "total", true, "same", "run-6", 6), "later");
    assert!(asks("mine", "total", true, "same", "run-6", 5), "a tie");
    assert!(
        asks("mine", "total", false, "same", "run-1", 1),
        "mine never finished"
    );
    assert!(
        asks("mine", "total", true, "parts", "run-6", 6),
        "a list covers it"
    );
    assert!(
        asks("parts", "fill", true, "mine", "run-6", 6),
        "the list asks"
    );

    assert!(!asks("mine", "total", true, "same", "run-4", 4), "earlier");
    assert!(
        !asks("mine", "total", true, "same", "run-5", 6),
        "the same run"
    );
    assert!(!asks("mine", "total", true, "same", "run-9", 9), "this run");
    assert!(
        !asks("mine", "total", false, "same", "run-9", 9),
        "this run, never finished"
    );
    assert!(
        !asks("mine", "total", true, "apart", "run-6", 6),
        "nothing shared"
    );
    assert!(!asks("mine", "total", true, "mine", "run-6", 6), "itself");
    assert!(
        !asks("mine", "total", true, "always", "run-6", 6),
        "no condition"
    );

    // A row that can't be read is an error, not an answer.
    for reads in 0..2 {
        let state = MockStateBackend::new();
        state.reads_before_failure.set(Some(reads));
        let block = manifest.blocks().find(|b| b.name == "mine").unwrap();
        remade_by_another_condition(&manifest, &graph, &state, block, "total", "run-9")
            .expect_err("a failed read");
    }
}

/// A backend whose reads of the rows under `step`'s name can be told to fail once.
struct FailsOneRead {
    inner: MockStateBackend,
    step: &'static str,
    /// How many reads of those rows succeed before one fails, counted from the last time it
    /// was set, and from the step's last record when `after_record` is set.
    left: std::cell::Cell<Option<usize>>,
    after_record: bool,
}

impl StateBackend for FailsOneRead {
    fn init(&self) -> Result<()> {
        self.inner.init()
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
        if step_name.starts_with(self.step)
            && let Some(left) = self.left.get()
        {
            self.left.set(left.checked_sub(1));
            if left == 0 {
                return Err(Error::StateBackend("the row cannot be read".to_string()));
            }
        }
        self.inner.get_step_state(step_name)
    }

    fn record_step(
        &self,
        step_name: &str,
        ran_with: RanWith<'_>,
        status: StepStatus,
    ) -> Result<()> {
        if self.after_record && step_name.starts_with(self.step) {
            self.left.set(Some(0));
        }
        self.inner.record_step(step_name, ran_with, status)
    }

    fn start_run(&self) -> Result<String> {
        self.inner.start_run()
    }

    fn finish_run(
        &self,
        run_id: &str,
        steps_executed: usize,
        outcome: &str,
        total_retries: usize,
    ) -> Result<()> {
        self.inner
            .finish_run(run_id, steps_executed, outcome, total_retries)
    }
}

/// When arc can't read when an item's step last ran, it can't say what that step left, so the
/// item fails: its later steps are not judged by a guess.
#[test]
fn an_item_fails_when_what_its_earlier_step_left_cant_be_told() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\ndb: t.duckdb\nsteps:\n  - name: each\n    for_each: { values: [a], key: k }\n    \
         steps:\n      - name: load\n        command: echo load\n        produces: [\"seen_{{k}}\"]\n      \
         - name: then\n        command: echo then\n",
        &[],
    );
    let state = FailsOneRead {
        inner: MockStateBackend::new(),
        step: "load",
        left: std::cell::Cell::new(None),
        after_record: true,
    };
    let err = run(dir.path(), &crate::engine::DuckDbEngine, &state, false).unwrap_err();
    assert!(err.to_string().contains("the row cannot be read"), "{err}");
}

/// A pause is taken when arc can't tell whether the steps after it would run.
#[test]
fn a_pause_is_taken_when_the_steps_after_it_cant_be_judged() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\ndb: t.duckdb\nsteps:\n  - name: raw\n    sql: raw.sql\n  - name: each\n    \
         for_each: { values: [a], key: k }\n    steps:\n      - name: rest\n        \
         wait: { for: { sec: 0.01 } }\n      - name: fill\n        op: convert_charset@1\n        \
         with: { input: raw, output: \"clean_{{k}}\", column: txt }\n",
        &[(
            "raw.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'x' AS txt;",
        )],
    );
    let state = FailsOneRead {
        inner: MockStateBackend::new(),
        step: "fill",
        left: std::cell::Cell::new(None),
        after_record: false,
    };
    let states = |run_id: &str| {
        let log = dir
            .path()
            .join(format!("build/.arcform/runs/{run_id}.json"));
        let record: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(log).unwrap()).unwrap();
        let each = record["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "each")
            .unwrap()
            .clone();
        let steps = each["block_info"]["items"][0]["steps"].clone();
        [0, 1].map(|i| steps[i]["state"].as_str().unwrap().to_string())
    };
    let engine = crate::engine::DuckDbEngine;
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(states("run-1"), ["success", "success"]);
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(states("run-2"), ["skipped", "skipped"]);
    // The row is read once to judge the step and once to say what it left.
    for (run_id, reads) in [("run-3", 0), ("run-4", 1)] {
        state.left.set(Some(reads));
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(states(run_id), ["success", "skipped"], "{reads} reads");
    }
}

/// When arc can't read whether another conditional block has written over this one, the run
/// stops, for a list and a plain block alike, where passing the steps over would be a guess.
#[test]
fn a_run_stops_when_it_cant_tell_whether_a_block_was_written_over() {
    let plain = "  - name: mine\n    only_if: \"SELECT true\"\n    steps:\n      - name: sum\n        \
                 sql: sum.sql\n";
    let list = "  - name: mine\n    only_if: \"SELECT true\"\n    \
                for_each: { values: [a], key: k }\n    steps:\n      - name: fill\n        \
                op: convert_charset@1\n        \
                with: { input: raw, output: \"clean_{{k}}\", column: txt }\n";
    for block in [plain, list] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!("name: t\ndb: t.duckdb\nsteps:\n  - name: raw\n    sql: raw.sql\n{block}"),
            &[
                (
                    "raw.sql",
                    "CREATE OR REPLACE TABLE raw AS SELECT 'x' AS txt;",
                ),
                ("sum.sql", "CREATE OR REPLACE TABLE total AS SELECT 1 AS n;"),
            ],
        );
        let state = FailsOneRead {
            inner: MockStateBackend::new(),
            step: ":block_finished:mine",
            left: std::cell::Cell::new(None),
            after_record: false,
        };
        let engine = crate::engine::DuckDbEngine;
        run(dir.path(), &engine, &state, false).unwrap();
        state.left.set(Some(0));
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert!(err.to_string().contains("the row cannot be read"), "{err}");
        run(dir.path(), &engine, &state, false).unwrap();
    }
}

/// When clearing `:item_sql_inflight:<block>` fails after item 1 succeeds, remaining items
/// must be marked `not_run` and keep their previously recorded files on disk rather than
/// being treated as removed items and deleted during cleanup.
#[test]
fn inflight_clear_error_preserves_unvisited_item_files_and_marks_not_run() {
    struct FailsClear {
        inner: MockStateBackend,
        fail_prefix: &'static str,
        armed: std::cell::Cell<bool>,
    }
    impl StateBackend for FailsClear {
        fn init(&self) -> Result<()> {
            self.inner.init()
        }
        fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
            self.inner.get_step_state(step_name)
        }
        fn record_step(
            &self,
            step_name: &str,
            ran_with: RanWith<'_>,
            status: StepStatus,
        ) -> Result<()> {
            self.inner.record_step(step_name, ran_with, status)
        }
        fn clear_step_state(&self, step_name: &str) -> Result<bool> {
            if self.armed.get() && step_name.starts_with(self.fail_prefix) {
                return Err(Error::StateBackend("inflight clear locked".to_string()));
            }
            self.inner.clear_step_state(step_name)
        }
        fn start_run(&self) -> Result<String> {
            self.inner.start_run()
        }
        fn finish_run(
            &self,
            run_id: &str,
            steps_executed: usize,
            outcome: &str,
            total_retries: usize,
        ) -> Result<()> {
            self.inner
                .finish_run(run_id, steps_executed, outcome, total_retries)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        r#"name: t
db: build/t.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: export_one
        op: parquet_export@1
        with:
          input: seed
          dest: "build/{{ticker}}.parquet"
      - name: write_one
        sql: write_one.sql
"#,
        &[
            ("seed.sql", "CREATE OR REPLACE TABLE seed AS SELECT 1 AS v;"),
            (
                "write_one.sql",
                "CREATE OR REPLACE TABLE prices AS SELECT '{{ticker}}' AS k, 1 AS v;",
            ),
        ],
    );
    let state = FailsClear {
        inner: MockStateBackend::new(),
        fail_prefix: ":item_sql_inflight:",
        armed: std::cell::Cell::new(false),
    };
    let engine = crate::engine::DuckDbEngine;

    // Run 1 succeeds and writes both `build/ACME.parquet` and `build/APEX.parquet`.
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(dir.path().join("build/ACME.parquet").exists());
    assert!(dir.path().join("build/APEX.parquet").exists());

    // Run 2 forces execution with `:item_sql_inflight:` clear armed to fail after item 1.
    state.armed.set(true);
    let err = run(dir.path(), &engine, &state, true).unwrap_err();
    assert!(err.to_string().contains("inflight clear locked"), "{err}");

    // Item 2 was not visited, so its file must survive and `items_items` must mark it `not_run`.
    assert!(
        dir.path().join("build/APEX.parquet").exists(),
        "unvisited item's file must not be deleted as removed"
    );
    let conn = duckdb::Connection::open(dir.path().join("build/t.duckdb")).unwrap();
    let outcomes: Vec<(String, String)> = conn
        .prepare("SELECT ticker, outcome FROM items_items ORDER BY ticker")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ("ACME".to_string(), "done".to_string()),
            ("APEX".to_string(), "not_run".to_string()),
        ]
    );
}
