//! A recorded step's stage, group and tags.

use super::*;

// -------------------------------------- a recorded step's stage, group and tags

#[test]
fn a_sql_step_records_its_stage_group_and_tags_after_its_description() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    shop_of_two_tables(&dir);
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let tags = [
        "plumbing".to_string(),
        "pre-join".to_string(),
        "plumbing".to_string(),
    ];
    let request = SqlRequest {
        sql: "SELECT * FROM orders ORDER BY id",
        name: "sorted",
        description: Some("Orders in id order."),
        stage: Some("Shape"),
        group: Some("ingest/orders"),
        tags: &tags,
    };
    record_sql(&dir, &request, &history).unwrap();

    let text = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    assert!(
        text.ends_with(
            "    description: Orders in id order.\n    stage: Shape\n    group: ingest/orders\n    tags:\n      - plumbing\n      - pre-join\n"
        ),
        "{text}"
    );
    let manifest = Manifest::load(&dir).unwrap();
    let step = manifest.top_level_steps().last().unwrap();
    assert_eq!(step.stage.as_deref(), Some("Shape"), "written as given");
    assert_eq!(step.resolved_stage(), (Some("shape".to_string()), true));
    assert_eq!(step.group.as_deref(), Some("ingest/orders"));
    assert_eq!(step.tags, ["plumbing", "pre-join"]);
}

#[test]
fn an_operation_records_its_stage_group_and_tags_and_a_step_without_them_splices_as_before() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    shop_of_two_tables(&dir);
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let reads = serde_json::Map::new();
    let arguments = serde_json::json!({ "where": "id > 0" });
    let arguments = arguments.as_object().unwrap();
    let tags = ["key".to_string()];
    let request = OperationRequest {
        long_name: FILTER_ROWS,
        on: Some("orders"),
        reads: &reads,
        name: "big",
        arguments,
        description: None,
        stage: Some("join"),
        group: Some("cities_join"),
        tags: &tags,
        secrets: &[],
        connection: None,
    };
    record_operation(&dir, &request, &history).unwrap();
    let plain = OperationRequest {
        name: "bigger",
        stage: None,
        group: None,
        tags: &[],
        ..request
    };
    record_operation(&dir, &plain, &history).unwrap();

    let text = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    assert!(
        text.contains(
            "  - name: big\n    sql: models/03_big.sql\n    stage: join\n    group: cities_join\n    tags:\n      - key\n"
        ),
        "{text}"
    );
    assert!(
        text.ends_with("  - name: bigger\n    sql: models/04_bigger.sql\n"),
        "{text}"
    );
}

#[test]
fn an_operator_records_its_stage_group_and_tags_and_reads_its_default_stage_without_one() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proto");
    std::fs::create_dir_all(&dir).unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    std::fs::write(dir.join(MANIFEST_FILENAME), "name: shop\nsteps: []\n").unwrap();
    let with = serde_json::json!({ "input": "orders", "dest": "build/orders.parquet" });
    let tags = ["handoff".to_string()];
    let request = OperatorRequest {
        operator: "parquet_export@1",
        name: "export_orders",
        with: &with,
        description: Some("Write orders Parquet"),
        stage: Some("shape"),
        group: Some("sec_entities"),
        tags: &tags,
    };
    record_operator(&dir, &request, &history).unwrap();
    let again_with = serde_json::json!({ "input": "orders", "dest": "build/again.parquet" });
    let plain = OperatorRequest {
        name: "export_again",
        with: &again_with,
        stage: None,
        group: None,
        tags: &[],
        ..request
    };
    record_operator(&dir, &plain, &history).unwrap();

    let manifest = Manifest::load(&dir).unwrap();
    let [authored, defaulted] = manifest.top_level_steps() else {
        panic!("two steps");
    };
    assert_eq!(authored.resolved_stage(), (Some("shape".to_string()), true));
    assert_eq!(authored.group.as_deref(), Some("sec_entities"));
    assert_eq!(authored.tags, ["handoff"]);
    assert_eq!(
        defaulted.resolved_stage(),
        (Some("publish".to_string()), false)
    );
    assert_eq!(defaulted.group, None);
    assert!(defaulted.tags.is_empty());
    let text = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    assert!(
        text.contains("    description: Write orders Parquet\n    stage: shape\n    group: sec_entities\n    tags:\n      - handoff\n"),
        "{text}"
    );
}

