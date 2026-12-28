//! `arc step describe <step>` answers, for a step an operator makes, the operator's
//! description beside what the step itself gives it: the path or columns each role
//! names, and for each value the operator takes, the value the step sets, the value
//! in force when the step runs, and any bound worked out on the data the step reads.
//!
//! The bound is the one `arc run` enforces, worked out in the same place, so a value
//! the description shows past its bound is refused by the run in the same words.
//!
//! NONE OF THIS NEEDS A REAL `uv`. Where a test runs the Protocol, a stand-in `uv` that
//! exits 0 is first on PATH, so the `umap_project` step "succeeds" without drawing a
//! map; what is described is the step's input, which the SQL step writes for real.

#[allow(dead_code)]
use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

/// The Protocol under test: `write_input` writes a Parquet of `rows` rows to
/// `build/in.parquet`, and `project` is `umap_project` reading it, with `with` (the
/// lines of its `with:` block, each indented six spaces) as its `with:`.
fn protocol(dir: &Path, rows: u64, with: &str) {
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    write_input_sql(dir, rows);
    let manifest = format!(
        r#"name: step_describe
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: write_input
    sql: models/write_input.sql

  - name: project
    op: umap_project@1
    with:
{with}"#
    );
    std::fs::write(dir.join("arcform.yaml"), manifest).unwrap();
}

fn write_input_sql(dir: &Path, rows: u64) {
    std::fs::write(
        dir.join("models/write_input.sql"),
        format!(
            "COPY (SELECT range AS id, range * 1.0 AS x, range * 2.0 AS y FROM range({rows})) \
             TO 'build/in.parquet' (FORMAT parquet);\n"
        ),
    )
    .unwrap();
}

/// The `with:` block most tests describe: the input, its two columns, the output, and
/// `metric: cosine` as the one value set.
const WITH: &str = "      input: build/in.parquet
      columns: [x, y]
      out: maps/out.parquet
      metric: cosine
";

/// The `duckdb` executable on this machine's PATH, which the SQL step shells out to.
fn duckdb_on_path() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("duckdb"))
        .find(|p| p.is_file())
        .expect("the duckdb CLI must be on PATH: arc runs a SQL step through it")
}

