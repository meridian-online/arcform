//! DuckDB statement forms arc reads without losing the rest of the step: `INSTALL …
//! FROM <repository>` and `FORCE INSTALL`, an empty-string `COPY` option
//! (`QUOTE ''`, `ESCAPE ''`, `DELIMITER ''`), a `PRAGMA` call with several
//! positional and/or named arguments, and `SET VARIABLE <name> = <expr>`.
//!
//! A step opening with a statement arc could not read once printed `could not parse …
//! — treating as opaque step` on stderr, and the tables it produced or read never
//! reached the asset graph, so a downstream step could run against a table arc still
//! believed was fresh after an upstream rebuild changed it. This file pins both the
//! negative (no opaque warning) and the positive (the assets show up, wired, in the
//! run's own contract) outcome against a real `arc run`.

use std::path::PathBuf;
use std::process::Command;

/// One project's `arc run`: its directory (kept alive via `_workspace`),
/// captured stdout/stderr, whether the process exited zero, and its parsed
/// run contract.
struct Run {
    _workspace: tempfile::TempDir,
    project: PathBuf,
    stdout: String,
    stderr: String,
    succeeded: bool,
    contract: serde_json::Value,
}

impl Run {
    /// The asset named `name` in this run's contract, or a panic naming what
    /// was actually discovered — never a missing-key panic with no context.
    fn asset(&self, name: &str) -> &serde_json::Value {
        self.contract["assets"]
            .as_array()
            .expect("assets array")
            .iter()
            .find(|a| a["name"] == name)
            .unwrap_or_else(|| panic!("asset {name:?} not discovered:\n{}", self.contract))
    }

    /// The negative outcome each case below guards against: an unparsed
    /// leading statement degrades the whole file to one opaque step.
    fn assert_not_opaque(&self) {
        assert!(
            !self.stderr.contains("could not parse")
                && !self.stderr.contains("treating as opaque step")
                && !self.stderr.contains("could not read statement"),
            "must not degrade to an opaque step:\nstderr:\n{}",
            self.stderr
        );
    }

    fn assert_succeeded(&self) {
        assert!(
            self.succeeded,
            "arc run should have succeeded:\nstdout:\n{}\nstderr:\n{}",
            self.stdout, self.stderr
        );
    }
}

/// Writes a two-step project — `load_source` runs `load_source_sql`,
/// `transform` runs `transform_sql` — and returns its `arc run` result.
fn run_project(label: &str, load_source_sql: &str, transform_sql: &str) -> Run {
    let arc = env!("CARGO_BIN_EXE_arc");
    let workspace = tempfile::tempdir().unwrap();
    let project = workspace.path().join(label);
    std::fs::create_dir_all(project.join("models")).unwrap();
    std::fs::write(
        project.join("arcform.yaml"),
        "name: statement_forms\n\
         engine: duckdb\n\
         db: statement_forms.duckdb\n\
         steps:\n\
         \x20\x20- name: load_source\n\
         \x20\x20\x20\x20sql: models/load_source.sql\n\
         \x20\x20- name: transform\n\
         \x20\x20\x20\x20sql: models/transform.sql\n",
    )
    .unwrap();
    std::fs::write(project.join("models/load_source.sql"), load_source_sql).unwrap();
    std::fs::write(project.join("models/transform.sql"), transform_sql).unwrap();

    let output = Command::new(arc)
        .current_dir(&project)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .arg("run")
        .output()
        .unwrap_or_else(|e| panic!("[{label}] spawn arc run: {e}"));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let contract = read_contract(&project);

    Run {
        project,
        _workspace: workspace,
        stdout,
        stderr,
        succeeded: output.status.success(),
        contract,
    }
}

/// The shape most cases below need: `load_source` creates table `a`,
/// `transform` runs `transform_sql`.
fn run_transform(label: &str, transform_sql: &str) -> Run {
    run_project(
        label,
        "CREATE TABLE a AS SELECT * FROM (VALUES (1), (2), (3)) AS t(x);\n",
        transform_sql,
    )
}

