//! Rewriting a recorded step's SQL in place.

use super::*;

// ------------------------------------------ rewriting a SQL step in place

/// The shop of two tables with a third step, `big`, recorded from a filter
/// of `orders`, and the history store the tests rewrite through.
fn shop_with_a_filter(root: &Path) -> (PathBuf, crate::history::LocalHistory) {
    let dir = root.join("shop");
    shop_of_two_tables(&dir);
    let history = crate::history::LocalHistory::at_root(root.join("history"));
    let request = SqlRequest {
        sql: "SELECT * FROM orders WHERE id > 0",
        name: "big",
        description: Some("Orders worth keeping."),
        stage: None,
        group: None,
        tags: &[],
    };
    let recorded = record_sql(&dir, &request, &history).unwrap();
    assert_eq!(recorded.model, Path::new("models/03_big.sql"));
    (dir, history)
}

fn model_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("models/03_big.sql")).unwrap()
}

#[test]
fn a_filter_rewritten_as_another_filter_stays_the_operations_step() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let manifest = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();

    let rewritten =
        rewrite_sql(&dir, "big", "SELECT * FROM orders WHERE id > 10", &history).unwrap();
    assert_eq!(rewritten.model, Path::new("models/03_big.sql"));
    assert_eq!(
        rewritten.operation,
        Some((FILTER_ROWS, Some("orders".to_string())))
    );
    assert!(rewritten.changed);

    let model = model_of(&dir);
    assert!(sql_is_generated(&model), "{model}");
    let read = read_step(&dir, "big").unwrap();
    assert_eq!(read["operation"], FILTER_ROWS);
    assert_eq!(read["arguments"]["where"], "id > 10");
    assert_eq!(read["as_recorded"], true);
    assert_eq!(
        std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest,
        "the manifest is not touched"
    );
}

#[test]
fn an_edit_past_the_operation_drops_the_header_and_keeps_the_step_in_place() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let manifest = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();
    // The whole file as an editor holds it, edited past a filter.
    let edited = model_of(&dir).replace("id > 0;", "id > 0\nORDER BY id DESC;");

    let rewritten = rewrite_sql(&dir, "big", &edited, &history).unwrap();
    assert_eq!(rewritten.operation, None);
    let model = model_of(&dir);
    assert!(!sql_is_generated(&model), "{model}");
    assert!(!model.contains(OPERATION_RECORD), "{model}");
    assert!(
        model.starts_with("CREATE OR REPLACE TABLE \"big\" AS\nSELECT *\nFROM orders\n"),
        "{model}"
    );
    assert!(model.contains("ORDER BY id DESC"), "{model}");
    assert_eq!(
        read_step(&dir, "big").unwrap()["operation"],
        serde_json::Value::Null
    );
    assert_eq!(
        std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest
    );
    let loaded = Manifest::load(&dir).unwrap();
    let names: Vec<&str> = loaded
        .top_level_steps()
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["orders", "customers", "big"]);

    // The analyst's file sent back as it stands is the same bytes again.
    let again = rewrite_sql(&dir, "big", &model, &history).unwrap();
    assert!(!again.changed);
    assert_eq!(model_of(&dir), model);
}

#[test]
fn the_generated_file_sent_back_unchanged_writes_and_records_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let model = model_of(&dir);
    let file = dir.join("models/03_big.sql");
    let entries = history.entries_for_file(&file).unwrap().len();

    let rewritten = rewrite_sql(&dir, "big", &model, &history).unwrap();
    assert!(!rewritten.changed);
    assert_eq!(
        rewritten.operation,
        Some((FILTER_ROWS, Some("orders".to_string())))
    );
    assert_eq!(model_of(&dir), model);
    assert_eq!(history.entries_for_file(&file).unwrap().len(), entries);
}

