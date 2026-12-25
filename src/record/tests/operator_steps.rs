//! Recording and updating a step that runs an operator.

use super::*;

#[test]
fn operator_record_accepts_op_ver_and_refuses_semantic_faults() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proto");
    std::fs::create_dir_all(&dir).unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    std::fs::write(dir.join(MANIFEST_FILENAME), "name: shop\nsteps: []\n").unwrap();

    let with = serde_json::json!({
        "input": "orders",
        "dest": "build/orders.parquet",
    });
    let req = OperatorRequest {
        operator: "parquet_export@1",
        name: "export_orders",
        with: &with,
        description: Some("Write orders Parquet"),
        stage: None,
        group: None,
        tags: &[],
    };
    let validated = record_operator(&dir, &req, &history).expect("op@1 records");
    let step = validated.manifest().top_level_steps().last().unwrap();
    assert_eq!(step.name, "export_orders");
    assert_eq!(step.op.as_deref(), Some("parquet_export@1"));
    assert_eq!(step.description.as_deref(), Some("Write orders Parquet"));

    let before = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();

    // Unsatisfied semver constraint is refused.
    let bad_ver = OperatorRequest {
        operator: "parquet_export@99",
        name: "export_bad_ver",
        with: &with,
        description: None,
        stage: None,
        group: None,
        tags: &[],
    };
    let err = record_operator(&dir, &bad_ver, &history).unwrap_err();
    assert!(err.to_string().contains("not satisfied"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        before
    );

    // Semantic fault on dlt@1 (missing source.client.base_url) is refused even when JSON Schema passes.
    let bad_dlt_with = serde_json::json!({
        "source": {},
        "out": "data/out.jsonl",
    });
    let bad_dlt = OperatorRequest {
        operator: "dlt@1",
        name: "fetch_api",
        with: &bad_dlt_with,
        description: None,
        stage: None,
        group: None,
        tags: &[],
    };
    let err = record_operator(&dir, &bad_dlt, &history).unwrap_err();
    assert!(err.to_string().contains("base_url"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        before
    );

    // Semantic fault on splink@1 (both thresholds set) is refused.
    let bad_splink_with = serde_json::json!({
        "inputs": [{ "role": "a", "path": "a.parquet" }],
        "model": "m.json",
        "out": "o.parquet",
        "threshold_match_probability": 0.9,
        "threshold_match_weight": 5.0,
    });
    let bad_splink = OperatorRequest {
        operator: "splink@1",
        name: "link",
        with: &bad_splink_with,
        description: None,
        stage: None,
        group: None,
        tags: &[],
    };
    let err = record_operator(&dir, &bad_splink, &history).unwrap_err();
    assert!(err.to_string().contains("threshold"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        before
    );
}

#[test]
fn operator_update_rewrites_with_preserving_comments_and_sibling_steps() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proto");
    std::fs::create_dir_all(&dir).unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let original = "\
# Top-level comment
name: embed_demo

steps:
  # Fetch source
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.com/data.csv
      out: data/data.csv

  # Project embeddings into 2D
  - name: project
    op: umap_project@1
    with:
      input: build/embed.parquet
      columns:
        - embedding
      out: build/umap.parquet
      neighbors: 15
      metric: euclidean
    description: Keep existing why

  # Export final table
  - name: export
    op: parquet_export@1
    with:
      input: summary
      dest: build/summary.parquet
";
    std::fs::write(dir.join(MANIFEST_FILENAME), original).unwrap();
    let history_before = history.entries(&dir).unwrap().len();

    let next_with = serde_json::json!({
        "input": "build/embed.parquet",
        "columns": ["embedding"],
        "out": "build/umap.parquet",
        "neighbors": 12,
        "metric": "cosine",
    });
    let updated = update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "project",
            with: &next_with,
            description: DescriptionUpdate::Keep,
        },
        &history,
    )
    .expect("update succeeds");
    assert_eq!(updated.operator, "umap_project@1");

    let after = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
    assert!(after.contains("# Top-level comment\n"), "{after}");
    assert!(after.contains("  # Fetch source\n"), "{after}");
    assert!(
        after.contains("  # Project embeddings into 2D\n"),
        "{after}"
    );
    assert!(after.contains("  # Export final table\n"), "{after}");
    assert!(
        after.contains("      url: https://example.com/data.csv\n      out: data/data.csv\n"),
        "{after}"
    );
    assert!(
        after.contains("      input: summary\n      dest: build/summary.parquet\n"),
        "{after}"
    );

    let manifest = Manifest::load(&dir).expect("reloads cleanly");
    assert_eq!(manifest.top_level_steps().len(), 3);
    let project = &manifest.top_level_steps()[1];
    assert_eq!(project.op.as_deref(), Some("umap_project@1"));
    assert_eq!(project.description.as_deref(), Some("Keep existing why"));
    assert_eq!(project.with, serde_yaml::to_value(&next_with).ok());
    assert!(
        history.entries(&dir).unwrap().len() > history_before,
        "update appends a history version"
    );
}

#[test]
fn operator_update_description_keep_set_and_clear() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proto");
    std::fs::create_dir_all(&dir).unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "\
name: desc_demo
steps:
  - name: export
    op: parquet_export@1
    with:
      input: orders
      dest: build/orders.parquet
