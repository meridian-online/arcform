//! End-to-end sink execution tests through the real `arc` binary:
//! - Missing parent directories are created automatically before SQL `COPY ... TO`
//!   for local file and directory outputs (never creating the leaf directory).
//! - Single-file and partitioned directory outputs are hashed for staleness and
//!   re-run cleanly when modified or removed.
//! - Paths containing spaces and escaped single quotes work end to end.
//! - `COPY ... TO` targeting a declared `inputs:` path (including through `..`) is
//!   refused before any step runs and without creating parent directories.
//! - `LOAD <ext>; COPY ... TO` classifies file, directory, and remote URL outputs.
//! - Pre-publish error checks allow local file/directory SQL sinks and block remote
//!   URL SQL sinks.
//!
//! Needs a DuckDB 2.x CLI on PATH, the same requirement as any `arc run`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common;
use common::{arc_run, arc_run_raw, step_outcome, strip_ansi};

const SEED_ORDERS: &str = "CREATE OR REPLACE TABLE orders AS\n\
    SELECT * FROM (VALUES (1, 'north', 100), (2, 'south', 250), (3, 'north', 175)) \
    AS t(id, region, amount);\n";

fn write_project(manifest: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest).unwrap();
    for (rel, contents) in files {
        let full = dir.path().join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, contents).unwrap();
    }
    dir
}

fn protocol_read_json(project: &Path) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(project)
        .args(["protocol", "read", "--json"])
        .output()
        .expect("spawn arc protocol read --json");
    assert!(
        out.status.success(),
        "arc protocol read --json failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("protocol read --json outputs valid JSON")
}

fn collect_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn sql_copy_to_creates_missing_parent_dirs_hashes_output_and_detects_drift() {
    let manifest = "\
name: sink_nested_file
engine: duckdb
db: sink_nested_file.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_nested
    sql: models/02_export_nested.sql
  - name: export_quoted
    sql: models/03_export_quoted.sql
";
    let dir = write_project(
        manifest,
        &[
            ("models/01_seed.sql", SEED_ORDERS),
            (
                "models/02_export_nested.sql",
                "COPY orders TO 'exports/nested/orders.csv' (HEADER);\n",
            ),
            (
                "models/03_export_quoted.sql",
                "COPY orders TO 'exports/Q1 ''26 sales.csv' (HEADER);\n",
            ),
        ],
    );
    assert!(
        !dir.path().join("exports").exists(),
        "exports/ must not exist before the first run"
    );

    // First run creates missing parent folders and writes both files.
    let first = arc_run(dir.path());
    assert_eq!(step_outcome(&first, "seed"), "ran");
    assert_eq!(step_outcome(&first, "export_nested"), "ran");
    assert_eq!(step_outcome(&first, "export_quoted"), "ran");

    let nested = dir.path().join("exports/nested/orders.csv");
    let quoted = dir.path().join("exports/Q1 '26 sales.csv");
    assert!(nested.is_file(), "nested CSV should be written");
    assert!(quoted.is_file(), "single-quoted path CSV should be written");
    let canonical_csv = std::fs::read_to_string(&nested).unwrap();
    assert!(
        canonical_csv.contains("id,region,amount"),
        "{canonical_csv}"
    );
    assert!(canonical_csv.contains("north"), "{canonical_csv}");
    assert_eq!(std::fs::read_to_string(&quoted).unwrap(), canonical_csv);

    // Second run with nothing changed skips every step as hash_clean.
    let second = arc_run(dir.path());
    assert_eq!(step_outcome(&second, "seed"), "skip: hash_clean");
    assert_eq!(step_outcome(&second, "export_nested"), "skip: hash_clean");
    assert_eq!(step_outcome(&second, "export_quoted"), "skip: hash_clean");

    // External modification to the nested CSV forces export_nested to re-run and
    // restores the canonical output while leaving export_quoted skipped.
    std::fs::write(&nested, "tampered\n").unwrap();
    let third = arc_run(dir.path());
    assert_eq!(step_outcome(&third, "seed"), "skip: hash_clean");
    assert_eq!(step_outcome(&third, "export_nested"), "ran");
    assert_eq!(step_outcome(&third, "export_quoted"), "skip: hash_clean");
    assert_eq!(std::fs::read_to_string(&nested).unwrap(), canonical_csv);

    // Deleting the whole exports/ tree forces both sinks to re-run and recreate parents.
    std::fs::remove_dir_all(dir.path().join("exports")).unwrap();
    let fourth = arc_run(dir.path());
    assert_eq!(step_outcome(&fourth, "seed"), "skip: hash_clean");
    assert_eq!(step_outcome(&fourth, "export_nested"), "ran");
    assert_eq!(step_outcome(&fourth, "export_quoted"), "ran");
    assert_eq!(std::fs::read_to_string(&nested).unwrap(), canonical_csv);
    assert_eq!(std::fs::read_to_string(&quoted).unwrap(), canonical_csv);
}

