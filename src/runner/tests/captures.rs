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

/// Neither the value nor a hash of a declared secret inside it is kept in the state,
/// whatever the secret's length (including values shorter than `MIN_SECRET_LEN`).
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

    let short_secret = "pin4299";
    assert_eq!(short_secret.len(), 7);
    let short_scrubber = crate::secrets::SecretScrubber::new(vec![short_secret.to_string()]);
    assert_ne!(
        captured_hash(short_secret, &short_scrubber),
        state::content_hash(short_secret.as_bytes()),
        "a 7-byte secret must not leave its plain SHA-256 in param_hash"
    );
    assert_eq!(
        captured_hash(short_secret, &short_scrubber),
        captured_hash(crate::secrets::REDACTED, &short_scrubber)
    );
    assert_ne!(
        captured_hash(&format!("token={short_secret}"), &short_scrubber),
        state::content_hash(format!("token={short_secret}").as_bytes())
    );
    assert_ne!(
        captured_hash("one", &short_scrubber),
        captured_hash("two", &short_scrubber)
    );
}

/// End-to-end: a command declaring a 7-byte secret in `secrets:` and capturing it with
/// `output:` never writes the secret's plain SHA-256 into `_arcform_state.param_hash` on
/// either the capturing step or the downstream reader.
#[test]
fn a_short_declared_secret_printed_by_a_command_never_hashes_plain_into_state() {
    let short_secret = "pin4299";
    assert_eq!(short_secret.len(), 7);
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: short_secret_capture\nengine: duckdb\ndotenv: [.env]\nsteps:\n\
         \x20 - name: get_tag\n    command: \"echo pin\"\n    secrets: [SHORT_PIN]\n    output: tag\n\
         \x20 - name: label\n    sql: label.sql\n",
        &[
            (".env", &format!("SHORT_PIN={short_secret}\n")),
            ("label.sql", LABEL),
        ],
    );
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, short_secret);
    assert_eq!(executed(dir.path()), ["get_tag", "label"]);

    let plain_hash = state::content_hash(short_secret.as_bytes());
    let redacted_hash = state::content_hash(crate::secrets::REDACTED.as_bytes());

    let capturer_params: serde_json::Value =
        serde_json::from_str(&state.get_step_state("get_tag").unwrap().unwrap().param_hash)
            .unwrap();
    assert_ne!(capturer_params["output:captured"], plain_hash);
    assert_eq!(capturer_params["output:captured"], redacted_hash);

    let reader_params: serde_json::Value =
        serde_json::from_str(&state.get_step_state("label").unwrap().unwrap().param_hash).unwrap();
    assert_ne!(reader_params["output:read:TAG"], plain_hash);
    assert_eq!(reader_params["output:read:TAG"], redacted_hash);
}

