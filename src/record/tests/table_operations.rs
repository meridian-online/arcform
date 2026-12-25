//! The operations that join, stack, compare, match and merge tables, and read a file.

use super::*;

#[test]
fn join_positional_writes_sql_and_validates_inputs() {
    let op = operation(JOIN_POSITIONAL).unwrap();
    let reads = Reads(vec![
        ("table", vec!["a".to_string()]),
        ("other", vec!["b".to_string()]),
    ]);
    let sql_of = |args: serde_json::Value| {
        let map = arguments(args);
        op.admit(&map).unwrap();
        (op.sql)(&Recording {
            name: "paired",
            on: "a",
            reads: &reads,
            arguments: &map,
        })
    };
    let plain = sql_of(serde_json::json!({}));
    assert_eq!(
        plain,
        "CREATE OR REPLACE TABLE \"paired\" AS\n\
             SELECT __arc_left.*, COLUMNS(__arc_right.*) AS 'b_\\0'\n\
             FROM a AS __arc_left\n\
             POSITIONAL JOIN b AS __arc_right;\n"
    );
    let ordered = sql_of(serde_json::json!({
        "order_by": "id asc",
        "other_order_by": "seq desc",
        "prefix": "rhs_"
    }));
    assert!(ordered.contains("(SELECT * FROM a ORDER BY id asc\n) AS __arc_left"));
    assert!(ordered.contains("(SELECT * FROM b ORDER BY seq desc\n) AS __arc_right"));
    assert!(ordered.contains("AS 'rhs_\\0'"));

    for (bad, expected) in [
        (serde_json::json!({ "order_by": "id LIMIT 1" }), "order_by"),
        (
            serde_json::json!({ "other_order_by": "id; DROP TABLE b" }),
            "other_order_by",
        ),
        (serde_json::json!({ "prefix": "" }), "prefix"),
        (serde_json::json!({ "prefix": "a\\b" }), "prefix"),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }
}

#[test]
fn set_operation_writes_sql_and_validates_inputs() {
    let op = operation(SET_OPERATION).unwrap();
    let reads = Reads(vec![
        ("table", vec!["a".to_string()]),
        ("other", vec!["b".to_string()]),
    ]);
    let sql_of = |args: serde_json::Value| {
        let map = arguments(args);
        op.admit(&map).unwrap();
        (op.sql)(&Recording {
            name: "res",
            on: "a",
            reads: &reads,
            arguments: &map,
        })
    };
    assert_eq!(
        sql_of(serde_json::json!({ "kind": "intersect" })),
        "CREATE OR REPLACE TABLE \"res\" AS\nSELECT *\nFROM a\nINTERSECT\nSELECT *\nFROM b;\n"
    );
    assert_eq!(
        sql_of(serde_json::json!({ "kind": "except", "all": true, "columns": ["id", "order"] })),
        "CREATE OR REPLACE TABLE \"res\" AS\nSELECT id, \"order\"\nFROM a\nEXCEPT ALL\nSELECT id, \"order\"\nFROM b;\n"
    );
    for (bad, expected) in [
        (serde_json::json!({}), "kind"),
        (serde_json::json!({ "kind": "union" }), "kind"),
        (
            serde_json::json!({ "kind": "intersect", "columns": ["id", "ID"] }),
            "twice",
        ),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }
}

#[test]
fn compare_tables_writes_all_modes_and_validates_inputs() {
    let op = operation(COMPARE_TABLES).unwrap();
    let reads = Reads(vec![
        ("table", vec!["v1".to_string()]),
        ("other", vec!["v2".to_string()]),
    ]);
    let sql_of = |args: serde_json::Value| {
        let map = arguments(args);
        op.admit(&map).unwrap();
        (op.sql)(&Recording {
            name: "diff",
            on: "v1",
            reads: &reads,
            arguments: &map,
        })
    };
    let rows = sql_of(serde_json::json!({ "keys": ["id"] }));
    assert!(rows.contains("BEGIN TRANSACTION;"));
    assert!(rows.contains("__arc_old.__arc_present IS NULL THEN 'added'"));
    assert!(rows.contains("WHERE status <> 'same'"));

    let rows_cols = sql_of(serde_json::json!({
        "keys": ["id"],
        "columns": ["amount"],
        "include_same": true,
        "status_column": "change_kind"
    }));
    assert!(rows_cols.contains("AS old_amount"));
    assert!(rows_cols.contains("AS new_amount"));
    assert!(rows_cols.contains("AS change_kind"));
    assert!(!rows_cols.contains("WHERE change_kind <> 'same'"));

    let cells = sql_of(serde_json::json!({
        "mode": "cells",
        "keys": ["id"],
        "columns": ["name", "qty"]
    }));
    assert!(cells.contains("UNPIVOT INCLUDE NULLS"));
    assert!(cells.contains("AS column_name"));

    let summary_keyed = sql_of(serde_json::json!({ "mode": "summary", "keys": ["id"] }));
    assert!(summary_keyed.contains("AS identical"));
    assert!(summary_keyed.contains("AS removed"));

    let summary_keyless = sql_of(serde_json::json!({ "mode": "summary" }));
    assert!(summary_keyless.contains("EXCEPT ALL"));
    assert!(summary_keyless.contains("only_in_left = 0 AND only_in_right = 0"));

    for (bad, expected) in [
        (serde_json::json!({}), "needs `keys`"),
        (
            serde_json::json!({ "mode": "cells", "keys": ["id"] }),
            "needs `columns`",
        ),
        (
            serde_json::json!({ "mode": "cells", "keys": ["id"], "columns": ["a"], "include_same": true }),
            "include_same",
        ),
        (
            serde_json::json!({ "mode": "summary", "columns": ["a"] }),
            "needs `keys`",
        ),
        (serde_json::json!({ "keys": ["id", "ID"] }), "twice"),
        (
            serde_json::json!({ "keys": ["id"], "columns": ["ID"] }),
            "both `keys` and `columns`",
        ),
        (serde_json::json!({ "keys": ["status"] }), "status_column"),
        (
            serde_json::json!({ "mode": "cells", "keys": ["column_name"], "columns": ["v"] }),
            "collides",
        ),
        (
            serde_json::json!({ "keys": ["old_price"], "columns": ["price"] }),
            "collides",
        ),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }

    let self_reads = Reads(vec![
        ("table", vec!["v1".to_string()]),
        ("other", vec!["V1".to_string()]),
    ]);
    assert!(compare_tables_reads_checks(&self_reads, &serde_json::Map::new()).is_err());
}