#[test]
fn an_unchanged_model_of_an_operation_arc_reads_no_statement_as_keeps_its_header() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    shop_of_two_tables(&dir);
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let arguments = arguments(serde_json::json!({ "order_by": "id DESC" }));
    let request = OperationRequest {
        long_name: SORT_ROWS,
        on: Some("orders"),
        reads: &serde_json::Map::new(),
        name: "sorted",
        arguments: &arguments,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    };
    let recorded = record_operation(&dir, &request, &history).unwrap();
    let file = dir.join(&recorded.model);
    let model = std::fs::read_to_string(&file).unwrap();
    let entries = history.entries_for_file(&file).unwrap().len();

    let rewritten = rewrite_sql(&dir, "sorted", &model, &history).unwrap();
    assert!(!rewritten.changed);
    assert_eq!(
        rewritten.operation,
        Some((SORT_ROWS, Some("orders".to_string())))
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), model);
    assert_eq!(history.entries_for_file(&file).unwrap().len(), entries);
    assert_eq!(read_step(&dir, "sorted").unwrap()["as_recorded"], true);
}

#[test]
fn a_script_of_several_statements_is_written_as_typed() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let script = "CREATE OR REPLACE MACRO doubled(x) AS x * 2;\n\
                      SET VARIABLE floor = 5;\n\
                      CREATE OR REPLACE TABLE \"big\" AS\n\
                      SELECT doubled(id) AS id FROM orders WHERE id > getvariable('floor');";

    let rewritten = rewrite_sql(&dir, "big", script, &history).unwrap();
    assert_eq!(rewritten.operation, None);
    assert_eq!(model_of(&dir), format!("{script}\n"));
}

#[test]
fn a_rewrite_keeps_the_text_it_replaces_in_the_files_history() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let file = dir.join("models/03_big.sql");
    let analyst = "-- kept by hand\nSELECT id FROM orders ORDER BY id";
    rewrite_sql(&dir, "big", analyst, &history).unwrap();
    let written = model_of(&dir);

    rewrite_sql(&dir, "big", "SELECT * FROM orders WHERE id > 3", &history).unwrap();
    let entries = history.entries_for_file(&file).unwrap();
    let texts: Vec<String> = entries
        .iter()
        .map(|entry| history.read_for_file(&file, &entry.id).unwrap())
        .collect();
    assert!(texts.contains(&written), "{texts:#?}");
}

#[test]
fn a_rewrite_is_refused_with_the_protocol_untouched() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let manifest = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();
    let model = model_of(&dir);
    let refusal = |step: &str, sql: &str| {
        rewrite_sql(&dir, step, sql, &history)
            .expect_err("refused")
            .to_string()
    };

    let err = refusal("big", "SELEC * FROM orders");
    assert!(err.contains("cannot parse"), "{err}");
    let err = refusal("big", "-- only a comment");
    assert!(err.contains("cannot parse"), "{err}");
    let err = refusal("missing", "SELECT 1");
    assert!(err.contains("no step named `missing`"), "{err}");
    let err = refusal("big", "SELECT * FROM nowhere WHERE id > 1");
    assert!(err.contains("`nowhere`"), "{err}");
    let err = refusal("big", "SELECT * FROM big WHERE id > 1");
    assert!(
        err.contains("no step before it") && err.contains("`big`"),
        "{err}"
    );
    let err = refusal("orders", "SELECT * FROM customers WHERE id > 1");
    assert!(err.contains("`customers`"), "{err}");
    let err = refusal(
        "big",
        "-- generated: a\n-- generated: b\nSELECT 1;\nSELECT 2;",
    );
    assert!(err.contains(GENERATED_MARKER), "{err}");

    assert_eq!(
        std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest
    );
    assert_eq!(model_of(&dir), model);
}

