//! The operations that sample, number, fill, expand and patch rows.

use super::*;

#[test]
fn the_sample_takes_count_or_percent_method_seed_stratify_or_split() {
    let schema = sample_rows_parameters();
    assert!(schema.get("required").is_none());
    assert_eq!(schema["additionalProperties"], serde_json::json!(false));
    assert_eq!(schema["properties"]["count"]["type"], "integer");
    assert_eq!(schema["properties"]["count"]["minimum"], 0);
    assert_eq!(schema["properties"]["percent"]["type"], "number");
    assert_eq!(schema["properties"]["percent"]["minimum"], 0);
    assert_eq!(schema["properties"]["percent"]["maximum"], 100);
    assert_eq!(
        schema["properties"]["method"]["enum"],
        serde_json::json!(SAMPLE_METHODS)
    );
    assert_eq!(schema["properties"]["seed"]["type"], "integer");
    assert_eq!(schema["properties"]["stratify_by"]["x-kind"], "partition");
    assert_eq!(schema["properties"]["split_column"]["x-kind"], "column");
    assert_eq!(schema["properties"]["split_column"]["x-new"], true);
    assert_eq!(
        schema["properties"]["validation_percent"]["exclusiveMinimum"],
        0
    );
}

#[test]
fn the_sample_writes_using_sample_stratified_and_split_sql() {
    let sql_of = |given: serde_json::Value| {
        let given = arguments(given);
        sample_rows_sql(&Recording {
            name: "sampled",
            on: "orders",
            reads: &Reads::default(),
            arguments: &given,
        })
    };
    assert_eq!(
        sql_of(serde_json::json!({ "count": 4, "seed": 42 })),
        "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT *\nFROM orders\nUSING SAMPLE reservoir(4 ROWS) REPEATABLE (42);\n"
    );
    assert_eq!(
        sql_of(serde_json::json!({ "percent": 25.5 })),
        "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT *\nFROM orders\nUSING SAMPLE bernoulli(25.5 PERCENT);\n"
    );
    assert_eq!(
        sql_of(serde_json::json!({ "percent": 50, "method": "system", "seed": 7 })),
        "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT *\nFROM orders\nUSING SAMPLE system(50 PERCENT) REPEATABLE (7);\n"
    );
    assert_eq!(
        sql_of(serde_json::json!({ "count": 2, "stratify_by": "product", "seed": 7 })),
        refuse_working_columns(SAMPLE_ROWS, &[("orders", &["__arc_src"])])
            + "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT __arc_src.*\nFROM orders AS __arc_src\nQUALIFY row_number() OVER (PARTITION BY product\nORDER BY hash(__arc_src, 7)) <= 2;\n"
    );
    let split_sql = sql_of(serde_json::json!({
        "split_column": "split",
        "percent": 60,
        "validation_percent": 20,
        "seed": 42,
    }));
    assert!(split_sql.starts_with("BEGIN TRANSACTION;\n"));
    assert!(split_sql.contains("THEN 'train' WHEN __arc_rn <= round(__arc_n * (60 + 20) / 100.0) THEN 'validation' ELSE 'test'"));
    assert!(
        split_sql
            .ends_with("ALTER TABLE \"sampled\" RENAME COLUMN __arc_split TO split;\nCOMMIT;\n")
    );
}