#[test]
fn join_range_writes_asof_between_overlap_and_validates_inputs() {
    let op = operation(JOIN_RANGE).unwrap();
    let reads = Reads(vec![
        ("table", vec!["orders".to_string()]),
        ("other", vec!["prices".to_string()]),
    ]);
    let sql_of = |args: serde_json::Value| {
        let map = arguments(args);
        op.admit(&map).unwrap();
        (op.sql)(&Recording {
            name: "priced",
            on: "orders",
            reads: &reads,
            arguments: &map,
        })
    };
    let asof = sql_of(serde_json::json!({
        "on": "order_date",
        "other_on": "valid_from",
        "by": ["product"]
    }));
    assert!(asof.contains("ASOF LEFT JOIN prices AS __arc_right"));
    assert!(asof.contains("__arc_left.product = __arc_right.product AND __arc_left.order_date >= __arc_right.valid_from"));

    let nearest_tol = sql_of(serde_json::json!({
        "on": "order_date",
        "other_on": "valid_from",
        "direction": "nearest",
        "tolerance": "3",
        "kind": "inner"
    }));
    assert!(nearest_tol.contains("ASOF LEFT JOIN __arc_r AS __arc_prev"));
    assert!(nearest_tol.contains("ASOF LEFT JOIN __arc_r AS __arc_next"));
    assert!(nearest_tol.contains("INNER JOIN __arc_r"));

    let between = sql_of(serde_json::json!({
        "mode": "between",
        "on": "v",
        "range_start": "lo",
        "range_end": "hi",
        "bounds": "half_open"
    }));
    assert!(between.contains("__arc_left.v >= __arc_right.lo AND __arc_left.v < __arc_right.hi"));

    let overlap = sql_of(serde_json::json!({
        "mode": "overlap",
        "on": "s",
        "end_column": "f",
        "range_start": "rs",
        "range_end": "rf",
        "bounds": "half_open"
    }));
    assert!(overlap.contains("__arc_left.s < __arc_right.rf AND __arc_right.rs < __arc_left.f"));

    for (bad, expected) in [
        (
            serde_json::json!({ "on": "d", "bounds": "half_open" }),
            "bounds",
        ),
        (
            serde_json::json!({ "mode": "between", "on": "v" }),
            "range_start",
        ),
        (
            serde_json::json!({ "mode": "between", "on": "v", "range_start": "a", "range_end": "A" }),
            "different columns",
        ),
        (
            serde_json::json!({ "mode": "overlap", "on": "s", "range_start": "a", "range_end": "b" }),
            "end_column",
        ),
        (
            serde_json::json!({ "mode": "overlap", "on": "s", "end_column": "S", "range_start": "a", "range_end": "b" }),
            "different columns",
        ),
        (serde_json::json!({ "on": "d", "by": ["p", "P"] }), "twice"),
        (serde_json::json!({ "on": "d", "prefix": "" }), "prefix"),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }

    let self_reads = Reads(vec![
        ("table", vec!["orders".to_string()]),
        ("other", vec!["ORDERS".to_string()]),
    ]);
    assert!(join_range_reads_checks(&self_reads, &serde_json::Map::new()).is_err());
}

