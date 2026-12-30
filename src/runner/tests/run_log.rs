//! What a run writes down: its contract, its stream and its outcome.

use super::*;

// ---- Live Protocol+Run contract ----

// The record names the commit the Protocol was at when the run began, and a clean checkout
// reads clean though the run wrote an untracked file and its own `build/` output.
#[test]
fn test_contract_names_the_commit_the_run_began_at() {
    use crate::contract::Contract;

    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: git\nsteps:\n  - name: make\n    command: echo hi > made.txt\n";
    setup_project(dir.path(), yaml, &[]);
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "one"]);
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let head = String::from_utf8(head.stdout).unwrap().trim().to_string();

    let engine = MockEngine::new();
    engine.set_command_writes("echo hi > made.txt", &dir.path().join("made.txt"), b"hi\n");
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert!(
        dir.path().join("made.txt").exists(),
        "the run wrote an untracked file"
    );
    assert!(
        crate::contract::git_info(dir.path()).unwrap().dirty,
        "read after the run, the tree is dirty"
    );

    let raw = std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap();
    let contract: Contract = serde_json::from_str(&raw).unwrap();
    let recorded = contract
        .run
        .protocol
        .git
        .expect("a checkout records its commit");
    assert_eq!(recorded.commit, head);
    assert!(
        !recorded.dirty,
        "the run's own output must not make it dirty"
    );
}

// A successful run persists a deserializable JSON contract with a measured
// row-count, per-statement SQL lineage, and a per-step + run_complete status
// stream. Row-count is measured against a real DuckDB table pre-seeded into the
// run database (the mock engine records but doesn't materialize tables).
#[test]
fn test_contract_persisted_with_row_count_and_stream() {
    use crate::contract::{Contract, StepKind};

    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: widgets\ndb: pipeline.duckdb\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: tally\n    sql: models/tally.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            (
                "models/load.sql",
                "CREATE TABLE widgets (id INTEGER, name TEXT);\n",
            ),
            (
                "models/tally.sql",
                "CREATE TABLE widget_tally AS SELECT count(*) AS n FROM widgets;\n",
            ),
        ],
    );

    // Pre-seed the run database with a real `widgets` table so the contract's
    // live row-count measure has something to count. Scoped so the connection
    // closes before the run opens the same file.
    {
        let conn = crate::scratch_duckdb::open(&dir.path().join("pipeline.duckdb")).unwrap();
        conn.execute_batch(
            "CREATE TABLE widgets (id INTEGER, name TEXT); \
                 INSERT INTO widgets VALUES (1,'a'),(2,'b'),(3,'c');",
        )
        .unwrap();
    }

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    // (a) The per-run JSON exists and deserializes.
    let json_path = dir.path().join("build/.arcform/runs/run-1.json");
    assert!(
        json_path.exists(),
        "contract JSON should exist at {json_path:?}"
    );
    let raw = std::fs::read_to_string(&json_path).unwrap();
    let contract: Contract = serde_json::from_str(&raw).expect("contract JSON deserializes");

    assert_eq!(contract.contract_version, "b5/1");
    assert_eq!(contract.run.outcome, "success");
    assert_eq!(contract.run.run_id, "run-1");
    assert_eq!(contract.run.attempt_id, "run-1");
    assert_eq!(contract.run.engine.arc, env!("CARGO_PKG_VERSION"));
    // The commit arc was built from, which a build from a git checkout always knows. It is
    // the one `arc --version` names, which `tests/build_commit.rs` checks against git.
    let git = contract
        .run
        .engine
        .arc_git
        .clone()
        .expect("built from a git checkout");
    let line = env!("ARCFORM_VERSION_LINE");
    let dirty = if git.dirty { "-dirty" } else { "" };
    assert!(
        line.ends_with(&format!("({}{dirty})", &git.commit[..12])),
        "{line} names another commit than {git:?}"
    );
    assert_eq!(git.commit.len(), 40);
    assert!(contract.run.protocol.manifest_sha256.is_some());

    // (b) At least one asset with a dotted id + kind + a populated row_count.
    let widgets = contract
        .assets
        .iter()
        .find(|a| a.name == "widgets")
        .expect("widgets asset present");
    assert_eq!(widgets.id, "table:widgets");
    assert_eq!(widgets.kind, "table");
    assert_eq!(
        widgets.row_count,
        Some(3),
        "row_count measured from the run db"
    );
    assert_eq!(widgets.produced_by.as_deref(), Some("load"));
    assert!(widgets.consumed_by.contains(&"tally".to_string()));

    // (c) A sql step carries non-empty sql_text + sql_hash + per-statement lineage.
    let load = contract.steps.iter().find(|s| s.name == "load").unwrap();
    assert_eq!(load.kind, StepKind::Sql);
    let sql = load.sql.as_ref().expect("sql detail present");
    assert!(!sql.sql_text.is_empty(), "sql_text captured");
    assert!(!sql.sql_hash.is_empty(), "sql_hash captured");
    // Per-statement lineage records the produced table (keeps the statement handle
    // to check its byte range).
    let widget_stmt = sql
        .statements
        .iter()
        .find(|st| st.produces.contains(&"widgets".to_string()))
        .expect("per-statement lineage records the produced table");
    // Measured asset fields: a relational asset carries its storage bytes
    // and a deterministic sha256-hex content hash of its rows.
    assert!(
        widgets.bytes.is_some(),
        "table bytes measured from storage blocks"
    );
    let hash = widgets
        .content_hash
        .as_ref()
        .expect("table content_hash computed");
    assert_eq!(hash.len(), 64, "content_hash is sha256 hex: {hash}");
    assert!(
        hash.chars().all(|c| c.is_ascii_hexdigit()),
        "content_hash is hex: {hash}"
    );
    // (c2) the producing statement carries a byte range that slices its
    // own source out of sql_text.
    let [lo, hi] = widget_stmt
        .byte_range
        .expect("statement carries a byte range");
    assert!(sql.sql_text[lo..hi].to_lowercase().contains("widgets"));
    // (c3) an executed step records ≥1 attempt and a wall-clock duration.
    assert!(
        load.attempts >= 1,
        "executed step records its attempt count"
    );
    assert!(
        load.duration_sec.is_some(),
        "executed step records its duration"
    );
    // (c4) each executed step records where it started, on the duration's clock,
    // so a later step starts no earlier than the step before it ended.
    let tally = contract.steps.iter().find(|s| s.name == "tally").unwrap();
    let (load_start, load_took) = (load.start_sec.unwrap(), load.duration_sec.unwrap());
    let tally_start = tally.start_sec.expect("executed step records its start");
    assert!(
        load_start >= 0.0,
        "a step starts after the run: {load_start}"
    );
    assert!(
        tally_start >= load_start + load_took,
        "tally starts at {tally_start}, before load ended at {}",
        load_start + load_took
    );
    assert!(
        load.status.skip_reason.is_none(),
        "an executed step has no skip reason"
    );

    // (d) The JSONL stream exists with a line per step + a run_complete line.
    let jsonl_path = dir.path().join("build/.arcform/runs/run-1.jsonl");
    assert!(jsonl_path.exists(), "status stream should exist");
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&jsonl_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["step"] == "load" && l["state"] == "success"),
        "stream has load success line"
    );
    assert!(
        lines
            .iter()
            .any(|l| l["step"] == "tally" && l["state"] == "success"),
        "stream has tally success line"
    );
    assert!(
        lines
            .iter()
            .any(|l| l["event"] == "run_complete" && l["outcome"] == "success"),
        "stream has terminal run_complete line"
    );
}

