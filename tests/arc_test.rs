//! End-to-end: `arc test` runs each test in `tests.yaml` in a copy of the Protocol, with
//! checked-in fixture files standing in for its fetches, through the real `arc` binary.
//! Needs a DuckDB 2 `duckdb` CLI on PATH, as any `arc run` with a SQL step does.

#[allow(dead_code)]
use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

/// The fixture the fetch step's output is replaced with: three codes, each labelled.
const CODES: &str = "code,label\n11,Management\n13,Business\n15,Computing\n";

/// Reads the fetched CSV, then refuses it when its `code` column has gone.
const LOAD: &str = "CREATE OR REPLACE TABLE codes AS FROM read_csv('build/raw/codes.csv', all_varchar = true);\n\
SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_name = 'codes' AND column_name = 'code') THEN error('codes header has moved') END AS guard;\n";

/// The same load, with a guard that fails whatever the data.
const LOAD_ALWAYS_FAILS: &str = "CREATE OR REPLACE TABLE codes AS FROM read_csv('build/raw/codes.csv', all_varchar = true);\n\
SELECT error('codes header has moved') AS guard;\n";

/// A Protocol at `root/p/`, beside nothing else: a fetch, a load, a measure, a check, an
/// export and a local publish.
struct Protocol {
    root: tempfile::TempDir,
}

impl Protocol {
    /// Build it with `tests` as `tests.yaml`, the fetch reading `url`, the load step's SQL
    /// `load`, and `params` as the manifest's `params:` block (empty for none).
    fn with(tests: &str, url: &str, load: &str, params: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("p");
        let catalog = root.path().join("lake").join("test.ducklake");
        let manifest = format!(
            "name: codes\n{params}steps:\n  \
             - name: fetch_codes\n    op: http_fetch@1\n    with:\n      url: {url}\n      out: build/raw/codes.csv\n  \
             - name: load\n    sql: models/load.sql\n  \
             - name: size\n    measure: measures/size.sql\n  \
             - name: labelled\n    check: checks/labelled.sql\n    risk: a code publishes without a label\n  \
             - name: export\n    sql: models/export.sql\n  \
             - name: publish\n    op: ducklake_write@1\n    with:\n      public_base: https://lake.example/\n      catalog: catalog/test.ducklake\n      data_path: lake/\n      local_catalog: {}\n      tables:\n        - table: demo.codes\n          from: build/codes.parquet\n          descriptor: codes.datapackage.json\n      credential:\n        type: r2\n        bucket: test-bucket\n        env:\n          key_id: ARC_TEST_LAKE_KEY_ID\n          secret: ARC_TEST_LAKE_SECRET\n          account_id: ARC_TEST_LAKE_ACCOUNT_ID\n",
            catalog.display()
        );
        let files = [
            ("arcform.yaml", manifest.as_str()),
            ("tests.yaml", tests),
            ("testdata/codes.csv", CODES),
            ("models/load.sql", load),
            (
                "measures/size.sql",
                "SELECT count(*) AS codes FROM codes;\n",
            ),
            (
                "checks/labelled.sql",
                "SELECT code FROM codes WHERE label IS NULL OR label = '';\n",
            ),
            (
                "models/export.sql",
                "COPY codes TO 'build/codes.parquet' (FORMAT parquet);\n",
            ),
            (
                "codes.datapackage.json",
                "{\"name\": \"codes\", \"resources\": []}\n",
            ),
        ];
        for (path, text) in files {
            let full = p.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        Protocol { root }
    }

    fn new(tests: &str) -> Self {
        Self::with(tests, "http://127.0.0.1:9/never", LOAD, "")
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("p")
    }

    fn write(&self, path: &str, text: &str) {
        let full = self.dir().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }

    /// `arc test --dir p`: (exit code, stdout with ANSI codes stripped, stderr).
    fn arc_test(&self) -> (Option<i32>, String, String) {
        self.arc_test_with(&[])
    }

    /// `arc test <args> --dir p`.
    fn arc_test_with(&self, args: &[&str]) -> (Option<i32>, String, String) {
        self.arc_test_env(args, &[])
    }

    /// `arc test <args> --dir p` with `env` added to its environment.
    fn arc_test_env(&self, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .arg("test")
            .args(args)
            .arg("--dir")
            .arg(self.dir())
            .env("ARCFORM_DB_DIR", self.root.path().join("arc-db"))
            .env_remove("ARC_PUBLISH")
            .env_remove("ARC_TARGET")
            .envs(env.iter().copied())
            .output()
            .expect("spawn arc test");
        (
            out.status.code(),
            common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
            common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
        )
    }
}

/// What `tests.yaml` holds for one test with the fetch fixtured: `name`, `risk` and the
/// rest of its keys, each line already indented by two spaces.
fn test_yaml(name: &str, rest: &str) -> String {
    format!(
        "- name: {name}\n  risk: the codes load wrong\n  fixtures:\n    fetch_codes: testdata/codes.csv\n{rest}"
    )
}

fn has_passed(stdout: &str, name: &str) -> bool {
    let prefix = format!("     Passed {name} in ");
    stdout.lines().any(|l| l.starts_with(&prefix))
}

fn has_failed_block(stdout: &str, name: &str, rest: &str) -> bool {
    let prefix = format!("     Failed {name} in ");
    let lines: Vec<&str> = stdout.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        if line.starts_with(&prefix) {
            let tail = lines[idx + 1..].join("\n");
            let expected = rest.trim_end_matches('\n');
            if tail == expected || tail.starts_with(&format!("{expected}\n")) {
                return true;
            }
        }
    }
    false
}

#[test]
fn a_passing_test_prints_passed_and_exits_0() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "the codes load"), "{stdout}");
}

#[test]
fn a_refusal_test_passes_when_the_break_triggers_the_message() {
    let p = Protocol::new(&test_yaml(
        "a moved header is refused",
        "  break:\n    fetch_codes: ALTER TABLE fixture RENAME COLUMN code TO kode\n  expect:\n    fails_with: header has moved\n",
    ));
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "a moved header is refused"), "{stdout}");
}

#[test]
fn a_refusal_test_fails_when_the_run_succeeds() {
    let tests = "- name: a moved header is refused\n  risk: the header moves and labels load into the wrong columns\n  fixtures:\n    fetch_codes: testdata/codes.csv\n  break:\n    fetch_codes: DELETE FROM fixture WHERE code = '11'\n  expect:\n    fails_with: header has moved\n";
    let p = Protocol::new(tests);
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let body = "  risk: the header moves and labels load into the wrong columns\n  \
                expected the run to fail with \"header has moved\"; it succeeded";
    assert!(
        has_failed_block(&stdout, "a moved header is refused", body),
        "{stdout}"
    );
}

