//! Reading a Protocol without running it through `arcform::spec::read_protocol`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use arcform::spec::{
    AssetReading, Declared, OperatorRef, OperatorRole, OperatorRoles, ProtocolReading, ReadOptions,
    StatementForm, StatementReading, StepKind, StepReading, operator_roles, read_protocol,
    read_sql_statements,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/protocol_reading")
        .join(name)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

fn walk_files(dir: &Path) -> BTreeSet<PathBuf> {
    fn walk(base: &Path, current: &Path, out: &mut BTreeSet<PathBuf>) {
        for entry in std::fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(path.strip_prefix(base).unwrap().to_path_buf());
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(dir, dir, &mut out);
    out
}

fn flatten_diagnostic(stderr: &str) -> String {
    let mut lines = stderr.trim().lines();
    let head = lines
        .next()
        .and_then(|l| l.strip_prefix("error: "))
        .unwrap_or_else(|| panic!("expected `error: ` prefix on stderr, got: {stderr:?}"));
    let mut causes = Vec::new();
    for line in lines {
        if line.is_empty() || line.starts_with("hint: ") {
            break;
        }
        if let Some(cause) = line.strip_prefix("  cause: ") {
            causes.push(cause);
        }
    }
    if causes.is_empty() {
        head.to_string()
    } else {
        format!("{head}: {}", causes.join(": "))
    }
}

fn arc_run_refusal(project: &Path, db_dir: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(project)
        .env("ARCFORM_DB_DIR", db_dir)
        .arg("run")
        .output()
        .expect("spawn arc run");
    assert!(
        !out.status.success(),
        "expected arc run to refuse, got exit {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    flatten_diagnostic(&String::from_utf8_lossy(&out.stderr))
}

fn default_options() -> ReadOptions {
    ReadOptions { duckdb: None }
}

fn write_protocol(dir: &Path, yaml: &str, files: &[(&str, &str)]) {
    std::fs::write(dir.join("arcform.yaml"), yaml).unwrap();
    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }
}

fn asset<'a>(reading: &'a ProtocolReading, name: &str) -> &'a AssetReading {
    reading
        .assets
        .iter()
        .find(|a| a.name == name)
        .unwrap_or_else(|| panic!("no asset `{name}` in {:?}", reading.assets))
}

fn step<'a>(reading: &'a ProtocolReading, name: &str) -> &'a StepReading {
    reading
        .steps
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no step `{name}` in {:?}", reading.steps))
}

#[test]
fn statements_are_read_one_by_one() {
    let dir = fixture("several_statements");
    let reading = read_protocol(&dir, &default_options()).unwrap();
    assert_eq!(reading.name, "several_statements");
    assert_eq!(reading.steps.len(), 1);
    let build = &reading.steps[0];
    assert_eq!(build.kind, StepKind::Sql);
    assert_eq!(build.statements.len(), 2);

    let sql_text = std::fs::read_to_string(dir.join("models/build.sql")).unwrap();

    let s1: &StatementReading = &build.statements[0];
    assert_eq!(s1.index, 1);
    assert_eq!(s1.line, 1);
    let r1 = s1.byte_range.expect("first statement byte range");
    assert_eq!(&sql_text[r1.0..r1.1], "CREATE TABLE a AS SELECT 1 AS id;");
    assert_eq!(s1.creates, vec!["a"]);
    assert!(s1.changes.is_empty());
    assert!(s1.reads.is_empty());
    assert!(s1.unread.is_none());

    let s2: &StatementReading = &build.statements[1];
    assert_eq!(s2.index, 2);
    assert_eq!(s2.line, 2);
    let r2 = s2.byte_range.expect("second statement byte range");
    assert_eq!(
        &sql_text[r2.0..r2.1],
        "CREATE TABLE b AS SELECT a.id FROM a JOIN c ON a.id = c.id;"
    );
    assert_eq!(s2.reads, vec!["a", "c"]);
    assert_eq!(s2.creates, vec!["b"]);
    assert!(s2.changes.is_empty());
    assert!(s2.unread.is_none());
}

#[test]
fn a_change_is_not_a_second_creator() {
    let reading = read_protocol(&fixture("create_then_upsert"), &default_options()).unwrap();
    let orders = asset(&reading, "orders");
    assert_eq!(orders.kind, "table");
    assert_eq!(orders.created_by, vec!["step_1"]);
    assert_eq!(orders.changed_by, vec!["step_2"]);
}

#[test]
fn two_creators_are_both_named() {
    let reading = read_protocol(&fixture("two_creators"), &default_options()).unwrap();
    let orders = asset(&reading, "orders");
    assert_eq!(orders.created_by, vec!["step_1", "step_2"]);
    assert!(orders.changed_by.is_empty());
}

#[test]
fn a_change_with_no_creator_is_listed_as_such() {
    let reading = read_protocol(&fixture("change_before_create"), &default_options()).unwrap();
    let orders = asset(&reading, "orders");
    assert!(orders.created_by.is_empty());
    assert_eq!(orders.changed_by, vec!["step_1"]);
}

#[test]
fn a_change_matches_its_creator_whatever_the_case() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: case_and_schema\nengine: duckdb\nsteps:\n  \
         - name: step_1\n    sql: models/create.sql\n  \
         - name: step_2\n    sql: models/change_case.sql\n  \
         - name: step_3\n    sql: models/change_schema.sql\n",
        &[
            (
                "models/create.sql",
                "CREATE TABLE orders AS SELECT 1 AS id;\n",
            ),
            ("models/change_case.sql", "INSERT INTO Orders VALUES (2);\n"),
            (
                "models/change_schema.sql",
                "INSERT INTO main.orders VALUES (3);\n",
            ),
        ],
    );

    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    assert_eq!(reading.assets.len(), 1, "{:?}", reading.assets);
    let orders = &reading.assets[0];
    assert_eq!(orders.name, "orders");
    assert_eq!(orders.created_by, vec!["step_1"]);
    assert_eq!(orders.changed_by, vec!["step_2", "step_3"]);
}

#[test]
fn explicit_empty_is_not_absent() {
    let reading = read_protocol(&fixture("declarations"), &default_options()).unwrap();
    assert_eq!(reading.steps.len(), 4);

    let empty = step(&reading, "empty_deps");
    assert_eq!(empty.kind, StepKind::Command);
    assert_eq!(empty.depends_on, Declared::Empty);
    assert_eq!(empty.produces, Declared::Absent);

    let absent = step(&reading, "absent_deps");
    assert_eq!(absent.depends_on, Declared::Absent);
    assert_eq!(absent.produces, Declared::Absent);

    let null_decl = step(&reading, "null_deps");
    assert_eq!(null_decl.depends_on, Declared::Absent);
    assert_eq!(null_decl.produces, Declared::Absent);

    let writes = step(&reading, "writes_csv");
    assert_eq!(writes.depends_on, Declared::Absent);
    assert_eq!(
        writes.produces,
        Declared::Names(vec!["out.csv".to_string()])
    );
    assert_eq!(writes.creates, vec!["out.csv"]);
    assert!(writes.changes.is_empty());
}

#[test]
fn a_null_declaration_is_no_declaration() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: null_declarations\nengine: duckdb\nsteps:\n  \
         - name: bare_null\n    command: echo a\n    depends_on:\n    produces:\n  \
         - name: explicit_null\n    command: echo b\n    depends_on: null\n    produces: null\n",
        &[],
    );

    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    for name in ["bare_null", "explicit_null"] {
        let s = step(&reading, name);
        assert_eq!(s.depends_on, Declared::Absent, "{name}");
        assert_eq!(s.produces, Declared::Absent, "{name}");
    }
}

#[test]
fn an_unknown_operator_is_refused_in_arcs_words() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    copy_dir(&fixture("unknown_operator"), &project);

    let err = read_protocol(&project, &default_options()).unwrap_err();
    let run_err = arc_run_refusal(&project, &root.path().join("db"));
    assert_eq!(err.to_string(), run_err);
}

#[test]
fn a_refused_order_returns_arcs_words() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    copy_dir(&fixture("refused_order"), &project);

    let err = read_protocol(&project, &default_options()).unwrap_err();
    let run_err = arc_run_refusal(&project, &root.path().join("db"));
    assert_eq!(err.to_string(), run_err);
}

#[test]
fn a_reader_before_a_later_update_or_delete_is_refused_in_arcs_words() {
    for (label, sql) in [
        ("update", "UPDATE orders SET total = total + 1;\n"),
        ("delete", "DELETE FROM orders WHERE total < 0;\n"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_protocol(
            &project,
            "name: reader_before_change\nengine: duckdb\nsteps:\n  \
             - name: read_first\n    sql: models/read_first.sql\n  \
             - name: mutate_later\n    sql: models/mutate_later.sql\n",
            &[
                (
                    "models/read_first.sql",
                    "CREATE TABLE summary AS SELECT * FROM orders;\n",
                ),
                ("models/mutate_later.sql", sql),
            ],
        );

        let err = read_protocol(&project, &default_options()).unwrap_err();
        let run_err = arc_run_refusal(&project, &root.path().join("db"));
        assert_eq!(err.to_string(), run_err, "case: {label}");
        assert!(
            run_err.contains("orders") && run_err.contains("mutate_later"),
            "case {label}: unexpected refusal: {run_err}"
        );
    }
}

#[test]
fn a_two_query_check_is_refused_in_arcs_words() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    write_protocol(
        &project,
        "name: bad_check\nengine: duckdb\nsteps:\n  \
         - name: load\n    sql: models/load.sql\n  \
         - name: two_queries\n    check: checks/two.sql\n    risk: bad rows\n",
        &[
            (
                "models/load.sql",
                "CREATE TABLE orders AS SELECT 1 AS id;\n",
            ),
            ("checks/two.sql", "SELECT 1;\nSELECT 2;\n"),
        ],
    );

    let err = read_protocol(&project, &default_options()).unwrap_err();
    let run_err = arc_run_refusal(&project, &root.path().join("db"));
    assert_eq!(err.to_string(), run_err);
}