// A step skipped as fresh ran in no time on this run, so its entry carries neither a
// start nor a duration, and a record written before `start_sec` existed reads with
// none.
#[test]
fn a_skipped_step_records_no_start_and_an_older_record_reads_without_one() {
    use crate::contract::{Contract, StepEntry};

    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: widgets\nsteps:\n  - name: load\n    sql: models/load.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[(
            "models/load.sql",
            "CREATE TABLE widgets (id INTEGER, name TEXT);\n",
        )],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    run(dir.path(), &engine, &state, false).unwrap();

    let contract: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-2.json")).unwrap(),
    )
    .unwrap();
    let load = &contract.steps[0];
    assert_eq!(load.status.state, "skipped");
    assert_eq!((load.start_sec, load.duration_sec), (None, None));

    let mut older = serde_json::to_value(load).unwrap();
    older.as_object_mut().unwrap().remove("start_sec");
    let older: StepEntry = serde_json::from_value(older).unwrap();
    assert_eq!(older.start_sec, None);
}

// Three runs of one unchanged manifest over a tool that moves between the second
// and the third: the step runs, is skipped as `precondition_tool` — a reason
// distinct from both `hash_clean` and `precondition_fresh` — and then runs again
// because the tool reports a different version. Nothing about the manifest, the
// command or the step's `with:` block differs across the three.
#[test]
fn a_step_reruns_when_its_declared_tool_changes_and_says_so_in_the_contract() {
    use crate::contract::Contract;

    let dir = tempfile::tempdir().unwrap();
    let yaml = r#"
name: test
steps:
  - name: describe
    command: "echo describing"
    preconditions:
      - tool:
          path: bin/faketool
          version: "$ARC_TOOL --version"
  - name: unrelated
    command: "echo unrelated"
    preconditions:
      - command: "true"
"#;
    setup_project(dir.path(), yaml, &[]);

    let tool = dir.path().join("bin/faketool");
    let install = |version: &str| {
        fs::create_dir_all(tool.parent().unwrap()).unwrap();
        fs::write(&tool, format!("#!/bin/sh\necho 'faketool {version}'\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        }
    };
    let outcome = |run_id: &str, step: &str| {
        let raw = fs::read_to_string(
            dir.path()
                .join(format!("build/.arcform/runs/{run_id}.json")),
        )
        .unwrap();
        let contract: Contract = serde_json::from_str(&raw).unwrap();
        let s = contract
            .steps
            .iter()
            .find(|s| s.name == step)
            .unwrap_or_else(|| panic!("{step} present in {run_id}"));
        (
            s.status.state.clone(),
            s.status.skip_reason.map(|r| r.as_str().to_string()),
        )
    };

    install("1.0.0");
    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        outcome("run-1", "describe"),
        ("success".to_string(), None),
        "a step that has never run against this tool runs"
    );

    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        outcome("run-2", "describe"),
        ("skipped".to_string(), Some("precondition_tool".to_string())),
        "an unchanged tool skips the step, and the contract says which mechanism \
             decided it"
    );
    // The distinction is the point: a sibling step gated by a `command:`
    // precondition is skipped in the same run under the generic reason.
    assert_eq!(
        outcome("run-2", "unrelated"),
        (
            "skipped".to_string(),
            Some("precondition_fresh".to_string())
        ),
    );

    install("1.0.1");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        outcome("run-3", "describe"),
        ("success".to_string(), None),
        "a tool reporting a different version re-runs the step"
    );
    assert_eq!(
        outcome("run-3", "unrelated"),
        (
            "skipped".to_string(),
            Some("precondition_fresh".to_string())
        ),
        "and the step that does not declare the tool is untouched by its move"
    );

    // A fourth run against the bumped tool settles back to skipped, so the re-run is
    // a consequence of the change rather than of the gate never being satisfiable.
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        outcome("run-4", "describe"),
        ("skipped".to_string(), Some("precondition_tool".to_string())),
    );
}

// A run that fails partway records the failed step's state, a "partial" outcome
// (some steps succeeded), and a `failed` line in the status stream.
#[test]
fn test_contract_records_failed_step_and_partial_outcome() {
    use crate::contract::Contract;

    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/s1.sql", "CREATE TABLE t (id INT);"),
            ("models/s2.sql", "CREATE TABLE u AS SELECT * FROM t;"),
        ],
    );

    let engine = MockEngine::new();
    // Fail the 2nd execution call (s2); s1 succeeds first.
    engine.set_fail_on_call(1, 1, "boom");
    let state = MockStateBackend::new();
    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err(), "run should fail on s2");

    let json_path = dir.path().join("build/.arcform/runs/run-1.json");
    let raw = std::fs::read_to_string(&json_path).unwrap();
    let contract: Contract = serde_json::from_str(&raw).unwrap();

    assert_eq!(contract.run.outcome, "partial", "s1 succeeded, s2 failed");
    // The state backend keeps the failed step's own outcome: a recheck of pinned
    // extensions that passes does not write the contract's outcome over it.
    assert_eq!(
        state.runs.borrow()[0]
            .1
            .as_ref()
            .map(|(_, outcome)| outcome.as_str()),
        Some("failed"),
        "the run table's outcome for a failed run"
    );
    let s1 = contract.steps.iter().find(|s| s.name == "s1").unwrap();
    let s2 = contract.steps.iter().find(|s| s.name == "s2").unwrap();
    assert_eq!(s1.status.state, "success");
    assert_eq!(s1.status.error, None);
    assert_eq!(s2.status.state, "failed");
    let s2_err = s2
        .status
        .error
        .as_deref()
        .expect("failed step records error");
    assert!(s2_err.contains("boom"), "s2 error: {s2_err}");
    let run_err = contract
        .run
        .error
        .as_deref()
        .expect("failed run records run.error");
    assert!(run_err.contains("boom"), "run error: {run_err}");

    let jsonl =
        std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = jsonl
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["step"] == "s2" && l["state"] == "failed")
    );
    assert!(
        lines
            .iter()
            .any(|l| l["event"] == "run_complete" && l["outcome"] == "partial")
    );
}