#[test]
fn sample_rows_admits_valid_requests_and_refuses_invalid_combinations() {
    let op = operation(SAMPLE_ROWS).unwrap();
    for ok_case in [
        serde_json::json!({ "count": 0 }),
        serde_json::json!({ "count": 4, "seed": 42 }),
        serde_json::json!({ "count": 4, "method": "system" }),
        serde_json::json!({ "percent": 25.5, "method": "bernoulli", "seed": 1 }),
        serde_json::json!({ "percent": 20, "stratify_by": "region, product" }),
        serde_json::json!({ "split_column": "split", "percent": 80, "seed": 42 }),
        serde_json::json!({ "split_column": "split", "percent": 60, "validation_percent": 20, "stratify_by": "product" }),
    ] {
        let res = op.admit(&arguments(ok_case.clone()));
        assert!(res.is_ok(), "{ok_case} refused: {res:?}");
    }
    for (bad, expected) in [
        (
            serde_json::json!({}),
            "`sample-rows` needs `count` or `percent`, and neither was given",
        ),
        (
            serde_json::json!({ "count": 5, "percent": 50 }),
            "`sample-rows` takes `count` or `percent`, not both",
        ),
        (
            serde_json::json!({ "count": 5, "method": "bernoulli" }),
            "cannot use method `bernoulli` with `count`",
        ),
        (
            serde_json::json!({ "count": 5, "stratify_by": "region", "method": "reservoir" }),
            "with `stratify_by` does not use `USING SAMPLE`",
        ),
        (
            serde_json::json!({ "percent": 50, "validation_percent": 10 }),
            "needs `split_column` as well",
        ),
        (
            serde_json::json!({ "split_column": "split", "count": 5 }),
            "labels every row by `percent` and does not take `count`",
        ),
        (
            serde_json::json!({ "split_column": "split" }),
            "needs `percent` for the training share",
        ),
        (
            serde_json::json!({ "split_column": "split", "percent": 80, "method": "bernoulli" }),
            "with `split_column` does not use `USING SAMPLE`",
        ),
        (
            serde_json::json!({ "split_column": "split", "percent": 70, "validation_percent": 40 }),
            "add up to more than 100",
        ),
        (
            serde_json::json!({ "split_column": "split", "percent": 70, "validation_percent": 0 }),
            "must be greater than 0",
        ),
        (
            serde_json::json!({ "percent": 101 }),
            "has a maximum of 100",
        ),
        (
            serde_json::json!({ "count": 2, "stratify_by": "1" }),
            "holds a constant",
        ),
        (
            serde_json::json!({ "count": 2, "stratify_by": "region AS r" }),
            "does not read as one `PARTITION BY` clause",
        ),
    ] {
        let err = op
            .admit(&arguments(bad.clone()))
            .expect_err(expected)
            .to_string();
        assert!(err.contains(expected), "{bad}: got {err}");
    }
}

#[test]
fn the_number_rows_takes_column_kind_order_partition_buckets_and_start() {
    let schema = number_rows_parameters();
    assert_eq!(schema["required"], serde_json::json!(["column"]));
    assert_eq!(schema["additionalProperties"], serde_json::json!(false));
    assert_eq!(schema["properties"]["column"]["x-kind"], "column");
    assert_eq!(schema["properties"]["column"]["x-new"], true);
    assert_eq!(
        schema["properties"]["kind"]["enum"],
        serde_json::json!(NUMBER_KINDS)
    );
    assert_eq!(schema["properties"]["kind"]["default"], "row_number");
    assert_eq!(schema["properties"]["order_by"]["x-kind"], "order");
    assert_eq!(schema["properties"]["partition_by"]["x-kind"], "partition");
    assert_eq!(schema["properties"]["buckets"]["minimum"], 1);
    assert_eq!(schema["properties"]["start"]["type"], "integer");
}

#[test]
fn the_number_rows_writes_window_sql_in_a_transaction() {
    let sql_of = |given: serde_json::Value| {
        let given = arguments(given);
        number_rows_sql(&Recording {
            name: "numbered",
            on: "orders",
            reads: &Reads::default(),
            arguments: &given,
        })
    };
    assert_eq!(
        sql_of(serde_json::json!({ "column": "rn" })),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, row_number() OVER () AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO rn;\nCOMMIT;\n"
    );
    assert_eq!(
        sql_of(serde_json::json!({ "column": "rn", "order_by": "amount desc", "start": 0 })),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, row_number() OVER (ORDER BY amount desc\n) - 1 AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO rn;\nCOMMIT;\n"
    );
    assert_eq!(
        sql_of(serde_json::json!({ "column": "rn", "start": 10 })),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, row_number() OVER () + 9 AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO rn;\nCOMMIT;\n"
    );
    assert_eq!(
        sql_of(
            serde_json::json!({ "column": "q", "kind": "ntile", "buckets": 4, "partition_by": "region", "order_by": "amount" })
        ),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, ntile(4) OVER (PARTITION BY region\nORDER BY amount\n) AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO q;\nCOMMIT;\n"
    );
}