#[test]
fn a_publish_before_error_check_is_refused_in_arcs_words() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    write_protocol(
        &project,
        "name: publish_before_check\nengine: duckdb\nsteps:\n  \
         - name: load\n    sql: models/load.sql\n  \
         - name: export\n    sql: models/export.sql\n  \
         - name: publish\n    op: ducklake_publish@1\n    with:\n      file: build/orders.parquet\n      catalog: build/lake/test.ducklake\n      table: demo.orders\n  \
         - name: check_orders\n    check: checks/positive.sql\n    risk: negative totals\n",
        &[
            (
                "models/load.sql",
                "CREATE TABLE orders AS SELECT 1 AS total;\n",
            ),
            (
                "models/export.sql",
                "COPY orders TO 'build/orders.parquet' (FORMAT parquet);\n",
            ),
            (
                "checks/positive.sql",
                "SELECT total FROM orders WHERE total < 0;\n",
            ),
        ],
    );

    let err = read_protocol(&project, &default_options()).unwrap_err();
    let run_err = arc_run_refusal(&project, &root.path().join("db"));
    assert_eq!(err.to_string(), run_err);
}

#[test]
fn reading_runs_nothing() {
    for name in [
        "several_statements",
        "create_then_upsert",
        "two_creators",
        "change_before_create",
        "declarations",
        "unknown_operator",
        "refused_order",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("protocol");
        copy_dir(&fixture(name), &project);
        let before = walk_files(&project);

        let _ = read_protocol(&project, &default_options());

        let after = walk_files(&project);
        assert_eq!(after, before, "fixture {name} changed on disk");
        assert!(!project.join(".arc").exists(), "{name}: .arc created");
        assert!(!project.join("build").exists(), "{name}: build created");
        assert!(
            !before
                .iter()
                .any(|p| p.extension().is_some_and(|e| e == "duckdb")),
            "{name}: unexpected duckdb file"
        );
    }
}

#[test]
fn valid_operator_and_fallback_duckdb_option_work() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: op_and_sql\nengine: duckdb\nsteps:\n  \
         - name: make_orders\n    sql: models/orders.sql\n  \
         - name: export_orders\n    op: parquet_export@1\n    with:\n      input: orders\n      dest: build/orders.parquet\n",
        &[(
            "models/orders.sql",
            "CREATE TABLE orders AS SELECT 1 AS id;\n",
        )],
    );

    let reading = read_protocol(
        dir.path(),
        &ReadOptions {
            duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
        },
    )
    .unwrap();

    let sql_step = step(&reading, "make_orders");
    assert_eq!(sql_step.statements[0].read_by, "sqlparser");

    let op_step = step(&reading, "export_orders");
    assert_eq!(op_step.kind, StepKind::Op);
    assert!(op_step.statements.is_empty());
    let op = op_step.operator.as_ref().expect("operator ref");
    assert_eq!(
        op,
        &OperatorRef {
            name: "parquet_export".to_string(),
            version: "1.1.0".to_string(),
            known: true,
        }
    );
    assert_eq!(op_step.reads, vec!["orders"]);
    assert_eq!(op_step.creates, vec!["build/orders.parquet"]);
    assert!(op_step.changes.is_empty());
}

#[test]
fn unreadable_duckdb_answer_is_refused_in_arcs_words() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: bad_duckdb\nengine: duckdb\nsteps:\n  \
         - name: s\n    sql: models/s.sql\n",
        &[("models/s.sql", "CREATE TABLE t AS SELECT 1;\n")],
    );

    // Stub executable that pretends to be DuckDB 2.0 on tokenization, then emits unreadable
    // output for json_serialize_sql.
    let stub = dir.path().join("fake-duckdb");
    std::fs::write(
        &stub,
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *-list*) printf 'arc-tokens:version:v2.0.0\\narc-tokens:text:0\\n0,6\\n7,5\\n13,1\\n15,2\\n18,6\\n25,1\\n26,1\\n' ;;\n\
           *-json*) printf 'not json\\n' ;;\n\
         esac\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let err = read_protocol(dir.path(), &ReadOptions { duckdb: Some(stub) }).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("step 's' (models/s.sql)")
            && msg.contains("DuckDB's answer for it could not be read"),
        "expected UnreadableStep::refusal words, got: {msg}"
    );
}

#[test]
fn hooks_checks_and_measures_carry_their_kinds_and_run_order() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: hooks_and_checks\nengine: duckdb\n\
         hooks:\n  on_init:\n    name: init_hook\n    command: echo init\n  \
         on_success:\n    name: success_hook\n    command: echo ok\n  \
         on_exit:\n    name: exit_hook\n    sql: models/exit.sql\n\
         steps:\n  \
         - name: load\n    sql: models/load.sql\n  \
         - name: check_orders\n    check: checks/positive.sql\n    risk: negative totals\n  \
         - name: measure_orders\n    measure: measures/count.sql\n",
        &[
            (
                "models/load.sql",
                "CREATE TABLE orders AS SELECT 1 AS total;\n",
            ),
            ("models/exit.sql", "SELECT 1;\n"),
            (
                "checks/positive.sql",
                "SELECT o.total FROM orders o, measures m WHERE o.total < 0;\n",
            ),
            (
                "measures/count.sql",
                "SELECT count(*) AS n FROM orders, measure_history;\n",
            ),
        ],
    );

    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    let names_and_kinds: Vec<(&str, StepKind)> = reading
        .steps
        .iter()
        .map(|s| (s.name.as_str(), s.kind))
        .collect();
    assert_eq!(
        names_and_kinds,
        vec![
            ("init_hook", StepKind::Hook),
            ("load", StepKind::Sql),
            ("check_orders", StepKind::Check),
            ("measure_orders", StepKind::Measure),
            ("success_hook", StepKind::Hook),
            ("exit_hook", StepKind::Hook),
        ]
    );

    let check_step = step(&reading, "check_orders");
    assert_eq!(check_step.reads, vec!["orders"]);
    assert_eq!(check_step.statements[0].reads, vec!["orders"]);

    let measure_step = step(&reading, "measure_orders");
    assert_eq!(measure_step.reads, vec!["orders"]);
    assert_eq!(measure_step.statements[0].reads, vec!["orders"]);

    let init_hook = step(&reading, "init_hook");
    assert_eq!(init_hook.kind, StepKind::Hook);
    assert!(init_hook.statements.is_empty());
    assert!(init_hook.reads.is_empty());
    assert!(init_hook.creates.is_empty());
    assert!(init_hook.changes.is_empty());

    let exit_hook = step(&reading, "exit_hook");
    assert_eq!(exit_hook.kind, StepKind::Hook);
    assert_eq!(exit_hook.statements.len(), 1);
    assert_eq!(exit_hook.statements[0].form, StatementForm::Query);
    assert!(exit_hook.reads.is_empty());
    assert!(exit_hook.creates.is_empty());
    assert!(exit_hook.changes.is_empty());
    assert_eq!(exit_hook.depends_on, Declared::Absent);
    assert_eq!(exit_hook.produces, Declared::Absent);
}

#[test]
fn unread_statement_carries_warning_and_text_while_other_statements_still_read() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: unread_stmt\nengine: duckdb\nsteps:\n  \
         - name: mixed\n    sql: models/mixed.sql\n",
        &[(
            "models/mixed.sql",
            "CREATE TABL broken AS SELECT 1;\nCREATE TABLE kept AS SELECT 1 AS id;\n",
        )],
    );

    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    let mixed = step(&reading, "mixed");
    assert_eq!(mixed.statements.len(), 2);

    assert_eq!(mixed.statements[0].index, 1);
    assert_eq!(mixed.statements[0].line, 1);
    assert_eq!(mixed.statements[0].read_by, "nothing");
    let unread = mixed.statements[0]
        .unread
        .as_ref()
        .expect("unread warning on statement 1");
    assert!(reading.warnings.contains(unread), "{:?}", reading.warnings);

    assert_eq!(mixed.statements[1].index, 2);
    assert_eq!(mixed.statements[1].line, 2);
    assert_eq!(mixed.statements[1].creates, vec!["kept"]);
    assert!(mixed.statements[1].unread.is_none());
}

#[test]
fn case_collision_and_cte_and_mixed_statements_match_contract() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: collision\nengine: duckdb\nsteps:\n  \
         - name: a\n    command: echo a\n    produces: [build/Report.csv]\n  \
         - name: b\n    command: echo b\n    produces: [build/report.csv]\n",
        &[],
    );
    let err = read_protocol(dir.path(), &default_options()).unwrap_err();
    let run_err = arc_run_refusal(dir.path(), &dir.path().join(".test-db"));
    assert_eq!(err.to_string(), run_err);

    let mixed_dir = tempfile::tempdir().unwrap();
    write_protocol(
        mixed_dir.path(),
        "name: cte_and_mixed\nengine: duckdb\nsteps:\n  \
         - name: build\n    sql: models/build.sql\n",
        &[(
            "models/build.sql",
            "CREATE TABLE orders AS WITH prep AS (SELECT * FROM raw_orders) SELECT * FROM prep;\n\
             INSERT INTO Orders SELECT * FROM extra_orders;\n\
             UPDATE main.orders SET id = 0;\n",
        )],
    );
    let reading = read_protocol(mixed_dir.path(), &default_options()).unwrap();
    let build = step(&reading, "build");
    assert_eq!(build.statements.len(), 3);
    assert_eq!(build.statements[0].internal, vec!["prep"]);
    assert_eq!(build.statements[0].reads, vec!["raw_orders"]);
    assert_eq!(build.statements[0].creates, vec!["orders"]);
    assert_eq!(build.statements[1].changes, vec!["orders"]);
    assert_eq!(build.statements[1].reads, vec!["extra_orders"]);
    assert_eq!(build.statements[2].changes, vec!["orders"]);
    assert_eq!(build.creates, vec!["orders"]);
    assert_eq!(build.changes, vec!["orders"]);

    let orders = asset(&reading, "orders");
    assert_eq!(orders.created_by, vec!["build"]);
    assert_eq!(orders.changed_by, vec!["build"]);
}