/// The shop of two tables with a check step, `unique_ids`, and a measure
/// step, `order_count`, each reading `orders`, and the history store.
fn shop_with_a_check_and_a_measure(root: &Path) -> (PathBuf, crate::history::LocalHistory) {
    let dir = root.join("shop");
    shop_of_two_tables(&dir);
    std::fs::create_dir_all(dir.join("checks")).unwrap();
    std::fs::create_dir_all(dir.join("measures")).unwrap();
    let mut manifest = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    manifest.push_str(
        "  - name: unique_ids\n    check: checks/unique_ids.sql\n    \
             risk: An order counted twice.\n  \
             - name: order_count\n    measure: measures/order_count.sql\n",
    );
    std::fs::write(dir.join(MANIFEST_FILENAME), manifest).unwrap();
    std::fs::write(
        dir.join("checks/unique_ids.sql"),
        "SELECT id FROM orders GROUP BY id HAVING count(*) > 1;\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("measures/order_count.sql"),
        "SELECT count(*) AS orders FROM orders;\n",
    )
    .unwrap();
    let history = crate::history::LocalHistory::at_root(root.join("history"));
    (dir, history)
}

#[test]
fn a_check_and_a_measure_are_rewritten_in_place_as_typed() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_check_and_a_measure(root.path());
    let manifest = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();

    for (step, kind, file, sql) in [
        (
            "unique_ids",
            "check",
            "checks/unique_ids.sql",
            // A filter arc would read as an operation in a `sql:` step stays
            // the analyst's query here: no header, no table line.
            "-- ids below one\nSELECT * FROM orders WHERE id < 1",
        ),
        (
            "order_count",
            "measure",
            "measures/order_count.sql",
            "SELECT count(*) AS orders, max(id) AS top FROM orders;\n",
        ),
    ] {
        let path = dir.join(file);
        let before = std::fs::read_to_string(&path).unwrap();
        let rewritten = rewrite_sql(&dir, step, sql, &history).unwrap();
        assert_eq!(rewritten.model, Path::new(file));
        assert_eq!(rewritten.operation, None);
        assert_eq!(rewritten.query_kind, Some(kind));
        assert!(rewritten.changed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), sql);

        // The text it replaced is in the file's history.
        let texts: Vec<String> = history
            .entries_for_file(&path)
            .unwrap()
            .iter()
            .map(|entry| history.read_for_file(&path, &entry.id).unwrap())
            .collect();
        assert!(texts.contains(&before), "{texts:#?}");

        // Sent back unchanged, it writes nothing.
        let entries = history.entries_for_file(&path).unwrap().len();
        let again = rewrite_sql(&dir, step, sql, &history).unwrap();
        assert!(!again.changed);
        assert_eq!(again.operation, None);
        assert_eq!(history.entries_for_file(&path).unwrap().len(), entries);
    }

    // The steps keep their names, kinds and places.
    assert_eq!(
        std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest
    );
    let loaded = Manifest::load(&dir).unwrap();
    let names: Vec<&str> = loaded
        .top_level_steps()
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["orders", "customers", "unique_ids", "order_count"]);
}

#[test]
fn a_check_or_measure_rewrite_that_is_not_one_query_is_refused_untouched() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_check_and_a_measure(root.path());
    let check = std::fs::read_to_string(dir.join("checks/unique_ids.sql")).unwrap();
    let measure = std::fs::read_to_string(dir.join("measures/order_count.sql")).unwrap();
    let refusal = |step: &str, sql: &str| {
        rewrite_sql(&dir, step, sql, &history)
            .expect_err("refused")
            .to_string()
    };

    let err = refusal("unique_ids", "SELECT 1; SELECT 2;");
    assert!(
        err.contains("is a check") && err.contains("2 statements"),
        "{err}"
    );
    let err = refusal("unique_ids", "CREATE TABLE t AS SELECT 1");
    assert!(err.contains("not a query"), "{err}");
    let err = refusal("order_count", "SELEC count(*) FROM orders");
    assert!(
        err.contains("is a measure") && err.contains("the measure is not valid SQL"),
        "{err}"
    );
    let err = refusal("order_count", "-- only a comment");
    assert!(err.contains("no SQL statement"), "{err}");

    assert_eq!(
        std::fs::read_to_string(dir.join("checks/unique_ids.sql")).unwrap(),
        check
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("measures/order_count.sql")).unwrap(),
        measure
    );
}