#[test]
fn the_control_catches_a_message_the_break_did_not_cause() {
    let p = Protocol::with(
        &test_yaml(
            "a moved header is refused",
            "  break:\n    fetch_codes: ALTER TABLE fixture RENAME COLUMN code TO kode\n  expect:\n    fails_with: header has moved\n",
        ),
        "http://127.0.0.1:9/never",
        LOAD_ALWAYS_FAILS,
        "",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(
            "  the control run, with the fixtures rewritten and no break, also failed with \
             \"header has moved\", so the failure does not come from the break\n"
        ),
        "{stdout}"
    );
}

#[test]
fn an_inline_check_with_rows_fails_the_test_with_its_sample() {
    let p = Protocol::new(&test_yaml(
        "only management codes",
        "  checks:\n    - SELECT code, label FROM codes WHERE code <> '11' ORDER BY code\n",
    ));
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let body = "  risk: the codes load wrong\n  \
                check 1 returned 2 rows: SELECT code, label FROM codes WHERE code <> '11' ORDER BY code\n    \
                13 | Business\n    \
                15 | Computing";
    assert!(
        has_failed_block(&stdout, "only management codes", body),
        "{stdout}"
    );
}

#[test]
fn params_reach_the_run() {
    let check = "  checks:\n    - SELECT count(*) AS n FROM codes HAVING count(*) < CAST(getenv('ARC_PARAM_MIN_CODES') AS INTEGER)\n";
    let tests = format!(
        "{}{}",
        test_yaml(
            "two codes are enough",
            &format!("{check}  params:\n    min_codes: \"2\"\n")
        ),
        test_yaml(
            "ten codes are not there",
            &format!("{check}  params:\n    min_codes: 10\n")
        ),
    );
    let p = Protocol::with(
        &tests,
        "http://127.0.0.1:9/never",
        LOAD,
        "params:\n  min_codes:\n    default: \"1\"\n",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "two codes are enough"), "{stdout}");
    assert!(
        stdout.contains("     Failed ten codes are not there in "),
        "{stdout}"
    );
    assert!(stdout.contains("  check 1 returned 1 rows: "), "{stdout}");
}

// A Protocol that declares targets, none naming a db:, tests on its own copy's database
// and top-level settings, even with ARC_TARGET set where `arc test` runs.
#[test]
fn a_protocol_with_targets_tests_on_its_top_level_settings() {
    let p = Protocol::with(
        &test_yaml("the codes load", ""),
        "http://127.0.0.1:9/never",
        LOAD,
        "params:\n  min_codes:\n    default: \"1\"\ntargets:\n  prod:\n    params:\n      min_codes: \"2\"\n    publish: required\n",
    );
    for env in [vec![], vec![("ARC_TARGET", "prod")]] {
        let (code, stdout, stderr) = p.arc_test_env(&[], &env);
        assert_eq!(
            code,
            Some(0),
            "{env:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(has_passed(&stdout, "the codes load"), "{stdout}");
    }
}

#[test]
fn measure_history_from_a_csv_lets_a_comparison_fail() {
    let check = "  checks:\n    - SELECT h.value FROM measure_history h JOIN measures m ON h.name = m.name WHERE m.name = 'size.codes' AND m.value < h.value / 2\n";
    let tests = format!(
        "{}{}",
        test_yaml("no history passes", check),
        test_yaml(
            "a shrunken list fails",
            &format!("{check}  measure_history: testdata/history.csv\n")
        ),
    );
    let p = Protocol::new(&tests);
    p.write(
        "testdata/history.csv",
        "run_id,run_at,name,value\nr1,2026-01-01T00:00:00Z,size.codes,1000\n",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "no history passes"), "{stdout}");
    assert!(
        stdout.contains("     Failed a shrunken list fails in ")
            && stdout.contains("  risk: the codes load wrong\n  check 1 returned 1 rows: ")
            && stdout.contains("\n    1000.0\n"),
        "{stdout}"
    );
}

#[test]
fn an_ingress_step_without_a_fixture_fails_the_test_and_fetches_nothing() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/never", listener.local_addr().unwrap());
    let tests = "- name: no fixture\n  risk: the test reaches the network\n";
    let p = Protocol::with(tests, &url, LOAD, "");
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("     Failed no fixture in ")
            && stdout.contains(
                "  risk: the test reaches the network\n  step 'fetch_codes' fetches data (http_fetch)"
            ),
        "{stdout}"
    );
    assert!(
        listener.accept().is_err(),
        "the test connected to the fetch's address"
    );
}

#[test]
fn the_publish_step_never_runs() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let lake = p.root.path().join("lake");
    assert!(!lake.exists(), "the publish step wrote {}", lake.display());
}

// arc only reads the SQL of an engine it cannot run, so it runs no test of such a
// Protocol: the refusal comes once, before any test, and not as each test's failure.
#[test]
fn a_protocol_of_another_engine_is_refused_before_any_test_runs() {
    let p = Protocol::with(
        &test_yaml("the codes load", ""),
        "http://127.0.0.1:9/never",
        LOAD,
        "engine: custom\n",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("engine 'custom': arc cannot run SQL on this engine"),
        "{stderr}"
    );
    assert!(!stdout.contains("the codes load"), "{stdout}");
    assert!(copies_in(p.root.path()).is_empty(), "a copy was made");
}

