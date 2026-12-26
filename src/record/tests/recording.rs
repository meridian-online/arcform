//! Writing a recorded step: model names, the spec line, reading back and rolling back.

use super::*;

/// No operation read from SQL today reads a table beside `on`, so the key
/// is held here and not through a statement.
#[test]
fn a_reading_as_json_names_the_other_reads_only_when_there_are_some() {
    let object = |value: serde_json::Value| value.as_object().unwrap().clone();
    let mut read = RecognisedOperation {
        long_name: "join-tables",
        on: "orders".to_string(),
        reads: object(serde_json::json!({ "with": "returns" })),
        arguments: object(serde_json::json!({ "keys": ["id"] })),
    };
    assert_eq!(
        recognised_json(Some(read.clone())),
        serde_json::json!({
            "operation": "join-tables",
            "on": "orders",
            "reads": { "with": "returns" },
            "arguments": { "keys": ["id"] },
        })
    );
    read.reads.clear();
    assert_eq!(
        recognised_json(Some(read)),
        serde_json::json!({
            "operation": "join-tables",
            "on": "orders",
            "arguments": { "keys": ["id"] },
        })
    );
}

/// A `models` that is a file and not a folder is refused when the folder is
/// made, before any model is written, and the manifest and the file are left
/// as they were.
#[test]
fn a_models_that_is_a_file_is_refused_where_the_folder_is_made() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let manifest = "name: p\nsteps: []\n";
    std::fs::write(dir.join(MANIFEST_FILENAME), manifest).unwrap();
    std::fs::write(dir.join("models"), "not a folder").unwrap();
    let step = RecordedStep {
        name: "kept".to_string(),
        sql: "SELECT 1".to_string(),
        provenance: "test".to_string(),
        description: None,
        extensions: Vec::new(),
        stage: None,
        group: None,
        tags: Vec::new(),
        connection: None,
    };
    let error = record_step(dir, &step).expect_err("refused");
    assert!(
        matches!(&error, Error::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "not the refusal of making `models`: {error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("models")).unwrap(),
        "not a folder"
    );
}

#[test]
fn the_marker_is_read_from_the_first_line_only() {
    assert!(sql_is_generated(
        "-- generated: grid filter on tides\nSELECT 1"
    ));
    assert!(sql_is_generated(
        "  -- generated: indented marker\nSELECT 1"
    ));
    assert!(!sql_is_generated("SELECT 1\n-- generated: too late"));
    assert!(!sql_is_generated("-- a hand comment\nSELECT 1"));
    assert!(!sql_is_generated(""));
}

#[test]
fn slugs_keep_safe_characters_and_degrade_to_step() {
    assert_eq!(filename_slug("filter_tides"), "filter_tides");
    assert_eq!(filename_slug("top-10 ports!"), "top-10_ports_");
    assert_eq!(filename_slug("///"), "step");
    assert_eq!(filename_slug(""), "step");
}

#[test]
fn numbering_continues_from_the_highest_numbered_model() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        next_model_number(dir.path()),
        1,
        "an absent dir starts at 1"
    );

    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    let models = dir.path().join("models");
    assert_eq!(next_model_number(&models), 1, "an empty dir starts at 1");

    std::fs::write(models.join("load_data.sql"), "SELECT 1").unwrap();
    assert_eq!(
        next_model_number(&models),
        1,
        "unnumbered models don't count"
    );

    std::fs::write(models.join("03_filter.sql"), "SELECT 1").unwrap();
    std::fs::write(models.join("01_seed.sql"), "SELECT 1").unwrap();
    assert_eq!(next_model_number(&models), 4, "continues past the highest");
}

#[test]
fn model_contents_normalises_only_the_final_newline() {
    assert_eq!(
        model_contents("grid filter", "SELECT 1"),
        "-- generated: grid filter\nSELECT 1\n"
    );
    let terminated = model_contents("v", "SELECT 1\n");
    assert_eq!(terminated, "-- generated: v\nSELECT 1\n");
}