/// Read the single run contract under `<project>/build/.arcform/runs/*.json`.
fn read_contract(project: &std::path::Path) -> serde_json::Value {
    let runs = project.join("build/.arcform/runs");
    let mut json_files: Vec<PathBuf> = std::fs::read_dir(&runs)
        .unwrap_or_else(|e| panic!("runs dir {}: {e}", runs.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .collect();
    assert_eq!(
        json_files.len(),
        1,
        "expected exactly one contract, got {json_files:?}"
    );
    let bytes = std::fs::read(json_files.remove(0)).unwrap();
    serde_json::from_slice(&bytes).expect("contract is valid JSON")
}

/// `first_stmt` followed by `CREATE TABLE b AS SELECT * FROM a;`, asserting
/// `first_stmt` parsed (no opaque warning) and `b`/`a` are wired in the run's
/// own contract — regardless of whether `first_stmt` itself succeeds at
/// runtime, because arc discovers lineage from the parsed SQL, never from what
/// the engine does with it.
fn assert_wired(label: &str, first_stmt: &str) -> Run {
    let run = run_transform(
        label,
        &format!("{first_stmt}\nCREATE TABLE b AS SELECT * FROM a;\n"),
    );
    run.assert_not_opaque();
    let a = run.asset("a");
    let b = run.asset("b");
    assert_eq!(a["produced_by"], "load_source", "[{label}]");
    assert_eq!(b["produced_by"], "transform", "[{label}]");
    let consumed_by: Vec<String> = a["consumed_by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(
        consumed_by.contains(&"transform".to_string()),
        "[{label}] transform should consume 'a', got {consumed_by:?}"
    );
    run
}

// ---- `INSTALL … FROM <repository>` and `FORCE INSTALL` ----

#[test]
fn install_from_community() {
    assert_wired("install_from_community", "INSTALL zipfs FROM community;");
}

#[test]
fn install_from_core() {
    assert_wired("install_from_core", "INSTALL httpfs FROM core;");
}

#[test]
fn force_install_from_community() {
    assert_wired(
        "force_install_from_community",
        "FORCE INSTALL zipfs FROM community;",
    );
}

#[test]
fn force_install_bare() {
    assert_wired("force_install_bare", "FORCE INSTALL spatial;");
}

// ---- an empty-string COPY option disables it instead of refusing to parse ----

#[test]
fn copy_with_empty_quote_writes_the_file() {
    let run = assert_wired(
        "copy_with_empty_quote",
        "COPY a TO 'out.csv' (HEADER false, QUOTE '');",
    );
    run.assert_succeeded();
    assert!(
        run.project.join("out.csv").is_file(),
        "COPY should have written out.csv"
    );
}

#[test]
fn copy_with_empty_escape_writes_the_file() {
    let run = assert_wired(
        "copy_with_empty_escape",
        "COPY a TO 'out.csv' (HEADER false, ESCAPE '');",
    );
    run.assert_succeeded();
    assert!(
        run.project.join("out.csv").is_file(),
        "COPY should have written out.csv"
    );
}

#[test]
fn copy_with_empty_delimiter_writes_the_file() {
    let run = assert_wired(
        "copy_with_empty_delimiter",
        "COPY a TO 'out.csv' (HEADER false, DELIMITER '');",
    );
    run.assert_succeeded();
    assert!(
        run.project.join("out.csv").is_file(),
        "COPY should have written out.csv"
    );
}

// ---- PRAGMA as a function call — several positional args, and a named one ----

fn assert_pragma_fts_wired(label: &str, trailing_args: &str) {
    let load_source = "CREATE TABLE a AS SELECT * FROM (VALUES (1), (2), (3)) AS t(x);\n\
                        CREATE TABLE docs (order_id INTEGER, body VARCHAR);\n\
                        INSERT INTO docs VALUES (1, 'hello world'), (2, 'goodbye world');\n";
    let transform = format!(
        "PRAGMA create_fts_index('docs', 'order_id', 'body'{trailing_args});\n\
         CREATE TABLE b AS SELECT * FROM a;\n"
    );
    let run = run_project(label, load_source, &transform);
    run.assert_not_opaque();
    run.assert_succeeded();
    assert_eq!(run.asset("b")["produced_by"], "transform", "[{label}]");
}

#[test]
fn pragma_with_three_positional_args() {
    assert_pragma_fts_wired("pragma_with_three_positional_args", "");
}

#[test]
fn pragma_with_a_named_arg() {
    assert_pragma_fts_wired("pragma_with_a_named_arg", ", overwrite = 1");
}

// ---- `SET VARIABLE <name> = <expr>` ----

#[test]
fn set_variable_with_a_typed_value() {
    assert_wired(
        "set_variable_with_a_typed_value",
        "SET VARIABLE cutoff = DATE '2026-01-01';",
    );
}

// ---- the forms that were always read keep being read. ----

#[test]
fn bare_install_unaffected() {
    assert_wired("bare_install_unaffected", "INSTALL spatial;");
}

#[test]
fn copy_with_a_one_character_quote_unaffected() {
    let run = assert_wired(
        "copy_with_a_one_character_quote_unaffected",
        "COPY a TO 'out.csv' (HEADER false, QUOTE '\"');",
    );
    run.assert_succeeded();
    assert!(run.project.join("out.csv").is_file());
}

#[test]
fn pragma_single_value_call_unaffected() {
    let run = assert_wired(
        "pragma_single_value_call_unaffected",
        "PRAGMA table_info('a');",
    );
    run.assert_succeeded();
}

#[test]
fn pragma_eq_form_unaffected() {
    let run = assert_wired("pragma_eq_form_unaffected", "PRAGMA threads = 4;");
    run.assert_succeeded();
}