/// A directory holding a link to `duckdb` and a `uv` that exits 0, for a run that
/// reaches the `umap_project` step without drawing a map. Made on first use.
fn bin_dir(project: &Path) -> PathBuf {
    let bin = project.join(".bin");
    if bin.is_dir() {
        return bin;
    }
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(duckdb_on_path(), bin.join("duckdb")).unwrap();
    let uv = bin.join("uv");
    std::fs::write(&uv, "#!/bin/sh\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// One `arc` command in `project` with the stand-in bin directory first on PATH,
/// returning (exit code, stdout, stderr).
fn arc(project: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(project)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .env("PATH", {
            // The system's own tools for a precondition's shell, after the stand-ins;
            // no `uv` is installed there.
            let mut path = bin_dir(project).into_os_string();
            path.push(":/usr/bin:/bin");
            path
        })
        .args(args)
        .output()
        .expect("spawn arc");
    (
        out.status.code(),
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

/// Run the Protocol, and fail the test when the run fails.
fn run(project: &Path) {
    let (code, stdout, stderr) = arc(project, &["run"]);
    assert_eq!(code, Some(0), "arc run failed:\n{stdout}\n{stderr}");
}

/// `arc step describe <step>`, parsed, failing the test when it does not exit 0.
fn describe(project: &Path, step: &str) -> serde_json::Value {
    let (code, stdout, stderr) = arc(project, &["step", "describe", step]);
    assert_eq!(
        code,
        Some(0),
        "arc step describe failed:\n{stdout}\n{stderr}"
    );
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("the answer is not JSON ({e}):\n{stdout}"))
}

#[test]
fn an_unset_neighbors_takes_15_under_a_bound_of_47() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);
    run(project);

    let answer = describe(project, "project");
    assert_eq!(answer["step"], "project");
    assert_eq!(answer["operator"], "umap_project");
    assert_eq!(answer["description"]["long_name"], "umap_project");
    let neighbors = &answer["values"]["neighbors"];
    assert_eq!(neighbors["set"], serde_json::Value::Null, "{answer:#}");
    assert_eq!(neighbors["in_force"], 15, "{answer:#}");
    assert_eq!(neighbors["bound"]["at_most"], 47, "{answer:#}");
    assert_eq!(neighbors["bound"]["rows"], 48, "{answer:#}");
    assert_eq!(neighbors["bound"]["role"], "input");
    assert_eq!(neighbors["bound"]["path"], "build/in.parquet");
    assert_eq!(neighbors["bound"]["writer"], "write_input", "{answer:#}");
    assert_eq!(neighbors["bound"]["writer_stale"], false, "{answer:#}");
    assert_eq!(neighbors["bound"]["reason"], serde_json::Value::Null);
    assert_eq!(neighbors["past_bound"], serde_json::Value::Null);

    let metric = &answer["values"]["metric"];
    assert_eq!(metric["set"], "cosine");
    assert_eq!(metric["in_force"], "cosine");
    assert_eq!(metric["bound"], serde_json::Value::Null);

    let min_dist = &answer["values"]["min_dist"];
    assert_eq!(min_dist["set"], serde_json::Value::Null);
    assert_eq!(min_dist["in_force"], 0.1);
}

#[test]
fn on_ten_rows_an_unset_neighbors_is_in_force_at_9() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 10, WITH);
    run(project);

    let neighbors = &describe(project, "project")["values"]["neighbors"];
    assert_eq!(neighbors["in_force"], 9, "{neighbors:#}");
    assert_eq!(neighbors["bound"]["at_most"], 9);
    assert_eq!(neighbors["set"], serde_json::Value::Null);
}

/// The run refuses `neighbors: 48` on 48 rows; the description answers, exit 0, with
/// the sentence the run refuses with.
#[test]
fn a_neighbors_past_the_bound_is_answered_with_the_runs_sentence() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, &format!("{WITH}      neighbors: 48\n"));

    let (code, _, stderr) = arc(project, &["run"]);
    assert_eq!(code, Some(1), "the run refuses the value: {stderr}");

    let neighbors = &describe(project, "project")["values"]["neighbors"];
    assert_eq!(neighbors["set"], 48);
    assert_eq!(neighbors["in_force"], 48);
    let sentence = neighbors["past_bound"]
        .as_str()
        .unwrap_or_else(|| panic!("a value past its bound says so: {neighbors:#}"));
    assert!(
        stderr
            .lines()
            .any(|l| (l.starts_with("error: ") || l.starts_with("  cause: "))
                && l.ends_with(sentence)),
        "the description's sentence is the run's refusal.\nsentence: {sentence}\nstderr: {stderr}"
    );
}

#[test]
fn before_the_input_is_written_the_bound_names_its_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);

    let answer = describe(project, "project");
    let bound = &answer["values"]["neighbors"]["bound"];
    assert_eq!(bound["at_most"], serde_json::Value::Null, "{bound:#}");
    assert_eq!(bound["rows"], serde_json::Value::Null);
    assert_eq!(bound["writer"], "write_input");
    assert_eq!(bound["writer_stale"], true);
    let reason = bound["reason"]
        .as_str()
        .expect("an uncounted bound says why");
    assert!(reason.contains("does not exist yet"), "{reason}");
    // With no bound to apply, the default is in force as the schema states it.
    assert_eq!(answer["values"]["neighbors"]["in_force"], 15);
    // Describing writes no state database.
    assert!(!project.join("build/fixture.duckdb").exists());
}