/// An undeclared short `.env` entry whose name happens to look secret (such as `AUTH_DEBUG=0`),
/// or a short undeclared ambient connection password, stays behind the `MIN_SECRET_LEN`
/// heuristic floor so distinct captured values (`"10"` vs `"100"`) still re-run downstream steps,
/// while an explicitly declared short credential still hashes as redacted.
#[test]
fn short_undeclared_heuristic_values_do_not_collapse_distinct_captures() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: short_heuristic_env\nengine: duckdb\ndotenv: [.env]\nsteps:\n\
         \x20 - name: get_tag\n    command: \"echo count\"\n    output: tag\n\
         \x20 - name: label\n    sql: label.sql\n",
        &[(".env", "AUTH_DEBUG=0\nUSE_AUTH=1\n"), ("label.sql", LABEL)],
    );
    let state = MockStateBackend::new();
    run_printing(dir.path(), &state, "10");
    assert_eq!(executed(dir.path()), ["get_tag", "label"]);

    run_printing(dir.path(), &state, "100");
    assert_eq!(
        executed(dir.path()),
        ["get_tag", "label"],
        "undeclared AUTH_DEBUG=0 must not collapse captured values \"10\" and \"100\""
    );

    // Same boundary for undeclared ambient PGPASSWORD vs an explicitly declared short password.
    let ambient_manifest = crate::manifest::Manifest::from_yaml_str(
        "name: ambient_pg\nengine: postgres\nsteps:\n  - name: s\n    command: echo ok\n",
    )
    .unwrap();
    let ambient_env =
        std::collections::BTreeMap::from([("PGPASSWORD".to_string(), "0".to_string())]);
    let ambient_resolver =
        crate::secrets::SecretResolver::with_process_env(ambient_env, None, HashMap::new());
    let ambient_scrubber = crate::secrets::SecretScrubber::from_run(
        &ambient_manifest,
        &HashMap::new(),
        &ambient_resolver,
    )
    .unwrap();
    assert_ne!(
        captured_hash("10", &ambient_scrubber),
        captured_hash("100", &ambient_scrubber),
        "short undeclared ambient PGPASSWORD must not collapse distinct captures"
    );

    let declared_manifest = crate::manifest::Manifest::from_yaml_str(
        "name: declared_pg\nconnections:\n  app_db:\n    type: postgres\n    host: h\n    \
         credentials:\n      password: APP_PIN\nsteps:\n  - name: s\n    command: echo ok\n",
    )
    .unwrap();
    let declared_env =
        std::collections::BTreeMap::from([("APP_PIN".to_string(), "pin4299".to_string())]);
    let declared_resolver =
        crate::secrets::SecretResolver::with_process_env(declared_env, None, HashMap::new());
    let declared_scrubber = crate::secrets::SecretScrubber::from_run(
        &declared_manifest,
        &HashMap::new(),
        &declared_resolver,
    )
    .unwrap();
    assert_ne!(
        captured_hash("pin4299", &declared_scrubber),
        state::content_hash(b"pin4299"),
        "short explicitly declared connection credential must still be redacted before hashing"
    );

    // Direct boundary checks on connection_secrets_with_lookup / filter_connection_secrets:
    // - 7-byte declared credential is kept even when an ambient variable holds the same value;
    // - 7-byte undeclared ambient value is dropped;
    // - exact 8-byte (MIN_HEURISTIC_SECRET_LEN) undeclared ambient value is kept.
    let declared_and_ambient = crate::manifest::Manifest::from_yaml_str(
        "name: mixed_pg\nengine: postgres\nconnections:\n  app_db:\n    type: postgres\n    \
         host: h\n    credentials:\n      password: APP_PIN\nsteps:\n  - name: s\n    \
         command: echo ok\n",
    )
    .unwrap();
    let mixed_lookup = HashMap::from([
        ("APP_PIN".to_string(), "pin4299".to_string()),
        ("PGPASSWORD".to_string(), "pin4299".to_string()),
    ]);
    assert!(
        connection_secrets_with_lookup(&declared_and_ambient, &mixed_lookup)
            .iter()
            .any(|v| v == "pin4299"),
        "short declared connection credential must stay in connection_secrets_with_lookup"
    );
    let ambient_7 = HashMap::from([("PGPASSWORD".to_string(), "1234567".to_string())]);
    assert!(
        !connection_secrets_with_lookup(&ambient_manifest, &ambient_7)
            .iter()
            .any(|v| v == "1234567"),
        "7-byte undeclared ambient PGPASSWORD must stay out of connection_secrets_with_lookup"
    );
    let ambient_8 = HashMap::from([("PGPASSWORD".to_string(), "12345678".to_string())]);
    assert!(
        connection_secrets_with_lookup(&ambient_manifest, &ambient_8)
            .iter()
            .any(|v| v == "12345678"),
        "exact 8-byte undeclared ambient PGPASSWORD must enter connection_secrets_with_lookup"
    );

    // Exact 8-byte vs 7-byte undeclared dotenv entry matching is_secret_key.
    let plain_manifest = crate::manifest::Manifest::from_yaml_str(
        "name: dotenv_floor\nengine: duckdb\nsteps:\n  - name: s\n    command: echo ok\n",
    )
    .unwrap();
    let dotenv_boundary = HashMap::from([
        ("AUTH_SEVEN".to_string(), "1234567".to_string()),
        ("AUTH_EIGHT".to_string(), "12345678".to_string()),
    ]);
    let dotenv_resolver = crate::secrets::SecretResolver::with_process_env(
        std::collections::BTreeMap::new(),
        None,
        dotenv_boundary.clone(),
    );
    let dotenv_scrubber = crate::secrets::SecretScrubber::from_run(
        &plain_manifest,
        &dotenv_boundary,
        &dotenv_resolver,
    )
    .unwrap();
    assert_eq!(
        captured_hash("1234567", &dotenv_scrubber),
        state::content_hash(b"1234567"),
        "7-byte undeclared dotenv entry must stay out of scrub_all"
    );
    assert_eq!(
        captured_hash("12345678", &dotenv_scrubber),
        captured_hash(crate::secrets::REDACTED, &dotenv_scrubber),
        "exact 8-byte undeclared dotenv entry must be redacted"
    );

    // Implicit Snowflake and undeclared ambient MotherDuck connections keep the heuristic floor.
    let sf_manifest = crate::manifest::Manifest::from_yaml_str(
        "name: ambient_sf\nengine: snowflake\nsteps:\n  - name: q\n    sql: q.sql\n",
    )
    .unwrap();
    let sf_env = std::collections::BTreeMap::from([
        ("SNOWFLAKE_ACCOUNT".to_string(), "acct".to_string()),
        ("SNOWFLAKE_PASSWORD".to_string(), "0".to_string()),
    ]);
    let sf_resolver =
        crate::secrets::SecretResolver::with_process_env(sf_env, None, HashMap::new());
    let sf_scrubber =
        crate::secrets::SecretScrubber::from_run(&sf_manifest, &HashMap::new(), &sf_resolver)
            .unwrap();
    assert_ne!(
        captured_hash("10", &sf_scrubber),
        captured_hash("100", &sf_scrubber),
        "short undeclared ambient SNOWFLAKE_PASSWORD must not collapse distinct captures"
    );

    let md_manifest = crate::manifest::Manifest::from_yaml_str(
        "name: ambient_md\nconnections:\n  md:\n    type: motherduck\n    database: analytics\n\
         steps:\n  - name: s\n    command: echo ok\n",
    )
    .unwrap();
    let md_env =
        std::collections::BTreeMap::from([("MOTHERDUCK_TOKEN".to_string(), "0".to_string())]);
    let md_resolver =
        crate::secrets::SecretResolver::with_process_env(md_env, None, HashMap::new());
    let md_scrubber =
        crate::secrets::SecretScrubber::from_run(&md_manifest, &HashMap::new(), &md_resolver)
            .unwrap();
    assert_ne!(
        captured_hash("10", &md_scrubber),
        captured_hash("100", &md_scrubber),
        "short undeclared ambient MOTHERDUCK_TOKEN must not collapse distinct captures"
    );
}