/// The read-back check holds each part of the recorded step on its own: a
/// manifest that differs from the request in any one of them is refused,
/// naming the part, and one that matches is not. No input reaches these
/// refusals through `record_step` today, because the name and description
/// gates refuse first, so the check is driven here with manifests built to
/// disagree.
#[test]
fn reads_back_refuses_a_manifest_that_differs_from_the_request_in_any_part() {
    let manifest = |steps: &str| {
        Manifest::from_yaml_str(&format!("name: shop\nsteps:\n{steps}"))
            .expect("the manifest loads")
    };
    let first = "  - name: orders\n    sql: models/01_orders.sql\n";
    let step = RecordedStep {
        name: "big".to_string(),
        sql: "SELECT 1;".to_string(),
        provenance: "test".to_string(),
        description: Some("Keep the big ones".to_string()),
        extensions: Vec::new(),
        stage: None,
        group: None,
        tags: Vec::new(),
        connection: None,
    };
    let sql = "models/02_big.sql";
    let recorded =
        "  - name: big\n    sql: models/02_big.sql\n    description: Keep the big ones\n";
    assert!(
        reads_back(&manifest(&format!("{first}{recorded}")), 1, &step, sql, &[]).is_ok(),
        "the manifest that carries exactly the request is refused"
    );

    for (what, steps, expected) in [
        (
            "another name",
            format!(
                "{first}  - name: small\n    sql: models/02_big.sql\n    description: Keep the big ones\n"
            ),
            "(name)",
        ),
        (
            "another file",
            format!(
                "{first}  - name: big\n    sql: models/03_big.sql\n    description: Keep the big ones\n"
            ),
            "(name)",
        ),
        (
            "two new steps",
            format!("{first}  - name: extra\n    sql: models/09_extra.sql\n{recorded}"),
            "(name)",
        ),
        ("no new step", first.to_string(), "(name)"),
        (
            "another description",
            format!(
                "{first}  - name: big\n    sql: models/02_big.sql\n    description: Keep the small ones\n"
            ),
            "(description)",
        ),
        (
            "no description",
            format!("{first}  - name: big\n    sql: models/02_big.sql\n"),
            "(description)",
        ),
    ] {
        match reads_back(&manifest(&steps), 1, &step, sql, &[]) {
            Err(Error::EditTarget { path, .. }) => assert_eq!(path, expected, "{what}"),
            other => panic!("{what}: expected the {expected} refusal, got {other:?}"),
        }
    }

    let undescribed = RecordedStep {
        description: None,
        ..step.clone()
    };
    assert!(
        reads_back(
            &manifest(&format!(
                "{first}  - name: big\n    sql: models/02_big.sql\n"
            )),
            1,
            &undescribed,
            sql,
            &[]
        )
        .is_ok(),
        "a step asked for with no description is refused when it reads back with none"
    );
    match reads_back(
        &manifest(&format!("{first}{recorded}")),
        1,
        &undescribed,
        sql,
        &[],
    ) {
        Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(description)"),
        other => panic!("a description nobody asked for: got {other:?}"),
    }

    let with_ext = RecordedStep {
        extensions: vec!["webbed".to_string()],
        ..undescribed.clone()
    };
    match reads_back(
        &manifest(&format!(
            "{first}  - name: big\n    sql: models/02_big.sql\n"
        )),
        1,
        &with_ext,
        sql,
        &[],
    ) {
        Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(extensions)"),
        other => panic!("missing extensions: got {other:?}"),
    }
}