#[test]
fn explicit_duckdb_option_uses_given_binary_without_env() {
    let Ok(bin) = std::env::var("ARC_DUCKDB_RECORD_BIN") else {
        return;
    };
    let reading = read_protocol(
        &fixture("several_statements"),
        &ReadOptions {
            duckdb: Some(PathBuf::from(bin)),
        },
    )
    .unwrap();
    assert_eq!(reading.steps[0].statements[0].read_by, "duckdb");
    assert_eq!(reading.steps[0].statements[1].read_by, "duckdb");
}

#[test]
fn the_command_line_prints_the_reading() {
    let dir = fixture("create_then_upsert");
    let expected = serde_json::to_value(read_protocol(&dir, &default_options()).unwrap()).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["protocol", "read", "--dir"])
        .arg(&dir)
        .arg("--json")
        .output()
        .expect("spawn arc protocol read --json");
    assert!(
        out.status.success(),
        "expected arc protocol read to succeed, got {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("arc protocol read --json prints JSON");
    assert_eq!(parsed, expected);

    // `--dir` defaults to the current directory.
    let from_cwd = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&dir)
        .args(["protocol", "read", "--json"])
        .output()
        .expect("spawn arc protocol read --json from cwd");
    assert!(
        from_cwd.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&from_cwd.stderr)
    );
    let parsed_cwd: serde_json::Value = serde_json::from_slice(&from_cwd.stdout).unwrap();
    assert_eq!(parsed_cwd, expected);

    // Without `--json`, a human-readable summary is printed.
    let plain = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["protocol", "read", "--dir"])
        .arg(&dir)
        .output()
        .expect("spawn arc protocol read");
    assert!(
        plain.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let summary = String::from_utf8(plain.stdout).unwrap();
    assert!(summary.contains("create_then_upsert"), "{summary}");
    assert!(summary.contains("step_1"), "{summary}");
    assert!(summary.contains("orders"), "{summary}");

    // Declared dependencies appear in plain-text output when explicitly set, while omitted/null
    // declarations stay silent.
    let decl_out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["protocol", "read", "--dir"])
        .arg(fixture("declarations"))
        .output()
        .expect("spawn arc protocol read on declarations");
    assert!(
        decl_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&decl_out.stderr)
    );
    let decl_summary = String::from_utf8(decl_out.stdout).unwrap();
    assert_eq!(
        decl_summary,
        "\
protocol: declarations
steps (4):
  empty_deps [command]: depends_on []
  absent_deps [command]
  null_deps [command]
  writes_csv [command]: creates out.csv; produces out.csv
assets (1):
  out.csv (file): created by writes_csv
"
    );

    let named_deps_dir = tempfile::tempdir().unwrap();
    write_protocol(
        named_deps_dir.path(),
        "name: named_deps\nengine: duckdb\nsteps:\n  \
         - name: use_inputs\n    command: echo ok\n    depends_on: [a.csv, b.csv]\n    produces: []\n",
        &[],
    );
    let named_out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["protocol", "read", "--dir"])
        .arg(named_deps_dir.path())
        .output()
        .expect("spawn arc protocol read on named_deps");
    assert!(
        named_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&named_out.stderr)
    );
    let named_summary = String::from_utf8(named_out.stdout).unwrap();
    assert_eq!(
        named_summary,
        "\
protocol: named_deps
steps (1):
  use_inputs [command]: reads a.csv, b.csv; depends_on a.csv, b.csv; produces []
assets (2):
  a.csv (file)
  b.csv (file)
"
    );
}

#[test]
fn the_command_line_refuses_in_arcs_words() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    copy_dir(&fixture("refused_order"), &project);
    let before = walk_files(&project);

    let expected = read_protocol(&project, &default_options())
        .unwrap_err()
        .to_string();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["protocol", "read", "--dir"])
        .arg(&project)
        .arg("--json")
        .output()
        .expect("spawn arc protocol read on refused_order");
    assert!(
        !out.status.success(),
        "expected arc protocol read to refuse, got exit {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout on refusal, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let message = flatten_diagnostic(&stderr);
    assert_eq!(message, expected);
    assert_eq!(walk_files(&project), before, "refusal touched files");
}

#[test]
fn operator_roles_answers_for_compiled_and_feature_gated_operators() {
    let opendal: OperatorRoles =
        operator_roles("opendal_fetch@1").expect("opendal_fetch roles available in any build");
    assert_eq!(opendal.name, "opendal_fetch");
    assert!(opendal.reads.is_empty());
    assert_eq!(
        opendal
            .writes
            .iter()
            .map(|r: &OperatorRole| (r.name.as_str(), r.kind.as_str(), r.list))
            .collect::<Vec<_>>(),
        vec![("to", "file", false)]
    );
    assert_eq!(opendal.sources, vec!["from".to_string()]);
    assert_eq!(operator_roles("opendal_fetch"), Some(opendal));

    let uv = operator_roles("uv@1").expect("uv roles");
    assert_eq!(uv.name, "uv");
    assert_eq!(
        uv.reads
            .iter()
            .map(|r| (r.name.as_str(), r.kind.as_str(), r.list, r.required))
            .collect::<Vec<_>>(),
        vec![("reads", "any", true, true)]
    );
    assert_eq!(
        uv.writes
            .iter()
            .map(|r| (r.name.as_str(), r.kind.as_str(), r.list, r.required))
            .collect::<Vec<_>>(),
        vec![("produces", "any", true, true)]
    );
    assert!(uv.sources.is_empty());

    let splink = operator_roles("splink@1").expect("splink roles");
    assert_eq!(
        splink
            .reads
            .iter()
            .map(|r| (r.name.as_str(), r.kind.as_str(), r.list))
            .collect::<Vec<_>>(),
        vec![("inputs.path", "file", true), ("model", "file", false)]
    );
    assert_eq!(splink.writes[0].name, "out");

    let dlt = operator_roles("dlt@1").expect("dlt roles");
    assert!(dlt.reads.is_empty());
    assert_eq!(dlt.writes[0].name, "out");
    assert_eq!(dlt.sources, vec!["source.client.base_url".to_string()]);

    assert!(operator_roles("does_not_exist@1").is_none());
}

#[test]
fn read_protocol_reports_web_sources_on_fetcher_steps() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        r#"name: web_sources
engine: duckdb
steps:
  - name: fetch_csv
    op: http_fetch@1
    with:
      url: https://example.org/data/items.csv
      out: raw/items.csv
  - name: discover
    op: html_link_discover@1
    with:
      url: https://example.org/downloads/
      pattern: '\.zip$'
      out: build/urls.txt
  - name: fetch_api
    op: dlt@1
    with:
      source:
        client:
          base_url: https://api.example.org/v1/
        resources:
          - name: items
            endpoint:
              path: items
      out: build/items.jsonl
  - name: lake_remote
    op: lake_descriptor@1
    with:
      catalog: https://openlake.example.org/catalog/open.ducklake
      table: demo.items
      out: build/items.datapackage.json
  - name: lake_local
    op: lake_descriptor@1
    with:
      catalog: build/local.ducklake
      table: demo.items
      out: build/local.datapackage.json
  - name: lake_prefixed_remote
    op: lake_descriptor@1
    with:
      catalog: ducklake:https://openlake.example.org/catalog/open.ducklake
      table: demo.items
      out: build/prefixed.datapackage.json
  - name: lake_prefixed_local
    op: lake_descriptor@1
    with:
      catalog: ducklake:build/local.ducklake
      table: demo.items
      out: build/prefixed_local.datapackage.json
"#,
        &[],
    );

    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    assert_eq!(
        step(&reading, "fetch_csv").sources,
        vec!["https://example.org/data/items.csv".to_string()]
    );
    assert_eq!(
        step(&reading, "discover").sources,
        vec!["https://example.org/downloads/".to_string()]
    );
    assert_eq!(
        step(&reading, "fetch_api").sources,
        vec!["https://api.example.org/v1/".to_string()]
    );
    assert_eq!(
        step(&reading, "lake_remote").sources,
        vec!["https://openlake.example.org/catalog/open.ducklake".to_string()]
    );
    assert!(
        step(&reading, "lake_local").sources.is_empty(),
        "local paths must not be reported as web sources"
    );
    assert_eq!(
        step(&reading, "lake_prefixed_remote").sources,
        vec!["https://openlake.example.org/catalog/open.ducklake".to_string()]
    );
    assert!(
        step(&reading, "lake_prefixed_local").sources.is_empty(),
        "local ducklake:-prefixed paths must not be reported as web sources"
    );
}

