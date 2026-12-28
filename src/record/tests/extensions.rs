//! The DuckDB extensions an operation or a step declares.

use super::*;

// ----------------------------------------- operation and step extensions

#[test]
fn extensions_load_extensions_sql_emits_load_only_statements() {
    let sql = load_extensions_sql(&["fts", "webbed", "textplot"]);
    assert_eq!(
        sql,
        "LOAD fts;\nLOAD webbed;\nLOAD textplot FROM query_farm;\n"
    );
    let upper = sql.to_ascii_uppercase();
    assert!(!upper.contains("INSTALL"), "{sql}");
    assert!(!upper.contains("SET "), "{sql}");
    assert!(!upper.contains("CREATE EXTENSION REPOSITORY"), "{sql}");
    assert_eq!(load_extensions_sql(&[]), "");
}

#[test]
fn extensions_record_step_splices_yaml_sequence_and_preserves_comments() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let before = "\
# Leading comment
name: shop
steps:
  # Existing step comment
  - name: orders
    sql: models/01_orders.sql
# Trailing footer comment
";
    std::fs::write(dir.join(MANIFEST_FILENAME), before).unwrap();

    let step = RecordedStep {
        name: "parse_xml".to_string(),
        sql: "LOAD webbed;\nCREATE OR REPLACE TABLE parse_xml AS SELECT 1;".to_string(),
        provenance: "test op".to_string(),
        description: None,
        extensions: vec!["webbed".to_string()],
        stage: None,
        group: None,
        tags: Vec::new(),
        connection: None,
    };
    let (_, validated) = record_step(dir, &step).expect("record_step with extensions");
    let expected = "\
# Leading comment
name: shop
steps:
  # Existing step comment
  - name: orders
    sql: models/01_orders.sql
  - name: parse_xml
    sql: models/01_parse_xml.sql
    extensions:
      - webbed
# Trailing footer comment
";
    let on_disk = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    assert_eq!(on_disk, expected);
    assert_eq!(validated.text(), expected);

    let reloaded = Manifest::load(dir).expect("spliced manifest reloads");
    assert_eq!(
        reloaded.top_level_steps().last().unwrap().extensions,
        vec!["webbed"]
    );

    // Empty extensions writes byte-identical YAML to before (no extensions key).
    let plain_root = tempfile::tempdir().unwrap();
    std::fs::write(plain_root.path().join(MANIFEST_FILENAME), before).unwrap();
    let plain = RecordedStep {
        name: "plain_step".to_string(),
        sql: "SELECT 1;".to_string(),
        provenance: "test op".to_string(),
        description: None,
        extensions: Vec::new(),
        stage: None,
        group: None,
        tags: Vec::new(),
        connection: None,
    };
    record_step(plain_root.path(), &plain).expect("record_step without extensions");
    let plain_disk = std::fs::read_to_string(plain_root.path().join(MANIFEST_FILENAME)).unwrap();
    assert!(!plain_disk.contains("extensions"), "{plain_disk}");

    // Invalid extension names or duplicates are refused before touching disk.
    let bad_root = tempfile::tempdir().unwrap();
    std::fs::write(bad_root.path().join(MANIFEST_FILENAME), before).unwrap();
    for bad_exts in [
        vec!["Webbed".to_string()],
        vec!["community:webbed".to_string()],
        vec!["fts".to_string(), "fts".to_string()],
    ] {
        let bad_step = RecordedStep {
            name: "bad_ext".to_string(),
            sql: "SELECT 1;".to_string(),
            provenance: "test".to_string(),
            description: None,
            extensions: bad_exts,
            stage: None,
            group: None,
            tags: Vec::new(),
            connection: None,
        };
        assert!(record_step(bad_root.path(), &bad_step).is_err());
        assert_eq!(
            std::fs::read_to_string(bad_root.path().join(MANIFEST_FILENAME)).unwrap(),
            before
        );
        assert!(!bad_root.path().join("models").exists());
    }
}