#[test]
fn sql_copy_partitioned_creates_only_parent_dir_and_hashes_directory() {
    // Note: OVERWRITE_OR_IGNORE is intentionally omitted on the initial run check so we
    // prove arc creates only `exports/` (never pre-creating `exports/by_region/`, which
    // DuckDB refuses when non-empty or already present without OVERWRITE_OR_IGNORE).
    // For the drift-recovery re-run we include OVERWRITE_OR_IGNORE after verifying the
    // initial directory creation succeeds cleanly without it.
    let manifest = "\
name: sink_partitioned
engine: duckdb
db: sink_partitioned.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_parts
    sql: models/02_export_parts.sql
";
    let dir = write_project(
        manifest,
        &[
            ("models/01_seed.sql", SEED_ORDERS),
            (
                "models/02_export_parts.sql",
                "COPY orders TO 'exports/by_region' (FORMAT parquet, PARTITION_BY (region));\n",
            ),
        ],
    );
    assert!(!dir.path().join("exports").exists());

    // First run succeeds without pre-creating exports/ or exports/by_region/.
    let first = arc_run(dir.path());
    assert_eq!(step_outcome(&first, "export_parts"), "ran");
    let parts_dir = dir.path().join("exports/by_region");
    assert!(
        parts_dir.is_dir(),
        "DuckDB should create exports/by_region/"
    );
    let initial_files = collect_files(&parts_dir);
    assert!(
        initial_files.len() >= 2,
        "expected at least 2 region partition files, got {initial_files:?}"
    );

    // Second run skips as hash_clean.
    let second = arc_run(dir.path());
    assert_eq!(step_outcome(&second, "export_parts"), "skip: hash_clean");

    // Switch to OVERWRITE_OR_IGNORE so DuckDB can repopulate a partially damaged
    // partition directory on re-run, settle it, then remove one partition file to prove
    // directory content drift triggers re-run.
    std::fs::write(
        dir.path().join("models/02_export_parts.sql"),
        "COPY orders TO 'exports/by_region' (FORMAT parquet, PARTITION_BY (region), OVERWRITE_OR_IGNORE);\n",
    )
    .unwrap();
    let settled_run = arc_run(dir.path());
    assert_eq!(step_outcome(&settled_run, "export_parts"), "ran");
    let skip_check = arc_run(dir.path());
    assert_eq!(
        step_outcome(&skip_check, "export_parts"),
        "skip: hash_clean"
    );

    let files_before = collect_files(&parts_dir);
    assert!(files_before.len() >= 2, "{files_before:?}");
    std::fs::remove_file(&files_before[0]).unwrap();

    let after_delete = arc_run(dir.path());
    assert_eq!(
        step_outcome(&after_delete, "export_parts"),
        "ran",
        "removing a partition file must force export_parts to re-run:\n{}",
        strip_ansi(&after_delete)
    );
    assert_eq!(collect_files(&parts_dir).len(), files_before.len());
}

#[test]
fn sql_copy_into_declared_input_is_refused() {
    let cases = [
        (
            "direct path",
            "COPY orders TO 'data/orders.csv' (HEADER);\n",
        ),
        (
            "parent traversal",
            "COPY orders TO 'exports/../data/orders.csv' (HEADER);\n",
        ),
    ];

    for (label, export_sql) in cases {
        let manifest = "\
name: sink_input_guard
engine: duckdb
db: sink_input_guard.duckdb
inputs:
  raw_orders:
    path: data/orders.csv
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_bad
    sql: models/02_export_bad.sql
";
        let sentinel = "id,region,amount\n99,original,999\n";
        let dir = write_project(
            manifest,
            &[
                ("data/orders.csv", sentinel),
                ("models/01_seed.sql", SEED_ORDERS),
                ("models/02_export_bad.sql", export_sql),
            ],
        );

        let (code, stdout, stderr) = arc_run_raw(dir.path());
        assert_ne!(
            code,
            Some(0),
            "[{label}] writing into a declared input must fail:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("inputs.raw_orders") && stderr.contains("export_bad"),
            "[{label}] refusal must name the step and input slot:\n{stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("data/orders.csv")).unwrap(),
            sentinel,
            "[{label}] declared input file must remain untouched"
        );
        assert!(
            !dir.path().join("exports").exists(),
            "[{label}] refused run must not create any output parent directories"
        );
    }
}