// DuckDB's own reading keeps one bare table name apart across the Protocol's database and
// two attached connections: two remote assets and one local table, no collision, and a
// statement that keeps the table a local SQLite connection reads while the step reads
// its file. Read by the DuckDB on PATH, as `arc run` reads it.
#[test]
fn duckdbs_reading_keeps_the_same_table_name_apart_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "name: shop\nengine: duckdb\nconnections:\n  \
         app_db:\n    type: postgres\n    host: db.example.com\n  \
         warehouse:\n    type: bigquery\n    database: analytics\n  \
         local_crm:\n    type: sqlite\n    path: data/crm.sqlite\n\
         steps:\n  \
         - name: load\n    sql: load.sql\n  \
         - name: joined\n    sql: joined.sql\n",
        &[
            ("load.sql", "CREATE TABLE orders AS SELECT 1 AS id;\n"),
            (
                "joined.sql",
                "CREATE TABLE joined AS SELECT * FROM app_db.public.orders \
                 JOIN warehouse.raw.orders USING (id) JOIN orders USING (id) \
                 JOIN local_crm.customers USING (id);\n",
            ),
        ],
    );
    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    let joined = step(&reading, "joined");
    assert_eq!(joined.statements[0].read_by, "duckdb");
    assert_eq!(
        joined.reads,
        [
            "app_db.public.orders",
            "data/crm.sqlite",
            "orders",
            "warehouse.raw.orders"
        ]
    );
    assert_eq!(
        joined.statements[0].reads,
        [
            "app_db.public.orders",
            "local_crm.customers",
            "orders",
            "warehouse.raw.orders"
        ]
    );
    let kind = |name: &str| {
        reading
            .assets
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("no asset {name}: {:?}", reading.assets))
            .kind
            .clone()
    };
    assert_eq!(kind("app_db.public.orders"), "remote");
    assert_eq!(kind("warehouse.raw.orders"), "remote");
    assert_eq!(kind("orders"), "table");
    assert_eq!(kind("data/crm.sqlite"), "file");
    let names: Vec<&str> = reading
        .connections
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    // In the order the manifest declares them.
    assert_eq!(names, ["app_db", "warehouse", "local_crm"]);
}

#[test]
fn each_step_carries_its_stage_group_and_tags_or_its_operators_stage() {
    let root = tempfile::tempdir().unwrap();
    write_protocol(
        root.path(),
        "name: staged
steps:
  - name: fetch
    op: http_fetch@1
    with: { url: 'https://example.com/a.csv', out: data/a.csv }
  - name: fetch_again
    op: http_fetch@1
    with: { url: 'https://example.com/b.csv', out: data/b.csv }
    stage: Shape
    group: sources
    tags: [plumbing, plumbing, raw]
  - name: load
    sql: load.sql
",
        &[("load.sql", "CREATE TABLE a AS SELECT 1 AS x;\n")],
    );
    let reading = read_protocol(root.path(), &default_options()).unwrap();

    let fetch = step(&reading, "fetch");
    assert_eq!(fetch.stage.as_deref(), Some("acquire"));
    assert!(!fetch.stage_authored);
    assert_eq!(fetch.group, None);
    assert!(fetch.tags.is_empty());

    let again = step(&reading, "fetch_again");
    assert_eq!(again.stage.as_deref(), Some("shape"));
    assert!(again.stage_authored);
    assert_eq!(again.group.as_deref(), Some("sources"));
    assert_eq!(again.tags, ["plumbing", "raw"]);

    let load = step(&reading, "load");
    assert_eq!(load.stage, None, "arc guesses no SQL step's stage");

    // In JSON, a step says only what it has.
    let json = serde_json::to_value(&reading).unwrap();
    let steps = json["steps"].as_array().unwrap();
    assert_eq!(steps[0]["stage"], "acquire");
    assert!(steps[0].get("stage_authored").is_none());
    assert!(steps[0].get("group").is_none());
    assert!(steps[0].get("tags").is_none());
    assert_eq!(steps[1]["stage_authored"], true);
    assert_eq!(steps[1]["tags"], serde_json::json!(["plumbing", "raw"]));
    assert!(steps[2].get("stage").is_none());
}

#[test]
fn the_default_stage_is_exported_for_every_catalogue_operator_a_step_can_be_grouped_by() {
    use arcform::spec::{default_stage_for_operator, operator_catalog_names};
    assert_eq!(default_stage_for_operator("http_fetch@1"), Some("acquire"));
    assert_eq!(
        default_stage_for_operator("finetype_validate"),
        Some("publish")
    );
    assert_eq!(default_stage_for_operator("run_protocol"), None);
    let staged = operator_catalog_names()
        .into_iter()
        .filter(|name| default_stage_for_operator(name).is_some())
        .count();
    assert!(staged >= 16, "{staged} operators have a default stage");
}

#[test]
fn file_writes_export_database_and_case_preserved_destinations_are_exposed() {
    let dir = tempfile::tempdir().unwrap();
    let export_sql = "\
LOAD httpfs;\n\
SET VARIABLE out_path = 'Build/Dynamic.csv';\n\
CREATE OR REPLACE TABLE Orders AS SELECT 1 AS id;\n\
COPY Orders TO 'Build/OrdersOut.csv' (HEADER);\n\
COPY Orders TO (getvariable('out_path'));\n\
COPY (SELECT * FROM Orders) TO out_bare;\n\
COPY Orders TO STDOUT;\n\
EXPORT DATABASE 'Build/ExportDir' (FORMAT parquet);\n\
EXPORT DATABASE memory TO 'Build/MemExport';\n\
EXPLAIN COPY Orders TO 'Build/NotWritten.csv';\n\
EXPLAIN ANALYZE COPY Orders TO 'Build/AnalyzedOut.csv';\n\
COPY FROM DATABASE a TO b;\n";
    write_protocol(
        dir.path(),
        "\
name: file_writes
engine: duckdb
steps:
  - name: export_all
    sql: models/export.sql
  - name: parquet_op
    op: parquet_export@1
    with:
      input: orders
      dest: Build/OpOut.parquet
  - name: cmd_step
    command: echo ok
    produces: [Build/CmdReport.pdf]
",
        &[("models/export.sql", export_sql)],
    );

    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    let stmts = &step(&reading, "export_all").statements;
    assert_eq!(stmts.len(), 12, "{stmts:?}");

    assert_eq!(stmts[0].form, StatementForm::Session);
    assert_eq!(stmts[0].file_destination, None);

    assert_eq!(stmts[1].form, StatementForm::Session);
    assert_eq!(stmts[1].file_destination, None);

    assert_eq!(stmts[2].form, StatementForm::CreateOrReplace);
    assert_eq!(stmts[2].creates, vec!["orders"]);
    assert_eq!(stmts[2].file_destination, None);

    // Literal COPY ... TO preserves destination case and byte range.
    assert_eq!(stmts[3].form, StatementForm::CopyTo);
    assert_eq!(
        stmts[3].file_destination.as_deref(),
        Some("Build/OrdersOut.csv")
    );
    assert_eq!(stmts[3].creates, vec!["Build/OrdersOut.csv"]);
    let r3 = stmts[3].byte_range.expect("copy literal range");
    assert_eq!(
        &export_sql[r3.0..r3.1],
        "COPY Orders TO 'Build/OrdersOut.csv' (HEADER);"
    );

    // Dynamic expression COPY ... TO is CopyTo with None destination and keeps its read.
    assert_eq!(stmts[4].form, StatementForm::CopyTo);
    assert_eq!(stmts[4].file_destination, None);
    assert_eq!(stmts[4].reads, vec!["orders"]);
    assert!(stmts[4].creates.is_empty());
    let r4 = stmts[4].byte_range.expect("copy expr range");
    assert_eq!(
        &export_sql[r4.0..r4.1],
        "COPY Orders TO (getvariable('out_path'));"
    );

    // Non-literal bare-name COPY ... TO is CopyTo with None destination and keeps query read.
    assert_eq!(stmts[5].form, StatementForm::CopyTo);
    assert_eq!(stmts[5].file_destination, None);
    assert_eq!(stmts[5].reads, vec!["orders"]);
    assert!(stmts[5].creates.is_empty());

    // COPY ... TO STDOUT is session-only, not a file write.
    assert_eq!(stmts[6].form, StatementForm::Session);
    assert_eq!(stmts[6].file_destination, None);
    assert_eq!(stmts[6].reads, vec!["orders"]);

    // EXPORT DATABASE exposes directory destination case-preserved and byte range.
    assert_eq!(stmts[7].form, StatementForm::ExportDatabase);
    assert_eq!(
        stmts[7].file_destination.as_deref(),
        Some("Build/ExportDir")
    );
    assert_eq!(stmts[7].creates, vec!["Build/ExportDir"]);
    let r7 = stmts[7].byte_range.expect("export database range");
    assert_eq!(
        &export_sql[r7.0..r7.1],
        "EXPORT DATABASE 'Build/ExportDir' (FORMAT parquet);"
    );

    // EXPORT DATABASE <db> TO 'dir' form.
    assert_eq!(stmts[8].form, StatementForm::ExportDatabase);
    assert_eq!(
        stmts[8].file_destination.as_deref(),
        Some("Build/MemExport")
    );

    // Plain EXPLAIN does not execute writes; EXPLAIN ANALYZE does.
    assert_eq!(stmts[9].form, StatementForm::Session);
    assert_eq!(stmts[9].file_destination, None);
    assert!(stmts[9].creates.is_empty());

    assert_eq!(stmts[10].form, StatementForm::CopyTo);
    assert_eq!(
        stmts[10].file_destination.as_deref(),
        Some("Build/AnalyzedOut.csv")
    );
    let r10 = stmts[10].byte_range.expect("explain analyze range");
    assert_eq!(
        &export_sql[r10.0..r10.1],
        "EXPLAIN ANALYZE COPY Orders TO 'Build/AnalyzedOut.csv';"
    );

    // COPY FROM DATABASE copies between databases, not to a file.
    assert_eq!(stmts[11].form, StatementForm::Other);
    assert_eq!(stmts[11].file_destination, None);

    // AssetReading preserves original case in `as_written` while keeping lowercased `name`.
    let csv = asset(&reading, "build/ordersout.csv");
    assert_eq!(csv.as_written.as_deref(), Some("Build/OrdersOut.csv"));
    assert_eq!(csv.kind, "file");

    let exp = asset(&reading, "build/exportdir");
    assert_eq!(exp.as_written.as_deref(), Some("Build/ExportDir"));
    assert_eq!(exp.kind, "directory");

    let op_out = asset(&reading, "build/opout.parquet");
    assert_eq!(op_out.as_written.as_deref(), Some("Build/OpOut.parquet"));
    assert_eq!(op_out.kind, "file");

    let cmd_out = asset(&reading, "build/cmdreport.pdf");
    assert_eq!(cmd_out.as_written.as_deref(), Some("Build/CmdReport.pdf"));
    assert_eq!(cmd_out.kind, "file");

    // Lowercase table assets omit `as_written` in JSON.
    let orders = asset(&reading, "orders");
    assert_eq!(orders.as_written, None);
    let json = serde_json::to_value(orders).unwrap();
    assert!(json.get("as_written").is_none());
}