#[test]
fn early_sql_file_failures_keep_state_stream_checks_and_contract_aligned() {
    use crate::contract::Contract;

    // 1. Missing check SQL file (`SqlFileNotFound` on a `check:` step).
    let check_dir = tempfile::tempdir().unwrap();
    let check_yaml = "name: test\nsteps:\n  - name: missing_check\n    check: checks/missing.sql\n    risk: missing check query\n";
    setup_project(check_dir.path(), check_yaml, &[]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(check_dir.path(), &engine, &state, false).unwrap_err();
    assert!(
        matches!(&err, Error::SqlFileNotFound { step, path }
            if step == "missing_check" && path.ends_with("checks/missing.sql")),
        "{err:?}"
    );

    assert_eq!(
        state.runs.borrow()[0]
            .1
            .as_ref()
            .map(|(_, outcome)| outcome.as_str()),
        Some("error"),
        "state backend must finish with error on SqlFileNotFound"
    );
    let contract: Contract = serde_json::from_str(
        &std::fs::read_to_string(check_dir.path().join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract.run.outcome, "error");
    assert_eq!(contract.run.checks.failed, 1);
    assert!(
        contract
            .run
            .error
            .as_deref()
            .is_some_and(|e| e.contains("sql file not found"))
    );
    let step = &contract.steps[0];
    assert_eq!(step.status.state, "failed");
    assert!(
        step.status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("sql file not found"))
    );
    assert!(
        step.check
            .as_ref()
            .and_then(|c| c.error.as_deref())
            .is_some_and(|e| e.contains("sql file not found"))
    );
    let jsonl =
        std::fs::read_to_string(check_dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = jsonl
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["step"] == "missing_check" && l["state"] == "failed")
    );
    assert!(
        lines
            .iter()
            .any(|l| l["event"] == "run_complete" && l["outcome"] == "error")
    );

    // 2. Directory at a SQL step's path (`FileRead` on a `sql:` step).
    let dir_sql = tempfile::tempdir().unwrap();
    let dir_yaml = "name: test\nsteps:\n  - name: dir_step\n    sql: models/as_dir.sql\n";
    setup_project(dir_sql.path(), dir_yaml, &[]);
    std::fs::create_dir_all(dir_sql.path().join("models/as_dir.sql")).unwrap();

    let engine2 = MockEngine::new();
    let state2 = MockStateBackend::new();
    let err2 = run(dir_sql.path(), &engine2, &state2, false).unwrap_err();
    assert!(matches!(err2, Error::FileRead { .. }), "{err2:?}");

    assert_eq!(
        state2.runs.borrow()[0]
            .1
            .as_ref()
            .map(|(_, outcome)| outcome.as_str()),
        Some("error"),
        "state backend must finish with error on FileRead"
    );
    let contract2: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir_sql.path().join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract2.run.outcome, "error");
    assert!(
        contract2
            .run
            .error
            .as_deref()
            .is_some_and(|e| e.contains("failed to read"))
    );
    assert_eq!(contract2.steps[0].status.state, "failed");
    assert!(
        contract2.steps[0]
            .status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("failed to read"))
    );
    let jsonl2 =
        std::fs::read_to_string(dir_sql.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
    let lines2: Vec<serde_json::Value> = jsonl2
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines2
            .iter()
            .any(|l| l["step"] == "dir_step" && l["state"] == "failed")
    );

    // 3. Pipeline timeout before a check step starts (`PipelineTimeout`).
    let timeout_dir = tempfile::tempdir().unwrap();
    let timeout_yaml = "\
name: test
timeout_sec: 0.000000001
steps:
  - name: timeout_check
    check: checks/ok.sql
    risk: check timed out before running
";
    setup_project(
        timeout_dir.path(),
        timeout_yaml,
        &[("checks/ok.sql", "SELECT 1;\n")],
    );
    let engine3 = MockEngine::new();
    let state3 = MockStateBackend::new();
    let err3 = run(timeout_dir.path(), &engine3, &state3, false).unwrap_err();
    assert!(
        matches!(&err3, Error::PipelineTimeout { step, elapsed_sec }
            if step == "timeout_check" && *elapsed_sec > 0.0),
        "{err3:?}"
    );
    assert_eq!(
        state3.runs.borrow()[0]
            .1
            .as_ref()
            .map(|(_, outcome)| outcome.as_str()),
        Some("timeout")
    );
    let contract3: Contract = serde_json::from_str(
        &std::fs::read_to_string(timeout_dir.path().join("build/.arcform/runs/run-1.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(contract3.run.outcome, "error");
    assert_eq!(contract3.run.checks.failed, 1);
    assert!(
        contract3
            .run
            .error
            .as_deref()
            .is_some_and(|e| e.contains("pipeline timeout"))
    );
    assert_eq!(contract3.steps[0].status.state, "failed");
    assert!(
        contract3.steps[0]
            .status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("pipeline timeout"))
    );
    assert!(
        contract3.steps[0]
            .check
            .as_ref()
            .and_then(|c| c.error.as_deref())
            .is_some_and(|e| e.contains("pipeline timeout"))
    );
    let jsonl3 =
        std::fs::read_to_string(timeout_dir.path().join("build/.arcform/runs/run-1.jsonl"))
            .unwrap();
    let lines3: Vec<serde_json::Value> = jsonl3
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines3
            .iter()
            .any(|l| l["step"] == "timeout_check" && l["state"] == "failed")
    );
}