// A test's inline check is SQL arc runs, so a Protocol of an engine arc cannot run, with no
// SQL of its own, is refused the same way when a test has one; an engine arc runs is not.
#[test]
fn a_protocol_of_another_engine_with_only_an_inline_check_is_refused_before_any_test() {
    let p = Protocol::new(&test_yaml("a check fails", "  checks:\n    - SELECT 1\n"));
    p.write(
        "arcform.yaml",
        "name: codes\nengine: custom\nsteps:\n  - name: s\n    command: \"true\"\n",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("engine 'custom': arc cannot run SQL on this engine"),
        "{stderr}"
    );
    assert!(!stdout.contains("a check fails"), "{stdout}");

    p.write(
        "arcform.yaml",
        "name: codes\nengine: postgres\nsteps:\n  - name: s\n    command: \"true\"\n",
    );
    let (_, stdout, stderr) = p.arc_test();
    assert!(!stderr.contains("arc cannot run SQL"), "{stderr}");
    assert!(
        stdout.contains("a check fails"),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

// A step on a connection whose SQL is not one query arc can send there is refused by
// name, once and before any test, as `arc run` refuses it.
#[test]
fn a_passthrough_step_holding_a_write_is_refused_before_any_test() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    p.write(
        "arcform.yaml",
        "name: codes\nconnections:\n  app_db:\n    type: postgres\n\
         steps:\n  - name: wipe\n    sql: wipe.sql\n    connection: app_db\n",
    );
    p.write("wipe.sql", "DELETE FROM orders;\n");
    let (code, stdout, stderr) = p.arc_test();
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("step 'wipe':"), "{stderr}");
    assert!(!stdout.contains("the codes load"), "{stdout}");
    assert!(copies_in(p.root.path()).is_empty(), "a copy was made");
}

#[test]
fn a_run_refused_before_any_step_still_reports() {
    let p = Protocol::with(
        &test_yaml("the codes load", ""),
        "http://127.0.0.1:9/never",
        LOAD,
        "params:\n  release: {}\n",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(
        stdout.contains("     Failed the codes load in ")
            && stdout.contains(
                "  risk: the codes load wrong\n  expected the run to succeed; it failed with: missing required parameter 'release'"
            ),
        "{stdout}"
    );
}

/// The entries in `dir` whose names hold `arc-test`.
fn copies_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("arc-test"))
        .collect()
}

#[test]
fn the_copy_is_removed_after_a_passing_and_a_failing_test() {
    let tests = format!(
        "{}{}",
        test_yaml("the codes load", ""),
        test_yaml("a check fails", "  checks:\n    - SELECT code FROM codes\n"),
    );
    let p = Protocol::new(&tests);
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "the codes load"), "{stdout}");
    assert!(stdout.contains("     Failed a check fails in "), "{stdout}");
    assert_eq!(copies_in(p.root.path()), Vec::<String>::new());
    assert_eq!(copies_in(&p.dir()), Vec::<String>::new());
    assert!(
        !p.dir().join("build").exists(),
        "the test ran in the Protocol"
    );
}

#[test]
fn a_path_outside_the_protocol_resolves_in_the_copy() {
    let p = Protocol::new(&test_yaml(
        "the shared model runs",
        "  checks:\n    - SELECT * FROM shared_codes WHERE n <> 3\n",
    ));
    let manifest = std::fs::read_to_string(p.dir().join("arcform.yaml")).unwrap();
    let manifest = manifest.replace(
        "  - name: size\n",
        "  - name: shared\n    sql: ../shared/model.sql\n  - name: size\n",
    );
    p.write("arcform.yaml", &manifest);
    let shared = p.root.path().join("shared/model.sql");
    std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
    std::fs::write(
        shared,
        "CREATE OR REPLACE TABLE shared_codes AS SELECT count(*) AS n FROM codes;\n",
    )
    .unwrap();
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "the shared model runs"), "{stdout}");
}

#[test]
fn a_message_in_duckdbs_echo_of_the_sql_does_not_pass_the_test() {
    // The renamed column fails the guard's own binding, and DuckDB's error echoes the
    // guard's SQL, message and all; only the error itself counts.
    let load = "CREATE OR REPLACE TABLE codes AS FROM read_csv('build/raw/codes.csv', all_varchar = true);\n\
SELECT CASE WHEN code IS NULL THEN error('codes header has moved') END FROM codes;\n";
    let p = Protocol::with(
        &test_yaml(
            "a moved header is refused",
            "  break:\n    fetch_codes: ALTER TABLE fixture RENAME COLUMN code TO kode\n  expect:\n    fails_with: header has moved\n",
        ),
        "http://127.0.0.1:9/never",
        load,
        "",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("     Failed a moved header is refused in "),
        "{stdout}"
    );
    assert!(
        stdout.contains("expected the run to fail with \"header has moved\"; it failed with: "),
        "{stdout}"
    );
    assert!(stdout.contains("Binder Error"), "{stdout}");
    assert!(!stdout.contains("LINE 1:"), "{stdout}");
}

/// `p`'s manifest with `db: <db>` added under its name.
fn with_db(p: &Protocol, db: &str) {
    let manifest = std::fs::read_to_string(p.dir().join("arcform.yaml")).unwrap();
    p.write(
        "arcform.yaml",
        &manifest.replacen("name: codes\n", &format!("name: codes\ndb: {db}\n"), 1),
    );
}

#[test]
fn a_database_outside_the_protocol_is_not_touched() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    with_db(&p, "../shared.duckdb");
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "the codes load"), "{stdout}");
    let shared = p.root.path().join("shared.duckdb");
    assert!(!shared.exists(), "the test wrote {}", shared.display());
}

#[test]
fn a_null_database_leaves_nothing_in_arcs_data_folder() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    with_db(&p, "null");
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let data = p.root.path().join("arc-db");
    let left: Vec<_> = std::fs::read_dir(&data)
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "arc's data folder holds {left:?}");
}