#[test]
fn export_database_into_declared_input_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "\
name: export_into_input
inputs:
  raw:
    path: build/raw/
    kind: directory
steps:
  - name: bad_export
    sql: models/bad.sql
",
        &[("models/bad.sql", "EXPORT DATABASE 'build/raw/dump';\n")],
    );
    let err = read_protocol(dir.path(), &default_options())
        .expect_err("EXPORT DATABASE into declared input must be refused")
        .to_string();
    assert!(
        err.contains("bad_export") && err.contains("inputs.raw"),
        "{err}"
    );
}

#[test]
fn statement_forms_idempotency_and_dynamic_calls_agree_across_readers() {
    let sql = "\
LOAD httpfs;\n\
SET threads = 2;\n\
PRAGMA version;\n\
SELECT 1;\n\
CREATE TABLE plain_t AS SELECT 1 AS id;\n\
CREATE OR REPLACE TABLE repl_t AS SELECT * FROM plain_t;\n\
CREATE VIEW plain_v AS SELECT * FROM repl_t;\n\
CREATE OR REPLACE VIEW repl_v AS SELECT * FROM repl_t;\n\
INSERT INTO plain_t VALUES (2);\n\
UPDATE plain_t SET id = 3;\n\
DELETE FROM plain_t WHERE id = 3;\n\
DROP VIEW plain_v;\n\
CREATE OR REPLACE TABLE dyn_q AS SELECT * FROM query('SELECT 1');\n\
CREATE OR REPLACE TABLE dyn_qt AS SELECT * FROM query_table('plain_t');\n\
CREATE OR REPLACE TABLE self_cte AS WITH self_cte AS (SELECT * FROM self_cte) SELECT * FROM self_cte;\n";

    let expected_forms = [
        StatementForm::Session,
        StatementForm::Session,
        StatementForm::Session,
        StatementForm::Query,
        StatementForm::Create,
        StatementForm::CreateOrReplace,
        StatementForm::Create,
        StatementForm::CreateOrReplace,
        StatementForm::Mutate,
        StatementForm::Mutate,
        StatementForm::Mutate,
        StatementForm::Mutate,
        StatementForm::CreateOrReplace,
        StatementForm::CreateOrReplace,
        StatementForm::CreateOrReplace,
    ];

    for (label, opts) in [
        ("duckdb", default_options()),
        (
            "sqlparser",
            ReadOptions {
                duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
            },
        ),
    ] {
        let stmts = read_sql_statements(sql, "duckdb", &opts).unwrap();
        let forms: Vec<StatementForm> = stmts.iter().map(|s| s.form).collect();
        assert_eq!(forms, expected_forms, "reader: {label}");
        assert_eq!(stmts[11].destroys, vec!["plain_v"], "reader: {label}");
        assert!(!stmts[5].dynamic_table_calls, "reader: {label}");
        assert!(stmts[12].dynamic_table_calls, "reader: {label}");
        assert!(stmts[13].dynamic_table_calls, "reader: {label}");
        assert!(
            stmts[14].reads.contains(&"self_cte".to_string()),
            "non-recursive self-named CTE must record table read ({label}): {:?}",
            stmts[14].reads
        );
    }
}

#[test]
fn lifecycle_hook_sql_readings_expose_statements_connections_and_file_writes() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "\
name: hook_sql_reading
engine: duckdb
connections:
  app:
    type: sqlite
    path: data/App.sqlite
    read_only: false
  warehouse:
    type: postgres
    host: db.example.com
hooks:
  on_init:
    name: init_hook
    sql: hooks/init.sql
  on_success:
    name: success_hook
    sql: hooks/success.sql
  on_failure:
    name: failure_hook
    sql: hooks/failure.sql
  on_exit:
    name: exit_hook
    command: echo done
steps:
  - name: build
    sql: models/build.sql
",
        &[
            (
                "hooks/init.sql",
                "CREATE OR REPLACE TABLE hook_tmp AS SELECT * FROM app.items;\n",
            ),
            (
                "hooks/success.sql",
                "INSERT INTO app.audit SELECT * FROM orders;\n\
                 COPY orders TO 'Build/HookOut.csv' (HEADER);\n",
            ),
            (
                "hooks/failure.sql",
                "DROP TABLE warehouse.public.staging_lock;\n",
            ),
            (
                "models/build.sql",
                "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id;\n",
            ),
        ],
    );

    let reading = read_protocol(dir.path(), &default_options()).unwrap();

    let init = step(&reading, "init_hook");
    assert_eq!(init.kind, StepKind::Hook);
    assert_eq!(init.statements.len(), 1);
    assert_eq!(init.statements[0].form, StatementForm::CreateOrReplace);
    assert_eq!(init.statements[0].reads, vec!["app.items"]);
    assert_eq!(init.statements[0].creates, vec!["hook_tmp"]);
    assert_eq!(init.reads, vec!["data/app.sqlite"]);
    assert_eq!(init.creates, vec!["hook_tmp"]);

    let success = step(&reading, "success_hook");
    assert_eq!(success.kind, StepKind::Hook);
    assert_eq!(success.statements.len(), 2);
    assert_eq!(success.statements[0].form, StatementForm::Mutate);
    assert_eq!(success.statements[0].changes, vec!["app.audit"]);
    assert_eq!(success.statements[0].reads, vec!["orders"]);
    assert_eq!(success.statements[1].form, StatementForm::CopyTo);
    assert_eq!(
        success.statements[1].file_destination.as_deref(),
        Some("Build/HookOut.csv")
    );
    assert_eq!(success.changes, vec!["data/app.sqlite"]);
    assert_eq!(success.creates, vec!["build/hookout.csv"]);
    assert_eq!(success.reads, vec!["orders"]);

    let failure = step(&reading, "failure_hook");
    assert_eq!(failure.kind, StepKind::Hook);
    assert_eq!(failure.statements.len(), 1);
    assert_eq!(failure.statements[0].form, StatementForm::Mutate);
    assert_eq!(
        failure.statements[0].destroys,
        vec!["warehouse.public.staging_lock"]
    );

    let exit = step(&reading, "exit_hook");
    assert_eq!(exit.kind, StepKind::Hook);
    assert!(exit.statements.is_empty());
    assert!(exit.reads.is_empty());
    assert!(exit.creates.is_empty());
    assert!(exit.changes.is_empty());

    // Hooks remain excluded from `ProtocolReading::assets`.
    assert!(
        !reading.assets.iter().any(|a| a.name == "hook_tmp"
            || a.name == "build/hookout.csv"
            || a.name == "data/app.sqlite"),
        "hook assets must not enter ProtocolReading::assets: {:?}",
        reading.assets
    );
}

#[test]
fn read_sql_statements_supports_stripping_non_duckdb_dialects_and_unreadable_failures() {
    let sql = "\
LOAD httpfs;\n\
CREATE OR REPLACE TABLE a AS SELECT 1 AS x;\n\
COPY a TO 'Build/Out.csv' (HEADER);\n";
    let stmts = read_sql_statements(sql, "duckdb", &default_options()).unwrap();
    assert_eq!(stmts.len(), 3);
    assert_eq!(stmts[0].form, StatementForm::Session);
    assert_eq!(stmts[1].form, StatementForm::CreateOrReplace);
    assert_eq!(stmts[2].form, StatementForm::CopyTo);
    assert_eq!(stmts[2].file_destination.as_deref(), Some("Build/Out.csv"));

    // Byte ranges cut the file-writing statement cleanly in reverse order.
    let mut stripped = sql.to_string();
    for stmt in stmts.iter().rev().filter(|s| {
        matches!(
            s.form,
            StatementForm::CopyTo | StatementForm::ExportDatabase
        )
    }) {
        let (start, end) = stmt.byte_range.expect("byte range");
        stripped.replace_range(start..end, "");
    }
    assert_eq!(
        stripped.trim_end(),
        "LOAD httpfs;\nCREATE OR REPLACE TABLE a AS SELECT 1 AS x;"
    );

    // Empty / comment-only SQL yields no statements.
    assert!(
        read_sql_statements("-- only a comment\n   \n", "duckdb", &default_options())
            .unwrap()
            .is_empty()
    );

    // Unterminated / unparseable SQL fails closed with read_by == "nothing" and form == Other
    // without panicking, including unclosed parenthesised option groups.
    for malformed in [
        "COPY t TO 'unended",
        "EXPLAIN (",
        "EXPLAIN (;",
        "COPY t TO 'x.csv' (PARTITION_BY (",
    ] {
        let bad = read_sql_statements(malformed, "duckdb", &default_options()).unwrap();
        assert_eq!(bad.len(), 1, "{malformed:?}");
        assert_eq!(bad[0].read_by, "nothing", "{malformed:?}");
        assert_eq!(bad[0].form, StatementForm::Other, "{malformed:?}");
        assert!(bad[0].unread.is_some(), "{malformed:?}");
    }

    // Non-DuckDB engine uses sqlparser-rs in that dialect without invoking DuckDB.
    let pg = read_sql_statements(
        "SELECT DISTINCT ON (id) id FROM public.orders;",
        "postgres",
        &ReadOptions {
            duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
        },
    )
    .unwrap();
    assert_eq!(pg.len(), 1);
    assert_eq!(pg[0].read_by, "sqlparser");
    assert_eq!(pg[0].form, StatementForm::Query);
    assert_eq!(pg[0].reads, vec!["orders"]);
}

