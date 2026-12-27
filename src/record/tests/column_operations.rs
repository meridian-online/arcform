//! The operations that reorder, split, encode, scale and map columns.

use super::*;

#[test]
fn partition_window_probe_admits_columns_and_refuses_escapes_orders_and_constants() {
    assert!(probe_partition_in_window("scale-column", "partition_by", "region").is_ok());
    assert!(
        probe_partition_in_window("scale-column", "partition_by", "region, lower(product)").is_ok()
    );
    for bad in [
        "region ORDER BY id",
        "region) + (1",
        "region AS r",
        "1",
        "'north'",
        "region; DROP TABLE orders",
    ] {
        assert!(
            probe_partition_in_window("scale-column", "partition_by", bad).is_err(),
            "{bad:?} should be refused"
        );
    }
}

#[test]
fn reorder_columns_writes_exclude_by_default_and_plain_select_when_dropping_others() {
    let op = operation(REORDER_COLUMNS).unwrap();
    let keep = arguments(serde_json::json!({ "columns": ["amount", "order"] }));
    op.admit(&keep).unwrap();
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);
    let sql = (op.sql)(&Recording {
        name: "reordered",
        on: "orders",
        reads: &reads,
        arguments: &keep,
    });
    assert_eq!(
        sql,
        "CREATE OR REPLACE TABLE \"reordered\" AS\n\
             SELECT amount, \"order\", * EXCLUDE (amount, \"order\")\n\
             FROM orders;\n"
    );

    let drop = arguments(serde_json::json!({
        "columns": ["amount", "id"],
        "keep_others": false
    }));
    op.admit(&drop).unwrap();
    let sql_drop = (op.sql)(&Recording {
        name: "subset",
        on: "orders",
        reads: &reads,
        arguments: &drop,
    });
    assert_eq!(
        sql_drop,
        "CREATE OR REPLACE TABLE \"subset\" AS\nSELECT amount, id\nFROM orders;\n"
    );

    let dup = arguments(serde_json::json!({ "columns": ["Amount", "amount"] }));
    assert!(op.admit(&dup).is_err());
}

