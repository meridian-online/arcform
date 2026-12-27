//! Operations that write a file or a remote table, and their previews.

use super::*;

fn test_sink_parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "required": ["path"],
        "additionalProperties": false,
        "properties": {
            "path": {
                "type": "string",
                "x-kind": "output_path",
                "description": "Destination file, directory, or remote URL."
            },
            "partition_by": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] }
            }
        }
    })
}

fn test_sink_sql(recording: &Recording) -> String {
    let escaped_path = recording.text("path").replace('\'', "''");
    if let Some(cols) = recording
        .arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_array)
    {
        let cols: Vec<String> = cols
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(column_ident)
            .collect();
        format!(
            "COPY {} TO '{escaped_path}' (FORMAT parquet, PARTITION_BY ({}));\n",
            from_ident(recording.on),
            cols.join(", "),
        )
    } else {
        format!(
            "COPY {} TO '{escaped_path}' (HEADER);\n",
            from_ident(recording.on),
        )
    }
}

fn test_sink_preview_sql(recording: &Recording) -> String {
    format!("SELECT * FROM {}", from_ident(recording.on))
}

fn test_sink_outputs(recording: &Recording) -> Vec<DeclaredOutput> {
    let path = recording.text("path");
    let kind = if matches!(path_place(path), PathPlace::Remote(_)) {
        OutputKind::Url
    } else if recording.arguments.contains_key("partition_by") {
        OutputKind::Directory
    } else {
        OutputKind::File
    };
    vec![DeclaredOutput {
        path: path.to_string(),
        kind,
    }]
}

fn test_sink_operation(preview_sql: fn(&Recording) -> String) -> Operation {
    Operation {
        long_name: "write-test-sink",
        stage: Stage::Publish,
        summary: "Test-only sink operation.",
        reads: &[Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table to write.",
        }],
        writes: &[STEP_OUTPUT],
        parameters: test_sink_parameters,
        sql: test_sink_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: Some(sink_path_notes),
        extensions: None,
        extension_hint: None,
        preview_sql: Some(preview_sql),
        outputs: Some(test_sink_outputs),
    }
}