#[test]
fn hook_sql_path_containment_and_missing_file_warning_are_enforced() {
    // 1. Hook SQL path with `..` traversal is refused both without `inputs:` (directly in
    // `hook_reading`) and with top-level `inputs:` (before `validate_no_input_writes` reads
    // the outside file).
    let parent = tempfile::tempdir().unwrap();
    std::fs::write(
        parent.path().join("outside.sql"),
        "COPY (SELECT 1 AS x) TO 'build/parts/out.csv';\n",
    )
    .unwrap();
    for (label, inputs_block) in [
        ("without_inputs", ""),
        (
            "with_inputs",
            "inputs:\n  parts:\n    path: build/parts/\n    kind: directory\n",
        ),
    ] {
        let escape_dir = parent.path().join(format!("protocol_{label}"));
        std::fs::create_dir_all(&escape_dir).unwrap();
        write_protocol(
            &escape_dir,
            &format!(
                "\
name: hook_escape_{label}
{inputs_block}hooks:
  on_init:
    name: init_hook
    sql: ../outside.sql
steps:
  - name: ok
    command: echo ok
"
            ),
            &[],
        );
        let err = read_protocol(&escape_dir, &default_options())
            .expect_err(&format!(
                "{label}: hook SQL path escaping dir must be refused"
            ))
            .to_string();
        assert!(
            err.contains("outside") && !err.contains("inputs.parts"),
            "{label}: {err}"
        );
    }

    // 2. Hook SQL symlink pointing outside the Protocol directory is refused both without
    // and with top-level `inputs:`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("outside.sql");
        std::fs::write(&secret, "COPY (SELECT 1 AS x) TO 'build/parts/out.csv';\n").unwrap();

        for (label, inputs_block) in [
            ("without_inputs", ""),
            (
                "with_inputs",
                "inputs:\n  parts:\n    path: build/parts/\n    kind: directory\n",
            ),
        ] {
            let link_dir = tempfile::tempdir().unwrap();
            write_protocol(
                link_dir.path(),
                &format!(
                    "\
name: hook_symlink_escape_{label}
{inputs_block}hooks:
  on_init:
    name: init_hook
    sql: hooks/link.sql
steps:
  - name: ok
    command: echo ok
"
                ),
                &[],
            );
            std::fs::create_dir_all(link_dir.path().join("hooks")).unwrap();
            symlink(&secret, link_dir.path().join("hooks/link.sql")).unwrap();
            let err = read_protocol(link_dir.path(), &default_options())
                .expect_err(&format!(
                    "{label}: hook SQL symlink escaping dir must be refused"
                ))
                .to_string();
            assert!(
                err.contains("outside") && !err.contains("inputs.parts"),
                "{label}: {err}"
            );

            // `arc run` must also refuse the escaping hook SQL symlink even without `inputs:`.
            let run_db = tempfile::tempdir().unwrap();
            let run_out = Command::new(env!("CARGO_BIN_EXE_arc"))
                .current_dir(link_dir.path())
                .env("ARCFORM_DB_DIR", run_db.path())
                .arg("run")
                .output()
                .expect("spawn arc run on escaping hook symlink");
            assert!(
                !run_out.status.success(),
                "{label}: arc run must refuse escaping hook symlink"
            );
            let run_stderr = String::from_utf8_lossy(&run_out.stderr);
            assert!(
                run_stderr.contains("outside"),
                "{label}: arc run stderr: {run_stderr}"
            );
        }
    }

    // `arc run` must refuse traversal hook SQL paths (`../outside.sql`) BEFORE reading or
    // tokenising the outside file, even when `steps: []` or the file contains an unvetted
    // `INSTALL` statement, and `arc secrets check --runnable` must also refuse it.
    {
        let outer = tempfile::tempdir().unwrap();
        let proj = outer.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            outer.path().join("outside.sql"),
            "INSTALL unvetted_ext FROM community;\n",
        )
        .unwrap();
        write_protocol(
            &proj,
            "\
name: hook_run_traversal
connections:
  db:
    type: sqlite
    path: data/app.sqlite
hooks:
  on_init:
    name: init_hook
    sql: ../outside.sql
steps: []
",
            &[],
        );
        let run_db = tempfile::tempdir().unwrap();
        let run_out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&proj)
            .env("ARCFORM_DB_DIR", run_db.path())
            .arg("run")
            .output()
            .expect("spawn arc run on traversal hook");
        assert!(
            !run_out.status.success(),
            "arc run must refuse traversal hook path even with empty steps"
        );
        let run_stderr = String::from_utf8_lossy(&run_out.stderr);
        assert!(
            run_stderr.contains("outside") && !run_stderr.contains("unvetted_ext"),
            "arc run must refuse path before reading outside file: {run_stderr}"
        );

        let secrets_out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&proj)
            .args(["secrets", "check", "--runnable"])
            .output()
            .expect("spawn arc secrets check on traversal hook");
        assert!(
            !secrets_out.status.success(),
            "arc secrets check --runnable must refuse traversal hook path"
        );
        let secrets_stderr = String::from_utf8_lossy(&secrets_out.stderr);
        assert!(
            secrets_stderr.contains("outside"),
            "arc secrets check stderr: {secrets_stderr}"
        );
    }

    // 3. Missing hook SQL file inside the directory records a warning rather than silently
    // pretending the hook was empty.
    let missing_dir = tempfile::tempdir().unwrap();
    write_protocol(
        missing_dir.path(),
        "\
name: hook_missing
hooks:
  on_init:
    name: init_hook
    sql: hooks/missing.sql
steps:
  - name: ok
    command: echo ok
",
        &[],
    );
    let reading = read_protocol(missing_dir.path(), &default_options()).unwrap();
    assert!(
        reading
            .warnings
            .iter()
            .any(|w| w.contains("hooks/missing.sql")),
        "missing hook SQL must emit a warning: {:?}",
        reading.warnings
    );
}

#[test]
fn producer_case_wins_for_as_written_when_reader_uses_different_case() {
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "\
name: producer_case_wins
steps:
  - name: export
    sql: models/export.sql
  - name: read_back
    sql: models/read_back.sql
",
        &[
            (
                "models/export.sql",
                "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id;\n\
                 COPY orders TO 'Build/OrdersOut.csv' (HEADER);\n",
            ),
            (
                "models/read_back.sql",
                "CREATE OR REPLACE TABLE copy_back AS SELECT * FROM read_csv('build/ordersout.csv');\n",
            ),
        ],
    );
    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    let csv = asset(&reading, "build/ordersout.csv");
    assert_eq!(csv.as_written.as_deref(), Some("Build/OrdersOut.csv"));
}