#[test]
fn split_column_admits_each_mode_and_refuses_mismatched_options() {
    let op = operation(SPLIT_COLUMN).unwrap();
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);

    let delim = arguments(serde_json::json!({
        "column": "customer",
        "delimiter": " ",
        "into": ["first_name", "last_name"]
    }));
    op.admit(&delim).unwrap();
    let sql = (op.sql)(&Recording {
        name: "split_names",
        on: "orders",
        reads: &reads,
        arguments: &delim,
    });
    assert!(sql.contains("string_split(CAST(customer AS VARCHAR), ' ')[1] AS __arc_split_1"));
    assert!(sql.contains("ALTER TABLE \"split_names\" RENAME COLUMN __arc_split_2 TO last_name;"));

    let pos = arguments(serde_json::json!({
        "column": "order_date",
        "mode": "position",
        "starts": [1, 6, 9],
        "widths": [4, 2, 2],
        "into": ["year", "month", "day"],
        "keep_source": false
    }));
    op.admit(&pos).unwrap();
    let pos_sql = (op.sql)(&Recording {
        name: "split_dates",
        on: "orders",
        reads: &reads,
        arguments: &pos,
    });
    assert!(pos_sql.contains(
        "SELECT * EXCLUDE (order_date), substr(CAST(order_date AS VARCHAR), 1, 4) AS __arc_split_1"
    ));
    assert!(pos_sql.contains("substr(CAST(order_date AS VARCHAR), 9, 2) AS __arc_split_3"));

    let list = arguments(serde_json::json!({
        "column": "tags",
        "mode": "list",
        "delimiter": "|",
        "into": ["tag_list"]
    }));
    op.admit(&list).unwrap();
    let list_sql = (op.sql)(&Recording {
        name: "tag_lists",
        on: "orders",
        reads: &reads,
        arguments: &list,
    });
    assert!(list_sql.contains("string_split(CAST(tags AS VARCHAR), '|') AS __arc_split_1"));

    for bad in [
        serde_json::json!({ "column": "c", "into": ["a"], "delimiter": "" }),
        serde_json::json!({ "column": "c", "into": ["a", "A"], "delimiter": "," }),
        serde_json::json!({ "column": "c", "mode": "list", "delimiter": ",", "into": ["a", "b"] }),
        serde_json::json!({ "column": "c", "mode": "position", "into": ["a", "b"], "widths": [2] }),
        serde_json::json!({ "column": "c", "mode": "position", "into": ["a"], "widths": [2], "delimiter": "," }),
        serde_json::json!({ "column": "c", "mode": "delimiter", "into": ["a"], "delimiter": ",", "widths": [2] }),
    ] {
        assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn promote_headers_admits_modes_and_refuses_cross_mode_options() {
    let op = operation(PROMOTE_HEADERS).unwrap();
    let reads = Reads(vec![("table", vec!["raw".to_string()])]);

    for ok_args in [
        serde_json::json!({}),
        serde_json::json!({ "mode": "promote", "row": 2 }),
        serde_json::json!({ "mode": "demote" }),
        serde_json::json!({ "mode": "clean", "style": "snake" }),
    ] {
        let args = arguments(ok_args);
        op.admit(&args).unwrap();
        let sql = (op.sql)(&Recording {
            name: "hdrs",
            on: "raw",
            reads: &reads,
            arguments: &args,
        });
        assert!(sql.contains("SET VARIABLE __arc_headers_sql ="));
        assert!(sql.contains("CREATE OR REPLACE TABLE \"hdrs\" AS"));
    }

    for bad in [
        serde_json::json!({ "mode": "demote", "row": 2 }),
        serde_json::json!({ "mode": "promote", "style": "snake" }),
        serde_json::json!({ "mode": "promote", "row": 0 }),
    ] {
        assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn set_column_metadata_writes_sorted_json_comment_and_requires_a_field() {
    let op = operation(SET_COLUMN_METADATA).unwrap();
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);
    let args = arguments(serde_json::json!({
        "column": "amount",
        "unit": "USD",
        "role": "measure",
        "format": "currency",
        "description": "Order's gross total"
    }));
    op.admit(&args).unwrap();
    let sql = (op.sql)(&Recording {
        name: "annotated",
        on: "orders",
        reads: &reads,
        arguments: &args,
    });
    assert_eq!(
        sql,
        "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"annotated\" AS\n\
             SELECT *\n\
             FROM orders;\n\
             COMMENT ON COLUMN \"annotated\".amount IS '{\"description\":\"Order''s gross total\",\"format\":\"currency\",\"role\":\"measure\",\"unit\":\"USD\"}';\n\
             COMMIT;\n"
    );

    let multi = arguments(serde_json::json!({
        "columns": [
            { "column": "amount", "role": "measure", "unit": "USD" },
            { "column": "region", "role": "dimension", "description": "Sales region" }
        ]
    }));
    op.admit(&multi).unwrap();
    let multi_sql = (op.sql)(&Recording {
        name: "annotated",
        on: "orders",
        reads: &reads,
        arguments: &multi,
    });
    assert_eq!(
        multi_sql,
        "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"annotated\" AS\n\
             SELECT *\n\
             FROM orders;\n\
             COMMENT ON COLUMN \"annotated\".amount IS '{\"role\":\"measure\",\"unit\":\"USD\"}';\n\
             COMMENT ON COLUMN \"annotated\".region IS '{\"description\":\"Sales region\",\"role\":\"dimension\"}';\n\
             COMMIT;\n"
    );

    for bad in [
        serde_json::json!({}),
        serde_json::json!({ "role": "measure" }),
        serde_json::json!({ "column": "amount" }),
        serde_json::json!({ "column": "amount", "role": "unknown_role" }),
        serde_json::json!({ "column": "amount", "unit": "  " }),
        serde_json::json!({ "column": "amount", "description": "line1\nline2" }),
        serde_json::json!({
            "column": "amount",
            "role": "measure",
            "columns": [{ "column": "region", "role": "dimension" }]
        }),
        serde_json::json!({
            "columns": [{ "column": "amount" }]
        }),
        serde_json::json!({
            "columns": [
                { "column": "amount", "role": "measure" },
                { "column": "AMOUNT", "unit": "USD" }
            ]
        }),
    ] {
        assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn encode_column_admits_all_four_methods_and_refuses_bad_combinations() {
    let op = operation(ENCODE_COLUMN).unwrap();
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);

    for ok_args in [
        serde_json::json!({ "column": "product" }),
        serde_json::json!({ "column": "product", "prefix": "", "include_null": true, "keep_source": false }),
        serde_json::json!({ "column": "product", "categories": ["widget", "gadget"], "include_null": true }),
        serde_json::json!({ "method": "label", "column": "product" }),
        serde_json::json!({ "method": "label", "column": "product", "categories": ["low", "high"], "into": "rank" }),
        serde_json::json!({ "method": "target", "column": "region", "target": "amount", "into": "region_mean" }),
        serde_json::json!({ "method": "collapse", "columns": ["widget", "gadget"], "into": "product", "keep_source": false }),
    ] {
        let args = arguments(ok_args.clone());
        op.admit(&args).unwrap_or_else(|e| panic!("{ok_args}: {e}"));
        let sql = (op.sql)(&Recording {
            name: "enc",
            on: "orders",
            reads: &reads,
            arguments: &args,
        });
        assert!(sql.contains("CREATE OR REPLACE TABLE \"enc\" AS"), "{sql}");
    }

    for bad in [
        serde_json::json!({}),
        serde_json::json!({ "column": "product", "prefix": "a\nb" }),
        serde_json::json!({ "column": "product", "prefix": "", "categories": [""] }),
        serde_json::json!({ "column": "product", "categories": ["A", "a"] }),
        serde_json::json!({ "column": "product", "categories": ["missing"], "include_null": true }),
        serde_json::json!({ "method": "label", "column": "product", "prefix": "p_" }),
        serde_json::json!({ "method": "target", "column": "region" }),
        serde_json::json!({ "method": "collapse", "columns": ["a", "A"], "into": "out" }),
        serde_json::json!({ "method": "collapse", "columns": ["a"] }),
    ] {
        assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn scale_column_admits_each_method_and_probes_partition_and_bounds() {
    let op = operation(SCALE_COLUMN).unwrap();
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);

    for ok_args in [
        serde_json::json!({ "column": "amount" }),
        serde_json::json!({ "column": "amount", "method": "zscore", "partition_by": "region", "into": "z" }),
        serde_json::json!({ "column": "amount", "method": "minmax", "min": -1, "max": 1 }),
        serde_json::json!({ "column": "amount", "method": "robust", "into": "rob" }),
        serde_json::json!({ "column": "amount", "method": "log" }),
        serde_json::json!({ "column": "amount", "method": "log1p" }),
        serde_json::json!({ "column": "amount", "method": "log10" }),
    ] {
        let args = arguments(ok_args.clone());
        op.admit(&args).unwrap_or_else(|e| panic!("{ok_args}: {e}"));
        let sql = (op.sql)(&Recording {
            name: "scaled",
            on: "orders",
            reads: &reads,
            arguments: &args,
        });
        assert!(
            sql.contains("CREATE OR REPLACE TABLE \"scaled\" AS"),
            "{sql}"
        );
    }

    for bad in [
        serde_json::json!({ "column": "amount", "method": "zscore", "min": 0 }),
        serde_json::json!({ "column": "amount", "method": "minmax", "min": 5, "max": 5 }),
        serde_json::json!({ "column": "amount", "method": "minmax", "min": 10, "max": 2 }),
        serde_json::json!({ "column": "amount", "method": "log", "partition_by": "region" }),
        serde_json::json!({ "column": "amount", "partition_by": "1" }),
        serde_json::json!({ "column": "amount", "partition_by": "region ORDER BY id" }),
    ] {
        assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn map_schema_admits_nested_mapping_entries_and_refuses_bad_types_or_expressions() {
    let op = operation(MAP_SCHEMA).unwrap();
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);

    let args = arguments(serde_json::json!({
        "mapping": [
            { "to": "customer_name", "from": "customer", "type": "VARCHAR" },
            { "to": "qty", "from": "raw_qty", "type": "INTEGER", "default": "0" },
            { "to": "source", "default": "'web'", "type": "VARCHAR" },
            { "to": "placeholder", "type": "DATE" }
        ],
        "try_cast": true,
        "keep_unmapped": true
    }));
    op.admit(&args).unwrap();
    let sql = (op.sql)(&Recording {
        name: "mapped",
        on: "orders",
        reads: &reads,
        arguments: &args,
    });
    assert!(sql.starts_with("BEGIN TRANSACTION;\n"), "{sql}");
    assert!(
        sql.contains("TRY_CAST(customer AS VARCHAR) AS __arc_map_0"),
        "{sql}"
    );
    assert!(
        sql.contains("coalesce(TRY_CAST(raw_qty AS INTEGER), CAST(0 AS INTEGER)) AS __arc_map_1"),
        "{sql}"
    );
    assert!(
        sql.contains("CAST('web' AS VARCHAR) AS __arc_map_2"),
        "{sql}"
    );
    assert!(sql.contains("CAST(NULL AS DATE) AS __arc_map_3"), "{sql}");
    assert!(sql.contains("* EXCLUDE (customer, raw_qty)"), "{sql}");
    assert!(
        sql.contains("ALTER TABLE \"mapped\" RENAME COLUMN __arc_map_0 TO customer_name;"),
        "{sql}"
    );
    assert!(
        sql.contains("ALTER TABLE \"mapped\" RENAME COLUMN __arc_map_3 TO placeholder;"),
        "{sql}"
    );

    let tight = arguments(serde_json::json!({
        "mapping": [
            { "to": "customer_name", "from": "customer", "type": "VARCHAR" }
        ]
    }));
    op.admit(&tight).unwrap();
    let tight_sql = (op.sql)(&Recording {
        name: "mapped",
        on: "orders",
        reads: &reads,
        arguments: &tight,
    });
    assert!(!tight_sql.contains("BEGIN TRANSACTION"), "{tight_sql}");
    assert!(
        tight_sql.contains("CAST(customer AS VARCHAR) AS customer_name"),
        "{tight_sql}"
    );

    for bad in [
        serde_json::json!({ "mapping": [] }),
        serde_json::json!({ "mapping": [{ "from": "a" }] }),
        serde_json::json!({ "mapping": [{ "to": "a" }, { "to": "A" }] }),
        serde_json::json!({ "mapping": [{ "to": "a", "extra": 1 }] }),
        serde_json::json!({ "mapping": [{ "to": "a", "type": "INTEGER) AS x, (1" }] }),
        serde_json::json!({ "mapping": [{ "to": "a", "default": "1; DROP TABLE orders" }] }),
        serde_json::json!({ "mapping": [{ "to": "  " }] }),
    ] {
        assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn cluster_values_admits_all_methods_and_refuses_levenshtein_key_or_bad_distance() {
    let op = operation(CLUSTER_VALUES).unwrap();
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);

    for ok_args in [
        serde_json::json!({ "column": "customer" }),
        serde_json::json!({ "column": "customer", "output": "key", "into": "fp" }),
        serde_json::json!({ "column": "customer", "method": "soundex" }),
        serde_json::json!({ "column": "customer", "method": "soundex", "output": "key", "into": "sdx" }),
        serde_json::json!({ "column": "customer", "method": "levenshtein", "max_distance": 2, "into": "canon" }),
    ] {
        let args = arguments(ok_args.clone());
        op.admit(&args).unwrap_or_else(|e| panic!("{ok_args}: {e}"));
        let sql = (op.sql)(&Recording {
            name: "clustered",
            on: "orders",
            reads: &reads,
            arguments: &args,
        });
        assert!(
            sql.contains("CREATE OR REPLACE TABLE \"clustered\" AS"),
            "{sql}"
        );
    }

    for bad in [
        serde_json::json!({ "column": "customer", "method": "levenshtein", "output": "key" }),
        serde_json::json!({ "column": "customer", "method": "fingerprint", "max_distance": 2 }),
        serde_json::json!({ "column": "customer", "method": "levenshtein", "max_distance": 0 }),
        serde_json::json!({ "column": "customer", "method": "levenshtein", "max_distance": 6 }),
    ] {
        assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
    }
}