#[test]
fn join_fuzzy_writes_sql_and_validates_inputs() {
    let op = operation(JOIN_FUZZY).unwrap();
    let reads = Reads(vec![
        ("table", vec!["orders".to_string()]),
        ("other", vec!["customers".to_string()]),
    ]);
    let sql_of = |args: serde_json::Value| {
        let map = arguments(args);
        op.admit(&map).unwrap();
        (op.sql)(&Recording {
            name: "matched",
            on: "orders",
            reads: &reads,
            arguments: &map,
        })
    };
    let plain = sql_of(serde_json::json!({
        "left_column": "customer",
        "threshold": 0.92
    }));
    assert!(plain.contains("jaro_winkler_similarity("));
    assert!(plain.contains("lower(strip_accents(trim("));
    assert!(plain.contains(">= 0.92"));
    assert!(plain.contains("INNER JOIN customers AS __arc_right"));

    let best_scored = sql_of(serde_json::json!({
        "left_column": "customer",
        "right_column": "name",
        "metric": "levenshtein",
        "threshold": 2,
        "kind": "left",
        "normalise": false,
        "block_by": ["country"],
        "best_only": true,
        "score_column": "edit_dist",
        "prefix": "c_"
    }));
    assert!(best_scored.contains("BEGIN TRANSACTION;"));
    assert!(best_scored.contains(
        "levenshtein(CAST(__arc_left.customer AS VARCHAR), CAST(__arc_right.name AS VARCHAR)) <= 2"
    ));
    assert!(best_scored.contains("__arc_left.country = __arc_right.country"));
    assert!(best_scored.contains("QUALIFY row_number() OVER"));
    assert!(
        best_scored.contains("ALTER TABLE \"matched\" RENAME COLUMN __arc_score TO edit_dist;")
    );

    for (bad, expected) in [
        (
            serde_json::json!({ "left_column": "a", "threshold": 1.2 }),
            "between 0 and 1",
        ),
        (
            serde_json::json!({ "left_column": "a", "threshold": -0.1 }),
            "between 0 and 1",
        ),
        (
            serde_json::json!({ "left_column": "a", "metric": "levenshtein", "threshold": 1.5 }),
            "non-negative integer",
        ),
        (
            serde_json::json!({ "left_column": "a", "metric": "levenshtein", "threshold": -1 }),
            "non-negative integer",
        ),
        (
            serde_json::json!({ "left_column": "a", "threshold": 0.9, "block_by": ["x", "X"] }),
            "twice",
        ),
        (
            serde_json::json!({ "left_column": "a", "threshold": 0.9, "prefix": "" }),
            "prefix",
        ),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }

    let self_reads = Reads(vec![
        ("table", vec!["orders".to_string()]),
        ("other", vec!["ORDERS".to_string()]),
    ]);
    assert!(join_fuzzy_reads_checks(&self_reads, &serde_json::Map::new()).is_err());
}

#[test]
fn group_matches_writes_recursive_sql_and_validates_reads_and_args() {
    let op = operation(GROUP_MATCHES).unwrap();
    let pairs_only = Reads(vec![("table", vec!["pairs".to_string()])]);
    let args = arguments(serde_json::json!({
        "left_column": "a",
        "right_column": "b"
    }));
    op.admit(&args).unwrap();
    group_matches_reads_checks(&pairs_only, &args).unwrap();
    let sql = (op.sql)(&Recording {
        name: "clusters",
        on: "pairs",
        reads: &pairs_only,
        arguments: &args,
    });
    assert!(sql.contains("WITH RECURSIVE"));
    assert!(sql.contains("USING KEY (__arc_id)"));
    assert!(sql.contains("SELECT __arc_id AS id, __arc_group AS group_id"));
    assert!(!sql.contains("FROM people"));

    let with_nodes = Reads(vec![
        ("table", vec!["pairs".to_string()]),
        ("nodes", vec!["people".to_string()]),
    ]);
    let node_args = arguments(serde_json::json!({
        "left_column": "a",
        "right_column": "b",
        "node_column": "person_id",
        "id_column": "record_id",
        "group_column": "cluster_id"
    }));
    op.admit(&node_args).unwrap();
    group_matches_reads_checks(&with_nodes, &node_args).unwrap();
    let node_sql = (op.sql)(&Recording {
        name: "clusters",
        on: "pairs",
        reads: &with_nodes,
        arguments: &node_args,
    });
    assert!(
        node_sql.contains("SELECT person_id AS __arc_id FROM people WHERE person_id IS NOT NULL")
    );
    assert!(node_sql.contains("SELECT __arc_id AS record_id, __arc_group AS cluster_id"));

    assert!(group_matches_reads_checks(&with_nodes, &args).is_err());
    assert!(group_matches_reads_checks(&pairs_only, &node_args).is_err());
    for (bad, expected) in [
        (
            serde_json::json!({ "left_column": "a", "right_column": "A" }),
            "different columns",
        ),
        (
            serde_json::json!({ "left_column": "a", "right_column": "b", "id_column": "g", "group_column": "G" }),
            "different output columns",
        ),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }
}