#[test]
fn number_rows_admits_valid_requests_and_refuses_invalid_ones() {
    let op = operation(NUMBER_ROWS).unwrap();
    for ok_case in [
        serde_json::json!({ "column": "rn" }),
        serde_json::json!({ "column": "rn", "start": 0, "partition_by": "region" }),
        serde_json::json!({ "column": "rk", "kind": "rank", "order_by": "amount desc" }),
        serde_json::json!({ "column": "drk", "kind": "dense_rank", "order_by": "amount desc", "partition_by": "region" }),
        serde_json::json!({ "column": "q", "kind": "ntile", "buckets": 4, "order_by": "amount" }),
        serde_json::json!({ "column": "pr", "kind": "percent_rank", "order_by": "amount" }),
        serde_json::json!({ "column": "cd", "kind": "cume_dist", "order_by": "amount" }),
    ] {
        let res = op.admit(&arguments(ok_case.clone()));
        assert!(res.is_ok(), "{ok_case} refused: {res:?}");
    }
    for (bad, expected) in [
        (
            serde_json::json!({}),
            "`number-rows` needs the argument `column`",
        ),
        (
            serde_json::json!({ "column": "q", "kind": "ntile", "order_by": "amount" }),
            "with kind `ntile` needs `buckets`",
        ),
        (
            serde_json::json!({ "column": "rn", "buckets": 4 }),
            "`buckets` of `number-rows` is only for kind `ntile`",
        ),
        (
            serde_json::json!({ "column": "rk", "kind": "rank", "order_by": "amount", "start": 0 }),
            "`start` of `number-rows` is only for kind `row_number`",
        ),
        (
            serde_json::json!({ "column": "rk", "kind": "rank" }),
            "with kind `rank` needs `order_by`",
        ),
        (
            serde_json::json!({ "column": "rn", "partition_by": "1" }),
            "the partition key `partition_by` of `number-rows` holds a constant",
        ),
        (
            serde_json::json!({ "column": "rn", "order_by": "2 desc" }),
            "the order `order_by` of `number-rows` holds a constant",
        ),
        (
            serde_json::json!({ "column": "rn", "order_by": "amount LIMIT 1" }),
            "the window clauses of `number-rows` do not read as one `row_number` window",
        ),
        (
            serde_json::json!({ "column": "rn", "partition_by": "region AS r" }),
            "the window clauses of `number-rows` do not read as one `row_number` window",
        ),
    ] {
        let err = op
            .admit(&arguments(bad.clone()))
            .expect_err(expected)
            .to_string();
        assert!(err.contains(expected), "{bad}: got {err}");
    }
}

#[test]
fn fill_rows_writes_down_up_and_blank_down_sql_and_validates_inputs() {
    let op = operation(FILL_ROWS).unwrap();
    let schema = fill_rows_parameters();
    assert_eq!(schema["required"], serde_json::json!(["columns"]));
    assert_eq!(schema["additionalProperties"], serde_json::json!(false));
    assert_eq!(
        schema["properties"]["direction"]["enum"],
        serde_json::json!(FILL_DIRECTIONS)
    );

    let sql_of = |given: serde_json::Value| {
        let given = arguments(given);
        fill_rows_sql(&Recording {
            name: "filled",
            on: "orders",
            reads: &Reads::default(),
            arguments: &given,
        })
    };
    assert_eq!(
        sql_of(serde_json::json!({ "columns": ["region"], "order_by": "id" })),
        "CREATE OR REPLACE TABLE \"filled\" AS\nSELECT * REPLACE (last_value(region IGNORE NULLS) OVER (ORDER BY id\nROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS region)\nFROM orders;\n"
    );
    assert_eq!(
        sql_of(
            serde_json::json!({ "columns": ["region"], "direction": "up", "partition_by": "product", "order_by": "id" })
        ),
        "CREATE OR REPLACE TABLE \"filled\" AS\nSELECT * REPLACE (first_value(region IGNORE NULLS) OVER (PARTITION BY product\nORDER BY id\nROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS region)\nFROM orders;\n"
    );
    let blank = sql_of(
        serde_json::json!({ "columns": ["region"], "direction": "blank_down", "order_by": "id" }),
    );
    assert!(blank.contains("IS NOT DISTINCT FROM lag(region)"));

    for ok_case in [
        serde_json::json!({ "columns": ["region"] }),
        serde_json::json!({ "columns": ["region", "product"], "direction": "up", "order_by": "id" }),
        serde_json::json!({ "columns": ["region"], "direction": "blank_down", "partition_by": "product", "order_by": "id" }),
    ] {
        let res = op.admit(&arguments(ok_case.clone()));
        assert!(res.is_ok(), "{ok_case} refused: {res:?}");
    }
    for (bad, expected) in [
        (
            serde_json::json!({ "columns": [] }),
            "shorter than its `minItems`",
        ),
        (
            serde_json::json!({ "columns": ["region", "REGION"] }),
            "in `columns` of `fill-rows` twice",
        ),
        (
            serde_json::json!({ "columns": ["region"], "direction": "sideways" }),
            "is one of",
        ),
        (
            serde_json::json!({ "columns": ["region"], "order_by": "1" }),
            "the order `order_by` of `fill-rows` holds a constant",
        ),
        (
            serde_json::json!({ "columns": ["region"], "partition_by": "'x'" }),
            "the partition key `partition_by` of `fill-rows` holds a constant",
        ),
        (
            serde_json::json!({ "columns": ["region"], "order_by": "id LIMIT 1" }),
            "the window clauses of `fill-rows` do not read as one `last_value` window",
        ),
    ] {
        let err = op
            .admit(&arguments(bad.clone()))
            .expect_err(expected)
            .to_string();
        assert!(err.contains(expected), "{bad}: got {err}");
    }
}