#[test]
fn a_stale_writer_is_said() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);
    run(project);
    write_input_sql(project, 20);

    let bound = &describe(project, "project")["values"]["neighbors"]["bound"];
    // The count is of the file on disk, which the edited step has not rewritten yet.
    assert_eq!(bound["at_most"], 47, "{bound:#}");
    assert_eq!(bound["writer"], "write_input");
    assert_eq!(bound["writer_stale"], true, "{bound:#}");
}

/// Describing a step evaluates no precondition, since one can run a command, ask the
/// network or discard a fetch's sidecar. A writer that only its precondition could
/// decide is said to be undecided: `writer_stale` is `null`.
#[test]
fn a_writers_precondition_is_not_evaluated() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);
    let manifest = std::fs::read_to_string(project.join("arcform.yaml")).unwrap();
    std::fs::write(
        project.join("arcform.yaml"),
        manifest.replace(
            "    sql: models/write_input.sql\n",
            "    sql: models/write_input.sql\n    preconditions:\n      - command: \"touch evaluated\"\n",
        ),
    )
    .unwrap();
    run(project);
    std::fs::remove_file(project.join("evaluated")).expect("the run evaluated it");

    let bound = &describe(project, "project")["values"]["neighbors"]["bound"];
    assert!(
        !project.join("evaluated").exists(),
        "describing a step ran a precondition"
    );
    assert_eq!(bound["writer"], "write_input");
    assert_eq!(bound["writer_stale"], serde_json::Value::Null, "{bound:#}");
    assert_eq!(bound["at_most"], 47);
}

/// A run in progress holds the Protocol's database, where the run state is. The values
/// and the bound do not need the state, so the step is still described, and only
/// whether the writer would run is left unsaid.
#[test]
fn a_locked_state_database_leaves_the_writer_undecided() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);
    run(project);

    // A writing connection holds DuckDB's lock on the file, as a run's SQL step does.
    let _held = duckdb::Connection::open(project.join("build/fixture.duckdb")).unwrap();
    let neighbors = &describe(project, "project")["values"]["neighbors"];
    assert_eq!(neighbors["in_force"], 15, "{neighbors:#}");
    assert_eq!(neighbors["bound"]["at_most"], 47);
    assert_eq!(neighbors["bound"]["writer"], "write_input");
    assert_eq!(neighbors["bound"]["writer_stale"], serde_json::Value::Null);
}

#[test]
fn roles_carry_what_the_step_names() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);

    let roles = &describe(project, "project")["roles"];
    assert_eq!(roles["input"], "build/in.parquet");
    assert_eq!(roles["columns"], serde_json::json!(["x", "y"]));
    assert_eq!(roles["out"], "maps/out.parquet");
    assert_eq!(roles["fit"], serde_json::Value::Null, "{roles:#}");
}

#[test]
fn values_are_exactly_the_described_parameters() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);

    let answer = describe(project, "project");
    let keys = |v: &serde_json::Value| -> Vec<String> {
        v.as_object()
            .unwrap_or_else(|| panic!("an object: {v}"))
            .keys()
            .cloned()
            .collect()
    };
    let described = keys(&answer["description"]["parameters"]["properties"]);
    assert!(!described.is_empty());
    assert_eq!(keys(&answer["values"]), described);
    // A role is not a value.
    assert!(!described.contains(&"input".to_string()));
}

#[test]
fn a_sql_step_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);

    let (code, stdout, stderr) = arc(project, &["step", "describe", "write_input"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.is_empty(), "nothing on stdout: {stdout}");
    assert!(stderr.starts_with("error: "), "{stderr}");
    assert!(stderr.contains("write_input"), "{stderr}");
}

#[test]
fn an_unknown_step_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);

    let (code, stdout, stderr) = arc(project, &["step", "describe", "nowhere"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stderr.starts_with("error: "), "{stderr}");
    assert!(stderr.contains("nowhere"), "{stderr}");
}