#[test]
fn merge_tables_writes_all_modes_and_validates_inputs() {
    let op = operation(MERGE_TABLES).unwrap();
    let reads = Reads(vec![
        ("table", vec!["target".to_string()]),
        ("other", vec!["incoming".to_string()]),
    ]);
    let sql_of = |args: serde_json::Value| {
        let map = arguments(args);
        op.admit(&map).unwrap();
        (op.sql)(&Recording {
            name: "merged",
            on: "target",
            reads: &reads,
            arguments: &map,
        })
    };
    let upsert = sql_of(serde_json::json!({ "keys": ["id"] }));
    assert!(upsert.contains("MERGE INTO \"merged\" AS __arc_target"));
    assert!(upsert.contains("WHEN MATCHED THEN UPDATE BY NAME"));
    assert!(upsert.contains("WHEN NOT MATCHED THEN INSERT BY NAME"));

    let update_only = sql_of(serde_json::json!({
        "mode": "update_only",
        "keys": ["id"],
        "columns": ["amount"]
    }));
    assert!(update_only.contains("WHEN MATCHED THEN UPDATE SET amount = __arc_source.amount"));
    assert!(!update_only.contains("WHEN NOT MATCHED"));

    let insert_new = sql_of(serde_json::json!({ "mode": "insert_new", "keys": ["id"] }));
    assert!(!insert_new.contains("WHEN MATCHED"));
    assert!(insert_new.contains("WHEN NOT MATCHED THEN INSERT BY NAME"));

    let sync_all = sql_of(serde_json::json!({
        "mode": "sync_flag",
        "keys": ["id"],
        "flag_column": "op_flag"
    }));
    assert!(sync_all.contains("SELECT * EXCLUDE (op_flag) FROM incoming WHERE op_flag = 'U'"));
    assert!(sync_all.contains("WHEN MATCHED THEN DELETE;"));

    let sync_cols = sql_of(serde_json::json!({
        "mode": "sync_flag",
        "keys": ["id"],
        "columns": ["v"],
        "flag_column": "flag",
        "insert_flag": "ins",
        "update_flag": "upd",
        "delete_flag": "del"
    }));
    assert!(sync_cols.contains("SELECT * EXCLUDE (flag) FROM incoming WHERE flag = 'upd'"));
    assert!(sync_cols.contains("WHEN MATCHED THEN UPDATE SET v = __arc_source.v;"));
    assert!(sync_cols.contains("SELECT id FROM incoming WHERE flag = 'del'"));
    assert!(sync_cols.contains("WHEN MATCHED THEN DELETE;"));
    assert!(
        sync_cols.contains(
            "SELECT * EXCLUDE (flag) FROM incoming WHERE flag = 'ins' AND id IS NOT NULL"
        )
    );
    assert!(sync_cols.contains("WHEN NOT MATCHED THEN INSERT BY NAME;"));

    let slice_part = sql_of(serde_json::json!({
        "mode": "replace_slice",
        "slice_by": ["region"]
    }));
    assert!(slice_part.contains("__arc_source.region IS NOT DISTINCT FROM __arc_target.region"));
    assert!(slice_part.contains("INSERT INTO \"merged\" BY NAME SELECT * FROM incoming;"));

    let slice_range = sql_of(serde_json::json!({
        "mode": "replace_slice",
        "range_column": "order_date"
    }));
    assert!(slice_range.contains(
        "BETWEEN (SELECT min(order_date) FROM incoming) AND (SELECT max(order_date) FROM incoming)"
    ));

    let history = sql_of(serde_json::json!({
        "mode": "history",
        "keys": ["id"],
        "columns": ["city"],
        "effective_at": "DATE '2026-03-01'"
    }));
    assert!(history.contains("UPDATE \"merged\" AS __arc_target"));
    assert!(history.contains("SET valid_to = DATE '2026-03-01'"));
    assert!(history.contains("INSERT INTO \"merged\" BY NAME"));
    assert!(
        history
            .contains("SELECT __arc_source.*, DATE '2026-03-01' AS valid_from, NULL AS valid_to")
    );

    for (bad, expected) in [
        (serde_json::json!({}), "needs `keys`"),
        (
            serde_json::json!({ "mode": "insert_new", "keys": ["id"], "columns": ["v"] }),
            "insert_new",
        ),
        (
            serde_json::json!({ "mode": "sync_flag", "keys": ["id"] }),
            "flag_column",
        ),
        (
            serde_json::json!({ "mode": "sync_flag", "keys": ["id"], "flag_column": "flag", "insert_flag": "U", "update_flag": "U" }),
            "must be distinct",
        ),
        (
            serde_json::json!({ "mode": "replace_slice" }),
            "exactly one of `slice_by` or `range_column`",
        ),
        (
            serde_json::json!({ "mode": "replace_slice", "slice_by": ["r"], "range_column": "d" }),
            "exactly one of `slice_by` or `range_column`",
        ),
        (
            serde_json::json!({ "mode": "history", "keys": ["id"], "columns": ["city"] }),
            "effective_at",
        ),
        (
            serde_json::json!({ "mode": "history", "keys": ["id"], "effective_at": "DATE '2026-03-01'" }),
            "needs `columns`",
        ),
        (
            serde_json::json!({ "mode": "history", "keys": ["id"], "columns": ["city"], "effective_at": "DATE '2026-03-01'", "valid_from_column": "vf", "valid_to_column": "VF" }),
            "different columns",
        ),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }

    let self_reads = Reads(vec![
        ("table", vec!["target".to_string()]),
        ("other", vec!["TARGET".to_string()]),
    ]);
    assert!(merge_tables_reads_checks(&self_reads, &serde_json::Map::new()).is_err());
}