#[test]
fn sink_operation_model_exposes_preview_sql_and_typed_outputs() {
    const {
        assert!(!STEP_FILE.list);
        assert!(STEP_FILE.required);
        assert!(!STEP_OUTPUT.list);
        assert!(STEP_OUTPUT.required);
    }
    assert_eq!(STEP_FILE.name, "out");
    assert_eq!(STEP_FILE.kind, "file");
    assert_eq!(STEP_FILE.of, None);
    assert_eq!(STEP_FILE.min_items, None);

    assert_eq!(STEP_OUTPUT.name, "out");
    assert_eq!(STEP_OUTPUT.kind, "any");
    assert_eq!(STEP_OUTPUT.of, None);
    assert_eq!(STEP_OUTPUT.min_items, None);

    let op = test_sink_operation(test_sink_preview_sql);
    let desc = description(
        op.long_name,
        op.summary,
        op.reads,
        op.writes,
        (op.parameters)(),
    );
    assert_eq!(desc["writes"][0]["name"], STEP_OUTPUT.name);
    assert_eq!(desc["writes"][0]["kind"], STEP_OUTPUT.kind);
    let file_desc = description(
        op.long_name,
        op.summary,
        op.reads,
        &[STEP_FILE],
        (op.parameters)(),
    );
    assert_eq!(file_desc["writes"][0]["name"], STEP_FILE.name);
    assert_eq!(file_desc["writes"][0]["kind"], STEP_FILE.kind);

    let empty_reads = serde_json::Map::new();
    let build = |args: serde_json::Value| {
        let args = arguments(args);
        let req = OperationRequest {
            long_name: op.long_name,
            on: Some("orders"),
            reads: &empty_reads,
            name: "export_orders",
            arguments: &args,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        };
        operation_model_for(&op, &req).expect("operation_model_for")
    };

    // Portable local file (including single quotes and spaces).
    let file_model = build(serde_json::json!({ "path": "exports/Q1 '26 sales.csv" }));
    assert_eq!(
        file_model.outputs,
        vec![DeclaredOutput {
            path: "exports/Q1 '26 sales.csv".to_string(),
            kind: OutputKind::File,
        }]
    );
    assert_eq!(
        file_model.preview_sql.as_deref(),
        Some("SELECT * FROM orders")
    );
    assert!(
        !file_model
            .preview_sql
            .as_deref()
            .unwrap()
            .to_ascii_uppercase()
            .contains("COPY"),
        "preview_sql must never contain COPY: {:?}",
        file_model.preview_sql
    );
    assert!(
        file_model
            .model
            .contains("COPY orders TO 'exports/Q1 ''26 sales.csv' (HEADER);"),
        "model SQL must escape single quotes: {}",
        file_model.model
    );
    assert!(file_model.notes.is_empty());

    // Plain relative local file.
    let simple_file = build(serde_json::json!({ "path": "exports/orders.csv" }));
    assert_eq!(
        simple_file.outputs,
        vec![DeclaredOutput {
            path: "exports/orders.csv".to_string(),
            kind: OutputKind::File,
        }]
    );
    assert_eq!(
        serde_json::to_value(&simple_file.outputs[0]).unwrap(),
        serde_json::json!({ "path": "exports/orders.csv", "kind": "file" })
    );

    // Partitioned directory output.
    let dir_model = build(serde_json::json!({
        "path": "exports/by_region",
        "partition_by": ["region"]
    }));
    assert_eq!(
        dir_model.outputs,
        vec![DeclaredOutput {
            path: "exports/by_region".to_string(),
            kind: OutputKind::Directory,
        }]
    );
    assert_eq!(
        serde_json::to_value(&dir_model.outputs[0]).unwrap(),
        serde_json::json!({ "path": "exports/by_region", "kind": "directory" })
    );
    assert_eq!(
        dir_model.preview_sql.as_deref(),
        Some("SELECT * FROM orders")
    );

    // Remote URL output.
    let url_model = build(serde_json::json!({ "path": "s3://bucket/orders.parquet" }));
    assert_eq!(
        url_model.outputs,
        vec![DeclaredOutput {
            path: "s3://bucket/orders.parquet".to_string(),
            kind: OutputKind::Url,
        }]
    );
    assert_eq!(
        serde_json::to_value(&url_model.outputs[0]).unwrap(),
        serde_json::json!({ "path": "s3://bucket/orders.parquet", "kind": "url" })
    );
    assert_eq!(url_model.notes.len(), 1);

    // Non-sink catalogue operations keep preview_sql = None and outputs = [].
    let filter_args = arguments(serde_json::json!({ "where": "amount > 10" }));
    let filter_model = operation_model(&OperationRequest {
        long_name: FILTER_ROWS,
        on: Some("orders"),
        reads: &empty_reads,
        name: "big_orders",
        arguments: &filter_args,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    })
    .expect("filter-rows model");
    assert_eq!(filter_model.preview_sql, None);
    assert!(filter_model.outputs.is_empty());
}