#[test]
fn explain_analyze_and_show_tables_stay_refused_as_check_queries() {
    for (label, sql, opts) in [
        (
            "explain_analyze_duckdb",
            "EXPLAIN ANALYZE SELECT * FROM orders;\n",
            default_options(),
        ),
        (
            "explain_analyze_sqlparser",
            "EXPLAIN ANALYZE SELECT * FROM orders;\n",
            ReadOptions {
                duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
            },
        ),
        (
            "show_tables_sqlparser",
            "SHOW TABLES;\n",
            ReadOptions {
                duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
            },
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_protocol(
            dir.path(),
            "\
name: bad_check_form
steps:
  - name: load
    sql: models/load.sql
  - name: bad_check
    check: checks/bad.sql
    risk: bad rows
",
            &[
                (
                    "models/load.sql",
                    "CREATE TABLE orders AS SELECT 1 AS id;\n",
                ),
                ("checks/bad.sql", sql),
            ],
        );
        let err = read_protocol(dir.path(), &opts)
            .expect_err(&format!("{label}: must be refused as check query"))
            .to_string();
        assert!(err.contains("bad_check"), "{label}: {err}");
    }
}

#[test]
fn special_string_literals_in_copy_and_export_refuse_declared_inputs() {
    for (label, sql) in [
        ("escape_string", "COPY orders TO E'build/raw/out.csv';\n"),
        ("dollar_quote", "COPY orders TO $$build/raw/out.csv$$;\n"),
        (
            "continued_string",
            "COPY orders TO 'build/raw/'\n'out.csv';\n",
        ),
        (
            "export_dollar_quote",
            "EXPORT DATABASE $$build/raw/dump$$;\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_protocol(
            dir.path(),
            "\
name: special_literals
inputs:
  raw:
    path: build/raw/
    kind: directory
steps:
  - name: load
    sql: models/load.sql
  - name: bad_out
    sql: models/bad.sql
",
            &[
                (
                    "models/load.sql",
                    "CREATE TABLE orders AS SELECT 1 AS id;\n",
                ),
                ("models/bad.sql", sql),
            ],
        );
        let err = read_protocol(dir.path(), &default_options())
            .expect_err(&format!("{label}: write under inputs.raw must be refused"))
            .to_string();
        assert!(
            err.contains("bad_out") && err.contains("inputs.raw"),
            "{label}: {err}"
        );
    }
}

#[test]
fn deep_explain_analyze_chain_does_not_overflow_stack() {
    let deep = format!("{}SELECT 1;", "EXPLAIN ANALYZE ".repeat(500));
    for (label, opts) in [
        ("duckdb", default_options()),
        (
            "sqlparser",
            ReadOptions {
                duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
            },
        ),
    ] {
        let stmts = read_sql_statements(&deep, "duckdb", &opts).unwrap();
        assert_eq!(stmts.len(), 1, "{label}");
        assert_eq!(stmts[0].form, StatementForm::Other, "{label}");
        assert_eq!(stmts[0].read_by, "nothing", "{label}");
    }
}

#[test]
fn malformed_copy_and_pivot_groups_fail_closed_without_panicking() {
    for sql in [
        "COPY ) TO",
        "COPY ) TO 'x.csv'",
        "COPY ) TO STDOUT",
        "COPY ) TO expr",
        "COPY (SELECT 1",
        "PIVOT",
        "UNPIVOT",
        "PIVOT )",
        "PIVOT (SELECT 1",
    ] {
        let stmts = read_sql_statements(sql, "duckdb", &default_options()).unwrap();
        assert_eq!(stmts.len(), 1, "{sql}");
        assert_eq!(stmts[0].form, StatementForm::Other, "{sql}");
        assert_eq!(stmts[0].read_by, "nothing", "{sql}");
    }
}

#[test]
fn export_database_named_connection_tracks_dependency_and_local_export_reruns() {
    // 1. `EXPORT DATABASE archive TO 'build/export'` records the named connection as a read
    // without pulling in unrelated connections.
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "\
name: export_conn
connections:
  archive:
    type: duckdb
    path: data/Archive.duckdb
  other:
    type: postgres
    host: db.example.com
steps:
  - name: dump_archive
    sql: models/dump.sql
",
        &[(
            "models/dump.sql",
            "EXPORT DATABASE archive TO 'Build/ArchiveDump';\n",
        )],
    );
    let reading = read_protocol(dir.path(), &default_options()).unwrap();
    let dump = step(&reading, "dump_archive");
    assert_eq!(dump.reads, vec!["data/archive.duckdb"]);
    assert_eq!(dump.creates, vec!["build/archivedump"]);
    assert_eq!(dump.statements[0].form, StatementForm::ExportDatabase);
    assert_eq!(
        dump.statements[0].file_destination.as_deref(),
        Some("Build/ArchiveDump")
    );

    // 2. A mixed `INSERT` + `EXPORT DATABASE 'build/exported'` step skips on an unchanged
    // second run (no duplicate insert), refreshes when an earlier table rebuilds, and
    // propagates staleness to a downstream step reading `build/exported/t.csv` in the same run.
    let run_root = tempfile::tempdir().unwrap();
    let project = run_root.path().join("project");
    let db_dir = run_root.path().join("db");
    std::fs::create_dir_all(&project).unwrap();
    write_protocol(
        &project,
        "\
name: export_staleness
steps:
  - name: make_t
    sql: models/make_t.sql
  - name: make_log
    sql: models/make_log.sql
  - name: export_db
    sql: models/export_db.sql
  - name: consume_export
    sql: models/consume_export.sql
",
        &[
            (
                "models/make_t.sql",
                "CREATE OR REPLACE TABLE t AS SELECT 1 AS v;\n",
            ),
            (
                "models/make_log.sql",
                "CREATE OR REPLACE TABLE run_log (n INTEGER);\n",
            ),
            (
                "models/export_db.sql",
                "INSERT INTO run_log VALUES (1);\n\
                 EXPORT DATABASE 'build/exported' (FORMAT csv);\n",
            ),
            (
                "models/consume_export.sql",
                "CREATE OR REPLACE TABLE summary AS SELECT * FROM read_csv('build/exported/t.csv');\n\
                 COPY summary TO 'build/summary.csv' (HEADER);\n",
            ),
        ],
    );
    let run_arc = || {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&project)
            .env("ARCFORM_DB_DIR", &db_dir)
            .arg("run")
            .output()
            .expect("spawn arc run");
        assert!(
            out.status.success(),
            "arc run failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    };
    run_arc();
    let csv_path = project.join("build/exported/t.csv");
    let log_csv_path = project.join("build/exported/run_log.csv");
    let summary_csv_path = project.join("build/summary.csv");
    assert!(
        std::fs::read_to_string(&csv_path).unwrap().contains('1'),
        "initial export must contain row 1"
    );
    assert_eq!(
        std::fs::read_to_string(&log_csv_path)
            .unwrap()
            .lines()
            .count(),
        2,
        "initial run_log must have header + 1 row"
    );
    assert!(
        std::fs::read_to_string(&summary_csv_path)
            .unwrap()
            .contains('1'),
        "initial downstream summary must contain 1"
    );

    // Unchanged second run: `export_db` must skip, leaving `run_log` with 1 row (not 2).
    run_arc();
    assert_eq!(
        std::fs::read_to_string(&log_csv_path)
            .unwrap()
            .lines()
            .count(),
        2,
        "unchanged second run must skip mixed INSERT + EXPORT DATABASE step"
    );

    // Edit the earlier table step; `export_db` must re-run and export `42`, AND
    // `consume_export` (reading `build/exported/t.csv`) must re-run in the same run.
    std::fs::write(
        project.join("models/make_t.sql"),
        "CREATE OR REPLACE TABLE t AS SELECT 42 AS v;\n",
    )
    .unwrap();
    run_arc();
    assert!(
        std::fs::read_to_string(&csv_path).unwrap().contains("42"),
        "rebuilding an earlier table must refresh EXPORT DATABASE output"
    );
    assert!(
        std::fs::read_to_string(&summary_csv_path)
            .unwrap()
            .contains("42"),
        "downstream reader of a file inside an exported directory must refresh in the same run"
    );

    // Edit a macro-only step (`CREATE OR REPLACE MACRO`); `export_db` must still refresh
    // `schema.sql` with the updated macro definition, AND an earlier step reading a file
    // under a later-produced directory still re-runs when that file is edited.
    let macro_root = tempfile::tempdir().unwrap();
    let macro_proj = macro_root.path().join("project");
    let macro_db = macro_root.path().join("db");
    std::fs::create_dir_all(macro_proj.join("data")).unwrap();
    std::fs::write(macro_proj.join("data/seed.csv"), "v\n10\n").unwrap();
    write_protocol(
        &macro_proj,
        "\
name: export_macro_and_later_dir
steps:
  - name: read_seed
    sql: models/read_seed.sql
  - name: define_macro
    sql: models/define_macro.sql
  - name: export_db
    sql: models/export_db.sql
",
        &[
            (
                "models/read_seed.sql",
                "CREATE OR REPLACE TABLE seeded AS SELECT * FROM read_csv('data/seed.csv');\n\
                 COPY seeded TO 'build/seeded.csv' (HEADER);\n",
            ),
            (
                "models/define_macro.sql",
                "CREATE OR REPLACE MACRO scale_v(x) AS x * 2;\n",
            ),
            (
                "models/export_db.sql",
                "EXPORT DATABASE 'data' (FORMAT csv);\n",
            ),
        ],
    );
    let run_macro = || {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&macro_proj)
            .env("ARCFORM_DB_DIR", &macro_db)
            .arg("run")
            .output()
            .expect("spawn arc run on macro export");
        assert!(
            out.status.success(),
            "arc run failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    };
    run_macro();
    let schema_path = macro_proj.join("data/schema.sql");
    assert!(
        std::fs::read_to_string(&schema_path)
            .unwrap()
            .contains("* 2"),
        "initial schema.sql must contain initial macro body"
    );

    // Editing the macro-only step must refresh `data/schema.sql`.
    std::fs::write(
        macro_proj.join("models/define_macro.sql"),
        "CREATE OR REPLACE MACRO scale_v(x) AS x * 9;\n",
    )
    .unwrap();
    run_macro();
    assert!(
        std::fs::read_to_string(&schema_path)
            .unwrap()
            .contains("* 9"),
        "editing an earlier macro step must refresh EXPORT DATABASE schema.sql"
    );

    // Editing `data/seed.csv` (read by `read_seed` BEFORE `export_db` writes `data/`) must
    // still re-run `read_seed` and refresh `build/seeded.csv`.
    std::fs::write(macro_proj.join("data/seed.csv"), "v\n77\n").unwrap();
    run_macro();
    assert!(
        std::fs::read_to_string(macro_proj.join("build/seeded.csv"))
            .unwrap()
            .contains("77"),
        "editing a file read before a later directory producer must invalidate the earlier step"
    );
}

#[test]
fn unresolved_dynamic_file_writes_refused_with_inputs_and_in_protocol_tests() {
    // 1. A dynamic COPY destination is refused when the Protocol declares `inputs:`, while
    // `COPY ... TO STDOUT` remains allowed.
    let dir = tempfile::tempdir().unwrap();
    write_protocol(
        dir.path(),
        "\
name: dynamic_copy_with_inputs
inputs:
  raw:
    path: raw/
    kind: directory
steps:
  - name: make_orders
    sql: models/make.sql
  - name: dyn_copy
    sql: models/dyn_copy.sql
",
        &[
            (
                "models/make.sql",
                "CREATE TABLE orders AS SELECT 1 AS id;\n",
            ),
            (
                "models/dyn_copy.sql",
                "SET VARIABLE out_path = 'raw/out.csv';\n\
                 COPY orders TO (getvariable('out_path'));\n",
            ),
        ],
    );
    let err = read_protocol(dir.path(), &default_options())
        .expect_err("dynamic COPY must be refused when inputs: is declared")
        .to_string();
    assert!(
        err.contains("dyn_copy") && err.contains("statically"),
        "{err}"
    );

    std::fs::write(
        dir.path().join("models/dyn_copy.sql"),
        "COPY orders TO STDOUT;\n",
    )
    .unwrap();
    read_protocol(dir.path(), &default_options())
        .expect("COPY TO STDOUT must stay allowed under declared inputs:");

    // 2. `arc test` refuses a kept step whose dynamic COPY target cannot be guaranteed
    // inside the Protocol folder.
    let test_dir = tempfile::tempdir().unwrap();
    write_protocol(
        test_dir.path(),
        "\
name: dynamic_copy_test
steps:
  - name: make_orders
    sql: models/make.sql
  - name: dyn_copy
    sql: models/dyn_copy.sql
",
        &[
            (
                "models/make.sql",
                "CREATE TABLE orders AS SELECT 1 AS id;\n",
            ),
            (
                "models/dyn_copy.sql",
                "SET VARIABLE out_path = '../escaped.csv';\n\
                 COPY orders TO (getvariable('out_path'));\n",
            ),
            (
                "tests.yaml",
                "- name: smoke\n  risk: writes outside folder\n",
            ),
        ],
    );
    let test_db = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(test_dir.path())
        .env("ARCFORM_DB_DIR", test_db.path())
        .arg("test")
        .output()
        .expect("spawn arc test on dynamic COPY");
    assert!(
        !out.status.success(),
        "arc test must refuse unresolved dynamic COPY write"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("dyn_copy") && combined.contains("statically"),
        "{combined}"
    );
}

#[test]
fn select_into_exists_dynamic_calls_drop_index_and_per_verb_local_connections() {
    // 1. PostgreSQL `SELECT ... INTO` reports Create + target and is refused in check steps.
    let pg_stmts = read_sql_statements(
        "SELECT id INTO new_orders FROM orders;",
        "postgres",
        &ReadOptions {
            duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
        },
    )
    .unwrap();
    assert_eq!(pg_stmts.len(), 1);
    assert_eq!(pg_stmts[0].form, StatementForm::Create);
    assert_eq!(pg_stmts[0].creates, vec!["new_orders"]);
    assert_eq!(pg_stmts[0].reads, vec!["orders"]);

    let pg_dir = tempfile::tempdir().unwrap();
    write_protocol(
        pg_dir.path(),
        "\
name: pg_select_into_check
connections:
  pg:
    type: postgres
    host: db.example.com
steps:
  - name: bad_check
    connection: pg
    check: checks/bad.sql
    risk: writes table
",
        &[("checks/bad.sql", "SELECT id INTO new_orders FROM orders;\n")],
    );
    let err = read_protocol(pg_dir.path(), &default_options())
        .expect_err("PostgreSQL SELECT INTO in check step must be refused")
        .to_string();
    assert!(err.contains("bad_check"), "{err}");

    // 2. Dynamic calls inside EXISTS and scalar subqueries, nested CTE scoping inside
    // expression subqueries, EXPLAIN (ANALYZE), DESCRIBE/DESC <query>, and DROP INDEX
    // non-destroy agree across both DuckDB and sqlparser-rs readers.
    let parity_sql = "\
SELECT 1 WHERE EXISTS (SELECT * FROM query_table('orders'));\n\
SELECT (SELECT count(*) FROM query('SELECT 1'));\n\
DROP INDEX IF EXISTS idx_orders;\n\
SELECT (WITH c AS (SELECT * FROM b) SELECT (SELECT count(*) FROM c));\n\
SELECT * FROM a WHERE EXISTS (WITH c AS (SELECT * FROM b) SELECT 1 FROM c WHERE EXISTS (SELECT 1 FROM c));\n\
EXPLAIN (ANALYZE) COPY orders TO 'Build/Out.csv';\n\
EXPLAIN (ANALYZE false) COPY orders TO 'Build/NoOp.csv';\n\
DESCRIBE SELECT * FROM orders;\n\
DESC SELECT * FROM orders;\n";
    for (label, opts) in [
        ("duckdb", default_options()),
        (
            "sqlparser",
            ReadOptions {
                duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
            },
        ),
    ] {
        let stmts = read_sql_statements(parity_sql, "duckdb", &opts).unwrap();
        assert_eq!(stmts.len(), 9, "{label}");
        assert!(
            stmts[0].dynamic_table_calls,
            "{label}: EXISTS query_table must flag dynamic_table_calls"
        );
        assert!(
            stmts[1].dynamic_table_calls,
            "{label}: scalar subquery query() must flag dynamic_table_calls"
        );
        assert_eq!(stmts[2].form, StatementForm::Mutate, "{label}");
        assert!(
            stmts[2].destroys.is_empty(),
            "{label}: DROP INDEX must not populate destroys: {:?}",
            stmts[2].destroys
        );
        assert_eq!(
            stmts[3].reads,
            vec!["b"],
            "{label}: nested CTE inside scalar subquery must not leak into reads"
        );
        assert_eq!(
            stmts[4].reads,
            vec!["a", "b"],
            "{label}: nested CTE inside EXISTS subquery must not leak into reads"
        );
        assert_eq!(stmts[5].form, StatementForm::CopyTo, "{label}");
        assert_eq!(stmts[5].reads, vec!["orders"], "{label}");
        assert_eq!(stmts[5].creates, vec!["Build/Out.csv"], "{label}");
        assert_eq!(
            stmts[5].file_destination.as_deref(),
            Some("Build/Out.csv"),
            "{label}"
        );
        assert_eq!(stmts[6].form, StatementForm::Session, "{label}");
        assert!(stmts[6].creates.is_empty(), "{label}");
        assert_eq!(stmts[6].file_destination, None, "{label}");
        assert_eq!(stmts[7].form, StatementForm::Query, "{label}");
        assert_eq!(stmts[7].reads, vec!["orders"], "{label}");
        assert_eq!(stmts[8].form, StatementForm::Query, "{label}");
        assert_eq!(stmts[8].reads, vec!["orders"], "{label}");
    }

    // EXPLAIN (ANALYZE) COPY into a declared input path is refused under sqlparser fallback too.
    let explain_input_dir = tempfile::tempdir().unwrap();
    write_protocol(
        explain_input_dir.path(),
        "\
name: explain_input_write
inputs:
  raw:
    path: raw/
    kind: directory
steps:
  - name: make_orders
    sql: models/make.sql
  - name: bad_explain
    sql: models/bad.sql
",
        &[
            (
                "models/make.sql",
                "CREATE TABLE orders AS SELECT 1 AS id;\n",
            ),
            (
                "models/bad.sql",
                "EXPLAIN (ANALYZE) COPY orders TO 'raw/out.csv';\n",
            ),
        ],
    );
    let err = read_protocol(
        explain_input_dir.path(),
        &ReadOptions {
            duckdb: Some(PathBuf::from("/nonexistent/duckdb")),
        },
    )
    .expect_err("EXPLAIN (ANALYZE) COPY into inputs.raw must be refused under sqlparser fallback")
    .to_string();
    assert!(
        err.contains("bad_explain") && err.contains("inputs.raw"),
        "{err}"
    );

    // 3. Per-verb qualified tables on one writable local SQLite connection stay distinct
    // in StatementReading while the step keeps file-level reads/changes.
    let hook_dir = tempfile::tempdir().unwrap();
    write_protocol(
        hook_dir.path(),
        "\
name: local_conn_per_verb
connections:
  app:
    type: sqlite
    path: data/app.sqlite
    read_only: false
hooks:
  on_success:
    name: sync_hook
    sql: hooks/sync.sql
steps:
  - name: ok
    command: echo ok
",
        &[(
            "hooks/sync.sql",
            "INSERT INTO app.audit SELECT * FROM app.items;\n\
             CREATE TABLE app.snapshot AS SELECT * FROM app.items;\n\
             DROP TABLE app.stale;\n",
        )],
    );
    let reading = read_protocol(hook_dir.path(), &default_options()).unwrap();
    let hook = step(&reading, "sync_hook");
    assert_eq!(hook.reads, vec!["data/app.sqlite"]);
    assert_eq!(hook.changes, vec!["data/app.sqlite"]);

    assert_eq!(hook.statements[0].reads, vec!["app.items"]);
    assert_eq!(hook.statements[0].changes, vec!["app.audit"]);
    assert!(hook.statements[0].creates.is_empty());
    assert!(hook.statements[0].destroys.is_empty());

    assert_eq!(hook.statements[1].reads, vec!["app.items"]);
    assert_eq!(hook.statements[1].creates, vec!["app.snapshot"]);
    assert!(hook.statements[1].changes.is_empty());
    assert!(hook.statements[1].destroys.is_empty());

    assert!(hook.statements[2].reads.is_empty());
    assert!(hook.statements[2].creates.is_empty());
    assert!(hook.statements[2].changes.is_empty());
    assert_eq!(hook.statements[2].destroys, vec!["app.stale"]);
}