// The runner is the only place the shared fetch cache is resolved and the only
// place it is handed to an operator, so nothing else can pin that wiring. A
// **pinned** fetch whose bytes the store already holds is the one route that never
// reaches the network: with the cache wired, this Protocol runs against a host that
// does not resolve; with `cache: None` in the `OpContext` the runner builds, it
// cannot, and the step fails.
#[cfg(feature = "http-fetch")]
#[test]
fn a_run_hands_the_shared_fetch_cache_to_its_operators() {
    // `$ARCFORM_FETCH_CACHE` is process-wide, and a run that resolved the real
    // default would write into the developer's home.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    const CACHE_ENV: &str = "ARCFORM_FETCH_CACHE";
    const URL: &str = "http://no-origin-is-reachable.invalid/artifact.bin";

    /// Points `$ARCFORM_FETCH_CACHE` at a root for as long as this value is alive,
    /// and clears it in `Drop`.
    ///
    /// `Drop` rather than a `remove_var` after the call under test: any unwind past
    /// that line skips it — a panic inside `run`, or the `expect` on its result —
    /// and leaves the variable naming a `TempDir` that is about to be deleted, for
    /// whatever the harness schedules next.
    struct CacheRoot {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl CacheRoot {
        fn set(root: &std::path::Path) -> Self {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: `set_var` is unsound against a concurrent `getenv`, and the
            // lock does not reach one — it serialises this crate's own *writers* of
            // the variable and nothing else. A `run` in a test the harness schedules
            // alongside this one still reads it, and resolves its shared cache from
            // this root; that changes what such a run does only where it fetches.
            unsafe { std::env::set_var(CACHE_ENV, root) };
            Self { _lock }
        }
    }

    impl Drop for CacheRoot {
        fn drop(&mut self) {
            // SAFETY: the same window as the write above, under the same lock —
            // which is released with this value, after the variable is cleared.
            unsafe { std::env::remove_var(CACHE_ENV) };
        }
    }

    let bytes = b"the artifact the shared store already holds";
    let digest = crate::state::content_hash(bytes);

    let store = tempfile::tempdir().unwrap();
    let root = store.path().join("cache");
    let seed = tempfile::tempdir().unwrap();
    let source = seed.path().join("artifact.bin");
    fs::write(&source, bytes).unwrap();
    crate::fetch_cache::FetchCache::at(root.clone())
        .store(
            &crate::ingress_meta::FetchMeta {
                url: URL.to_string(),
                sha256: digest.clone(),
                ..Default::default()
            },
            &source,
        )
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &format!(
            "name: test\nsteps:\n  - name: fetch\n    op: http_fetch\n    with:\n      url: {URL}\n      out: build/artifact.bin\n      sha256: {digest}\n"
        ),
        &[],
    );

    let _cache_root = CacheRoot::set(&root);
    run(
        dir.path(),
        &MockEngine::new(),
        &MockStateBackend::new(),
        false,
    )
    .expect("a pinned artifact the store holds needs no origin");
    assert_eq!(
        fs::read(dir.path().join("build/artifact.bin")).unwrap(),
        bytes,
        "the bytes came off the shared store"
    );
}

// A step whose source answered with a refusal ends the run as any failed step does, in the
// state row as in the run log.
#[test]
fn a_refusing_source_ends_the_run_as_failed() {
    let err = Error::SourceAnswered {
        step: "fetch".to_string(),
        answer: crate::error::Answer::Missing,
        message: "not found".to_string(),
    };
    assert_eq!(run_status(&err), "failed");
}

/// A state backend wrapper that fails `finish_run` (from a chosen 1-based call onwards)
/// and/or `record_step`, recording every attempted `finish_run` call.
struct FailingWriteState {
    inner: MockStateBackend,
    fail_finish_from: Option<usize>,
    finish_error: String,
    fail_record_step: bool,
    finish_attempts: std::cell::RefCell<Vec<(usize, String)>>,
}