#[test]
fn load_prefixed_copy_to_classifies_file_directory_and_url() {
    let manifest = "\
name: sink_load_lineage
engine: duckdb
db: sink_load_lineage.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_file
    sql: models/02_export_file.sql
  - name: export_dir
    sql: models/03_export_dir.sql
  - name: export_url
    sql: models/04_export_url.sql
  - name: export_query_url
    sql: models/05_export_query_url.sql
";
    let dir = write_project(
        manifest,
        &[
            ("models/01_seed.sql", SEED_ORDERS),
            (
                "models/02_export_file.sql",
                "LOAD parquet;\nCOPY orders TO 'exports/a.parquet' (FORMAT parquet);\n",
            ),
            (
                "models/03_export_dir.sql",
                "LOAD parquet;\nCOPY orders TO 'exports/parts' (FORMAT parquet, PARTITION_BY (region));\n",
            ),
            (
                "models/04_export_url.sql",
                "LOAD httpfs;\nCOPY orders TO 's3://b/a.parquet' (FORMAT parquet);\n",
            ),
            (
                "models/05_export_query_url.sql",
                "LOAD httpfs;\nCOPY (SELECT * FROM orders WHERE amount > 100) TO 's3://b/filtered.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    let reading = protocol_read_json(dir.path());
    let assets = reading["assets"].as_array().expect("assets array");
    let find_asset = |name: &str| {
        assets
            .iter()
            .find(|a| a["name"] == name)
            .unwrap_or_else(|| panic!("missing asset {name:?} in {assets:?}"))
    };

    let file = find_asset("exports/a.parquet");
    assert_eq!(file["kind"], "file");
    assert_eq!(file["created_by"], serde_json::json!(["export_file"]));

    let directory = find_asset("exports/parts");
    assert_eq!(directory["kind"], "directory");
    assert_eq!(directory["created_by"], serde_json::json!(["export_dir"]));

    let url = find_asset("s3://b/a.parquet");
    assert_eq!(url["kind"], "remote");
    assert_eq!(url["created_by"], serde_json::json!(["export_url"]));

    let query_url = find_asset("s3://b/filtered.parquet");
    assert_eq!(query_url["kind"], "remote");
    assert_eq!(
        query_url["created_by"],
        serde_json::json!(["export_query_url"])
    );

    // Also prove a LOAD-prefixed local parquet sink executes end to end with automatic
    // parent-directory creation.
    let runnable = write_project(
        "\
name: sink_load_run
engine: duckdb
db: sink_load_run.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_file
    sql: models/02_export_file.sql
",
        &[
            ("models/01_seed.sql", SEED_ORDERS),
            (
                "models/02_export_file.sql",
                "LOAD parquet;\nCOPY orders TO 'exports/loaded/a.parquet' (FORMAT parquet);\n",
            ),
        ],
    );
    let stdout = arc_run(runnable.path());
    assert_eq!(step_outcome(&stdout, "export_file"), "ran");
    assert!(runnable.path().join("exports/loaded/a.parquet").is_file());
}

#[test]
fn error_check_guard_allows_local_sql_sink_and_blocks_remote_url_sink() {
    let check_sql = "SELECT * FROM orders WHERE amount < 0;\n";

    // Local file and partitioned directory sinks before a severity: error check are allowed.
    let local = write_project(
        "\
name: sink_local_before_check
engine: duckdb
db: sink_local_before_check.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_csv
    sql: models/02_export_csv.sql
  - name: export_parts
    sql: models/03_export_parts.sql
  - name: positive_amounts
    check: checks/positive_amounts.sql
    risk: negative order amounts
",
        &[
            ("models/01_seed.sql", SEED_ORDERS),
            (
                "models/02_export_csv.sql",
                "COPY orders TO 'exports/out.csv' (HEADER);\n",
            ),
            (
                "models/03_export_parts.sql",
                "COPY orders TO 'exports/by_region' (FORMAT parquet, PARTITION_BY (region));\n",
            ),
            ("checks/positive_amounts.sql", check_sql),
        ],
    );
    let stdout = arc_run(local.path());
    assert_eq!(step_outcome(&stdout, "export_csv"), "ran");
    assert_eq!(step_outcome(&stdout, "export_parts"), "ran");
    assert_eq!(step_outcome(&stdout, "positive_amounts"), "ran");
    assert!(local.path().join("exports/out.csv").is_file());
    assert!(local.path().join("exports/by_region").is_dir());

    // Remote URL sink before a severity: error check on orders is refused before any step runs.
    let remote = write_project(
        "\
name: sink_remote_before_check
engine: duckdb
db: sink_remote_before_check.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: publish_s3
    sql: models/02_publish_s3.sql
  - name: positive_amounts
    check: checks/positive_amounts.sql
    risk: negative order amounts
",
        &[
            ("models/01_seed.sql", SEED_ORDERS),
            (
                "models/02_publish_s3.sql",
                "LOAD httpfs;\nCOPY orders TO 's3://bucket/out.parquet' (FORMAT parquet);\n",
            ),
            ("checks/positive_amounts.sql", check_sql),
        ],
    );
    let (code, stdout, stderr) = arc_run_raw(remote.path());
    assert_ne!(
        code,
        Some(0),
        "remote URL SQL sink before an error check must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("step 'publish_s3'")
            && stderr.contains("error check 'positive_amounts'")
            && stderr.contains("reads orders"),
        "refusal should name the publish step, check, and table:\n{stderr}"
    );
}

#[test]
fn sql_copy_to_home_relative_path_expands_tilde_and_leaves_no_tilde_dir() {
    let manifest = "\
name: sink_tilde_path
engine: duckdb
db: sink_tilde_path.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_home
    sql: models/02_export_home.sql
";
    let dir = write_project(
        manifest,
        &[
            ("models/01_seed.sql", SEED_ORDERS),
            (
                "models/02_export_home.sql",
                "COPY orders TO '~/new/nested/orders.csv' (HEADER);\n",
            ),
        ],
    );
    let fake_home = tempfile::tempdir().unwrap();

    let run_with_home = || {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir.path())
            .env("HOME", fake_home.path())
            .env("USERPROFILE", fake_home.path())
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .arg("run")
            .output()
            .expect("spawn arc run");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "arc run with ~/ destination must exit 0:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        (stdout, stderr)
    };

    let (first_out, first_err) = run_with_home();
    assert_eq!(step_outcome(&first_out, "export_home"), "ran");
    assert!(
        !first_err.contains("does not appear to have produced"),
        "a ~/ output written under HOME must hash cleanly with no missing-output warning:\n{first_err}"
    );
    let export_line = strip_ansi(&first_out)
        .lines()
        .find(|l| l.contains("Ran export_home"))
        .expect("Ran export_home line")
        .to_string();
    assert!(
        export_line.contains("-> ~/new/nested/orders.csv ("),
        "step output summary line should report the written ~/ file and byte size:\n{export_line}"
    );

    let written = fake_home.path().join("new/nested/orders.csv");
    assert!(
        written.is_file(),
        "expected output under temporary HOME at {}",
        written.display()
    );
    let csv = std::fs::read_to_string(&written).unwrap();
    assert!(csv.contains("id,region,amount"), "{csv}");
    assert!(csv.contains("north"), "{csv}");
    assert!(
        !dir.path().join("~").exists(),
        "Protocol directory must never gain a literal `~` folder"
    );

    // Unchanged second run must skip as hash_clean.
    let (second_out, second_err) = run_with_home();
    assert_eq!(step_outcome(&second_out, "seed"), "skip: hash_clean");
    assert_eq!(step_outcome(&second_out, "export_home"), "skip: hash_clean");
    assert!(
        !second_err.contains("does not appear to have produced"),
        "{second_err}"
    );

    // Deleting the output under HOME must force export_home to re-run and recreate it.
    std::fs::remove_file(&written).unwrap();
    let (third_out, third_err) = run_with_home();
    assert_eq!(step_outcome(&third_out, "seed"), "skip: hash_clean");
    assert_eq!(step_outcome(&third_out, "export_home"), "ran");
    assert!(
        !third_err.contains("does not appear to have produced"),
        "{third_err}"
    );
    assert_eq!(std::fs::read_to_string(&written).unwrap(), csv);
}

#[test]
fn sql_read_csv_home_relative_glob_detects_drift_under_home() {
    let manifest = "\
name: sink_tilde_glob
engine: duckdb
db: sink_tilde_glob.duckdb
steps:
  - name: load_glob
    sql: models/01_load_glob.sql
";
    let dir = write_project(
        manifest,
        &[(
            "models/01_load_glob.sql",
            "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('~/data/*.csv', header = true);\n",
        )],
    );
    let fake_home = tempfile::tempdir().unwrap();
    let data_dir = fake_home.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let sample = data_dir.join("part1.csv");
    std::fs::write(&sample, "id,val\n1,alpha\n").unwrap();

    let run_with_home = || {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir.path())
            .env("HOME", fake_home.path())
            .env("USERPROFILE", fake_home.path())
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .arg("run")
            .output()
            .expect("spawn arc run");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "arc run with ~/ glob must exit 0:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        stdout
    };

    let first = run_with_home();
    assert_eq!(step_outcome(&first, "load_glob"), "ran");

    let second = run_with_home();
    assert_eq!(step_outcome(&second, "load_glob"), "skip: hash_clean");

    // Mutating a CSV under HOME must invalidate the glob hash and force re-run.
    std::fs::write(&sample, "id,val\n1,beta\n2,gamma\n").unwrap();
    let third = run_with_home();
    assert_eq!(
        step_outcome(&third, "load_glob"),
        "ran",
        "editing a file under ~/data/*.csv must re-run load_glob:\n{}",
        strip_ansi(&third)
    );
}

#[test]
fn arc_test_and_run_protocol_refuse_home_relative_sql_copy_outputs() {
    let fake_home = tempfile::tempdir().unwrap();

    // 1. `arc test` refuses a Protocol writing to ~/... or ~name and creates nothing under HOME.
    for target in ["~/new/nested/orders.csv", "~draft.csv"] {
        let tested = write_project(
            "\
name: sink_tilde_test
engine: duckdb
db: sink_tilde_test.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_home
    sql: models/02_export_home.sql
",
            &[
                ("models/01_seed.sql", SEED_ORDERS),
                (
                    "models/02_export_home.sql",
                    &format!("COPY orders TO '{target}' (HEADER);\n"),
                ),
                (
                    "tests.yaml",
                    "- name: smoke\n  risk: writes outside folder\n",
                ),
            ],
        );
        let test_out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(tested.path())
            .env("HOME", fake_home.path())
            .env("USERPROFILE", fake_home.path())
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .arg("test")
            .output()
            .expect("spawn arc test");
        let test_stdout = String::from_utf8_lossy(&test_out.stdout);
        let test_stderr = String::from_utf8_lossy(&test_out.stderr);
        assert_ne!(
            test_out.status.code(),
            Some(0),
            "[{target}] arc test must refuse tilde COPY output:\nstdout:\n{test_stdout}\nstderr:\n{test_stderr}"
        );
        assert!(
            test_stderr.contains("outside the Protocol's folder")
                || test_stdout.contains("outside the Protocol's folder"),
            "[{target}] refusal should explain path is outside the Protocol's folder:\nstdout:\n{test_stdout}\nstderr:\n{test_stderr}"
        );
        assert!(
            !fake_home.path().join("new").exists(),
            "[{target}] refused arc test must create nothing under HOME"
        );
    }

    // 2. `run_protocol@1` refuses a child Protocol writing to ~/... and creates nothing under HOME.
    let workspace = tempfile::tempdir().unwrap();
    let child_dir = workspace.path().join("child");
    std::fs::create_dir_all(child_dir.join("models")).unwrap();
    std::fs::write(
        child_dir.join("arcform.yaml"),
        "\
name: child_tilde
engine: duckdb
db: child_tilde.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_home
    sql: models/02_export_home.sql
",
    )
    .unwrap();
    std::fs::write(child_dir.join("models/01_seed.sql"), SEED_ORDERS).unwrap();
    std::fs::write(
        child_dir.join("models/02_export_home.sql"),
        "COPY orders TO '~/new/nested/orders.csv' (HEADER);\n",
    )
    .unwrap();

    let parent_dir = workspace.path().join("parent");
    std::fs::create_dir_all(&parent_dir).unwrap();
    std::fs::write(
        parent_dir.join("arcform.yaml"),
        "\
name: parent_tilde
engine: duckdb
db: parent_tilde.duckdb
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child
",
    )
    .unwrap();
    let parent_out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&parent_dir)
        .env("HOME", fake_home.path())
        .env("USERPROFILE", fake_home.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .arg("run")
        .output()
        .expect("spawn parent arc run");
    let parent_stdout = String::from_utf8_lossy(&parent_out.stdout);
    let parent_stderr = String::from_utf8_lossy(&parent_out.stderr);
    assert_ne!(
        parent_out.status.code(),
        Some(0),
        "run_protocol must refuse child ~/ COPY output:\nstdout:\n{parent_stdout}\nstderr:\n{parent_stderr}"
    );
    assert!(
        parent_stderr.contains("leaves the child protocol's folder"),
        "refusal should cite child containment:\n{parent_stderr}"
    );
    assert!(
        !fake_home.path().join("new").exists(),
        "refused child run must create nothing under HOME"
    );
}

#[test]
fn operator_step_with_tilde_output_writes_and_skips_consistently_without_home_expansion() {
    let manifest = "\
name: op_tilde_path
engine: duckdb
db: op_tilde_path.duckdb
steps:
  - name: seed
    sql: models/01_seed.sql
  - name: export_op
    op: parquet_export@1
    with:
      input: orders
      dest: ~/op_out/orders.parquet
";
    let dir = write_project(manifest, &[("models/01_seed.sql", SEED_ORDERS)]);
    let fake_home = tempfile::tempdir().unwrap();

    let run_with_home = || {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir.path())
            .env("HOME", fake_home.path())
            .env("USERPROFILE", fake_home.path())
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .arg("run")
            .output()
            .expect("spawn arc run");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "operator run must exit 0:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        (stdout, stderr)
    };

    let (first_out, first_err) = run_with_home();
    assert_eq!(step_outcome(&first_out, "export_op"), "ran");
    assert!(
        !first_err.contains("does not appear to have produced"),
        "operator output must hash at the path the operator wrote:\n{first_err}"
    );
    assert!(
        dir.path().join("~/op_out/orders.parquet").is_file(),
        "parquet_export writes relative to ctx.dir"
    );
    assert!(
        !fake_home.path().join("op_out").exists(),
        "parquet_export must not expand ~/"
    );

    let (second_out, second_err) = run_with_home();
    assert_eq!(step_outcome(&second_out, "export_op"), "skip: hash_clean");
    assert!(
        !second_err.contains("does not appear to have produced"),
        "{second_err}"
    );
}