#[test]
fn pick_survivor_writes_sql_and_validates_inputs() {
    let op = operation(PICK_SURVIVOR).unwrap();
    let reads = Reads(vec![("table", vec!["recs".to_string()])]);
    let sql_of = |args: serde_json::Value| {
        let map = arguments(args);
        op.admit(&map).unwrap();
        (op.sql)(&Recording {
            name: "survivors",
            on: "recs",
            reads: &reads,
            arguments: &map,
        })
    };
    let sql = sql_of(serde_json::json!({
        "group_by": ["group_id"],
        "default_order_by": "updated",
        "rules": [
            { "column": "name", "strategy": "latest", "ignore_nulls": false },
            { "column": "name", "strategy": "earliest", "as": "first_name_raw", "ignore_nulls": false },
            { "column": "email", "strategy": "latest", "as": "best_email" },
            { "column": "updated", "strategy": "max" },
            { "column": "tag", "strategy": "concat", "separator": "; " }
        ],
        "count_column": "merged"
    }));
    assert!(sql.contains("arg_max_null(name, updated) AS name"));
    assert!(sql.contains("arg_min_null(name, updated) AS first_name_raw"));
    assert!(sql.contains("arg_max(email, updated) FILTER (WHERE email IS NOT NULL) AS best_email"));
    assert!(sql.contains("max(updated) FILTER (WHERE updated IS NOT NULL) AS updated"));
    assert!(sql.contains("string_agg(DISTINCT CAST(tag AS VARCHAR), '; ' ORDER BY CAST(tag AS VARCHAR)) FILTER (WHERE tag IS NOT NULL) AS tag"));
    assert!(sql.contains("count(*) AS merged"));
    assert!(sql.contains("GROUP BY 1;"));

    for (bad, expected) in [
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "latest" }]
            }),
            "order_by",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "first" }]
            }),
            "order_by",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "last" }]
            }),
            "order_by",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "longest", "ignore_nulls": false }]
            }),
            "ignore_nulls",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "shortest", "ignore_nulls": false }]
            }),
            "ignore_nulls",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "max", "order_by": "updated" }]
            }),
            "rules[0].order_by",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "max", "separator": "," }]
            }),
            "rules[0].separator",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "max", "as": "G" }]
            }),
            "collides",
        ),
        (
            serde_json::json!({
                "group_by": ["g"],
                "rules": [{ "column": "name", "strategy": "max" }],
                "count_column": "NAME"
            }),
            "count_column",
        ),
    ] {
        let err = op.admit(&arguments(bad)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in {err}");
    }
}