#[test]
fn extensions_operation_model_populates_argument_dependent_extensions() {
    fn ext_params() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "required": ["format"],
            "additionalProperties": false,
            "properties": {
                "format": { "type": "string", "enum": ["a", "b", "c"] }
            }
        })
    }
    fn ext_for(recording: &Recording) -> Vec<&'static str> {
        match recording.text("format") {
            "a" => vec![],
            "b" => vec!["webbed"],
            "c" => vec!["textplot"],
            _ => vec![],
        }
    }
    fn ext_sql(recording: &Recording) -> String {
        let exts = ext_for(recording);
        let prelude = load_extensions_sql(&exts);
        format!(
            "{prelude}CREATE OR REPLACE TABLE {} AS\nSELECT '{}' AS fmt FROM {};\n",
            quote_ident(recording.name),
            recording.text("format"),
            from_ident(recording.on),
        )
    }
    let op = Operation {
        long_name: FILTER_ROWS,
        stage: Stage::Shape,
        summary: "Test operation with argument-dependent extensions.",
        reads: &[Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "Source table.",
        }],
        writes: &[Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "Output table.",
        }],
        parameters: ext_params,
        sql: ext_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
        extensions: Some(ext_for),
        extension_hint: Some(ExtensionHint::ByArgument(&["textplot", "webbed"])),
        preview_sql: None,
        outputs: None,
    };

    let empty_reads = serde_json::Map::new();
    for (fmt, expected_exts, expected_load) in [
        ("a", vec![], None),
        ("b", vec!["webbed".to_string()], Some("LOAD webbed;\n")),
        (
            "c",
            vec!["textplot".to_string()],
            Some("LOAD textplot FROM query_farm;\n"),
        ),
    ] {
        let args = arguments(serde_json::json!({ "format": fmt }));
        let req = OperationRequest {
            long_name: op.long_name,
            on: Some("orders"),
            reads: &empty_reads,
            name: "out",
            arguments: &args,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        };
        let built = operation_model_for(&op, &req).expect("operation_model_for");
        assert_eq!(built.extensions, expected_exts, "format {fmt}");
        if let Some(load) = expected_load {
            assert!(built.model.contains(load), "format {fmt}: {}", built.model);
        } else {
            assert!(
                !built.model.contains("LOAD "),
                "format {fmt}: {}",
                built.model
            );
        }
    }

    // Verify describe hint shapes: omitted for None, fixed, and by_argument.
    let desc = op.description();
    assert_eq!(
        desc["extensions"],
        serde_json::json!({ "by_argument": true, "candidates": ["textplot", "webbed"] })
    );
    let fixed_op = Operation {
        extension_hint: Some(ExtensionHint::Fixed(&["webbed"])),
        ..op
    };
    assert_eq!(
        fixed_op.description()["extensions"],
        serde_json::json!({ "fixed": ["webbed"] })
    );
    let plain_op = Operation {
        extensions: None,
        extension_hint: None,
        ..op
    };
    assert!(plain_op.description().get("extensions").is_none());

    // Verify Operation::record splices extensions into arcform.yaml and
    // Recorded::to_json includes extensions when non-empty and omits when empty.
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "name: shop\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/01_orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id;\n",
    )
    .unwrap();

    let args_b = arguments(serde_json::json!({ "format": "b" }));
    let req_b = OperationRequest {
        long_name: op.long_name,
        on: Some("orders"),
        reads: &empty_reads,
        name: "step_b",
        arguments: &args_b,
        description: Some("Parse XML"),
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    };
    let rec_b = op.record(&dir, &req_b, &history).expect("record with ext");
    assert_eq!(rec_b.extensions, vec!["webbed"]);
    assert_eq!(
        rec_b.to_json("step_b"),
        serde_json::json!({
            "step": "step_b",
            "model": "models/02_step_b.sql",
            "notes": [],
            "extensions": ["webbed"],
        })
    );
    let manifest_after = Manifest::load(&dir).unwrap();
    let step_b = manifest_after.top_level_steps().last().unwrap();
    assert_eq!(step_b.description.as_deref(), Some("Parse XML"));
    assert_eq!(step_b.extensions, vec!["webbed"]);

    let args_a = arguments(serde_json::json!({ "format": "a" }));
    let req_a = OperationRequest {
        long_name: op.long_name,
        on: Some("orders"),
        reads: &empty_reads,
        name: "step_a",
        arguments: &args_a,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    };
    let rec_a = op
        .record(&dir, &req_a, &history)
        .expect("record without ext");
    assert!(rec_a.extensions.is_empty());
    assert_eq!(
        rec_a.to_json("step_a"),
        serde_json::json!({
            "step": "step_a",
            "model": "models/03_step_a.sql",
            "notes": [],
        })
    );
}