#[test]
fn an_error_line_inside_a_steps_failure_does_not_cut_the_message_short() {
    // DuckDB's failure, which arc's error for the step holds whole, has a line of its own
    // that starts `error: `; the message is still all of arc's error.
    let load = "CREATE OR REPLACE TABLE codes AS FROM read_csv('build/raw/codes.csv', all_varchar = true);\n\
SELECT error('codes header has moved' || chr(10) || 'error: aborting') AS guard;\n";
    let p = Protocol::with(
        &test_yaml(
            "a moved header is refused",
            "  expect:\n    fails_with: header has moved\n",
        ),
        "http://127.0.0.1:9/never",
        load,
        "",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "a moved header is refused"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn a_database_reached_through_a_linked_folder_is_not_touched() {
    let elsewhere = tempfile::tempdir().unwrap();
    let p = Protocol::new(&test_yaml("the codes load", ""));
    std::os::unix::fs::symlink(elsewhere.path(), p.dir().join("data")).unwrap();
    with_db(&p, "data/x.duckdb");
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let target = elsewhere.path().join("x.duckdb");
    assert!(!target.exists(), "the test wrote {}", target.display());
}

/// A passing test and a failing one, in that order.
fn one_passing_one_failing() -> String {
    format!(
        "{}{}",
        test_yaml("the codes load", ""),
        test_yaml(
            "only management codes",
            "  checks:\n    - SELECT code FROM codes WHERE code <> '11'\n"
        )
    )
}

#[test]
fn arc_test_by_name_runs_one() {
    let p = Protocol::new(&one_passing_one_failing());
    let (code, stdout, stderr) = p.arc_test_with(&["the codes load"]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "the codes load"), "{stdout}");
    assert!(!stdout.contains("only management codes"), "{stdout}");
    assert!(
        stdout
            .lines()
            .last()
            .is_some_and(|l| l.starts_with("Finished 1 test (1 passed, 0 failed) in ")),
        "{stdout}"
    );
}

#[test]
fn an_unknown_test_name_lists_the_names() {
    let p = Protocol::new(&one_passing_one_failing());
    let (code, stdout, stderr) = p.arc_test_with(&["nope"]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("no test is named 'nope'"), "{stderr}");
    assert!(
        stderr.contains("the codes load, only management codes"),
        "{stderr}"
    );
    assert!(
        !stdout.contains("Passed "),
        "no test should have run: {stdout}"
    );
}

#[test]
fn junit_file_is_written_and_exit_is_1_on_failure() {
    let p = Protocol::new(&one_passing_one_failing());
    let file = p.root.path().join("results.xml");
    let (code, stdout, stderr) = p.arc_test_with(&["--junit", file.to_str().unwrap()]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout
            .lines()
            .last()
            .is_some_and(|l| l.starts_with("Finished 2 tests (1 passed, 1 failed) in ")),
        "{stdout}"
    );
    assert!(stderr.contains("1 of 2 tests failed"), "{stderr}");
    let xml = std::fs::read_to_string(&file).expect("the junit file is written");
    assert!(
        xml.contains("<testsuite name=\"codes\" tests=\"2\" failures=\"1\""),
        "{xml}"
    );
    assert!(
        xml.contains("<testcase classname=\"codes\" name=\"the codes load\""),
        "{xml}"
    );
    assert!(
        xml.contains("<failure message=\"risk: the codes load wrong\">"),
        "{xml}"
    );
}

#[test]
fn a_missing_tests_file_exits_1_naming_it() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    std::fs::remove_file(p.dir().join("tests.yaml")).unwrap();
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("tests.yaml"), "{stderr}");
}

/// Write `text` to `path` under `root`, creating its folders.
fn write_at(root: &Path, path: &str, text: &str) -> PathBuf {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(&full, text).unwrap();
    full
}

#[test]
fn a_fixture_landing_above_the_protocol_is_refused_and_writes_nothing() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    let manifest = std::fs::read_to_string(p.dir().join("arcform.yaml")).unwrap();
    p.write(
        "arcform.yaml",
        &manifest.replace("out: build/raw/codes.csv", "out: ../raw/codes.csv"),
    );
    let real = write_at(p.root.path(), "raw/codes.csv", "the user's own\n");
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(
            "fixture 'fetch_codes' lands at ../raw/codes.csv, outside the Protocol's folder; a test writes only inside its copy"
        ),
        "{stdout}"
    );
    assert_eq!(std::fs::read_to_string(real).unwrap(), "the user's own\n");
}

#[test]
fn a_sql_step_writing_above_the_protocol_is_refused_and_writes_nothing() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    p.write(
        "models/export.sql",
        "COPY codes TO '../exports/codes.csv';\n",
    );
    let real = write_at(p.root.path(), "exports/codes.csv", "the user's own\n");
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(
            "step 'export' writes ../exports/codes.csv, outside the Protocol's folder, which a test must not change"
        ),
        "{stdout}"
    );
    assert_eq!(std::fs::read_to_string(real).unwrap(), "the user's own\n");
}

#[cfg(unix)]
#[test]
fn a_fixture_landing_through_a_linked_folder_is_refused_and_writes_nothing() {
    let elsewhere = tempfile::tempdir().unwrap();
    let real = write_at(elsewhere.path(), "codes.csv", "the user's own\n");
    let p = Protocol::new(&test_yaml("the codes load", ""));
    std::os::unix::fs::symlink(elsewhere.path(), p.dir().join("linked")).unwrap();
    let manifest = std::fs::read_to_string(p.dir().join("arcform.yaml")).unwrap();
    p.write(
        "arcform.yaml",
        &manifest.replace("out: build/raw/codes.csv", "out: linked/codes.csv"),
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(
            "fixture 'fetch_codes' lands at linked/codes.csv, outside the Protocol's folder; a test writes only inside its copy"
        ),
        "{stdout}"
    );
    assert_eq!(std::fs::read_to_string(real).unwrap(), "the user's own\n");
}

/// The Protocol with a `shout` command step running `script` before the measure.
fn with_command_step(tests: &str, script: &str) -> Protocol {
    let p = Protocol::new(tests);
    let manifest = std::fs::read_to_string(p.dir().join("arcform.yaml")).unwrap();
    p.write(
        "arcform.yaml",
        &manifest.replace(
            "  - name: size\n",
            &format!("  - name: shout\n    command: \"{script}\"\n  - name: size\n"),
        ),
    );
    p
}

#[test]
fn a_failed_command_steps_standard_error_is_in_arcs_error() {
    let p = with_command_step(
        &test_yaml("the codes load", ""),
        "echo 'warming up' >&2; echo 'the real cause' >&2; exit 3",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(
            "it failed with: step 'shout' failed (exit code 3):\n  warming up\n  the real cause\n"
        ),
        "{stdout}"
    );
}

#[test]
fn fails_with_matches_a_command_steps_own_refusal() {
    let p = with_command_step(
        &test_yaml(
            "a script refuses",
            "  expect:\n    fails_with: code list has a duplicate\n",
        ),
        "echo 'code list has a duplicate: 11' >&2; exit 1",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "a script refuses"), "{stdout}");
}

#[test]
fn fails_with_does_not_match_a_command_step_that_crashed() {
    let p = with_command_step(
        &test_yaml(
            "a script refuses",
            "  expect:\n    fails_with: code list has a duplicate\n",
        ),
        "echo 'Traceback (most recent call last):' >&2; echo 'KeyError: code' >&2; exit 1",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(
            "expected the run to fail with \"code list has a duplicate\"; it failed with: step 'shout' failed (exit code 1):\n  Traceback (most recent call last):\n  KeyError: code"
        ),
        "{stdout}"
    );
}