#[test]
fn a_check_file_outside_the_folder_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(dir.join("checks")).unwrap();
    let outside = root.path().join("outside.sql");
    std::fs::write(&outside, "SELECT 1;\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, dir.join("checks/linked.sql")).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "name: p\nsteps:\n  - name: escapes\n    check: ../outside.sql\n    risk: r\n  \
             - name: linked\n    measure: checks/linked.sql\n",
    )
    .unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let refusal = |step: &str| {
        rewrite_sql(&dir, step, "SELECT 2", &history)
            .expect_err("refused")
            .to_string()
    };
    assert!(refusal("escapes").contains("outside the Protocol folder"));
    #[cfg(unix)]
    assert!(refusal("linked").contains("outside the Protocol folder"));
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "SELECT 1;\n");
}

#[test]
fn a_step_whose_file_is_the_spec_is_refused_with_the_spec_untouched() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(dir.join("models")).unwrap();
    let manifest = "name: p\nsteps:\n  - name: count\n    measure: arcform.yaml\n  \
                        - name: model\n    sql: arcform.yaml\n  \
                        - name: log\n    measure: protocol-versions.jsonl\n  \
                        - name: old_log\n    check: arcform-log.txt\n    risk: r\n";
    std::fs::write(dir.join(MANIFEST_FILENAME), manifest).unwrap();
    let log = "{\"line\":1}\n";
    std::fs::write(dir.join("protocol-versions.jsonl"), log).unwrap();
    std::fs::write(dir.join("arcform-log.txt"), log).unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    for step in ["count", "model", "log", "old_log"] {
        let err = rewrite_sql(&dir, step, "SELECT 1", &history)
            .expect_err("refused")
            .to_string();
        assert!(err.contains("does not write SQL over a spec"), "{err}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest
    );
    for kept in ["protocol-versions.jsonl", "arcform-log.txt"] {
        assert_eq!(std::fs::read_to_string(dir.join(kept)).unwrap(), log);
    }

    // A nested Protocol's spec and log are refused too.
    let child = dir.join("child");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::write(child.join(MANIFEST_FILENAME), "name: child\nsteps: []\n").unwrap();
    std::fs::write(child.join("protocol-versions.jsonl"), log).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "name: p\nsteps:\n  - name: spec\n    measure: child/arcform.yaml\n  \
             - name: log\n    measure: child/protocol-versions.jsonl\n",
    )
    .unwrap();
    for step in ["spec", "log"] {
        let err = rewrite_sql(&dir, step, "SELECT 1", &history)
            .expect_err("refused")
            .to_string();
        assert!(err.contains("does not write SQL over a spec"), "{err}");
    }
    assert_eq!(
        std::fs::read_to_string(child.join(MANIFEST_FILENAME)).unwrap(),
        "name: child\nsteps: []\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.join("protocol-versions.jsonl")).unwrap(),
        log
    );
}