#[test]
fn extensions_rewrite_sql_syncs_for_operations_and_preserves_for_arbitrary_sql() {
    fn ext_params() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "required": ["format"],
            "additionalProperties": false,
            "properties": {
                "format": { "type": "string", "enum": ["a", "b", "c"] }
            }
        })
    }
    fn ext_for(recording: &Recording) -> Vec<&'static str> {
        match recording.text("format") {
            "a" => vec![],
            "b" => vec!["webbed"],
            "c" => vec!["textplot"],
            _ => vec![],
        }
    }
    fn ext_sql(recording: &Recording) -> String {
        let exts = ext_for(recording);
        let prelude = load_extensions_sql(&exts);
        format!(
            "{prelude}CREATE OR REPLACE TABLE {} AS\nSELECT '{}' AS fmt FROM {};\n",
            quote_ident(recording.name),
            recording.text("format"),
            from_ident(recording.on),
        )
    }
    fn ext_recognise(statement: &Statement) -> Option<Reading> {
        for fmt in ["a", "b", "c"] {
            let candidate = format!("SELECT '{fmt}' AS fmt FROM orders");
            if statement.reads_as(&candidate) {
                return Some((
                    "orders".to_string(),
                    serde_json::Map::new(),
                    arguments(serde_json::json!({ "format": fmt })),
                ));
            }
        }
        None
    }
    let catalogue = [Operation {
        long_name: "ext-test",
        stage: Stage::Shape,
        summary: "Test operation.",
        reads: &[Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "Source table.",
        }],
        writes: &[Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "Output table.",
        }],
        parameters: ext_params,
        sql: ext_sql,
        recognised: Some(ext_recognise),
        checks: None,
        reads_checks: None,
        notes: None,
        extensions: Some(ext_for),
        extension_hint: Some(ExtensionHint::ByArgument(&["textplot", "webbed"])),
        preview_sql: None,
        outputs: None,
    }];

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "# Keep this comment\nname: shop\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n  - name: parsed\n    sql: models/02_parsed.sql\n# Keep footer\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/01_orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id;\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/02_parsed.sql"),
        "CREATE OR REPLACE TABLE \"parsed\" AS\nSELECT 'a' AS fmt FROM orders;\n",
    )
    .unwrap();

    // 1. Gain extension when rewritten to format b.
    let r1 = rewrite_sql_with_catalogue(
        &dir,
        "parsed",
        "SELECT 'b' AS fmt FROM orders",
        &history,
        &catalogue,
    )
    .unwrap();
    assert!(r1.changed);
    assert_eq!(r1.operation, Some(("ext-test", Some("orders".to_string()))));
    let m1 = Manifest::load(&dir).unwrap();
    assert_eq!(m1.top_level_steps()[1].extensions, vec!["webbed"]);
    let raw1 = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    assert!(raw1.contains("# Keep this comment") && raw1.contains("# Keep footer"));
    assert!(raw1.contains("    extensions:\n      - webbed\n"), "{raw1}");

    // 2. Change extension when argument changes from b to c (sending full model with LOAD).
    let current_model = std::fs::read_to_string(dir.join("models/02_parsed.sql")).unwrap();
    let edited_to_c = current_model.replace("'b'", "'c'");
    let r2 =
        rewrite_sql_with_catalogue(&dir, "parsed", &edited_to_c, &history, &catalogue).unwrap();
    assert!(r2.changed);
    assert_eq!(r2.operation, Some(("ext-test", Some("orders".to_string()))));
    let m2 = Manifest::load(&dir).unwrap();
    assert_eq!(m2.top_level_steps()[1].extensions, vec!["textplot"]);
    let model2 = std::fs::read_to_string(dir.join("models/02_parsed.sql")).unwrap();
    assert!(
        model2.contains("LOAD textplot FROM query_farm;\n"),
        "{model2}"
    );

    // 3. Remove extensions key when rewritten to format a (no extensions).
    let r3 = rewrite_sql_with_catalogue(
        &dir,
        "parsed",
        "SELECT 'a' AS fmt FROM orders",
        &history,
        &catalogue,
    )
    .unwrap();
    assert!(r3.changed);
    let m3 = Manifest::load(&dir).unwrap();
    assert!(m3.top_level_steps()[1].extensions.is_empty());
    let raw3 = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    assert!(!raw3.contains("extensions"), "{raw3}");

    // 4. Gain extension again, then rewrite with arbitrary non-operation SQL:
    //    existing step.extensions must be preserved unchanged.
    rewrite_sql_with_catalogue(
        &dir,
        "parsed",
        "SELECT 'b' AS fmt FROM orders",
        &history,
        &catalogue,
    )
    .unwrap();
    let manifest_before_arbitrary = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    let r4 = rewrite_sql_with_catalogue(
        &dir,
        "parsed",
        "SELECT id, 42 AS custom FROM orders",
        &history,
        &catalogue,
    )
    .unwrap();
    assert!(r4.changed);
    assert_eq!(r4.operation, None);
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest_before_arbitrary
    );
    let m4 = Manifest::load(&dir).unwrap();
    assert_eq!(m4.top_level_steps()[1].extensions, vec!["webbed"]);

    // 5. User-declared extension not contributed by the operation (spatial) is
    //    preserved while the operation's own extensions cycle b -> c -> a.
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "# Keep this comment\nname: shop\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n  - name: parsed\n    sql: models/02_parsed.sql\n    extensions:\n      - spatial\n# Keep footer\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/02_parsed.sql"),
        "CREATE OR REPLACE TABLE \"parsed\" AS\nSELECT 'a' AS fmt FROM orders;\n",
    )
    .unwrap();
    rewrite_sql_with_catalogue(
        &dir,
        "parsed",
        "SELECT 'b' AS fmt FROM orders",
        &history,
        &catalogue,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[1].extensions,
        vec!["spatial", "webbed"]
    );
    rewrite_sql_with_catalogue(
        &dir,
        "parsed",
        "SELECT 'c' AS fmt FROM orders",
        &history,
        &catalogue,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[1].extensions,
        vec!["spatial", "textplot"]
    );
    rewrite_sql_with_catalogue(
        &dir,
        "parsed",
        "SELECT 'a' AS fmt FROM orders",
        &history,
        &catalogue,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[1].extensions,
        vec!["spatial"]
    );

    // 6. Analyst script with a leading LOAD that the recognised operation does
    //    not emit must NOT be swallowed into the operation: kept verbatim.
    let user_script =
        "LOAD h3;\nCREATE OR REPLACE TABLE \"parsed\" AS\nSELECT 'a' AS fmt FROM orders;";
    let r_user =
        rewrite_sql_with_catalogue(&dir, "parsed", user_script, &history, &catalogue).unwrap();
    assert_eq!(r_user.operation, None);
    assert_eq!(
        std::fs::read_to_string(dir.join("models/02_parsed.sql")).unwrap(),
        format!("{user_script}\n")
    );
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[1].extensions,
        vec!["spatial"]
    );

    // 7. An operation returning multiple extensions in unsorted order still
    //    matches its own leading LOAD lines when rewritten.
    fn multi_ext_for(_recording: &Recording) -> Vec<&'static str> {
        vec!["webbed", "fts"]
    }
    fn multi_ext_sql(recording: &Recording) -> String {
        let exts = multi_ext_for(recording);
        let prelude = load_extensions_sql(&exts);
        format!(
            "{prelude}CREATE OR REPLACE TABLE {} AS\nSELECT 'd' AS fmt FROM {};\n",
            quote_ident(recording.name),
            from_ident(recording.on),
        )
    }
    fn multi_ext_recognise(statement: &Statement) -> Option<Reading> {
        statement
            .reads_as("SELECT 'd' AS fmt FROM orders")
            .then(|| {
                (
                    "orders".to_string(),
                    serde_json::Map::new(),
                    serde_json::Map::new(),
                )
            })
    }
    let multi_catalogue = [Operation {
        long_name: "multi-ext-test",
        stage: Stage::Shape,
        summary: "Test operation returning multiple extensions in unsorted order.",
        reads: catalogue[0].reads,
        writes: catalogue[0].writes,
        parameters: || serde_json::json!({ "type": "object", "additionalProperties": false }),
        sql: multi_ext_sql,
        recognised: Some(multi_ext_recognise),
        checks: None,
        reads_checks: None,
        notes: None,
        extensions: Some(multi_ext_for),
        extension_hint: Some(ExtensionHint::Fixed(&["fts", "webbed"])),
        preview_sql: None,
        outputs: None,
    }];
    let edited_multi = "LOAD webbed;\nLOAD fts;\nCREATE OR REPLACE TABLE \"parsed\" AS\nSELECT 'd' AS fmt FROM orders;";
    // A spec that cannot be written puts the model back as it was.
    #[cfg(unix)]
    {
        let refused = super::rewriting::with_folder_closed(&dir, || {
            rewrite_sql_with_catalogue(&dir, "parsed", edited_multi, &history, &multi_catalogue)
                .is_err()
        });
        assert!(refused.unwrap_or(true));
        assert_eq!(
            std::fs::read_to_string(dir.join("models/02_parsed.sql")).unwrap(),
            format!("{user_script}\n")
        );
    }
    let r_multi =
        rewrite_sql_with_catalogue(&dir, "parsed", edited_multi, &history, &multi_catalogue)
            .unwrap();
    assert_eq!(
        r_multi.operation,
        Some(("multi-ext-test", Some("orders".to_string())))
    );
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[1].extensions,
        vec!["spatial", "fts", "webbed"]
    );
}

#[test]
fn extensions_amend_step_sql_leaves_manifest_byte_identical() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "name: shop\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n",
    )
    .unwrap();
    let step = RecordedStep {
        name: "parse_xml".to_string(),
        sql: "LOAD webbed;\nSELECT 1;".to_string(),
        provenance: "test op".to_string(),
        description: None,
        extensions: vec!["webbed".to_string()],
        stage: None,
        group: None,
        tags: Vec::new(),
        connection: None,
    };
    record_step(dir, &step).expect("record");
    let manifest_before = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();

    amend_step_sql(dir, "parse_xml", "LOAD webbed;\nSELECT 2;", "test amend")
        .expect("amend succeeds");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        manifest_before
    );
    let model = std::fs::read_to_string(dir.join("models/01_parse_xml.sql")).unwrap();
    assert_eq!(model, "-- generated: test amend\nLOAD webbed;\nSELECT 2;\n");
}