#[test]
fn a_remote_input_has_no_bound() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(
        project,
        48,
        "      input: https://example.org/a.parquet
      columns: [x, y]
      out: maps/out.parquet
",
    );

    let bound = &describe(project, "project")["values"]["neighbors"]["bound"];
    assert_eq!(bound["at_most"], serde_json::Value::Null, "{bound:#}");
    assert_eq!(bound["writer"], serde_json::Value::Null);
    let reason = bound["reason"]
        .as_str()
        .expect("an uncounted bound says why");
    assert!(reason.contains("not a local file"), "{reason}");
}

/// A value of the wrong type is the manifest's fault, and `step describe` refuses
/// with the loader's sentence rather than guessing what was meant.
#[test]
fn a_value_out_of_type_is_refused_as_the_run_refuses_it() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, &format!("{WITH}      neighbors: \"15\"\n"));

    let (run_code, _, run_stderr) = arc(project, &["run"]);
    let (code, stdout, stderr) = arc(project, &["step", "describe", "project"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_ne!(run_code, Some(0), "the run refuses it too: {run_stderr}");
    assert!(stderr.starts_with("error: "), "{stderr}");
    assert!(stderr.contains("invalid type: string \"15\""), "{stderr}");
    assert!(
        run_stderr.contains(stderr.trim()),
        "the refusal is the loader's, as the run gives it.\ndescribe: {stderr}\nrun: {run_stderr}"
    );
}

/// `--dir` names the Protocol, as it does for the other verbs that read one.
#[test]
fn dir_names_the_protocol() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("p");
    std::fs::create_dir_all(&project).unwrap();
    protocol(&project, 48, WITH);
    let elsewhere = tempfile::tempdir().unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(elsewhere.path())
        .args(["step", "describe", "project", "--dir"])
        .arg(&project)
        .output()
        .expect("spawn arc");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["roles"]["input"], "build/in.parquet");
}

/// A list writes its files under one name with `*` where each item's value goes. A step
/// after the list that reads one of them is told the list's step writes it; a step before
/// the list reads a file that was there already, which no step writes.
#[test]
fn a_file_a_list_writes_names_the_lists_step_as_its_writer() {
    let project_step = |name: &str, out: &str| {
        format!(
            "  - name: {name}\n    op: umap_project@1\n    with:\n      input: build/parts/acme.parquet\n      columns: [x, y]\n      out: maps/{out}.parquet\n"
        )
    };
    let list = "  - name: parts\n    for_each: { values: [acme, apex], key: part }\n    steps:\n      - name: write_part\n        sql: models/write_part.sql\n";
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    std::fs::create_dir_all(project.join("models")).unwrap();
    std::fs::create_dir_all(project.join("build")).unwrap();
    std::fs::write(
        project.join("models/write_part.sql"),
        "COPY (SELECT range AS id, range * 1.0 AS x, range * 2.0 AS y FROM range(48)) \
         TO 'build/parts/{{part}}.parquet' (FORMAT parquet);\n",
    )
    .unwrap();
    std::fs::write(
        project.join("arcform.yaml"),
        format!(
            "name: step_describe\nengine: duckdb\ndb: build/fixture.duckdb\n\nsteps:\n{}{list}{}",
            project_step("before", "before"),
            project_step("after", "after")
        ),
    )
    .unwrap();

    let writer =
        |step: &str| describe(project, step)["values"]["neighbors"]["bound"]["writer"].clone();
    assert_eq!(writer("after"), "write_part");
    assert_eq!(writer("before"), serde_json::Value::Null);

    // The file a list is read from is not one it writes, though it sits beside them.
    let read_from = list.replace(
        "{ values: [acme, apex], key: part }",
        "{ file: build/parts/list.parquet, key: part }",
    );
    std::fs::write(
        project.join("arcform.yaml"),
        format!(
            "name: step_describe\nengine: duckdb\ndb: build/fixture.duckdb\n\nsteps:\n{read_from}{}",
            project_step("after", "after").replace("acme.parquet", "list.parquet")
        ),
    )
    .unwrap();
    assert_eq!(writer("after"), serde_json::Value::Null);
}