#[test]
fn command_step_with_tilde_output_and_sql_reader_tracks_home_file_staleness() {
    let manifest = "\
name: cmd_tilde_path
engine: duckdb
db: cmd_tilde_path.duckdb
steps:
  - name: make_csv
    command: mkdir -p ~/cmd_data && printf 'id,val\\n1,alpha\\n' > ~/cmd_data/x.csv
    produces: [~/cmd_data/x.csv]
    preconditions:
      - command: 'test -f ~/cmd_data/x.csv'
  - name: read_csv
    sql: models/02_read_csv.sql
";
    let dir = write_project(
        manifest,
        &[(
            "models/02_read_csv.sql",
            "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('~/cmd_data/x.csv', header = true);\n",
        )],
    );
    let fake_home = tempfile::tempdir().unwrap();

    let run_with_home = || {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir.path())
            .env("HOME", fake_home.path())
            .env("USERPROFILE", fake_home.path())
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .arg("run")
            .output()
            .expect("spawn arc run");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "command+sql ~/ run must exit 0:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        (stdout, stderr)
    };

    let (first_out, first_err) = run_with_home();
    assert_eq!(step_outcome(&first_out, "make_csv"), "ran");
    assert_eq!(step_outcome(&first_out, "read_csv"), "ran");
    assert!(
        !first_err.contains("does not appear to have produced"),
        "command ~/ output must hash under HOME with no missing-output warning:\n{first_err}"
    );
    let target = fake_home.path().join("cmd_data/x.csv");
    assert!(target.is_file());

    // Unchanged re-run skips both the command step and the SQL reader.
    let (second_out, second_err) = run_with_home();
    assert_eq!(
        step_outcome(&second_out, "make_csv"),
        "skip: precondition_fresh"
    );
    assert_eq!(step_outcome(&second_out, "read_csv"), "skip: hash_clean");
    assert!(
        !second_err.contains("does not appear to have produced"),
        "{second_err}"
    );

    // Editing the file under HOME forces make_csv to re-run rather than skipping stale data.
    std::fs::write(&target, "id,val\n1,tampered\n").unwrap();
    let (third_out, third_err) = run_with_home();
    assert_eq!(step_outcome(&third_out, "make_csv"), "ran");
    assert!(
        !third_err.contains("does not appear to have produced"),
        "{third_err}"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "id,val\n1,alpha\n"
    );
}