#[test]
fn a_write_whose_dotdot_stays_inside_the_protocol_runs() {
    let p = Protocol::new(&test_yaml("the codes load", ""));
    p.write(
        "models/export.sql",
        "COPY (SELECT 1 AS n) TO 'models/../out.csv';\n",
    );
    let (code, stdout, stderr) = p.arc_test();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "the codes load"), "{stdout}");
}

#[test]
fn inputs_fixture_and_parquet_break_run_end_to_end() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path().join("consumer");
    std::fs::create_dir_all(p.join("testdata")).unwrap();
    std::fs::create_dir_all(p.join("models")).unwrap();

    // Generate a real Parquet fixture via DuckDB CLI.
    let fixture_parquet = p.join("testdata/codes.parquet");
    let status = Command::new("duckdb")
        .args([
            "-c",
            &format!(
                "COPY (SELECT * FROM (VALUES ('11', 'Management'), ('13', 'Business')) t(code, label)) TO '{}' (FORMAT parquet);",
                fixture_parquet.display()
            ),
        ])
        .status()
        .expect("spawn duckdb");
    assert!(status.success());

    std::fs::write(
        p.join("arcform.yaml"),
        "\
name: consumer
inputs:
  raw_codes:
    path: build/in/codes.parquet
steps:
  - name: load
    sql: models/load.sql
",
    )
    .unwrap();
    std::fs::write(
        p.join("models/load.sql"),
        "\
CREATE OR REPLACE TABLE codes AS FROM read_parquet('build/in/codes.parquet');
SELECT CASE WHEN count(*) = 0 THEN error('codes table is empty') END AS guard FROM codes;
",
    )
    .unwrap();
    std::fs::write(
        p.join("tests.yaml"),
        "\
- name: input parquet loads cleanly
  risk: input parquet rows are missing
  fixtures:
    raw_codes: testdata/codes.parquet
  checks:
    - SELECT count(*) AS n FROM codes HAVING count(*) <> 2

- name: empty parquet input is refused
  risk: empty input silently passes
  fixtures:
    build/in/codes.parquet: testdata/codes.parquet
  break:
    build/in/codes.parquet: DELETE FROM fixture
  expect:
    fails_with: codes table is empty
",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["test", "--dir"])
        .arg(&p)
        .env("ARCFORM_DB_DIR", root.path().join("arc-db"))
        .output()
        .expect("spawn arc test");
    let stdout = common::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        has_passed(&stdout, "input parquet loads cleanly"),
        "{stdout}"
    );
    assert!(
        has_passed(&stdout, "empty parquet input is refused"),
        "{stdout}"
    );
}

#[test]
fn live_local_subflow_runs_with_source_dir_and_no_publish_and_fixtured_subflow_skips_fetch() {
    let root = tempfile::tempdir().unwrap();
    let child_live = root.path().join("child_live");
    let child_fetch = root.path().join("child_fetch");
    let parent = root.path().join("parent");
    let child_lake = root.path().join("child_lake").join("test.ducklake");

    // 1. Live local child with inputs:, SQL step, outputs:, and a publish step that must be skipped.
    std::fs::create_dir_all(child_live.join("models")).unwrap();
    std::fs::write(
        child_live.join("arcform.yaml"),
        format!(
            "\
name: child_live
inputs:
  src:
    path: build/in/src.csv
outputs: [build/out.csv]
steps:
  - name: transform
    sql: models/transform.sql
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/test.ducklake
      data_path: lake/
      local_catalog: {}
      tables:
        - table: demo.t
          from: build/out.csv
          descriptor: out.datapackage.json
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: ARC_TEST_LAKE_KEY_ID
          secret: ARC_TEST_LAKE_SECRET
          account_id: ARC_TEST_LAKE_ACCOUNT_ID
",
            child_lake.display()
        ),
    )
    .unwrap();
    std::fs::write(
        child_live.join("models/transform.sql"),
        "COPY (SELECT code, upper(label) AS label FROM read_csv('build/in/src.csv', all_varchar = true)) TO 'build/out.csv' (HEADER true);\n",
    )
    .unwrap();
    std::fs::write(
        child_live.join("out.datapackage.json"),
        "{\"name\": \"out\", \"resources\": []}\n",
    )
    .unwrap();

    // 2. Fetch child with unreachable URL — must NEVER be contacted when parent fixtures the step.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dead_url = format!("http://{}/never", listener.local_addr().unwrap());
    std::fs::create_dir_all(&child_fetch).unwrap();
    std::fs::write(
        child_fetch.join("arcform.yaml"),
        format!(
            "\
name: child_fetch
outputs: [build/raw.csv]
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: {dead_url}
      out: build/raw.csv
"
        ),
    )
    .unwrap();

    // 3. Parent calling both children.
    std::fs::create_dir_all(parent.join("testdata")).unwrap();
    std::fs::create_dir_all(parent.join("models")).unwrap();
    std::fs::write(parent.join("testdata/in.csv"), "code,label\n11,alpha\n").unwrap();
    std::fs::write(
        parent.join("testdata/fetched.csv"),
        "code,label\n11,ALPHA\n",
    )
    .unwrap();
    std::fs::write(
        parent.join("arcform.yaml"),
        "\
name: parent
inputs:
  seed:
    path: build/seed.csv
steps:
  - name: run_live
    op: run_protocol@1
    with:
      protocol: ../child_live
      allow_publish: true
      inputs:
        src: build/seed.csv
      outputs:
        build/out.csv: build/live_out.csv
  - name: run_fetch
    op: run_protocol@1
    with:
      protocol: ../child_fetch
      outputs:
        build/raw.csv: build/fetched.csv
  - name: check_join
    sql: models/join.sql
",
    )
    .unwrap();
    std::fs::write(
        parent.join("models/join.sql"),
        "\
CREATE OR REPLACE TABLE joined AS
SELECT a.code, a.label AS live_label, b.label AS fetched_label
FROM read_csv('build/live_out.csv', all_varchar = true) a
JOIN read_csv('build/fetched.csv', all_varchar = true) b USING (code);
",
    )
    .unwrap();
    std::fs::write(
        parent.join("tests.yaml"),
        "\
- name: live and fixtured subflows combine cleanly
  risk: subflow resolution or fixture isolation breaks
  fixtures:
    seed: testdata/in.csv
    run_fetch: testdata/fetched.csv
  checks:
    - SELECT * FROM joined WHERE live_label <> 'ALPHA' OR fetched_label <> 'ALPHA'
    - SELECT count(*) AS n FROM joined HAVING count(*) <> 1
",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["test", "--dir"])
        .arg(&parent)
        .env("ARCFORM_DB_DIR", root.path().join("arc-db"))
        .output()
        .expect("spawn arc test");
    let stdout = common::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        has_passed(&stdout, "live and fixtured subflows combine cleanly"),
        "{stdout}"
    );
    assert!(listener.accept().is_err(), "fetch child hit the network");
    assert!(
        !parent.join("build").exists(),
        "test left build/ in parent source"
    );
    assert!(
        !child_live.join("build").exists(),
        "test left build/ in child source"
    );
    assert!(
        !root.path().join("child_lake").exists(),
        "child publish step ran despite arc test forcing --no-publish"
    );
}