",
    )
    .unwrap();

    let with = serde_json::json!({
        "input": "orders",
        "dest": "build/orders_v2.parquet",
    });

    // Keep on a step without description keeps it absent.
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "export",
            with: &with,
            description: DescriptionUpdate::Keep,
        },
        &history,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[0].description,
        None
    );

    // Set adds description when previously absent (with YAML quoting when needed).
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "export",
            with: &with,
            description: DescriptionUpdate::Set("Export: orders v2"),
        },
        &history,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[0]
            .description
            .as_deref(),
        Some("Export: orders v2")
    );

    // Set replaces existing description.
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "export",
            with: &with,
            description: DescriptionUpdate::Set("New why"),
        },
        &history,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[0]
            .description
            .as_deref(),
        Some("New why")
    );

    // Keep preserves existing description.
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "export",
            with: &with,
            description: DescriptionUpdate::Keep,
        },
        &history,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[0]
            .description
            .as_deref(),
        Some("New why")
    );

    // Clear removes existing description.
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "export",
            with: &with,
            description: DescriptionUpdate::Clear,
        },
        &history,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[0].description,
        None
    );
    assert!(
        !std::fs::read_to_string(dir.join(MANIFEST_FILENAME))
            .unwrap()
            .contains("description:"),
        "Clear removes the description key from a block mapping"
    );

    // Clear when already absent is a clean no-op on description.
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "export",
            with: &with,
            description: DescriptionUpdate::Clear,
        },
        &history,
    )
    .unwrap();
    assert_eq!(
        Manifest::load(&dir).unwrap().top_level_steps()[0].description,
        None
    );
}

#[test]
fn operator_update_refuses_missing_non_op_and_invalid_with() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proto");
    std::fs::create_dir_all(&dir).unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let original = "\
name: refuse_demo
steps:
  - name: load
    sql: models/01_load.sql
  - name: shell_step
    command: echo hi
  - name: fetch_api
    op: dlt@1
    with:
      source:
        client:
          base_url: https://example.com
        resources:
          - items
      out: data/items.jsonl
";
    std::fs::write(dir.join(MANIFEST_FILENAME), original).unwrap();

    // Missing step
    let err = update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "ghost",
            with: &serde_json::json!({}),
            description: DescriptionUpdate::Keep,
        },
        &history,
    )
    .unwrap_err();
    assert!(err.to_string().contains("ghost"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        original
    );

    // SQL step
    let err = update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "load",
            with: &serde_json::json!({}),
            description: DescriptionUpdate::Keep,
        },
        &history,
    )
    .unwrap_err();
    assert!(err.to_string().contains("load"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        original
    );

    // Command step
    let err = update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "shell_step",
            with: &serde_json::json!({}),
            description: DescriptionUpdate::Keep,
        },
        &history,
    )
    .unwrap_err();
    assert!(err.to_string().contains("shell_step"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        original
    );

    // Semantic invalid with: on dlt@1 (missing source.client.base_url)
    let err = update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "fetch_api",
            with: &serde_json::json!({ "source": {}, "out": "data/items.jsonl" }),
            description: DescriptionUpdate::Keep,
        },
        &history,
    )
    .unwrap_err();
    assert!(err.to_string().contains("base_url"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        original
    );

    // Empty description refused
    let err = update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "fetch_api",
            with: &serde_json::json!({
                "source": { "client": { "base_url": "https://example.com" }, "resources": ["items"] },
                "out": "data/items.jsonl"
            }),
            description: DescriptionUpdate::Set("   "),
        },
        &history,
    )
    .unwrap_err();
    assert!(err.to_string().contains("empty"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
        original
    );
}

#[test]
fn operator_update_handles_flow_mapping_inline_with_and_dash_line_description() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proto");
    std::fs::create_dir_all(&dir).unwrap();
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "\
name: edge_demo
steps:
  - { name: flow_step, op: parquet_export@1, with: { input: orders, dest: build/a.parquet }, description: Old flow }
  - description: On dash line
    name: dash_step
    op: parquet_export@1
    with: { input: orders, dest: build/b.parquet }
",
    )
    .unwrap();

    let next_a = serde_json::json!({
        "input": "orders",
        "dest": "build/a2.parquet",
    });
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "flow_step",
            with: &next_a,
            description: DescriptionUpdate::Set("Export a, b } [c]"),
        },
        &history,
    )
    .expect("flow mapping description with comma and braces succeeds");
    let m = Manifest::load(&dir).unwrap();
    assert_eq!(
        m.top_level_steps()[0].with,
        serde_yaml::to_value(&next_a).ok()
    );
    assert_eq!(
        m.top_level_steps()[0].description.as_deref(),
        Some("Export a, b } [c]")
    );

    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "flow_step",
            with: &next_a,
            description: DescriptionUpdate::Clear,
        },
        &history,
    )
    .expect("flow mapping update clear succeeds");
    let m = Manifest::load(&dir).unwrap();
    assert_eq!(
        m.top_level_steps()[0].with,
        serde_yaml::to_value(&next_a).ok()
    );
    assert_eq!(m.top_level_steps()[0].description, None);

    let next_b = serde_json::json!({
        "input": "orders",
        "dest": "build/b2.parquet",
    });
    update_operator(
        &dir,
        &OperatorUpdateRequest {
            step: "dash_step",
            with: &next_b,
            description: DescriptionUpdate::Clear,
        },
        &history,
    )
    .expect("dash-line description clear and inline with rewrite succeed");
    let m = Manifest::load(&dir).unwrap();
    assert_eq!(
        m.top_level_steps()[1].with,
        serde_yaml::to_value(&next_b).ok()
    );
    assert_eq!(m.top_level_steps()[1].description, None);
}