#[test]
fn expand_rows_writes_list_split_and_range_sql_and_validates_inputs() {
    let op = operation(EXPAND_ROWS).unwrap();
    let sql_of = |given: serde_json::Value| {
        let given = arguments(given);
        expand_rows_sql(&Recording {
            name: "expanded",
            on: "orders",
            reads: &Reads::default(),
            arguments: &given,
        })
    };
    assert_eq!(
        sql_of(serde_json::json!({ "column": "items" })),
        "CREATE OR REPLACE TABLE \"expanded\" AS\nSELECT * REPLACE (unnest(items) AS items)\nFROM orders;\n"
    );
    assert_eq!(
        sql_of(
            serde_json::json!({ "column": "tags", "separator": "|", "into": "tag", "keep_empty": true })
        ),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"expanded\" AS\nSELECT *, unnest(CASE WHEN len(string_split(tags, '|')) > 0 THEN string_split(tags, '|') ELSE [NULL] END) AS __arc_expanded\nFROM orders;\nALTER TABLE \"expanded\" RENAME COLUMN __arc_expanded TO tag;\nCOMMIT;\n"
    );
    assert_eq!(
        sql_of(
            serde_json::json!({ "range_start": "start_d", "range_stop": "end_d", "range_step": "INTERVAL 1 DAY", "into": "day" })
        ),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"expanded\" AS\nSELECT *, unnest(generate_series(start_d, end_d, INTERVAL 1 DAY)) AS __arc_expanded\nFROM orders;\nALTER TABLE \"expanded\" RENAME COLUMN __arc_expanded TO day;\nCOMMIT;\n"
    );

    for ok_case in [
        serde_json::json!({ "column": "items" }),
        serde_json::json!({ "column": "items", "keep_empty": true }),
        serde_json::json!({ "column": "tags", "separator": ",", "into": "tag" }),
        serde_json::json!({ "range_start": "1", "range_stop": "copies", "into": "copy" }),
        serde_json::json!({ "range_start": "start_d", "range_stop": "end_d", "range_step": "INTERVAL 1 DAY", "into": "day", "keep_empty": true }),
    ] {
        let res = op.admit(&arguments(ok_case.clone()));
        assert!(res.is_ok(), "{ok_case} refused: {res:?}");
    }
    for (bad, expected) in [
        (
            serde_json::json!({}),
            "needs either `column` or both `range_start` and `range_stop`",
        ),
        (
            serde_json::json!({ "column": "items", "range_start": "1", "range_stop": "3", "into": "x" }),
            "expands either `column` or a range",
        ),
        (
            serde_json::json!({ "separator": "|" }),
            "needs either `column` or both `range_start` and `range_stop`",
        ),
        (
            serde_json::json!({ "range_start": "1", "range_stop": "3", "separator": "|", "into": "x" }),
            "`separator` of `expand-rows` needs `column` as well",
        ),
        (
            serde_json::json!({ "range_start": "1", "into": "x" }),
            "range mode needs both `range_start` and `range_stop`",
        ),
        (
            serde_json::json!({ "range_start": "1", "range_stop": "3" }),
            "range mode needs `into` to name the new column",
        ),
        (
            serde_json::json!({ "column": "tags", "separator": "a\0b" }),
            "holds a NUL byte",
        ),
        (
            serde_json::json!({ "column": "items", "keep_empty": "yes" }),
            "is a boolean",
        ),
    ] {
        let err = op
            .admit(&arguments(bad.clone()))
            .expect_err(expected)
            .to_string();
        assert!(err.contains(expected), "{bad}: got {err}");
    }
}