#[cfg(unix)]
#[test]
fn a_rewrite_leaves_a_linked_version_log_and_its_target_alone() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_check_and_a_measure(root.path());
    let outside = root.path().join("outside.jsonl");
    std::fs::write(&outside, "kept\n").unwrap();
    let log = dir.join(crate::history::VERSIONS_FILENAME);
    let _ = std::fs::remove_file(&log);
    std::os::unix::fs::symlink(&outside, &log).unwrap();
    // A FIFO under the old name would block any read of it forever.
    let fifo = dir.join(crate::history::OLD_VERSIONS_FILENAME);
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.is_ok_and(|s| s.success()), "mkfifo");

    rewrite_sql(&dir, "order_count", "SELECT 2 AS two", &history).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("measures/order_count.sql")).unwrap(),
        "SELECT 2 AS two"
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept\n");
    assert!(
        std::fs::symlink_metadata(&log)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn a_check_malformed_in_every_dialect_the_protocol_declares_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_check_and_a_measure(root.path());
    let manifest = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        format!(
            "{manifest}connections:\n  app:\n    type: postgres\n    host: localhost\n    \
                 database: app\n"
        ),
    )
    .unwrap();
    let check = dir.join("checks/unique_ids.sql");
    let before = std::fs::read_to_string(&check).unwrap();

    let err = rewrite_sql(&dir, "unique_ids", "SELECT sum(1 + ) FROM orders", &history)
        .expect_err("refused")
        .to_string();
    assert!(err.contains("is a check"), "{err}");
    assert_eq!(std::fs::read_to_string(&check).unwrap(), before);
    assert!(history.entries_for_file(&check).unwrap().is_empty());

    let err = rewrite_sql(
        &dir,
        "unique_ids",
        "WITH x AS (SELECT 1) DELETE FROM orders",
        &history,
    )
    .expect_err("refused")
    .to_string();
    assert!(err.contains("is a check"), "{err}");
    assert_eq!(std::fs::read_to_string(&check).unwrap(), before);

    // A query only Postgres reads is still taken.
    let postgres_only = "SELECT id FROM orders WHERE id = ANY(ARRAY[1, 2]) FOR UPDATE";
    rewrite_sql(&dir, "unique_ids", postgres_only, &history).unwrap();
    assert_eq!(std::fs::read_to_string(&check).unwrap(), postgres_only);
}

#[cfg(unix)]
#[test]
fn a_spec_behind_a_link_and_a_hard_linked_log_are_left_whole() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(dir.join("measures")).unwrap();
    let manifest = "name: p\nsteps:\n  - name: link\n    measure: arcform.yaml\n  \
                        - name: target\n    measure: spec.yaml\n  \
                        - name: count\n    measure: measures/count.sql\n";
    std::fs::write(dir.join("spec.yaml"), manifest).unwrap();
    std::os::unix::fs::symlink("spec.yaml", dir.join(MANIFEST_FILENAME)).unwrap();
    std::fs::write(dir.join("measures/count.sql"), "SELECT 1 AS one;\n").unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));

    for step in ["link", "target"] {
        let err = rewrite_sql(&dir, step, "SELECT 1", &history)
            .expect_err("refused")
            .to_string();
        assert!(err.contains("does not write SQL over a spec"), "{err}");
    }
    assert!(
        std::fs::symlink_metadata(dir.join(MANIFEST_FILENAME))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("spec.yaml")).unwrap(),
        manifest
    );

    // A version log hard-linked to the spec gets no line from a rewrite.
    let log = dir.join(crate::history::VERSIONS_FILENAME);
    let _ = std::fs::remove_file(&log);
    std::fs::hard_link(dir.join("spec.yaml"), &log).unwrap();
    rewrite_sql(&dir, "count", "SELECT 2 AS two", &history).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("spec.yaml")).unwrap(),
        manifest
    );
}

#[cfg(unix)]
#[test]
fn a_step_file_that_is_a_fifo_is_refused_without_blocking() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_check_and_a_measure(root.path());
    let file = dir.join("measures/order_count.sql");
    std::fs::remove_file(&file).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&file).status();
    assert!(made.is_ok_and(|s| s.success()), "mkfifo");
    let err = rewrite_sql(&dir, "order_count", "SELECT 1", &history)
        .expect_err("refused")
        .to_string();
    assert!(err.contains("not a regular file"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_file_in_a_linked_folder_outside_is_refused_even_when_it_links_back_in() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("inside.sql"), "SELECT 1;\n").unwrap();
    let away = root.path().join("away");
    std::fs::create_dir_all(&away).unwrap();
    std::os::unix::fs::symlink(dir.join("inside.sql"), away.join("q.sql")).unwrap();
    std::os::unix::fs::symlink(&away, dir.join("checks")).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "name: p\nsteps:\n  - name: c\n    check: checks/q.sql\n    risk: r\n  \
             - name: m\n    sql: checks/q.sql\n",
    )
    .unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    for step in ["c", "m"] {
        let err = rewrite_sql(&dir, step, "SELECT 2", &history)
            .expect_err("refused")
            .to_string();
        assert!(err.contains("outside the Protocol folder"), "{err}");
    }
    assert!(
        std::fs::symlink_metadata(away.join("q.sql"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("inside.sql")).unwrap(),
        "SELECT 1;\n"
    );
}