/// A `duckdb` in `dir` that appends each call's arguments to `dir/calls.log`, with a line
/// for every argument that is a file holding `ATTACH` (a step's SQL with a connection
/// prelude in front of it), then runs the real one. Returns the program and the log.
#[cfg(unix)]
fn logging_duckdb(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let real = std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("duckdb"))
                .find(|c| c.is_file())
        })
        .expect("these tests run a real DuckDB, and found no `duckdb` on PATH");
    let log = dir.join("calls.log");
    let program = dir.join("logging-duckdb");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\necho \"call: $*\" >> '{log}'\n\
             for a in \"$@\"; do\n  if [ -f \"$a\" ] && grep -q ATTACH \"$a\"; then echo \"ATTACH in $a\" >> '{log}'; fi\n\
             done\nexec '{real}' \"$@\"\n",
            log = log.display(),
            real = real.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    (program, log)
}

/// What the logging DuckDB was asked, or nothing when it never ran.
#[cfg(unix)]
fn calls(log: &Path) -> String {
    std::fs::read_to_string(log).unwrap_or_default()
}

/// The orders a remote step's table fixture holds: two orders, totalling 5.
const RECENT_ORDERS: &str = "id,amount\n1,10\n2,-5\n";

// A step whose query runs on the Protocol's engine database, with no fixture, fails its
// test before the copy's `arc run` starts: nothing connects to the database's address and
// no DuckDB attaches it.
#[cfg(unix)]
#[test]
fn an_unfixtured_remote_step_fails_its_test_and_reaches_nothing() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let p = Protocol::new("- name: no fixture\n  risk: the test reaches the database\n");
    p.write(
        "arcform.yaml",
        "name: orders\nengine: postgres\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n",
    );
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let (code, stdout, stderr) = p.arc_test_env(
        &[],
        &[
            ("ARC_DUCKDB_BIN", duckdb.to_str().unwrap()),
            ("PGHOST", "127.0.0.1"),
            ("PGPORT", &port),
        ],
    );
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        has_failed_block(
            &stdout,
            "no fixture",
            "  risk: the test reaches the database\n  step 'recent_orders' runs its query on the \
             engine: postgres database, which a test cannot reach; give the step a table \
             fixture under fixtures:"
        ),
        "{stdout}"
    );
    assert!(
        listener.accept().is_err(),
        "the test connected to the database"
    );
    assert!(!calls(&log).contains("ATTACH"), "{}", calls(&log));
    assert!(copies_in(p.root.path()).is_empty(), "a copy was made");
}

// A table fixture stands in for a step on a remote connection: the copy loads it into the
// step's table, takes the connection out, and the rest of the Protocol runs on it. A break
// on the fixture still has to be what makes the run fail.
#[cfg(unix)]
#[test]
fn a_table_fixture_stands_in_for_a_remote_step() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let tests = "- name: the summary counts the fixture\n  risk: the summary miscounts orders\n  \
                 fixtures:\n    recent_orders: testdata/recent.csv\n  checks:\n    \
                 - SELECT * FROM summary WHERE n <> 2 OR total <> 5\n\
                 - name: a lost amount column is refused\n  risk: amounts load as nothing\n  \
                 fixtures:\n    recent_orders: testdata/recent.csv\n  break:\n    \
                 recent_orders: ALTER TABLE fixture RENAME COLUMN amount TO amt\n  expect:\n    \
                 fails_with: amount\n";
    let p = Protocol::new(tests);
    p.write(
        "arcform.yaml",
        &format!(
            "name: orders\nconnections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    \
             port: {port}\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n    \
             connection: app_db\n  - name: summary\n    sql: summary.sql\n"
        ),
    );
    p.write(
        "recent.sql",
        "SELECT id, amount FROM public.orders WHERE placed > now() - interval '7 days'\n",
    );
    p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n, sum(amount) AS total FROM recent_orders;\n",
    );
    p.write("testdata/recent.csv", RECENT_ORDERS);
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let (code, stdout, stderr) =
        p.arc_test_env(&[], &[("ARC_DUCKDB_BIN", duckdb.to_str().unwrap())]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        has_passed(&stdout, "the summary counts the fixture"),
        "{stdout}"
    );
    assert!(
        has_passed(&stdout, "a lost amount column is refused"),
        "{stdout}"
    );
    assert!(
        listener.accept().is_err(),
        "the test connected to the database"
    );
    let calls = calls(&log);
    assert!(calls.contains("call: "), "the logging DuckDB never ran");
    assert!(!calls.contains("ATTACH"), "{calls}");
}

// Under a top-level `engine: postgres`, once its one step has a table fixture the copy
// runs on DuckDB alone, checks included.
#[cfg(unix)]
#[test]
fn a_table_fixture_stands_in_for_a_step_on_the_engine() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let tests = "- name: orders have ids\n  risk: an order loads with no id\n  fixtures:\n    \
                 recent_orders: testdata/recent.csv\n";
    let p = Protocol::new(tests);
    p.write(
        "arcform.yaml",
        "name: orders\nengine: postgres\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n  \
         - name: ids\n    check: ids.sql\n    risk: an order has no id\n",
    );
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    p.write("ids.sql", "SELECT * FROM recent_orders WHERE id IS NULL;\n");
    p.write("testdata/recent.csv", RECENT_ORDERS);
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let (code, stdout, stderr) = p.arc_test_env(
        &[],
        &[
            ("ARC_DUCKDB_BIN", duckdb.to_str().unwrap()),
            ("PGHOST", "127.0.0.1"),
            ("PGPORT", &port),
        ],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "orders have ids"), "{stdout}");
    assert!(
        listener.accept().is_err(),
        "the test connected to the database"
    );
    let calls = calls(&log);
    assert!(calls.contains("call: "), "the logging DuckDB never ran");
    assert!(!calls.contains("ATTACH"), "{calls}");
}

