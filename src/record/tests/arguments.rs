//! Reading an operation's arguments: their types, lists and probes.

use super::*;

#[test]
fn typed_arguments_coerces_number_and_boolean_arguments() {
    let typed = typed_arguments(
        SAMPLE_ROWS,
        arguments(serde_json::json!({ "percent": "25.5", "seed": "42" })),
    )
    .unwrap();
    assert_eq!(
        serde_json::Value::Object(typed),
        serde_json::json!({ "percent": 25.5, "seed": 42 })
    );
    let typed = typed_arguments(
        EXPAND_ROWS,
        arguments(serde_json::json!({ "column": "items", "keep_empty": "true" })),
    )
    .unwrap();
    assert_eq!(
        serde_json::Value::Object(typed),
        serde_json::json!({ "column": "items", "keep_empty": true })
    );
    let kept = typed_arguments(
        EXPAND_ROWS,
        arguments(serde_json::json!({ "column": "items", "keep_empty": "yes" })),
    )
    .unwrap();
    assert_eq!(kept["keep_empty"], serde_json::json!("yes"));
}

#[test]
fn typed_arguments_split_a_list_of_strings_on_commas_and_trim_each() {
    let given = arguments(serde_json::json!({
        "using": "customer_id, region",
        "kind": "full",
        "condition": "a, b",
    }));
    assert_eq!(
        serde_json::Value::Object(typed_arguments(JOIN_TABLES, given).unwrap()),
        serde_json::json!({
            "using": ["customer_id", "region"],
            "kind": "full",
            "condition": "a, b",
        })
    );
    let empty = typed_arguments(
        JOIN_TABLES,
        arguments(serde_json::json!({ "using": "a,,b" })),
    )
    .unwrap();
    assert_eq!(empty["using"], serde_json::json!(["a", "", "b"]));
    assert!(
        operation(JOIN_TABLES).unwrap().admit(&empty).is_err(),
        "an empty item is admitted"
    );
}