impl FailingWriteState {
    fn failing_finish(message: &str) -> Self {
        Self {
            inner: MockStateBackend::new(),
            fail_finish_from: Some(1),
            finish_error: message.to_string(),
            fail_record_step: false,
            finish_attempts: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn failing_finish_from(inner: MockStateBackend, from_call: usize, message: &str) -> Self {
        Self {
            inner,
            fail_finish_from: Some(from_call),
            finish_error: message.to_string(),
            fail_record_step: false,
            finish_attempts: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn failing_record_step() -> Self {
        Self {
            inner: MockStateBackend::new(),
            fail_finish_from: None,
            finish_error: String::new(),
            fail_record_step: true,
            finish_attempts: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl StateBackend for FailingWriteState {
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
        if self.fail_record_step {
            return Err(Error::StateBackend(format!(
                "state write locked recording {step_name}"
            )));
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
        let mut attempts = self.finish_attempts.borrow_mut();
        attempts.push((steps_executed, outcome.to_string()));
        let call = attempts.len();
        drop(attempts);
        if self.fail_finish_from.is_some_and(|from| call >= from) {
            return Err(Error::StateBackend(self.finish_error.clone()));
        }
        self.inner
            .finish_run(run_id, steps_executed, outcome, total_retries)
    }
}

// A failed `finish_run` write must not silently exit green on a successful run: the run
// fails with the scrubbed state error, runs `on_failure` instead of `on_success`, and writes
// the failed outcome to the run log and status stream — both when steps ran and on an
// unchanged re-run that skipped every step.
#[test]
fn a_failed_finish_run_fails_a_successful_run_and_records_the_error() {
    use crate::contract::Contract;

    // 1. A step runs and succeeds, then `finish_run` fails (carrying a secret value).
    let dir = tempfile::tempdir().unwrap();
    let yaml = "\
name: test
dotenv: [.env]
secrets:
  api:
    type: bearer
    env:
      token: ARC_TEST_FINISH_SECRET
hooks:
  on_success:
    name: yay
    command: \"echo yay\"
  on_failure:
    name: alert
    command: \"echo alert\"
steps:
  - name: s1
    sql: models/s1.sql
";
    setup_project(
        dir.path(),
        yaml,
        &[
            (".env", "ARC_TEST_FINISH_SECRET=super-secret-value-99\n"),
            ("models/s1.sql", "SELECT 1;\n"),
        ],
    );
    let engine = MockEngine::new();
    let state = FailingWriteState::failing_finish("database locked token=super-secret-value-99");
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(
        matches!(&err, Error::StateBackend(msg)
            if msg.contains("database locked") && !msg.contains("super-secret-value-99")),
        "{err:?}"
    );
    // `on_failure` ran, `on_success` did not.
    let commands: Vec<String> = engine
        .calls
        .borrow()
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, .. } => Some(command.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(commands, vec!["echo alert"]);

    let contract: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract.run.outcome, "partial");
    let run_err = contract.run.error.as_deref().unwrap();
    assert!(run_err.contains("database locked"), "{run_err}");
    assert!(!run_err.contains("super-secret-value-99"), "{run_err}");
    let stream =
        std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
    let last: serde_json::Value = serde_json::from_str(stream.lines().last().unwrap()).unwrap();
    assert_eq!(last["event"], "run_complete");
    assert_eq!(last["outcome"], "partial");

    // 2. An unchanged re-run (all steps skipped, 0 executed, 0 succeeded) where `finish_run` fails.
    let dir2 = tempfile::tempdir().unwrap();
    setup_project(
        dir2.path(),
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n",
        &[("models/s1.sql", "SELECT 1;\n")],
    );
    let inner = MockStateBackend::new();
    run(dir2.path(), &MockEngine::new(), &inner, false).unwrap();

    let state2 = FailingWriteState::failing_finish_from(inner, 1, "read-only database");
    let err2 = run(dir2.path(), &MockEngine::new(), &state2, false).unwrap_err();
    assert!(
        matches!(&err2, Error::StateBackend(msg) if msg.contains("read-only database")),
        "{err2:?}"
    );
    let contract2: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir2.path().join("build/.arcform/runs/run-2.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract2.run.outcome, "error");
    assert!(
        contract2
            .run
            .error
            .as_deref()
            .is_some_and(|e| e.contains("read-only database")),
        "{:?}",
        contract2.run.error
    );
    let stream2 =
        std::fs::read_to_string(dir2.path().join("build/.arcform/runs/run-2.jsonl")).unwrap();
    let last2: serde_json::Value = serde_json::from_str(stream2.lines().last().unwrap()).unwrap();
    assert_eq!(last2["event"], "run_complete");
    assert_eq!(last2["outcome"], "error");
}

// When the run already has an error of its own (planning refusal, `on_init`, step failure,
// or post-step output/hook failure), a failed `finish_run` must keep the run's own error.
#[test]
fn a_failed_finish_run_preserves_the_runs_own_error_on_every_failure_path() {
    // 1. Planning refusal after `start_run` (missing required secret).
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "\
name: test
secrets:
  api:
    type: bearer
    env:
      token: ARC_TEST_MISSING_FINISH_SECRET
steps:
  - name: s1
    command: echo hi
    secrets: [api]
",
        &[],
    );
    let state = FailingWriteState::failing_finish("locked during refuse");
    let err = run(dir.path(), &MockEngine::new(), &state, false).unwrap_err();
    assert!(matches!(err, Error::MissingSecrets { .. }), "{err:?}");
    assert_eq!(
        *state.finish_attempts.borrow(),
        vec![(0, "error".to_string())]
    );

    // 2. `on_init` hook failure.
    let dir2 = tempfile::tempdir().unwrap();
    setup_project(
        dir2.path(),
        "name: test\nhooks:\n  on_init:\n    name: boot\n    command: echo boot\nsteps:\n  - name: s1\n    command: echo hi\n",
        &[],
    );
    let engine2 = MockEngine::new();
    engine2.set_fail_on_call(0, 1, "init boom");
    let state2 = FailingWriteState::failing_finish("locked during init_failed");
    let err2 = run(dir2.path(), &engine2, &state2, false).unwrap_err();
    assert!(
        matches!(&err2, Error::StepFailed { stderr, .. } if stderr.contains("init boom")),
        "{err2:?}"
    );
    assert_eq!(
        *state2.finish_attempts.borrow(),
        vec![(0, "init_failed".to_string())]
    );

    // 3. Step failure.
    let dir3 = tempfile::tempdir().unwrap();
    setup_project(
        dir3.path(),
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n",
        &[("models/s1.sql", "SELECT 1;\n")],
    );
    let engine3 = MockEngine::new();
    engine3.set_fail_on_call(0, 1, "step boom");
    let state3 = FailingWriteState::failing_finish("locked during step failure");
    let err3 = run(dir3.path(), &engine3, &state3, false).unwrap_err();
    assert!(
        matches!(&err3, Error::StepFailed { step, stderr, .. } if step == "s1" && stderr.contains("step boom")),
        "{err3:?}"
    );
    assert_eq!(
        *state3.finish_attempts.borrow(),
        vec![(1, "failed".to_string())]
    );

    // 4. Declared output missing after step loop succeeded (1st `finish_run` succeeded with
    //    `success`, 2nd `finish_run` fails while updating to `partial`).
    let dir4 = tempfile::tempdir().unwrap();
    setup_project(
        dir4.path(),
        "name: test\noutputs:\n  - build/missing.csv\nsteps:\n  - name: s1\n    command: echo hi\n",
        &[],
    );
    let state4 = FailingWriteState::failing_finish_from(
        MockStateBackend::new(),
        2,
        "locked on post-output update",
    );
    let err4 = run(dir4.path(), &MockEngine::new(), &state4, false).unwrap_err();
    assert!(matches!(err4, Error::OutputMissing { .. }), "{err4:?}");
    assert_eq!(
        *state4.finish_attempts.borrow(),
        vec![(1, "success".to_string()), (1, "partial".to_string())]
    );
}

// A failed `record_step` on a succeeding step fails the step (preventing stale downstream
// skips) and finishes the run as `error`; on a failing step it keeps the step's own error.
#[test]
fn a_failed_record_step_fails_a_succeeding_step_and_preserves_a_failing_steps_error() {
    use crate::contract::Contract;

    // 1. Succeeding step whose `record_step` fails: step 2 does not run, run fails with
    //    `StateBackend`, and the state row, run log, and stream all agree.
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n",
        &[
            ("models/s1.sql", "CREATE TABLE t AS SELECT 1;\n"),
            ("models/s2.sql", "CREATE TABLE u AS SELECT * FROM t;\n"),
        ],
    );
    let engine = MockEngine::new();
    let state = FailingWriteState::failing_record_step();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(
        matches!(&err, Error::StateBackend(msg) if msg.contains("state write locked recording s1")),
        "{err:?}"
    );
    let sql_calls = engine
        .calls
        .borrow()
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .count();
    assert_eq!(
        sql_calls, 1,
        "s2 must not run after s1's state write failed"
    );
    assert_eq!(
        state.inner.runs.borrow()[0].1,
        Some((1, "error".to_string()))
    );
    let contract: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract.run.outcome, "error");
    assert_eq!(contract.steps[0].status.state, "failed");
    assert_eq!(contract.steps[0].attempts, 1);
    assert!(contract.steps[0].start_sec.is_some());
    assert!(contract.steps[0].duration_sec.is_some_and(|d| d > 0.0));
    assert!(
        contract.steps[0]
            .status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("state write locked recording s1"))
    );
    let stream =
        std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = stream
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["step"] == "s1" && l["state"] == "failed")
    );
    assert_eq!(lines.last().unwrap()["outcome"], "error");

    // 2. Failing step (retryable error exhausted) whose `record_step` also fails: keeps
    //    the step's own `StepFailed` error.
    let dir2 = tempfile::tempdir().unwrap();
    setup_project(
        dir2.path(),
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n",
        &[("models/s1.sql", "SELECT 1;\n")],
    );
    let engine2 = MockEngine::new();
    engine2.set_fail_on_call(0, 1, "query failed");
    let state2 = FailingWriteState::failing_record_step();
    let err2 = run(dir2.path(), &engine2, &state2, false).unwrap_err();
    assert!(
        matches!(&err2, Error::StepFailed { step, stderr, .. } if step == "s1" && stderr.contains("query failed")),
        "{err2:?}"
    );
    assert_eq!(
        state2.inner.runs.borrow()[0].1,
        Some((1, "failed".to_string()))
    );

    // 3. Failing step (non-retryable `StepExecution` when output parent is a file) whose
    //    `record_step` also fails: keeps `StepExecution`, not `StateBackend`.
    let dir3 = tempfile::tempdir().unwrap();
    setup_project(
        dir3.path(),
        "\
name: test
steps:
  - name: export
    sql: models/export.sql
    produces: [blocked/out.csv]
",
        &[
            ("models/export.sql", "SELECT 1;\n"),
            ("blocked", "not a directory"),
        ],
    );
    let state3 = FailingWriteState::failing_record_step();
    let err3 = run(dir3.path(), &MockEngine::new(), &state3, false).unwrap_err();
    assert!(
        matches!(err3, Error::StepExecution { .. }),
        "must preserve StepExecution, got {err3:?}"
    );
    assert_eq!(
        state3.inner.runs.borrow()[0].1,
        Some((0, "error".to_string()))
    );
}

// When a `check:` step or `run_protocol` step has already executed and `record_step` or
// `upstream_inputs` then fails, `steps[i].check`, `steps[i].child_run`, and `run.checks`
// preserve the check and child-run results rather than dropping them to zero.
#[test]
fn a_failed_post_step_state_op_preserves_check_and_child_run_results() {
    use crate::contract::Contract;
    use crate::duckdb_lineage::Refusal;
    use crate::duckdb_tokens::FileTokens;
    use crate::engine::{
        Engine, EngineInfo, EngineReport, ExtensionCatalog, ReportedExtension, SqlExecutionExtra,
        StepOutput,
    };
    use crate::extension_meta::ExtensionSource;
    use std::collections::BTreeSet;

    /// Engine wrapper that writes a warning `answer.json` beside a check's `wrapper.sql`.
    struct WarnCheckEngine {
        inner: MockEngine,
    }

    impl Engine for WarnCheckEngine {
        fn preflight(&self) -> Result<EngineInfo> {
            self.inner.preflight()
        }

        fn execute_sql(
            &self,
            db_path: &Path,
            sql_path: &Path,
            env: &HashMap<String, String>,
            timeout: Option<Duration>,
            loaded: &mut Option<Vec<(String, ReportedExtension)>>,
            extra: SqlExecutionExtra<'_>,
        ) -> Result<StepOutput> {
            if let Some(dir) = sql_path.parent()
                && sql_path.file_name().is_some_and(|n| n == "wrapper.sql")
            {
                std::fs::write(
                    dir.join("answer.json"),
                    r#"{"rows_returned":2,"columns":["id"],"sample":[["a"],["b"]]}"#,
                )
                .unwrap();
            }
            self.inner
                .execute_sql(db_path, sql_path, env, timeout, loaded, extra)
        }

        fn execute_command(
            &self,
            command: &str,
            env: &HashMap<String, String>,
            strip_env: &BTreeSet<String>,
            readonly_vars: &[String],
            capture_stdout: bool,
            scrubber: Option<&crate::secrets::SecretScrubber>,
            timeout: Option<Duration>,
        ) -> Result<StepOutput> {
            self.inner.execute_command(
                command,
                env,
                strip_env,
                readonly_vars,
                capture_stdout,
                scrubber,
                timeout,
            )
        }

        fn extension_platform(&self) -> Result<String> {
            self.inner.extension_platform()
        }

        fn install_vetted_extension(
            &self,
            name: &str,
            source: ExtensionSource,
        ) -> Result<Option<PathBuf>> {
            self.inner.install_vetted_extension(name, source)
        }

        fn force_install_vetted_extension(
            &self,
            name: &str,
            source: ExtensionSource,
        ) -> Result<Option<PathBuf>> {
            self.inner.force_install_vetted_extension(name, source)
        }

        fn report(&self, extensions: &[String]) -> EngineReport {
            self.inner.report(extensions)
        }

        fn statically_linked_extensions(&self) -> BTreeSet<String> {
            self.inner.statically_linked_extensions()
        }

        fn extension_catalog(&self) -> Result<ExtensionCatalog> {
            self.inner.extension_catalog()
        }

        fn tokenize(&self, file: &[u8]) -> std::result::Result<FileTokens, Refusal> {
            self.inner.tokenize(file)
        }

        fn tokenizer_failure(&self) -> Option<String> {
            self.inner.tokenizer_failure()
        }

        fn which(&self, printed: &str) -> String {
            self.inner.which(printed)
        }
    }

    // 1. A `severity: warn` check step returns 2 rows, then `record_step` fails.
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "\
name: test
steps:
  - name: orphan_check
    check: checks/orphans.sql
    risk: orphan rows
    severity: warn
",
        &[("checks/orphans.sql", "SELECT 1;\n")],
    );
    let engine = WarnCheckEngine {
        inner: MockEngine::new(),
    };
    let state = FailingWriteState::failing_record_step();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(matches!(err, Error::StateBackend(_)), "{err:?}");
    let contract: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract.run.outcome, "error");
    assert_eq!(contract.run.checks.warned, 1);
    assert_eq!(contract.run.checks.passed, 0);
    assert_eq!(contract.run.checks.failed, 0);
    assert_eq!(contract.steps[0].status.state, "failed");
    let check = contract.steps[0]
        .check
        .as_ref()
        .expect("check section preserved");
    assert!(!check.success);
    assert_eq!(check.rows_returned, 2);
    assert_eq!(check.risk, "orphan rows");

    // 2. A `run_protocol` step completes with child checks, then `record_step` fails.
    let tmp = tempfile::tempdir().unwrap();
    let child = tmp.path().join("child");
    fs::create_dir_all(&child).unwrap();
    setup_project(
        &child,
        "name: child\nsteps:\n  - name: c\n    command: echo c\n",
        &[],
    );
    let parent = tmp.path().join("parent");
    fs::create_dir_all(&parent).unwrap();
    setup_project(
        &parent,
        "\
name: parent
steps:
  - name: sub
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/out.txt
",
        &[("build/out.txt", "1")],
    );
    let child_info = contract::ChildRunInfo {
        protocol: "../child".to_string(),
        protocol_name: "child".to_string(),
        revision: None,
        source_hash: "h".to_string(),
        run_id: "child-1".to_string(),
        log_path: "build/.arcform/subflows/sub/work/build/.arcform/runs/child-1.json".to_string(),
        outcome: "success".to_string(),
        checks: contract::ChecksSummary {
            passed: 2,
            warned: 1,
            failed: 0,
            not_run: 0,
        },
        flagged_checks: vec![contract::CheckSection {
            name: "warn_rows".to_string(),
            risk: "soft warning".to_string(),
            severity: "warn".to_string(),
            success: false,
            rows_returned: 2,
            sample: Vec::new(),
            sample_columns: Vec::new(),
            error: None,
            item: None,
        }],
        failed_step: None,
    };
    let info_clone = child_info.clone();
    let state2 = FailingWriteState::failing_record_step();
    let err2 = crate::operator::test_run_hook::with(
        move |_with, _ctx| {
            Ok(StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: Some(info_clone.clone()),
            })
        },
        || run(&parent, &MockEngine::new(), &state2, false),
    )
    .unwrap_err();
    assert!(matches!(err2, Error::StateBackend(_)), "{err2:?}");
    let contract2: Contract = serde_json::from_str(
        &std::fs::read_to_string(parent.join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract2.run.outcome, "error");
    assert_eq!(contract2.run.checks.passed, 2);
    assert_eq!(contract2.run.checks.warned, 1);
    assert_eq!(contract2.steps[0].status.state, "failed");
    let cr = contract2.steps[0]
        .child_run
        .as_ref()
        .expect("child_run preserved");
    assert_eq!(cr.run_id, "child-1");
    assert_eq!(cr.flagged_checks.len(), 1);

    // 3. A `run_protocol` step that depends on an upstream step completes with child checks,
    //    then `upstream_inputs` fails reading the upstream step's state -> child_run preserved.
    let parent3 = tmp.path().join("parent3");
    fs::create_dir_all(&parent3).unwrap();
    setup_project(
        &parent3,
        "\
name: parent3
steps:
  - name: prep
    command: echo prep
    produces: [build/in.txt]
  - name: sub
    op: run_protocol@1
    depends_on: [build/in.txt]
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/out.txt
",
        &[("build/in.txt", "a"), ("build/out.txt", "1")],
    );
    struct FailsPrepReadAfterRecord {
        inner: MockStateBackend,
        prep_recorded: std::cell::Cell<bool>,
    }
    impl StateBackend for FailsPrepReadAfterRecord {
        fn init(&self) -> Result<()> {
            self.inner.init()
        }
        fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
            if self.prep_recorded.get() && step_name == "prep" {
                return Err(Error::StateBackend(
                    "upstream prep state unreadable".to_string(),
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
            if step_name == "prep" {
                self.prep_recorded.set(true);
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
    let state3 = FailsPrepReadAfterRecord {
        inner: MockStateBackend::new(),
        prep_recorded: std::cell::Cell::new(false),
    };
    let info_clone3 = child_info;
    let err3 = crate::operator::test_run_hook::with(
        move |_with, _ctx| {
            Ok(StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: Some(info_clone3.clone()),
            })
        },
        || run(&parent3, &MockEngine::new(), &state3, false),
    )
    .unwrap_err();
    assert!(matches!(err3, Error::StateBackend(_)), "{err3:?}");
    let contract3: Contract = serde_json::from_str(
        &std::fs::read_to_string(parent3.join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract3.run.outcome, "partial");
    assert_eq!(contract3.run.checks.passed, 2);
    assert_eq!(contract3.run.checks.warned, 1);
    assert_eq!(contract3.steps[1].status.state, "failed");
    assert_eq!(
        contract3.steps[1]
            .child_run
            .as_ref()
            .map(|c| c.run_id.as_str()),
        Some("child-1")
    );
}

// A state read failure before a SQL step executes — either in `compute_staleness` Phase 2b
// or in `StepRun::run`'s `rerun_owned_rename` check — fails closed with `StateBackend`
// rather than swallowing the error and executing the SQL step without its prior state.
#[test]
fn a_failed_state_read_before_a_sql_step_fails_closed() {
    use crate::contract::Contract;

    struct FailsNthReadOfStep {
        inner: MockStateBackend,
        target: &'static str,
        fail_on: usize,
        reads: std::cell::Cell<usize>,
    }

    impl StateBackend for FailsNthReadOfStep {
        fn init(&self) -> Result<()> {
            self.inner.init()
        }

        fn get_step_state(&self, step_name: &str) -> Result<Option<crate::state::StepState>> {
            if step_name == self.target {
                let n = self.reads.get() + 1;
                self.reads.set(n);
                if n == self.fail_on {
                    return Err(Error::StateBackend("state read locked".to_string()));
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

    // 1. Phase 2b of `compute_staleness`: read #1 in Phase 1 returns `None` (directly stale),
    //    read #2 in Phase 2b fails -> run is refused with `StateBackend`, 0 steps executed.
    let dir1 = tempfile::tempdir().unwrap();
    setup_project(
        dir1.path(),
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n",
        &[("models/s1.sql", "SELECT 1;\n")],
    );
    let engine1 = MockEngine::new();
    let state1 = FailsNthReadOfStep {
        inner: MockStateBackend::new(),
        target: "s1",
        fail_on: 2,
        reads: std::cell::Cell::new(0),
    };
    let err1 = run(dir1.path(), &engine1, &state1, false).unwrap_err();
    assert!(matches!(err1, Error::StateBackend(_)), "{err1:?}");
    assert_eq!(state1.reads.get(), 2);
    assert!(
        !engine1
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. })),
        "s1 must not execute when Phase 2b state read failed"
    );
    assert_eq!(
        state1.inner.runs.borrow()[0].1,
        Some((0, "error".to_string()))
    );

    // 2. `rerun_owned_rename` in `StepRun::run`: under `force = true` (`compute_staleness`
    //    skips state reads), `s1` succeeds, then reading `s2`'s state before `s2` runs fails
    //    -> `s2` never executes, fails closed with `StateBackend`, and records `failed` with
    //    0 attempts.
    let dir2 = tempfile::tempdir().unwrap();
    setup_project(
        dir2.path(),
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n",
        &[
            ("models/s1.sql", "SELECT 1;\n"),
            ("models/s2.sql", "SELECT 2;\n"),
        ],
    );
    let engine2 = MockEngine::new();
    let state2 = FailsNthReadOfStep {
        inner: MockStateBackend::new(),
        target: "s2",
        fail_on: 1,
        reads: std::cell::Cell::new(0),
    };
    let err2 = run(dir2.path(), &engine2, &state2, true).unwrap_err();
    assert!(matches!(err2, Error::StateBackend(_)), "{err2:?}");
    assert_eq!(state2.reads.get(), 1);
    let sql_calls: Vec<String> = engine2
        .calls
        .borrow()
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { sql_content, .. } => Some(sql_content.trim().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(sql_calls, vec!["SELECT 1;"], "s2 must not execute");
    assert_eq!(
        state2.inner.runs.borrow()[0].1,
        Some((1, "error".to_string()))
    );
    let contract2: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir2.path().join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract2.run.outcome, "partial");
    assert_eq!(contract2.steps[0].status.state, "success");
    assert_eq!(contract2.steps[1].status.state, "failed");
    assert_eq!(contract2.steps[1].attempts, 0);
    assert!(
        contract2.steps[1]
            .status
            .error
            .as_deref()
            .is_some_and(|e| e.contains("state read locked"))
    );
}

/// When post-write hash re-baselining fails after `record_step(..., Success)` has
/// committed, `_arcform_state`, the run log under `build/.arcform/runs/`, and the
/// `.jsonl` status stream must all agree that the writer step and run succeeded, while
/// the earlier reader keeps its pre-write hash rather than skipping stale data.
#[test]
fn failed_post_write_rebaseline_keeps_all_run_records_in_agreement() {
    use crate::contract::Contract;

    let dir = tempfile::tempdir().unwrap();
    let app_db = dir.path().join("data/app.duckdb");
    std::fs::create_dir_all(app_db.parent().unwrap()).unwrap();
    {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let escaped = app_db.to_string_lossy().replace('\'', "''");
        conn.execute_batch(&format!(
            "ATTACH '{escaped}' AS side; \
             CREATE TABLE side.main.customers (id INTEGER); \
             CREATE TABLE side.main.x (id INTEGER); \
             DETACH side;"
        ))
        .unwrap();
    }
    let yaml = "\
name: test
engine: duckdb
connections:
  side:
    type: duckdb
    path: data/app.duckdb
    read_only: false
steps:
  - name: read_orders
    connection: side
    sql: models/read_orders.sql
    as: seen
  - name: write_summary
    sql: models/write_summary.sql
";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/read_orders.sql", "SELECT * FROM customers\n"),
            (
                "models/write_summary.sql",
                "CREATE OR REPLACE TABLE side.x AS SELECT 1;\n",
            ),
        ],
    );

    let state = MockStateBackend::new();
    state.fail_update_step_hashes.set(true);
    run(dir.path(), &MockEngine::new(), &state, false)
        .expect("re-baselining failure must not turn a committed writer step into a failure");
    assert_eq!(
        state.update_step_hashes_calls.get(),
        1,
        "post-write re-baselining must have attempted update_step_hashes"
    );

    // `_arcform_state` records both steps as `Success` and the run as `success`.
    assert_eq!(
        state
            .get_step_state("write_summary")
            .unwrap()
            .unwrap()
            .status,
        StepStatus::Success
    );
    assert_eq!(state.runs.borrow()[0].1, Some((2, "success".to_string())));

    // The run log (`build/.arcform/runs/run-1.json`) agrees.
    let contract: Contract = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(contract.run.outcome, "success");
    assert_eq!(contract.steps[0].name, "read_orders");
    assert_eq!(contract.steps[0].status.state, "success");
    assert_eq!(contract.steps[1].name, "write_summary");
    assert_eq!(contract.steps[1].status.state, "success");

    // The `.jsonl` status stream agrees on both `write_summary` and `run_complete`.
    let stream =
        std::fs::read_to_string(dir.path().join("build/.arcform/runs/run-1.jsonl")).unwrap();
    let events: Vec<serde_json::Value> = stream
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let writer_done = events
        .iter()
        .find(|e| e["step"] == "write_summary")
        .expect("status stream entry for write_summary");
    assert_eq!(writer_done["state"], "success");
    let run_done = events.last().unwrap();
    assert_eq!(run_done["event"], "run_complete");
    assert_eq!(run_done["outcome"], "success");
}