#[test]
fn a_step_with_no_model_or_one_outside_the_folder_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(dir.join("models")).unwrap();
    let outside = root.path().join("outside.sql");
    std::fs::write(&outside, "SELECT 1;\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, dir.join("models/linked.sql")).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "name: p\nsteps:\n  - name: shell\n    command: echo hi\n  \
             - name: escapes\n    sql: ../outside.sql\n  \
             - name: linked\n    sql: models/linked.sql\n  \
             - name: gone\n    sql: models/gone.sql\n",
    )
    .unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let refusal = |step: &str| {
        rewrite_sql(&dir, step, "SELECT 2", &history)
            .expect_err("refused")
            .to_string()
    };

    assert!(refusal("shell").contains("no SQL file"));
    assert!(refusal("escapes").contains("outside the Protocol folder"));
    #[cfg(unix)]
    assert!(refusal("linked").contains("outside the Protocol folder"));
    assert!(matches!(
        rewrite_sql(&dir, "gone", "SELECT 2", &history),
        Err(Error::SqlFileNotFound { .. })
    ));
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "SELECT 1;\n");
}

#[test]
fn the_header_and_the_step_table_line_are_read_off_only_where_arc_writes_them() {
    assert_eq!(
        without_generated_header("-- generated: f\n-- operation: {}\nSELECT 1"),
        "SELECT 1"
    );
    assert_eq!(
        without_generated_header("-- generated: f\nSELECT 1"),
        "SELECT 1"
    );
    assert_eq!(
        without_generated_header("-- mine\nSELECT 1"),
        "-- mine\nSELECT 1"
    );
    assert_eq!(
        query_of_step_table("big", "CREATE OR REPLACE TABLE \"big\" AS\nSELECT 1;\n"),
        Some("SELECT 1;\n")
    );
    assert_eq!(
        query_of_step_table("big", "CREATE OR REPLACE TABLE other AS SELECT 1"),
        None
    );
    assert_eq!(
        query_of_step_table(
            "big",
            "CREATE OR REPLACE TABLE \"big\" AS SELECT 1; SELECT 2"
        ),
        None
    );
}

/// An update reads the model it is about to replace, and refuses the same files a
/// rewrite does: a spec or a version log, by name or behind a link, and a file that a
/// link puts outside the folder.
#[cfg(unix)]
#[test]
fn an_update_refuses_a_spec_a_version_log_and_a_file_outside() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("spec.sql"), "name: p\nsteps: []\n").unwrap();
    std::os::unix::fs::symlink("spec.sql", dir.join(MANIFEST_FILENAME)).unwrap();
    std::fs::write(dir.join("protocol-versions.jsonl"), "{}\n").unwrap();
    let away = root.path().join("away.sql");
    std::fs::write(&away, "SELECT 1;\n").unwrap();
    std::os::unix::fs::symlink(&away, dir.join("models/away.sql")).unwrap();
    std::fs::write(dir.join("models/q.sql"), "SELECT 1;\n").unwrap();

    for (file, why) in [
        (MANIFEST_FILENAME, "does not write SQL over a spec"),
        ("spec.sql", "does not write SQL over a spec"),
        ("protocol-versions.jsonl", "does not write SQL over a spec"),
        ("models/away.sql", "outside the Protocol folder"),
    ] {
        let err = read_step_sql_for_update(&dir, "s", file)
            .expect_err("refused")
            .to_string();
        let err = err.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(err.contains(why), "{file}: {err}");
    }
    let (_, text) = read_step_sql_for_update(&dir, "s", "models/q.sql").unwrap();
    assert_eq!(text, "SELECT 1;\n");
}