/// A multiline secret of length `>= MIN_SECRET_LEN` (such as a pretty-printed service account
/// JSON key) redacts the full credential and its long lines without adding short structural
/// lines (`{`, `}`) into `short_forms`.
#[test]
fn multiline_long_secret_does_not_turn_short_structural_lines_into_short_scrub_patterns() {
    let sa_json =
        "{\n  \"type\": \"service_account\",\n  \"private_key\": \"secret-key-material-12345\"\n}";
    let scrubber = crate::secrets::SecretScrubber::new(vec![sa_json.to_string()]);
    assert_eq!(
        captured_hash(sa_json, &scrubber),
        captured_hash(crate::secrets::REDACTED, &scrubber)
    );
    assert_eq!(
        captured_hash("\"private_key\": \"secret-key-material-12345\"", &scrubber),
        captured_hash(crate::secrets::REDACTED, &scrubber)
    );
    assert_ne!(
        captured_hash("{", &scrubber),
        captured_hash("}", &scrubber),
        "short structural lines from a multiline secret must not collapse distinct captures"
    );
    assert_ne!(
        captured_hash("{}", &scrubber),
        captured_hash("{{}}", &scrubber)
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

/// An ungated command (runs on every run) brings the precondition-gated command whose
/// captured value it names, so the value is set on every run rather than silently unset.
#[test]
fn an_ungated_command_brings_the_skipped_command_whose_value_it_names() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: get_tag\n    command: \"echo tag\"\n    output: tag\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: use_tag\n    command: \"echo $ARC_PARAM_TAG\"\n",
        &[],
    );
    let state = MockStateBackend::new();

    // Run 1: fresh.txt is absent so get_tag runs and writes fresh.txt.
    let run1 = MockEngine::new();
    run1.set_simulated_stdout("one");
    run1.set_command_writes("echo tag", &dir.path().join("fresh.txt"), b"ok");
    run(dir.path(), &run1, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_tag", "use_tag"]);
    let tag_seen = |engine: &MockEngine| {
        engine.calls.borrow().iter().find_map(|c| match c {
            MockCall::Command { command, env, .. } if command == "echo $ARC_PARAM_TAG" => {
                env.get("ARC_PARAM_TAG").cloned()
            }
            _ => None,
        })
    };
    assert_eq!(tag_seen(&run1).as_deref(), Some("one"));

    // Run 2: fresh.txt is now fresh, yet get_tag runs so use_tag still receives ARC_PARAM_TAG.
    let run2 = MockEngine::new();
    run2.set_simulated_stdout("one");
    run(dir.path(), &run2, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_tag", "use_tag"]);
    assert_eq!(tag_seen(&run2).as_deref(), Some("one"));

    // Read-only would_run agrees: get_tag is stale (not undecided), because use_tag will run.
    let manifest = Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    let plan = would_run(&manifest, dir.path(), &graph).unwrap();
    assert!(plan.stale.contains("get_tag"), "stale={:?}", plan.stale);
    assert!(
        !plan.undecided.contains("get_tag"),
        "undecided={:?}",
        plan.undecided
    );
}

/// A check or measure that names a captured value brings its precondition-gated command,
/// keeps a skippable reader provisional (so it skips if the value holds), and ignores comments.
#[test]
fn a_check_or_measure_brings_the_skipped_command_whose_value_it_names() {
    let check_sql =
        "-- ARC_PARAM_UNUSED is only a comment\nSELECT 1 WHERE getenv('ARC_PARAM_TAG') = '';";
    let measure_sql = "SELECT length(getenv('ARC_PARAM_MEASURE_TAG')) AS tag_len;";
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: get_tag\n    command: \"echo tag\"\n    output: tag\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: get_measure_tag\n    command: \"echo mtag\"\n    output: measure_tag\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: get_unused\n    command: \"echo unused\"\n    output: unused\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: label\n    sql: label.sql\n\
         \x20 - name: check_tag\n    check: check_tag.sql\n    risk: tag must be set\n\
         \x20 - name: measure_tag\n    measure: measure_tag.sql\n",
        &[
            ("fresh.txt", "ok"),
            ("label.sql", LABEL),
            ("check_tag.sql", check_sql),
            ("measure_tag.sql", measure_sql),
        ],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    let all_produced = all_produced_assets(&graph);
    let state = MockStateBackend::new();

    // Seed prior success for label so it would skip on its own.
    let label_step = manifest
        .top_level_steps()
        .iter()
        .find(|s| s.name == "label")
        .unwrap();
    let label_hash = sql_config_hash(
        &manifest,
        label_step,
        LABEL.as_bytes(),
        graph.steps.get("label"),
        &[],
    );
    state
        .record_step(
            "label",
            RanWith {
                sql_hash: &label_hash,
                artifact_hash: &produced_artifact_hash(
                    label_step,
                    dir.path(),
                    &graph,
                    &all_produced,
                    Unreadable::for_step(label_step),
                )
                .unwrap(),
                pack_hash: "",
                param_hash: "",
                remote_state: "",
                input_hash: "",
            },
            StepStatus::Success,
        )
        .unwrap();

    let env = HashMap::new();
    let no_strip = std::collections::BTreeSet::new();
    let staleness = compute_staleness(&mut StalenessInputs {
        protocol: ProtocolAssets {
            manifest: &manifest,
            dir: dir.path(),
            source_dir: dir.path(),
            state: &state,
            asset_graph: &graph,
            all_produced: &all_produced,
        },
        force: false,
        no_publish: false,
        env: Some(&env),
        strip_env: &no_strip,
        secret_resolver: None,
        scrubber: None,
        resolved_params: &env,
        packs: &PackPlan::default(),
        step_needs: None,
        external_cache: None,
        only: None,
    })
    .unwrap();

    // Both capturing commands named by the check and measure are pulled into stale and not
    // provisional (they must run); get_unused (comment only) stays skipped.
    assert!(staleness.stale.contains("get_tag"));
    assert!(staleness.stale.contains("get_measure_tag"));
    assert!(!staleness.propagated.contains_key("get_tag"));
    assert!(!staleness.propagated.contains_key("get_measure_tag"));
    assert!(!staleness.stale.contains("get_unused"));
    assert_eq!(
        staleness.skip_reasons.get("get_unused"),
        Some(&SkipReason::PreconditionModifiedAfter)
    );
    // `label` is only provisionally stale via `get_tag`, so it skips if the value holds.
    assert!(staleness.stale.contains("label"));
    assert_eq!(
        staleness.propagated.get("label"),
        Some(&SkipReason::HashClean)
    );
}

/// A publishing operator that always runs pulls its capturer in on a normal run, and leaves
/// it skipped when `--no-publish` skips the publishing step (while non-publishing steps
/// still pull their own capturers under `--no-publish`).
#[test]
fn a_publishing_operator_pulls_its_capturer_unless_no_publish_skips_it() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: get_tag\n    command: \"echo tag\"\n    output: tag\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: get_other\n    command: \"echo other\"\n    output: other\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: use_other\n    command: \"echo $ARC_PARAM_OTHER\"\n\
         \x20 - name: publish\n    op: opendal_put@1\n    with:\n\
         \x20     from: data.txt\n\
         \x20     to: s3://bucket/ARC_PARAM_TAG/data.txt\n",
        &[("fresh.txt", "ok"), ("data.txt", "payload\n")],
    );

    let manifest = Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    let all_produced = all_produced_assets(&graph);
    let state = MockStateBackend::new();
    let env = HashMap::new();
    let no_strip = std::collections::BTreeSet::new();

    // Normal plan (no_publish = false): publish will run, so get_tag is stale too.
    let plan = would_run(&manifest, dir.path(), &graph).unwrap();
    assert!(plan.stale.contains("publish"), "stale={:?}", plan.stale);
    assert!(plan.stale.contains("get_tag"), "stale={:?}", plan.stale);
    assert!(plan.stale.contains("get_other"), "stale={:?}", plan.stale);

    let normal = compute_staleness(&mut StalenessInputs {
        protocol: ProtocolAssets {
            manifest: &manifest,
            dir: dir.path(),
            source_dir: dir.path(),
            state: &state,
            asset_graph: &graph,
            all_produced: &all_produced,
        },
        force: false,
        no_publish: false,
        env: Some(&env),
        strip_env: &no_strip,
        secret_resolver: None,
        scrubber: None,
        resolved_params: &env,
        packs: &PackPlan::default(),
        step_needs: None,
        external_cache: None,
        only: None,
    })
    .unwrap();
    assert!(normal.stale.contains("publish"));
    assert!(normal.stale.contains("get_tag"));
    assert!(normal.stale.contains("get_other"));

    // With no_publish = true: publish is skipped so get_tag stays skipped, while the
    // non-publishing always-running step still pulls get_other in.
    let skipped = compute_staleness(&mut StalenessInputs {
        protocol: ProtocolAssets {
            manifest: &manifest,
            dir: dir.path(),
            source_dir: dir.path(),
            state: &state,
            asset_graph: &graph,
            all_produced: &all_produced,
        },
        force: false,
        no_publish: true,
        env: Some(&env),
        strip_env: &no_strip,
        secret_resolver: None,
        scrubber: None,
        resolved_params: &env,
        packs: &PackPlan::default(),
        step_needs: None,
        external_cache: None,
        only: None,
    })
    .unwrap();
    assert!(!skipped.stale.contains("get_tag"));
    assert_eq!(
        skipped.skip_reasons.get("get_tag"),
        Some(&SkipReason::PreconditionModifiedAfter)
    );
    assert!(skipped.stale.contains("get_other"));

    // Full runner path under --no-publish with ducklake_write@1 (default http-fetch feature).
    #[cfg(feature = "http-fetch")]
    {
        let pub_dir = tempfile::tempdir().unwrap();
        setup_project(
            pub_dir.path(),
            "\
name: pub_capture
engine: duckdb
steps:
  - name: get_tag
    command: \"echo tag\"
    output: tag
    preconditions:
      - modified_after: { path: fresh.txt, period: 24h }
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/ARC_PARAM_TAG/
      catalog: catalog/t.ducklake
      data_path: lake/
      local_catalog: build/lake/t.ducklake
      tables:
        - table: demo.t
          from: build/t.parquet
          descriptor: t.datapackage.json
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: KID
          secret: SEC
          account_id: ACC
",
            &[("fresh.txt", "ok")],
        );
        let pub_state = MockStateBackend::new();
        let engine = MockEngine::new();
        engine.set_simulated_stdout("one");
        run_with_request(
            pub_dir.path(),
            &engine,
            &pub_state,
            RunRequest {
                overrides: RunOverrides {
                    no_publish: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert!(executed(pub_dir.path()).is_empty());
    }
}

/// Chained precondition-gated commands all run when an always-running step names the tail.
#[test]
fn chained_precondition_gated_captures_run_for_an_always_running_reader() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: get_a\n    command: \"echo a\"\n    output: a\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: get_b\n    command: \"echo $ARC_PARAM_A\"\n    output: b\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: use_b\n    command: \"echo $ARC_PARAM_B\"\n",
        &[("fresh.txt", "ok")],
    );
    let state = MockStateBackend::new();
    let engine = MockEngine::new();
    engine.set_simulated_stdout("val");
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_a", "get_b", "use_b"]);
    assert!(engine.calls.borrow().iter().any(|c| matches!(
        c,
        MockCall::Command { command, env, .. }
            if command == "echo $ARC_PARAM_A"
                && env.get("ARC_PARAM_A").map(String::as_str) == Some("val")
    )));
    assert!(engine.calls.borrow().iter().any(|c| matches!(
        c,
        MockCall::Command { command, env, .. }
            if command == "echo $ARC_PARAM_B"
                && env.get("ARC_PARAM_B").map(String::as_str) == Some("val")
    )));
}

/// A precondition-gated capture feeding an ungated command that captures its own value for a
/// SQL step still runs on unchanged re-runs: `get_b` receives `ARC_PARAM_A`, captures the
/// same `tag`, and `label` stays skipped until `tag` changes.
#[test]
fn an_ungated_capturing_command_carries_a_skipped_capture_to_a_sql_reader() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: duckdb\nsteps:\n\
         \x20 - name: get_a\n    command: \"echo a\"\n    output: a\n\
         \x20   preconditions:\n      - modified_after: { path: fresh.txt, period: 24h }\n\
         \x20 - name: get_b\n    command: \"echo $ARC_PARAM_A\"\n    output: tag\n\
         \x20 - name: label\n    sql: label.sql\n",
        &[("label.sql", LABEL)],
    );
    let state = MockStateBackend::new();
    let param_a_seen = |engine: &MockEngine| {
        engine.calls.borrow().iter().find_map(|c| match c {
            MockCall::Command { command, env, .. } if command == "echo $ARC_PARAM_A" => {
                env.get("ARC_PARAM_A").cloned()
            }
            _ => None,
        })
    };
    let param_tag_seen = |engine: &MockEngine| {
        engine.calls.borrow().iter().find_map(|c| match c {
            MockCall::Sql {
                sql_content, env, ..
            } if sql_content == LABEL => env.get("ARC_PARAM_TAG").cloned(),
            _ => None,
        })
    };

    // Run 1: fresh.txt is absent, so get_a runs and writes fresh.txt; all three steps run.
    let run1 = MockEngine::new();
    run1.set_simulated_stdout("one");
    run1.set_command_writes("echo a", &dir.path().join("fresh.txt"), b"ok");
    run(dir.path(), &run1, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_a", "get_b", "label"]);
    assert_eq!(param_a_seen(&run1).as_deref(), Some("one"));
    assert_eq!(param_tag_seen(&run1).as_deref(), Some("one"));

    // Run 2: fresh.txt is now fresh and the value is unchanged. get_a still runs for get_b,
    // get_b sees ARC_PARAM_A, and label stays skipped.
    let run2 = MockEngine::new();
    run2.set_simulated_stdout("one");
    run(dir.path(), &run2, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_a", "get_b"]);
    assert_eq!(param_a_seen(&run2).as_deref(), Some("one"));
    assert_eq!(param_tag_seen(&run2), None);

    // Run 3: fresh.txt is still fresh, but the captured value changes; label reruns with it.
    let run3 = MockEngine::new();
    run3.set_simulated_stdout("two");
    run(dir.path(), &run3, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_a", "get_b", "label"]);
    assert_eq!(param_a_seen(&run3).as_deref(), Some("two"));
    assert_eq!(param_tag_seen(&run3).as_deref(), Some("two"));

    // Run 4: unchanged again; label returns to skipped.
    let run4 = MockEngine::new();
    run4.set_simulated_stdout("two");
    run(dir.path(), &run4, &state, false).unwrap();
    assert_eq!(executed(dir.path()), ["get_a", "get_b"]);
    assert_eq!(param_a_seen(&run4).as_deref(), Some("two"));
    assert_eq!(param_tag_seen(&run4), None);

    // Read-only would_run agrees: get_a is stale (not undecided), because get_b always runs.
    let manifest = Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    let plan = would_run(&manifest, dir.path(), &graph).unwrap();
    assert!(plan.stale.contains("get_a"), "stale={:?}", plan.stale);
    assert!(
        !plan.undecided.contains("get_a"),
        "undecided={:?}",
        plan.undecided
    );
}