#[test]
fn patch_rows_writes_join_and_action_sql_and_validates_reads_and_args() {
    let op = operation(PATCH_ROWS).unwrap();
    let reads = Reads(vec![
        ("table", vec!["orders".to_string()]),
        ("patch", vec!["edits".to_string()]),
    ]);
    let sql_of = |given: serde_json::Value| {
        let given = arguments(given);
        patch_rows_sql(&Recording {
            name: "patched",
            on: "orders",
            reads: &reads,
            arguments: &given,
        })
    };
    assert_eq!(
        sql_of(serde_json::json!({ "keys": ["order_id"], "columns": ["amount"] })),
        "BEGIN TRANSACTION;\nSELECT CASE WHEN EXISTS (SELECT 1 FROM edits GROUP BY order_id HAVING count(*) > 1) THEN error('patch-rows: duplicate keys in patch table') END;\nCREATE OR REPLACE TABLE \"patched\" AS\nSELECT __arc_base.* REPLACE (coalesce(__arc_patch.amount, __arc_base.amount) AS amount)\nFROM orders AS __arc_base\nLEFT JOIN edits AS __arc_patch USING (order_id);\nCOMMIT;\n"
    );
    let with_action = sql_of(serde_json::json!({
        "keys": ["order_id"],
        "columns": ["amount"],
        "action_column": "_action",
    }));
    assert!(with_action.contains("unknown action value"));
    assert!(with_action.contains("duplicate keys in patch table"));
    assert!(with_action.contains("CASE WHEN __arc_patch._action = 'replace'"));
    assert!(with_action.contains("WHERE _action IS DISTINCT FROM 'insert'"));
    assert!(with_action.contains("WHERE __arc_patch._action IS DISTINCT FROM 'delete'"));
    assert!(with_action.contains(
        "UNION ALL BY NAME\nSELECT * EXCLUDE (_action)\nFROM edits\nWHERE _action = 'insert';\nCOMMIT;\n"
    ));

    let delete_insert_only = sql_of(serde_json::json!({
        "keys": ["order_id"],
        "action_column": "_action",
    }));
    assert!(
        delete_insert_only
            .contains("action requires columns unless every patch row is delete or insert")
    );
    assert!(delete_insert_only.contains("SELECT __arc_base.*\nFROM orders AS __arc_base"));

    for ok_case in [
        serde_json::json!({ "keys": ["order_id"], "columns": ["amount", "region"] }),
        serde_json::json!({ "keys": ["order_id"], "action_column": "_action" }),
        serde_json::json!({ "keys": ["order_id"], "columns": ["amount"], "action_column": "_action" }),
    ] {
        let res = op.admit(&arguments(ok_case.clone()));
        assert!(res.is_ok(), "{ok_case} refused: {res:?}");
    }
    for (bad, expected) in [
        (
            serde_json::json!({ "keys": ["order_id"] }),
            "needs `columns`, `action_column`, or both",
        ),
        (
            serde_json::json!({ "keys": ["id", "ID"], "columns": ["amount"] }),
            "in `keys` of `patch-rows` twice",
        ),
        (
            serde_json::json!({ "keys": ["id"], "columns": ["a", "A"] }),
            "in `columns` of `patch-rows` twice",
        ),
        (
            serde_json::json!({ "keys": ["id"], "columns": ["ID"] }),
            "in both `keys` and `columns`",
        ),
        (
            serde_json::json!({ "keys": ["id"], "columns": ["amount"], "action_column": "ID" }),
            "also in `keys`",
        ),
        (
            serde_json::json!({ "keys": ["id"], "columns": ["amount"], "action_column": "AMOUNT" }),
            "also in `columns`",
        ),
    ] {
        let err = op
            .admit(&arguments(bad.clone()))
            .expect_err(expected)
            .to_string();
        assert!(err.contains(expected), "{bad}: got {err}");
    }

    // Self-patch refused
    let self_reads = Reads(vec![
        ("table", vec!["orders".to_string()]),
        ("patch", vec!["ORDERS".to_string()]),
    ]);
    let err = patch_rows_reads_checks(&self_reads, &serde_json::Map::new())
        .expect_err("self-patch refused")
        .to_string();
    assert!(err.contains("both `table` and `patch`"), "{err}");
}