#[test]
fn a_stage_group_or_tag_that_is_not_one_line_is_refused_with_the_protocol_untouched() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    shop_of_two_tables(&dir);
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let before = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();
    let blank = ["  ".to_string()];
    let spanning = ["a\nb".to_string()];
    for (what, stage, group, tags, path) in [
        ("an empty stage", Some(""), None, &[][..], "(stage)"),
        (
            "a stage of two lines",
            Some("acquire\n- name: x"),
            None,
            &[][..],
            "(stage)",
        ),
        (
            "a group with a control character",
            None,
            Some("a\u{7}b"),
            &[][..],
            "(group)",
        ),
        ("a blank tag", None, None, &blank[..], "(tags)"),
        ("a tag of two lines", None, None, &spanning[..], "(tags)"),
    ] {
        let request = SqlRequest {
            sql: "SELECT * FROM orders",
            name: "copy",
            description: None,
            stage,
            group,
            tags,
        };
        match record_sql(&dir, &request, &history) {
            Err(Error::EditTarget { path: got, .. }) => assert_eq!(got, path, "{what}"),
            Err(other) => panic!("{what}: expected the {path} refusal, got {other}"),
            Ok(_) => panic!("{what}: recorded"),
        }
        assert_eq!(std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(), before);
        assert!(!dir.join("models/03_copy.sql").exists(), "{what}");
    }
}

#[test]
fn a_stage_that_yaml_would_read_as_another_type_is_quoted_and_reads_back() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    shop_of_two_tables(&dir);
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let tags = ["true".to_string(), "#1".to_string()];
    let request = SqlRequest {
        sql: "SELECT * FROM orders",
        name: "copy",
        description: None,
        stage: Some("12"),
        group: Some("a: b"),
        tags: &tags,
    };
    record_sql(&dir, &request, &history).unwrap();
    let manifest = Manifest::load(&dir).unwrap();
    let step = manifest.top_level_steps().last().unwrap();
    assert_eq!(step.stage.as_deref(), Some("12"));
    assert_eq!(step.group.as_deref(), Some("a: b"));
    assert_eq!(step.tags, ["true", "#1"]);
}

#[test]
fn reads_back_refuses_a_step_whose_stage_group_or_tags_differ() {
    let manifest = |extra: &str| {
        Manifest::from_yaml_str(&format!(
            "name: shop\nsteps:\n  - name: big\n    sql: models/01_big.sql\n{extra}"
        ))
        .unwrap()
    };
    let step = RecordedStep {
        name: "big".to_string(),
        sql: String::new(),
        provenance: String::new(),
        description: None,
        extensions: Vec::new(),
        stage: Some("acquire".to_string()),
        group: Some("g".to_string()),
        tags: vec!["t".to_string(), "t".to_string()],
        connection: None,
    };
    let sql = "models/01_big.sql";
    let exact = "    stage: acquire\n    group: g\n    tags: [t]\n";
    assert!(reads_back(&manifest(exact), 0, &step, sql, &[]).is_ok());
    for (what, extra) in [
        ("no stage", "    group: g\n    tags: [t]\n"),
        (
            "another group",
            "    stage: acquire\n    group: h\n    tags: [t]\n",
        ),
        (
            "another tag",
            "    stage: acquire\n    group: g\n    tags: [u]\n",
        ),
        ("no tags", "    stage: acquire\n    group: g\n"),
    ] {
        match reads_back(&manifest(extra), 0, &step, sql, &[]) {
            Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(stage)", "{what}"),
            other => panic!("{what}: got {other:?}"),
        }
    }
}