// Under `engine: postgres`, a fixtured step that named its own connection loses it in the
// copy; the copy runs on DuckDB, so the step does not fall onto the engine's database.
#[cfg(unix)]
#[test]
fn a_fixtured_step_naming_a_connection_does_not_fall_onto_the_engine() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let tests = "- name: orders have ids\n  risk: an order loads with no id\n  fixtures:\n    \
                 recent_orders: testdata/recent.csv\n";
    let p = Protocol::new(tests);
    p.write(
        "arcform.yaml",
        &format!(
            "name: orders\nengine: postgres\nconnections:\n  app_db:\n    type: postgres\n    \
             host: 127.0.0.1\n    port: {port}\nsteps:\n  - name: recent_orders\n    \
             sql: recent.sql\n    connection: app_db\n  - name: ids\n    check: ids.sql\n    \
             risk: an order has no id\n"
        ),
    );
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    p.write("ids.sql", "SELECT * FROM recent_orders WHERE id IS NULL;\n");
    p.write("testdata/recent.csv", RECENT_ORDERS);
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let port = port.to_string();
    let (code, stdout, stderr) = p.arc_test_env(
        &[],
        &[
            ("ARC_DUCKDB_BIN", duckdb.to_str().unwrap()),
            ("PGHOST", "127.0.0.1"),
            ("PGPORT", &port),
        ],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(has_passed(&stdout, "orders have ids"), "{stdout}");
    assert!(
        listener.accept().is_err(),
        "the test connected to the database"
    );
    let calls = calls(&log);
    assert!(calls.contains("call: "), "the logging DuckDB never ran");
    assert!(!calls.contains("ATTACH"), "{calls}");
}

/// Run `arc test` on a Protocol whose remote step `recent_orders` has the table fixture
/// `testdata/<fixture>`, which `make` (DuckDB SQL writing to the path given as `{out}`)
/// generates with the real DuckDB, and a summary step whose inline check holds only when
/// the fixture's two orders, totalling 5, were loaded. Asserts it passes and reaches
/// nothing.
#[cfg(unix)]
fn a_generated_table_fixture_passes(fixture: &str, make: &str) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let tests = format!(
        "- name: the summary counts the fixture\n  risk: the summary miscounts orders\n  \
         fixtures:\n    recent_orders: testdata/{fixture}\n  checks:\n    \
         - SELECT * FROM summary WHERE n <> 2 OR total <> 5\n"
    );
    let p = Protocol::new(&tests);
    p.write(
        "arcform.yaml",
        &format!(
            "name: orders\nconnections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    \
             port: {port}\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n    \
             connection: app_db\n  - name: summary\n    sql: summary.sql\n"
        ),
    );
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n, sum(CAST(amount AS INTEGER)) AS total FROM recent_orders;\n",
    );
    std::fs::create_dir_all(p.dir().join("testdata")).unwrap();
    let out = p.dir().join("testdata").join(fixture);
    let made = Command::new("duckdb")
        .arg("-no-init")
        .arg("-c")
        .arg(make.replace("{out}", &out.display().to_string()))
        .output()
        .expect("run duckdb");
    assert!(
        made.status.success() && out.is_file(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let (code, stdout, stderr) =
        p.arc_test_env(&[], &[("ARC_DUCKDB_BIN", duckdb.to_str().unwrap())]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        has_passed(&stdout, "the summary counts the fixture"),
        "{stdout}"
    );
    assert!(
        listener.accept().is_err(),
        "the test connected to the database"
    );
    assert!(!calls(&log).contains("ATTACH"), "{}", calls(&log));
}

/// The two orders the generated fixtures hold.
#[cfg(unix)]
const ORDERS_QUERY: &str = "SELECT * FROM (VALUES (1, 10), (2, -5)) AS t(id, amount)";

#[cfg(unix)]
#[test]
fn a_table_fixture_in_a_parquet_file_stands_in_for_a_remote_step() {
    a_generated_table_fixture_passes(
        "recent.parquet",
        &format!("COPY ({ORDERS_QUERY}) TO '{{out}}' (FORMAT parquet);"),
    );
}

#[cfg(unix)]
#[test]
fn a_table_fixture_in_a_json_file_stands_in_for_a_remote_step() {
    a_generated_table_fixture_passes(
        "recent.json",
        &format!("COPY ({ORDERS_QUERY}) TO '{{out}}' (FORMAT json, ARRAY true);"),
    );
}

#[cfg(unix)]
#[test]
#[ignore = "needs a DuckDB 2 CLI with the excel extension"]
fn a_table_fixture_in_an_xlsx_file_stands_in_for_a_remote_step() {
    a_generated_table_fixture_passes(
        "recent.xlsx",
        &format!(
            "INSTALL excel; LOAD excel; COPY ({ORDERS_QUERY}) TO '{{out}}' (FORMAT xlsx, HEADER true);"
        ),
    );
}

// A DuckDB step that makes its own schema and a table in it, from a remote connection:
// the copy's load makes the schema too, and a later step reads the table there.
#[cfg(unix)]
#[test]
fn a_table_fixture_loads_into_the_schema_its_step_made() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let tests = "- name: the summary counts the fixture\n  risk: the summary miscounts orders\n  \
                 fixtures:\n    copy: testdata/recent.csv\n  checks:\n    \
                 - SELECT * FROM summary WHERE n <> 2 OR total <> 5\n";
    let p = Protocol::new(tests);
    p.write(
        "arcform.yaml",
        &format!(
            "name: orders\nconnections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    \
             port: {port}\nsteps:\n  - name: copy\n    sql: copy.sql\n  - name: summary\n    \
             sql: summary.sql\n"
        ),
    );
    p.write(
        "copy.sql",
        "CREATE SCHEMA IF NOT EXISTS analytics;\nCREATE OR REPLACE TABLE analytics.recent AS SELECT * FROM app_db.public.orders;\n",
    );
    p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n, sum(amount) AS total FROM analytics.recent;\n",
    );
    p.write("testdata/recent.csv", RECENT_ORDERS);
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let (code, stdout, stderr) =
        p.arc_test_env(&[], &[("ARC_DUCKDB_BIN", duckdb.to_str().unwrap())]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        has_passed(&stdout, "the summary counts the fixture"),
        "{stdout}"
    );
    assert!(
        listener.accept().is_err(),
        "the test connected to the database"
    );
    assert!(!calls(&log).contains("ATTACH"), "{}", calls(&log));
}