#[test]
fn typed_arguments_read_a_list_opening_with_a_bracket_as_json_so_an_item_can_hold_a_comma() {
    let typed = typed_arguments(
        JOIN_TABLES,
        arguments(serde_json::json!({
            "using": r#"["north, south", " region ", "[units]"]"#,
            "condition": "[a] = [b]",
        })),
    )
    .unwrap();
    assert_eq!(
        serde_json::Value::Object(typed.clone()),
        serde_json::json!({
            "using": ["north, south", " region ", "[units]"],
            "condition": "[a] = [b]",
        }),
        "a JSON list's items are kept as written, and a string argument is not read as JSON"
    );
    let mut one = typed;
    one.remove("condition");
    assert!(
        operation(JOIN_TABLES).unwrap().admit(&one).is_ok(),
        "a JSON list of names is refused by admit"
    );

    let spaced = typed_arguments(
        JOIN_TABLES,
        arguments(serde_json::json!({ "using": r#" ["north, south"]"# })),
    )
    .unwrap();
    assert_eq!(
        spaced["using"],
        serde_json::json!(["north, south"]),
        "a JSON list after a space is split on its commas"
    );

    for given in ["[units]", "[\"a\", ", "[a, b]", " [a, b]"] {
        let err = typed_arguments(
            JOIN_TABLES,
            arguments(serde_json::json!({ "using": given })),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "the argument `using` of `join-tables` opens with `[` but is not a JSON list"
            ) && err.contains(r#"`using=["a, b", "c"]`"#),
            "{given:?} was refused with another message: {err}"
        );
    }

    let numbers = typed_arguments(
        JOIN_TABLES,
        arguments(serde_json::json!({ "using": "[1, 2]" })),
    )
    .unwrap();
    assert_eq!(numbers["using"], serde_json::json!([1, 2]));
    assert!(
        operation(JOIN_TABLES).unwrap().admit(&numbers).is_err(),
        "a JSON list of numbers is admitted as column names"
    );
}

#[test]
fn list_of_integers_parses_csv_and_json_and_refuses_bad_json() {
    assert_eq!(
        list_of_integers("build-features", "lags", "1, 7, 14").unwrap(),
        serde_json::json!([1, 7, 14])
    );
    assert_eq!(
        list_of_integers("build-features", "lags", "[1, 7]").unwrap(),
        serde_json::json!([1, 7])
    );
    // Non-integer tokens stay strings so `admit_items` reports the standard type refusal.
    assert_eq!(
        list_of_integers("build-features", "lags", "1, two").unwrap(),
        serde_json::json!([1, "two"])
    );
    let err = list_of_integers("build-features", "lags", "[1, ")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("opens with `[` but is not a JSON list"),
        "{err}"
    );
}

#[test]
fn object_value_and_typed_arguments_admit_and_refuse() {
    let parsed = object_value("test-op", "parameters", r#"{"mean":0,"stddev":1}"#).unwrap();
    assert_eq!(parsed, serde_json::json!({"mean": 0, "stddev": 1}));
    for bad in ["not-json", "[1, 2]", "42", "\"text\""] {
        let err = object_value("test-op", "parameters", bad)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be a JSON object"), "{bad:?}: {err}");
    }

    let typed = typed_arguments(
        stats_ops::EVALUATE_DISTRIBUTION,
        arguments(serde_json::json!({
            "distribution": "normal",
            "function": "density",
            "column": "x",
            "parameters": r#"{"mean":0,"stddev":1}"#
        })),
    )
    .unwrap();
    assert_eq!(
        typed["parameters"],
        serde_json::json!({"mean": 0, "stddev": 1})
    );
    assert_eq!(typed["distribution"], serde_json::json!("normal"));

    let err = typed_arguments(
        stats_ops::EVALUATE_DISTRIBUTION,
        arguments(serde_json::json!({
            "parameters": "[1, 2]"
        })),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("must be a JSON object"), "{err}");
}

#[test]
fn list_of_objects_and_nested_object_items_admit_and_refuse() {
    let parsed = list_of_objects("test-op", "rules", r#"[{"col":"a","expr":"x + 1"}]"#).unwrap();
    assert_eq!(parsed, serde_json::json!([{"col": "a", "expr": "x + 1"}]));
    for bad in ["not-json", "{\"a\":1}", "[unclosed"] {
        let err = list_of_objects("test-op", "rules", bad)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("must be a JSON array of objects"),
            "{bad:?}: {err}"
        );
    }

    let op = operation_taking(|| {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["rules"],
            "properties": {
                "rules": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["column", "strategy"],
                        "properties": {
                            "column": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                            "strategy": { "type": "string", "enum": ["latest", "max"] },
                            "order_by": { "type": "string", "x-kind": "expression" }
                        }
                    }
                }
            }
        })
    });
    assert!(
        op.admit(&arguments(serde_json::json!({
            "rules": [{ "column": "name", "strategy": "latest", "order_by": "updated" }]
        })))
        .is_ok()
    );
    for (case, expected) in [
        (
            serde_json::json!({ "rules": [{ "strategy": "max" }] }),
            "rules[0].column",
        ),
        (
            serde_json::json!({ "rules": [{ "column": "name", "strategy": "max", "bogus": 1 }] }),
            "rules[0].bogus",
        ),
        (
            serde_json::json!({ "rules": [{ "column": "  ", "strategy": "max" }] }),
            "rules[0].column",
        ),
        (
            serde_json::json!({ "rules": [{ "column": "name", "strategy": "nope" }] }),
            "rules[0].strategy",
        ),
        (
            serde_json::json!({ "rules": [{ "column": "name", "strategy": "latest", "order_by": "a; DROP TABLE t" }] }),
            "rules[0].order_by",
        ),
    ] {
        let err = op.admit(&arguments(case)).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}` in: {err}");
    }
}

#[test]
fn reads_maybe_one_and_shared_order_and_prefix_helpers() {
    let reads = Reads(vec![("table", vec!["orders".to_string()])]);
    assert_eq!(reads.maybe_one("table"), Some("orders"));
    assert_eq!(reads.maybe_one("nodes"), None);

    assert!(validate_prefix("join-test", "r_").is_ok());
    assert!(validate_prefix("join-test", "").is_err());
    assert!(validate_prefix("join-test", "a\\b").is_err());
    assert!(validate_prefix("join-test", "a\nb").is_err());

    assert!(probe_order_alone("join-test", "order_by", "id desc").is_ok());
    assert!(probe_order_alone("join-test", "order_by", "id LIMIT 5").is_err());
    assert!(probe_order_alone("join-test", "order_by", "id; DROP TABLE t").is_err());
}

#[test]
fn a_fragment_holding_the_sentinel_in_any_case_is_refused() {
    for expression in ["__arc_probe", "amount AS __ARC_PROBE", "'__Arc_Probe'"] {
        let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, expression)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("holds `__arc_probe`"),
            "{expression:?} was refused with another message: {err}"
        );
    }
}

#[test]
fn a_probe_is_bare_only_when_it_lists_items_and_does_nothing_else() {
    assert_eq!(
        probe_items("SELECT 1 AS a, 2 AS b").map(|i| i.len()),
        Some(2)
    );
    let con = crate::scratch_duckdb::open_in_memory().unwrap();
    assert!(bare_select(&tree(&con, "SELECT amount * 2, note").unwrap()));
    for probe in [
        "SELECT 1 FROM orders",
        "SELECT 1 WHERE true",
        "SELECT 1 GROUP BY 1",
        "SELECT 1 GROUP BY ALL",
        "SELECT 1 HAVING true",
        "SELECT 1 QUALIFY true",
        "SELECT 1 USING SAMPLE 1",
        "SELECT 1 ORDER BY 1",
        "SELECT 1 LIMIT 1",
        "SELECT DISTINCT 1",
        "WITH c AS (SELECT 1) SELECT 1",
        "SELECT 1 UNION SELECT 2",
        "SELECT 1; SELECT 2",
        "SELECT 1)",
        "DROP TABLE orders",
    ] {
        assert!(probe_items(probe).is_none(), "{probe:?} was read as bare");
    }
}

#[test]
fn cli_coercion_handles_booleans_numbers_integer_lists_and_object_lists() {
    assert_eq!(boolean_value("true"), Some(serde_json::json!(true)));
    assert_eq!(boolean_value("false"), Some(serde_json::json!(false)));
    assert_eq!(boolean_value("yes"), None);
    assert_eq!(boolean_value("TRUE"), None);

    assert_eq!(decimal_number("0"), Some(serde_json::json!(0)));
    assert_eq!(decimal_number("-2.5"), Some(serde_json::json!(-2.5)));
    assert_eq!(decimal_number("1e2"), Some(serde_json::json!(100.0)));
    assert_eq!(decimal_number("NaN"), None);
    assert_eq!(decimal_number("inf"), None);
    assert_eq!(decimal_number(" 1.0"), None);
    assert_eq!(decimal_number("abc"), None);

    assert_eq!(
        list_of_integers("split-column", "widths", "4, 2, 2").unwrap(),
        serde_json::json!([4, 2, 2])
    );
    assert_eq!(
        list_of_integers("split-column", "widths", "[4, 2, 2]").unwrap(),
        serde_json::json!([4, 2, 2])
    );
    assert_eq!(
        list_of_integers("split-column", "widths", "4, nope").unwrap(),
        serde_json::json!([4, "nope"])
    );
    assert!(list_of_integers("split-column", "widths", "[4,").is_err());

    assert_eq!(
        list_of_objects("map-schema", "mapping", r#"[{"to":"a","from":"b"}]"#).unwrap(),
        serde_json::json!([{"to": "a", "from": "b"}])
    );
    assert!(list_of_objects("map-schema", "mapping", r#"{"to":"a"}"#).is_err());
    assert!(list_of_objects("map-schema", "mapping", "not json").is_err());
}