#[test]
fn sink_operation_refuses_blank_control_and_non_read_only_preview() {
    let op = test_sink_operation(test_sink_preview_sql);
    let empty_reads = serde_json::Map::new();

    // "x-kind": "output_path" refuses empty, whitespace-only, and control chars.
    for (what, bad_path) in [
        ("empty", ""),
        ("spaces", "   "),
        ("tab and newline", "\t\n"),
        ("embedded NUL", "a\0b"),
        ("newline in path", "exports/a\nb.csv"),
        ("bell control", "exports/a\x07b.csv"),
    ] {
        let args = arguments(serde_json::json!({ "path": bad_path }));
        let err = op
            .model(Some("orders"), &empty_reads, "export_orders", &args)
            .expect_err(what);
        assert!(
            err.to_string().contains("path"),
            "{what}: expected path refusal, got {err}"
        );
    }

    // Valid single read-only SELECT shapes (plain, CTE, set operation) are admitted.
    type PreviewFn = fn(&Recording) -> String;
    let valid_args = arguments(serde_json::json!({ "path": "exports/orders.csv" }));
    let valid_previews: [(&str, PreviewFn); 3] = [
        ("plain select", |_| "SELECT * FROM orders".to_string()),
        ("cte select", |_| {
            "WITH base AS (SELECT * FROM orders) SELECT * FROM base;".to_string()
        }),
        ("union select", |_| {
            "SELECT id FROM orders UNION ALL SELECT id FROM returns".to_string()
        }),
    ];
    for (what, preview_fn) in valid_previews {
        let valid_op = test_sink_operation(preview_fn);
        valid_op
            .model(Some("orders"), &empty_reads, "export_orders", &valid_args)
            .unwrap_or_else(|e| panic!("{what} should pass: {e}"));
    }

    // Non-read-only, empty, unparseable, or multi-statement preview_sql is refused.
    let bad_previews: [(&str, PreviewFn); 11] = [
        ("empty", |_| String::new()),
        ("whitespace", |_| "   \n\t ".to_string()),
        ("copy statement", |_| {
            "COPY orders TO 'exports/orders.csv'".to_string()
        }),
        ("copy query", |_| {
            "COPY (SELECT * FROM orders) TO 'exports/orders.csv'".to_string()
        }),
        ("drop table", |_| "DROP TABLE orders".to_string()),
        ("create table", |_| {
            "CREATE TABLE x AS SELECT * FROM orders".to_string()
        }),
        ("insert", |_| "INSERT INTO orders VALUES (1)".to_string()),
        ("two selects", |_| {
            "SELECT * FROM orders; SELECT 1".to_string()
        }),
        ("select then drop", |_| {
            "SELECT * FROM orders; DROP TABLE orders".to_string()
        }),
        ("load then select", |_| {
            "LOAD parquet; SELECT * FROM orders".to_string()
        }),
        ("nul byte", |_| "SELECT * FROM orders\0".to_string()),
    ];
    for (what, preview_fn) in bad_previews {
        let bad_op = test_sink_operation(preview_fn);
        let err = bad_op
            .model(Some("orders"), &empty_reads, "export_orders", &valid_args)
            .expect_err(what);
        assert!(
            err.to_string().contains("preview"),
            "{what}: expected preview SQL refusal, got {err}"
        );
    }
}

#[test]
fn sink_path_notes_distinguish_portable_outside_and_remote_paths() {
    let notes = |path: &str| sink_path_notes(&arguments(serde_json::json!({ "path": path })));

    for portable in [
        "exports/Q1 '26 sales.csv",
        "exports/orders.csv",
        "./exports/orders.csv",
        "exports/sub/../orders.csv",
    ] {
        assert_eq!(notes(portable), Vec::<String>::new(), "{portable}");
    }

    for outside in [
        "/tmp/out.csv",
        "~/out.csv",
        "file:///tmp/out.csv",
        "FILE:///tmp/out.csv",
        "../outside/out.csv",
        "exports/../../outside/out.csv",
    ] {
        let got = notes(outside);
        assert_eq!(got.len(), 1, "{outside}: {got:?}");
        assert!(
            got[0].contains(&format!("`{outside}`"))
                && got[0].contains("outside the Protocol's folder")
                && !got[0].contains("remote"),
            "{outside}: {got:?}"
        );
        assert!(got[0].ends_with('.') && !got[0].contains('\n'), "{outside}");
    }

    for remote in [
        "s3://bucket/out.parquet",
        "r2://bucket/out.parquet",
        "gs://bucket/out.parquet",
        "gcs://bucket/out.parquet",
        "azblob://container/out.parquet",
        "https://example.com/out.csv",
    ] {
        let got = notes(remote);
        assert_eq!(got.len(), 1, "{remote}: {got:?}");
        assert!(
            got[0].contains(&format!("`{remote}`"))
                && got[0].contains("remote")
                && got[0].contains("preview"),
            "{remote}: {got:?}"
        );
        assert!(got[0].ends_with('.') && !got[0].contains('\n'), "{remote}");
    }
}

#[test]
fn leaves_the_folder_rejects_home_relative_paths() {
    for outside in [
        "~",
        "~/out.csv",
        "~\\out.csv",
        "~draft.csv",
        "/abs/out.csv",
        "../out.csv",
    ] {
        assert!(leaves_the_folder(outside), "{outside}");
    }
    for inside in ["exports/out.csv", "./exports/out.csv", "exports/~draft.csv"] {
        assert!(!leaves_the_folder(inside), "{inside}");
    }
}