#[cfg(unix)]
#[test]
fn arc_test_skips_arc_staged_inputs_and_refuses_planted_external_symlink() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let ext = root.path().join("external");
    let proto = root.path().join("proto");

    std::fs::create_dir_all(ext.join("parts")).unwrap();
    std::fs::write(ext.join("parts/p.csv"), "code\nEXT\n").unwrap();
    std::fs::write(ext.join("notes.csv"), "code,label\nEXT,External\n").unwrap();

    std::fs::create_dir_all(proto.join("models")).unwrap();
    std::fs::create_dir_all(proto.join("testdata")).unwrap();
    std::fs::write(
        proto.join("testdata/notes_fixture.csv"),
        "code,label\nFIX,Fixed\n",
    )
    .unwrap();
    std::fs::write(
        proto.join("models/out.sql"),
        "COPY (SELECT code, label FROM read_csv('data/notes.csv', all_varchar = true)) TO 'build/out.parquet' (FORMAT parquet);\n",
    )
    .unwrap();

    let make_manifest = |notes_required: bool| {
        format!(
            "\
name: staged_test
inputs:
  parts:
    path: data/parts/
    kind: directory
    required: false
  notes:
    path: data/notes.csv
    required: {notes_required}
steps:
  - name: out
    sql: models/out.sql
"
        )
    };
    std::fs::write(proto.join("arcform.yaml"), make_manifest(true)).unwrap();
    std::fs::write(
        proto.join("tests.yaml"),
        "\
- name: fixtured file input passes after standalone staged run
  risk: staged symlink or hardlink leaks into test copy
  fixtures:
    notes: testdata/notes_fixture.csv
  checks:
    - SELECT * FROM read_parquet('build/out.parquet') WHERE code <> 'FIX' OR label <> 'Fixed'
",
    )
    .unwrap();

    // 1. Run standalone with --input for both optional directory slot and file slot.
    let run_out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args([
            "run",
            "--dir",
            &proto.to_string_lossy(),
            "--input",
            &format!("parts={}", ext.join("parts").display()),
            "--input",
            &format!("notes={}", ext.join("notes.csv").display()),
        ])
        .env("NO_COLOR", "1")
        .env("ARCFORM_DB_DIR", &db_dir)
        .output()
        .expect("spawn arc run");
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        common::strip_ansi(&String::from_utf8_lossy(&run_out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&run_out.stderr)),
    );
    assert!(
        std::fs::symlink_metadata(proto.join("data/parts"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(proto.join("data/notes.csv").is_file());
    assert!(proto.join("build/.arcform/staged-inputs.json").is_file());

    // 2. `arc test` on the same Protocol directory passes cleanly.
    let test_out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["test", "--dir"])
        .arg(&proto)
        .env("NO_COLOR", "1")
        .env("ARCFORM_DB_DIR", &db_dir)
        .output()
        .expect("spawn arc test");
    let test_stdout = common::strip_ansi(&String::from_utf8_lossy(&test_out.stdout));
    let test_stderr = common::strip_ansi(&String::from_utf8_lossy(&test_out.stderr));
    assert_eq!(
        test_out.status.code(),
        Some(0),
        "stdout:\n{test_stdout}\nstderr:\n{test_stderr}"
    );
    assert!(
        has_passed(
            &test_stdout,
            "fixtured file input passes after standalone staged run"
        ),
        "{test_stdout}"
    );

    // 3. Also test a staged symlink file input (e.g. cross-device fallback): still skips cleanly and
    //    omitting a fixture for a required staged input reports the missing required input error.
    let symlink_notes = root.path().join("symlink_notes_proto");
    std::fs::create_dir_all(symlink_notes.join("models")).unwrap();
    std::fs::create_dir_all(symlink_notes.join("data")).unwrap();
    std::fs::create_dir_all(symlink_notes.join("build/.arcform")).unwrap();
    std::fs::write(symlink_notes.join("arcform.yaml"), make_manifest(true)).unwrap();
    std::fs::write(
        symlink_notes.join("models/out.sql"),
        "COPY (SELECT code, label FROM read_csv('data/notes.csv', all_varchar = true)) TO 'build/out.parquet' (FORMAT parquet);\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(ext.join("notes.csv"), symlink_notes.join("data/notes.csv"))
        .unwrap();
    std::fs::write(
        symlink_notes.join("build/.arcform/staged-inputs.json"),
        serde_json::json!({
            "notes": {
                "kind": "symlink",
                "target": ext.join("notes.csv").to_string_lossy()
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        symlink_notes.join("tests.yaml"),
        "\
- name: missing required staged input fails clearly
  risk: test relies on unfixtured staged input
",
    )
    .unwrap();
    let missing_out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["test", "--dir"])
        .arg(&symlink_notes)
        .env("NO_COLOR", "1")
        .env("ARCFORM_DB_DIR", &db_dir)
        .output()
        .expect("spawn arc test");
    let missing_stdout = common::strip_ansi(&String::from_utf8_lossy(&missing_out.stdout));
    assert_eq!(missing_out.status.code(), Some(1), "{missing_stdout}");
    assert!(
        missing_stdout.contains("missing required input 'notes'"),
        "expected missing required input diagnostic:\n{missing_stdout}"
    );

    // 4. A user-planted external symlink at data/parts (not recorded in staged-inputs.json) is still refused.
    let rogue_dir = root.path().join("rogue");
    std::fs::create_dir_all(&rogue_dir).unwrap();
    std::fs::write(rogue_dir.join("leak.txt"), "leak").unwrap();
    std::fs::remove_file(proto.join("data/parts")).unwrap();
    std::os::unix::fs::symlink(&rogue_dir, proto.join("data/parts")).unwrap();

    let planted_out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["test", "--dir"])
        .arg(&proto)
        .env("NO_COLOR", "1")
        .env("ARCFORM_DB_DIR", &db_dir)
        .output()
        .expect("spawn arc test");
    let planted_stdout = common::strip_ansi(&String::from_utf8_lossy(&planted_out.stdout));
    assert_eq!(
        planted_out.status.code(),
        Some(1),
        "expected planted external symlink to fail arc test:\n{planted_stdout}"
    );
    assert!(
        planted_stdout.contains("parts") && planted_stdout.contains("escape"),
        "expected symlink escape refusal:\n{planted_stdout}"
    );
}