#[test]
fn the_join_reads_a_table_a_column_of_it_and_another_table_and_takes_four_keys() {
    let op = operation(JOIN_TABLES).expect("the join is held");
    let description = op.description();
    let reads: Vec<(&str, &str, bool)> = description["reads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|role| {
            (
                role["name"].as_str().unwrap(),
                role["kind"].as_str().unwrap(),
                role["required"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        reads,
        [
            ("table", "table", true),
            ("column", "column", false),
            ("other", "table", true)
        ]
    );
    assert_eq!(description["reads"][1]["of"], "table");
    assert_eq!(description["writes"][0]["name"], STEP_TABLE.name);

    let schema = join_tables_parameters();
    assert_eq!(schema["additionalProperties"], serde_json::json!(false));
    let mut keys: Vec<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["condition", "kind", "prefix", "using"]);
    let kind = &schema["properties"]["kind"];
    assert_eq!(
        kind["enum"],
        serde_json::json!(["left", "inner", "right", "full", "semi", "anti", "cross"])
    );
    assert_eq!(kind["default"], "left");
    let using = &schema["properties"]["using"];
    assert_eq!(
        (
            &using["type"],
            &using["minItems"],
            &using["items"]["x-kind"]
        ),
        (
            &serde_json::json!("array"),
            &serde_json::json!(1),
            &serde_json::json!("column")
        )
    );
    assert_eq!(schema["properties"]["condition"]["x-kind"], "condition");
    let prefix = schema["properties"]["prefix"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(
        prefix.contains("keep their names") && prefix.contains("once"),
        "`prefix` does not state what a clashing column becomes: {prefix}"
    );
}

/// The SQL [`join_tables_sql`] writes for a join of `on` to `other`, as the
/// step `joined`, with `given` as its arguments.
fn join_sql(on: &str, other: &str, given: serde_json::Value) -> String {
    let arguments = arguments(given);
    let reads = Reads(vec![
        ("table", vec![on.to_string()]),
        ("other", vec![other.to_string()]),
    ]);
    join_tables_sql(&Recording {
        name: "joined",
        on,
        reads: &reads,
        arguments: &arguments,
    })
}

#[test]
fn the_join_writes_each_kind_with_its_key_and_the_other_tables_columns_prefixed() {
    let head = "CREATE OR REPLACE TABLE \"joined\" AS\n";
    for (given, query) in [
        (
            serde_json::json!({ "using": ["customer_id"] }),
            "SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0'\nFROM orders\nLEFT JOIN customers USING (customer_id)",
        ),
        (
            serde_json::json!({ "kind": "full", "using": ["customer_id", "region"] }),
            "SELECT customer_id, region, COLUMNS(orders.* EXCLUDE (customer_id, region)), COLUMNS(customers.* EXCLUDE (customer_id, region)) AS 'customers_\\0'\nFROM orders\nFULL JOIN customers USING (customer_id, region)",
        ),
        (
            serde_json::json!({ "kind": "inner", "condition": "orders.customer_id = customers.id" }),
            "SELECT orders.*, COLUMNS(customers.*) AS 'customers_\\0'\nFROM orders\nINNER JOIN customers ON orders.customer_id = customers.id",
        ),
        (
            serde_json::json!({ "kind": "semi", "condition": "orders.customer_id = customers.id" }),
            "SELECT orders.*\nFROM orders\nSEMI JOIN customers ON orders.customer_id = customers.id",
        ),
        (
            serde_json::json!({ "kind": "anti", "using": ["customer_id"] }),
            "SELECT orders.*\nFROM orders\nANTI JOIN customers USING (customer_id)",
        ),
        (
            serde_json::json!({ "kind": "cross" }),
            "SELECT orders.*, COLUMNS(customers.*) AS 'customers_\\0'\nFROM orders\nCROSS JOIN customers",
        ),
        (
            serde_json::json!({ "using": ["customer_id"], "prefix": "c_" }),
            "SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), COLUMNS(customers.* EXCLUDE (customer_id)) AS 'c_\\0'\nFROM orders\nLEFT JOIN customers USING (customer_id)",
        ),
        (
            serde_json::json!({ "kind": "cross", "prefix": "o's_" }),
            "SELECT orders.*, COLUMNS(customers.*) AS 'o''s_\\0'\nFROM orders\nCROSS JOIN customers",
        ),
    ] {
        assert_eq!(
            join_sql("orders", "customers", given.clone()),
            format!("{head}{query};\n"),
            "{given}"
        );
    }
}

#[test]
fn the_join_quotes_a_table_and_a_key_that_need_it_and_escapes_a_default_prefix() {
    assert_eq!(
        join_sql(
            "my orders",
            "customers",
            serde_json::json!({ "using": ["customer id"] })
        ),
        "CREATE OR REPLACE TABLE \"joined\" AS\nSELECT \"customer id\", COLUMNS(\"my orders\".* EXCLUDE (\"customer id\")), COLUMNS(customers.* EXCLUDE (\"customer id\")) AS 'customers_\\0'\nFROM \"my orders\"\nLEFT JOIN customers USING (\"customer id\");\n"
    );
    for (other, prefix) in [("c\\x", "c\\\\x_"), ("o'k", "o''k_")] {
        assert_eq!(
            join_sql("orders", other, serde_json::json!({ "kind": "cross" })),
            format!(
                "CREATE OR REPLACE TABLE \"joined\" AS\nSELECT orders.*, COLUMNS({}.*) AS '{prefix}\\0'\nFROM orders\nCROSS JOIN {};\n",
                quote_ident(other),
                quote_ident(other)
            ),
            "the default prefix of {other:?}"
        );
    }
}

#[test]
fn a_join_given_the_wrong_key_kind_or_prefix_is_refused_naming_it() {
    let op = operation(JOIN_TABLES).unwrap();
    let on = "orders.customer_id = customers.id";
    for (given, named) in [
        (
            serde_json::json!({ "using": ["id"], "prefix": "" }),
            "the `prefix` of `join-tables` is empty",
        ),
        (
            serde_json::json!({ "using": ["id"], "prefix": "a\\1" }),
            "the `prefix` of `join-tables` holds a `\\`",
        ),
        (
            serde_json::json!({ "using": ["id"], "prefix": "a\nb" }),
            "the `prefix` of `join-tables` holds a control character",
        ),
        (
            serde_json::json!({ "using": ["id"], "condition": on }),
            "exactly one of `using` or `condition`",
        ),
        (
            serde_json::json!({ "kind": "left" }),
            "exactly one of `using` or `condition`",
        ),
        (
            serde_json::json!({ "kind": "cross", "using": ["id"] }),
            "`cross`, which takes neither",
        ),
        (
            serde_json::json!({ "kind": "cross", "condition": on }),
            "`cross`, which takes neither",
        ),
        (
            serde_json::json!({ "using": ["id", "region", "ID"] }),
            "the key `ID` is in `using` of `join-tables` twice",
        ),
        (
            serde_json::json!({ "kind": "semi", "condition": on, "prefix": "c_" }),
            "`prefix` of `join-tables` has no effect on a `semi` join",
        ),
        (
            serde_json::json!({ "kind": "outer", "using": ["id"] }),
            "the argument `kind` of `join-tables` is one of `left`",
        ),
        (
            serde_json::json!({ "using": [] }),
            "the list `using` of `join-tables` is shorter than its `minItems` of 1",
        ),
        (
            serde_json::json!({ "using": ["id", " "] }),
            "the column `using` of `join-tables` holds a name that is empty or blank",
        ),
        (
            serde_json::json!({ "using": ["id", 7] }),
            "each item of the argument `using` of `join-tables` is a string, not 7",
        ),
        (
            serde_json::json!({ "condition": "a = b; DROP TABLE x" }),
            "the condition `condition` holds a `;`",
        ),
        (
            serde_json::json!({ "condition": "a = b;" }),
            "the condition `condition` holds a `;`",
        ),
    ] {
        let err = op
            .admit(&arguments(given.clone()))
            .err()
            .unwrap_or_else(|| panic!("{given} was admitted"))
            .to_string();
        assert!(
            err.contains(named),
            "{given} was refused with another message: {err}"
        );
    }
    for given in [
        serde_json::json!({ "using": ["id"] }),
        serde_json::json!({ "kind": "anti", "condition": on }),
        serde_json::json!({ "kind": "cross", "prefix": "c_" }),
    ] {
        let admitted = op.admit(&arguments(given.clone()));
        assert!(admitted.is_ok(), "{given} was refused: {admitted:?}");
    }
}

#[test]
fn a_join_of_a_table_to_itself_in_any_case_is_refused_naming_both_roles() {
    let op = operation(JOIN_TABLES).unwrap();
    let checks = op.reads_checks.expect("the join checks its reads");
    let reads = op
        .admit_reads(
            Some("orders"),
            &arguments(serde_json::json!({ "other": "Orders" })),
        )
        .unwrap();
    let err = checks(&reads, &serde_json::Map::new())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("`table`") && err.contains("`other`") && err.contains("itself"),
        "{err}"
    );
    let reads = op
        .admit_reads(
            Some("orders"),
            &arguments(serde_json::json!({ "other": "customers" })),
        )
        .unwrap();
    assert!(checks(&reads, &serde_json::Map::new()).is_ok());
}

#[test]
fn the_union_reads_a_table_a_column_of_it_and_a_list_of_others_and_takes_no_key() {
    let op = operation(APPEND_ROWS).expect("the union is held");
    let description = op.description();
    let reads = description["reads"].as_array().unwrap();
    let shape: Vec<(&str, &str, bool, bool)> = reads
        .iter()
        .map(|role| {
            (
                role["name"].as_str().unwrap(),
                role["kind"].as_str().unwrap(),
                role["required"].as_bool().unwrap(),
                role["list"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("table", "table", true, false),
            ("column", "column", false, false),
            ("other", "table", true, true)
        ]
    );
    assert_eq!(reads[2]["min_items"], 1);
    let schema = append_rows_parameters();
    assert_eq!(schema["additionalProperties"], serde_json::json!(false));
    assert_eq!(schema["properties"], serde_json::json!({}));
    assert!(op.reads_checks.is_none() && op.notes.is_none());
}

/// The SQL [`append_rows_sql`] writes for `on` with the tables `others`,
/// as the step `unioned`.
fn union_sql(on: &str, others: &[&str]) -> String {
    let arguments = arguments(serde_json::json!({}));
    let reads = Reads(vec![
        ("table", vec![on.to_string()]),
        ("other", others.iter().map(ToString::to_string).collect()),
    ]);
    append_rows_sql(&Recording {
        name: "unioned",
        on,
        reads: &reads,
        arguments: &arguments,
    })
}

#[test]
fn the_union_writes_each_other_table_after_the_first_in_the_order_given() {
    assert_eq!(
        union_sql("orders_2024", &["orders_2025"]),
        "CREATE OR REPLACE TABLE \"unioned\" AS\nSELECT * FROM orders_2024\nUNION ALL BY NAME\nSELECT * FROM orders_2025;\n"
    );
    assert_eq!(
        union_sql("a", &["c", "b", "c"]),
        "CREATE OR REPLACE TABLE \"unioned\" AS\nSELECT * FROM a\nUNION ALL BY NAME\nSELECT * FROM c\nUNION ALL BY NAME\nSELECT * FROM b\nUNION ALL BY NAME\nSELECT * FROM c;\n"
    );
    assert_eq!(
        union_sql("my orders", &["order"]),
        "CREATE OR REPLACE TABLE \"unioned\" AS\nSELECT * FROM \"my orders\"\nUNION ALL BY NAME\nSELECT * FROM \"order\";\n"
    );
}

#[test]
fn a_union_with_no_other_table_or_one_for_a_list_is_refused_and_a_repeat_is_admitted() {
    let op = operation(APPEND_ROWS).unwrap();
    for (given, named) in [
        (
            serde_json::json!({ "other": [] }),
            ["`other`", "at least 1"],
        ),
        (serde_json::json!({ "other": "x" }), ["`other`", "a list"]),
    ] {
        let err = op
            .admit_reads(Some("orders"), &arguments(given.clone()))
            .expect_err(&given.to_string())
            .to_string();
        assert!(named.iter().all(|n| err.contains(n)), "{given}: {err}");
    }
    for other in [
        serde_json::json!(["b", "b"]),
        serde_json::json!(["orders"]),
        serde_json::json!(["b"]),
    ] {
        let reads = op
            .admit_reads(
                Some("orders"),
                &arguments(serde_json::json!({ "other": other })),
            )
            .unwrap_or_else(|e| panic!("{other} was refused: {e}"));
        assert!(!reads.list("other").is_empty());
    }
}

#[test]
fn the_file_read_reads_no_table_and_takes_one_required_path() {
    let op = operation(READ_FILE).expect("the file read is held");
    let description = op.description();
    assert_eq!(description["reads"], serde_json::json!([]));
    assert_eq!(description["writes"][0]["name"], "out");
    let schema = read_file_parameters();
    assert_eq!(schema["additionalProperties"], serde_json::json!(false));
    assert_eq!(schema["required"], serde_json::json!(["path"]));
    let path = &schema["properties"]["path"];
    assert_eq!(path["type"], "string");
    assert_eq!(path["x-kind"], "path");
    assert!(path["description"].as_str().is_some_and(is_one_sentence));
    assert!(op.notes.is_some() && op.reads_checks.is_none());
}

/// The SQL [`read_file_sql`] writes for `path`, as the step `orders`.
fn file_read_sql(path: &str) -> String {
    let arguments = arguments(serde_json::json!({ "path": path }));
    read_file_sql(&Recording {
        name: "orders",
        on: "",
        reads: &Reads::default(),
        arguments: &arguments,
    })
}

#[test]
fn the_file_read_writes_the_path_as_a_literal_with_its_quotes_doubled() {
    for (path, literal) in [
        ("data/orders.csv", "'data/orders.csv'"),
        ("data/*.csv", "'data/*.csv'"),
        ("https://x.org/a.parquet", "'https://x.org/a.parquet'"),
        ("data/o'brien.csv", "'data/o''brien.csv'"),
    ] {
        assert_eq!(
            file_read_sql(path),
            format!("CREATE OR REPLACE TABLE \"orders\" AS\nSELECT *\nFROM {literal};\n"),
            "{path}"
        );
    }
    assert_eq!(provenance(READ_FILE, &Reads::default()), "read-file");
}

#[test]
fn the_file_read_notes_a_path_outside_the_folder_or_read_live() {
    let notes = |path: &str| read_file_notes(&arguments(serde_json::json!({ "path": path })));
    for inside in ["data/a.csv", "./data/a.csv", "data/../a.csv", "data/*.csv"] {
        assert_eq!(notes(inside), Vec::<String>::new(), "{inside}");
    }
    for outside in [
        "/tmp/a.csv",
        "~/a.csv",
        "file:///tmp/a.csv",
        "FILE:///tmp/a.csv",
        "../a.csv",
        "data/../../a.csv",
    ] {
        let notes = notes(outside);
        assert_eq!(notes.len(), 1, "{outside}: {notes:?}");
        assert!(
            notes[0].contains(&format!("`{outside}`"))
                && notes[0].contains("outside the Protocol's folder")
                && !notes[0].contains("live"),
            "{outside}: {notes:?}"
        );
    }
    let opendal = cfg!(feature = "opendal");
    for (remote, http, by_opendal, opendal_only) in [
        ("s3://b/k.csv", false, true, true),
        ("S3://b/k.csv", false, false, false),
        ("r2://b/k.csv", false, true, true),
        ("gcs://b/k.csv", false, true, true),
        ("gs://b/k.csv", false, true, true),
        ("azblob://c/k.csv", false, true, true),
        ("az://c/k.csv", false, true, true),
        ("azure://c/k.csv", false, true, true),
        ("sftp://files.example/k.csv", false, true, true),
        ("webhdfs://files.example/k.csv", false, true, true),
        ("HTTPS://x.org/a.csv", true, false, false),
        ("http://x.org/a.csv", true, true, false),
        ("hf://datasets/x", false, false, false),
    ] {
        let notes = notes(remote);
        assert_eq!(notes.len(), 1, "{remote}: {notes:?}");
        let note = &notes[0];
        assert!(
            note.contains(&format!("`{remote}`")) && note.contains("live"),
            "{remote}: {note}"
        );
        assert_eq!(
            note.contains("`http_fetch`"),
            http,
            "{remote}: `http_fetch` is named for an HTTP URL alone: {note}"
        );
        assert_eq!(
            note.contains("fetch it with `opendal_fetch`") || note.contains("or `opendal_fetch`"),
            opendal && by_opendal,
            "{remote}: `opendal_fetch` is offered only in a build that holds it, for a \
                 scheme it takes: {note}"
        );
        assert_eq!(
            note.contains("needs a build of arc with the `opendal` feature"),
            !opendal && opendal_only,
            "{remote}: {note}"
        );
        assert_eq!(
            note.contains("no fetch arc holds reaches its scheme"),
            !(http || by_opendal || opendal_only),
            "{remote}: {note}"
        );
        assert!(
            note.ends_with('.') && !note.contains('\n'),
            "{remote}: {note}"
        );
    }
}

#[test]
fn a_file_read_of_an_empty_blank_or_control_path_or_of_a_table_is_refused() {
    let op = operation(READ_FILE).unwrap();
    for path in ["", "  ", "data/a.csv\n", "data/\ta.csv"] {
        let err = op
            .admit(&arguments(serde_json::json!({ "path": path })))
            .expect_err(path)
            .to_string();
        assert!(err.contains("`path`"), "{path:?}: {err}");
    }
    let err = op.admit(&arguments(serde_json::json!({}))).unwrap_err();
    assert!(err.to_string().contains("`path`"), "{err}");
    for path in [
        "data/a.csv",
        "s3://b/k.csv",
        "/tmp/a.csv",
        "data/o'brien.csv",
    ] {
        let admitted = op.admit(&arguments(serde_json::json!({ "path": path })));
        assert!(admitted.is_ok(), "{path} was refused: {admitted:?}");
    }
    for (on, reads) in [
        (Some("orders"), serde_json::json!({})),
        (None, serde_json::json!({ "table": "x" })),
    ] {
        let err = op
            .admit_reads(on, &arguments(reads.clone()))
            .expect_err(&reads.to_string())
            .to_string();
        assert!(err.contains("reads no table"), "{on:?} {reads}: {err}");
    }
    assert!(
        op.admit_reads(None, &arguments(serde_json::json!({})))
            .unwrap()
            .tables()
            .next()
            .is_none()
    );
}