/// The read-back check is wired into the record path: a name or a
/// description the gates would have refused, handed straight to the splice,
/// reads back as something else and is refused by the check, naming the
/// part, with the directory untouched.
#[test]
fn past_the_gates_a_step_that_does_not_read_back_is_refused_with_the_directory_untouched() {
    for (what, name, description, expected) in [
        ("a name holding ` #`", "big # draft", None, "(name)"),
        (
            "a description that spans lines",
            "big",
            Some("Keep the big ones\n      and no others"),
            "(description)",
        ),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifest = dir.path().join(MANIFEST_FILENAME);
        std::fs::write(
            &manifest,
            "name: shop\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n",
        )
        .unwrap();
        let step = RecordedStep {
            name: name.to_string(),
            sql: "SELECT 1;".to_string(),
            provenance: "test".to_string(),
            description: description.map(str::to_string),
            extensions: Vec::new(),
            stage: None,
            group: None,
            tags: Vec::new(),
            connection: None,
        };
        match record_gated(dir.path(), &step) {
            Err(Error::EditTarget { path, .. }) => assert_eq!(path, expected, "{what}"),
            other => panic!("{what}: expected the {expected} refusal, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&manifest).unwrap(),
            "name: shop\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n",
            "{what}: the manifest changed"
        );
        assert!(
            !dir.path().join("models").exists(),
            "{what}: a model was written"
        );
    }
}

#[test]
fn a_sql_step_gets_the_line_where_the_line_and_the_statement_parse() {
    for (sql, expected) in [
        // Each form of `SELECT`: bare, ended by a `;`, with a trailing comment,
        // a `WITH`, and a statement that opens with `FROM`.
        ("SELECT 1", "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1\n"),
        ("SELECT 1;", "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1;\n"),
        (
            "SELECT 1 -- one",
            "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1 -- one\n",
        ),
        (
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "CREATE OR REPLACE TABLE \"t\" AS\nWITH x AS (SELECT 1) SELECT * FROM x\n",
        ),
        (
            "FROM orders SELECT id",
            "CREATE OR REPLACE TABLE \"t\" AS\nFROM orders SELECT id\n",
        ),
        // A final newline the statement has is the one it keeps.
        ("SELECT 1\n", "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1\n"),
        // DuckDB 2.0 parses `CREATE TABLE … AS DESCRIBE …` and `… AS SHOW TABLES`,
        // and runs them, so these get the line too.
        (
            "DESCRIBE orders",
            "CREATE OR REPLACE TABLE \"t\" AS\nDESCRIBE orders\n",
        ),
        (
            "SHOW TABLES\n",
            "CREATE OR REPLACE TABLE \"t\" AS\nSHOW TABLES\n",
        ),
        // A statement the line cannot go in front of is written as typed, with
        // one final newline: the line before it is a parser error.
        (
            "CREATE TABLE t2 AS SELECT 1",
            "CREATE TABLE t2 AS SELECT 1\n",
        ),
        (
            "UPDATE orders SET amount = 0",
            "UPDATE orders SET amount = 0\n",
        ),
        (
            "INSERT INTO orders VALUES (1)\n",
            "INSERT INTO orders VALUES (1)\n",
        ),
    ] {
        assert_eq!(
            sql_step_contents("t", sql).expect("the statement is recorded"),
            expected,
            "{sql:?}"
        );
    }
}

#[test]
fn the_line_quotes_a_name_that_would_read_as_sql() {
    assert_eq!(
        sql_step_contents("a\"b c", "SELECT 1").unwrap(),
        "CREATE OR REPLACE TABLE \"a\"\"b c\" AS\nSELECT 1\n"
    );
}

#[test]
fn a_statement_written_as_typed_never_opens_with_the_generated_line() {
    for sql in [
        "-- generated: mine\nUPDATE orders SET amount = 0",
        "  -- generated: mine\nINSERT INTO orders VALUES (1)",
    ] {
        let refusal = sql_step_contents("t", sql)
            .expect_err("refused")
            .to_string();
        assert!(refusal.contains("-- generated:"), "{sql:?}: {refusal}");
    }
    // A `SELECT`'s file, and on DuckDB 2.0 a `DESCRIBE`'s, opens with the line arc
    // adds, so it never reads so.
    for sql in [
        "-- generated: mine\nSELECT 1",
        "-- generated: mine\nDESCRIBE orders",
    ] {
        let contents = sql_step_contents("t", sql).unwrap();
        assert!(!sql_is_generated(&contents), "{contents:?}");
    }
}

#[test]
fn a_multi_line_provenance_is_refused() {
    match one_line("line one\nline two") {
        Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(provenance)"),
        other => panic!("expected EditTarget, got {other:?}"),
    }
}

#[test]
fn names_that_would_not_read_back_as_themselves_are_refused() {
    for hostile in [
        "",                      // nothing to record
        "x\n    timeout_sec: 1", // field injection
        "x\n  - name: injected", // step injection
        "x\ry",                  // carriage return is a break too
        "x\ty",                  // tab is a control character
        "top10 # draft",         // '#' silently truncates
        "a: b",                  // ':' opens a mapping
        " padded",               // YAML drops the padding
        "padded ",               // ... on either side
        "- item",                // leading indicator
        "[list]",                // leading indicator
        "*anchor",               // leading indicator
    ] {
        match valid_step_name(hostile) {
            Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(name)", "{hostile:?}"),
            other => panic!("expected {hostile:?} refused, got {other:?}"),
        }
    }
}

#[test]
fn plain_names_pass_the_gate() {
    for plain in ["filter_tides", "top-10 ports", "dover", "Reprise 2", "café"] {
        assert!(valid_step_name(plain).is_ok(), "{plain:?} should pass");
    }
}

#[test]
fn rollback_removes_the_model_and_a_directory_this_promotion_created() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().join("models");
    std::fs::create_dir_all(&models).unwrap();
    let model = models.join("01_x.sql");
    std::fs::write(&model, "SELECT 1;").unwrap();

    remove_orphan_model(&model, &models, true);
    assert!(
        !models.exists(),
        "a created dir is taken back out with the model"
    );
}

#[test]
fn rollback_leaves_a_pre_existing_models_directory_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().join("models");
    std::fs::create_dir_all(&models).unwrap();
    let model = models.join("01_x.sql");
    std::fs::write(&model, "SELECT 1;").unwrap();

    remove_orphan_model(&model, &models, false);
    assert!(!model.exists(), "the orphan model is removed");
    assert!(
        models.exists(),
        "a directory the promotion found is not its to remove"
    );
}

#[test]
fn rollback_never_takes_out_a_directory_something_else_now_occupies() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().join("models");
    std::fs::create_dir_all(&models).unwrap();
    let model = models.join("01_x.sql");
    std::fs::write(&model, "SELECT 1;").unwrap();
    let bystander = models.join("theirs.sql");
    std::fs::write(&bystander, "SELECT 2;").unwrap();

    remove_orphan_model(&model, &models, true);
    assert!(!model.exists(), "the orphan model is removed");
    assert!(bystander.exists(), "the bystander survives");
    assert!(models.exists(), "a non-empty directory is left standing");
}