/// Run `act` while nothing can be created in `folder`; `None` for a user its mode does
/// not bind, for whom there is nothing to test.
#[cfg(unix)]
pub(super) fn with_folder_closed<T>(folder: &Path, act: impl FnOnce() -> T) -> Option<T> {
    use std::os::unix::fs::PermissionsExt;
    let mode = |mode| {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o555);
    let bound = std::fs::write(folder.join("probe"), "").is_err();
    let done = bound.then(act);
    mode(0o755);
    done
}

/// The request that makes the step `big` keep other orders and changes its description.
#[cfg(unix)]
fn update_of_big(
    dir: &Path,
    history: &crate::history::LocalHistory,
    description: DescriptionUpdate<'_>,
) -> Result<OperationUpdated> {
    let arguments = arguments(serde_json::json!({ "where": "id > 7" }));
    let request = OperationUpdateRequest {
        step: "big",
        long_name: None,
        on: None,
        reads: &serde_json::Map::new(),
        arguments: &arguments,
        secrets: SecretsUpdate::Keep,
        description,
    };
    update_operation(dir, &request, history)
}

#[cfg(unix)]
#[test]
fn a_model_that_cannot_be_written_fails_the_rewrite_and_the_update() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let before = model_of(&dir);
    let refused = with_folder_closed(&dir.join("models"), || {
        [
            rewrite_sql(&dir, "big", "SELECT 2 AS two", &history).is_err(),
            update_of_big(&dir, &history, DescriptionUpdate::Keep).is_err(),
        ]
    });
    assert_eq!(refused.unwrap_or([true; 2]), [true; 2]);
    assert_eq!(model_of(&dir), before);
    // The same update goes through once the folder takes files.
    assert!(
        update_of_big(&dir, &history, DescriptionUpdate::Keep)
            .unwrap()
            .changed
    );
    assert_ne!(model_of(&dir), before);

    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_check_and_a_measure(root.path());
    let refused = with_folder_closed(&dir.join("measures"), || {
        rewrite_sql(&dir, "order_count", "SELECT 2 AS two", &history).is_err()
    });
    assert!(refused.unwrap_or(true));
}

#[cfg(unix)]
#[test]
fn a_spec_that_cannot_be_written_puts_the_updated_model_back() {
    let root = tempfile::tempdir().unwrap();
    let (dir, history) = shop_with_a_filter(root.path());
    let before = model_of(&dir);
    let spec = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    let update = || update_of_big(&dir, &history, DescriptionUpdate::Set("Other orders."));
    let refused = with_folder_closed(&dir, || update().is_err());
    assert!(refused.unwrap_or(true));
    assert_eq!(model_of(&dir), before);
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        spec
    );
    // Only the closed folder stopped it.
    assert!(update().unwrap().changed);
    assert_ne!(model_of(&dir), before);
}

/// Amending a step reads its file only once the file is known to be one arc may replace,
/// so the refusal is about its place and not what it holds.
#[test]
fn an_amend_checks_a_file_before_reading_it() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(dir.join("models/a_folder")).unwrap();
    std::fs::write(root.path().join("away.sql"), "SELECT 1;\n").unwrap();
    std::fs::write(dir.join(crate::history::VERSIONS_FILENAME), "{}\n").unwrap();
    for (cited, says) in [
        ("../away.sql", "outside the Protocol folder"),
        ("../p/models/x.sql", "outside the Protocol folder"),
        (
            "protocol-versions.jsonl",
            "is a Protocol's protocol-versions.jsonl",
        ),
        ("models/a_folder", "is not a regular file"),
    ] {
        let spec = format!("name: p\nsteps:\n  - name: x\n    sql: {cited}\n");
        std::fs::write(dir.join(MANIFEST_FILENAME), spec).unwrap();
        let err = amend_step_sql(&dir, "x", "SELECT 2;", "a test")
            .expect_err(cited)
            .to_string();
        assert!(err.contains(says), "{cited}: {err}");
    }
    let away = std::fs::read_to_string(root.path().join("away.sql")).unwrap();
    assert_eq!(away, "SELECT 1;\n");
}
