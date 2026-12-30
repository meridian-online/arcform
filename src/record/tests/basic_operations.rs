//! The operations that filter, sort, hide, rename, derive, summarise, dedupe, limit and fill one table.

use super::*;

#[test]
fn the_filter_takes_one_required_condition_and_no_other_key() {
    let schema = filter_rows_parameters();
    let where_ = &schema["properties"]["where"];

    assert_eq!(
        schema["required"],
        serde_json::json!(["where"]),
        "`where` is the one required parameter"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is closed to any other key"
    );
    assert_eq!(
        schema["properties"].as_object().map(|p| p.len()),
        Some(1),
        "`where` is the one parameter; the column is not an argument"
    );
    assert_eq!(where_["type"], "string", "`where` is a string");
    assert_eq!(
        where_["x-kind"], "condition",
        "`where` does not say its value is a condition"
    );
    assert!(
        where_["description"]
            .as_str()
            .is_some_and(|d| is_one_sentence(d.split_inclusive(". ").next().unwrap().trim())),
        "`where` has no description whose first sentence the panel can print: {where_}"
    );
    for constraint in ["enum", "pattern"] {
        assert!(
            where_.get(constraint).is_none(),
            "`where` holds `{constraint}`, which would hold the condition to it: {where_}"
        );
    }
}

#[test]
fn the_condition_offers_six_comparisons_by_word_and_sign_in_order() {
    let schema = filter_rows_parameters();
    assert_eq!(
        schema["properties"]["where"]["x-comparisons"],
        serde_json::json!([
            { "word": "is", "sign": "=" },
            { "word": "is not", "sign": "!=" },
            { "word": "over", "sign": ">" },
            { "word": "under", "sign": "<" },
            { "word": "between", "sign": "between" },
            { "word": "is null", "sign": "is null" },
        ]),
        "the comparisons offered, in order, as a word and a sign"
    );
}

#[test]
fn the_sort_takes_one_required_order_and_no_other_key() {
    let schema = sort_rows_parameters();
    let order_by = &schema["properties"]["order_by"];

    assert_eq!(
        schema["required"],
        serde_json::json!(["order_by"]),
        "`order_by` is the one required parameter"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is closed to any other key"
    );
    assert_eq!(
        schema["properties"].as_object().map(|p| p.len()),
        Some(1),
        "`order_by` is the one parameter; the column is not an argument"
    );
    assert_eq!(order_by["type"], "string", "`order_by` is a string");
    assert_eq!(
        order_by["x-kind"], "order",
        "`order_by` does not say its value is an order"
    );
    assert!(
        order_by["description"]
            .as_str()
            .is_some_and(|d| !d.trim().is_empty()),
        "`order_by` has no description: {order_by}"
    );
    // Described by its key, recorded as written: no `title`, and nothing that
    // would hold the order to a column or to the directions listed.
    for absent in ["title", "enum", "pattern", "x-comparisons"] {
        assert!(
            order_by.get(absent).is_none(),
            "`order_by` holds `{absent}`, which it must not: {order_by}"
        );
    }
}

#[test]
fn the_order_offers_two_directions_by_word_and_sign_in_order() {
    let schema = sort_rows_parameters();
    assert_eq!(
        schema["properties"]["order_by"]["x-directions"],
        serde_json::json!([
            { "word": "ascending", "sign": "asc" },
            { "word": "descending", "sign": "desc" },
        ]),
        "the directions offered, in order, as a word and a sign"
    );
}

#[test]
fn the_hide_takes_one_required_column_and_no_other_key() {
    let schema = hide_column_parameters();
    let column = &schema["properties"]["column"];

    assert_eq!(
        schema["required"],
        serde_json::json!(["column"]),
        "`column` is not the one required parameter"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is open to a key it does not name"
    );
    assert_eq!(
        schema["properties"].as_object().map(|p| p.len()),
        Some(1),
        "the schema takes a parameter besides `column`"
    );
    assert_eq!(column["type"], "string", "`column` is not a string");
    assert_eq!(
        column["x-kind"], "column",
        "`column` does not say its value is a column name"
    );
    assert!(
        column["description"]
            .as_str()
            .is_some_and(|d| !d.trim().is_empty()),
        "`column` has no description: {column}"
    );
}

#[test]
fn a_column_is_written_bare_only_when_duckdb_reads_it_bare_as_that_column() {
    // A plain name DuckDB reads bare as the column is written bare.
    assert_eq!(column_ident("amount"), "amount");
    assert_eq!(column_ident("big_amount"), "big_amount");
    // A reserved word, a name holding a space or a `"`, and one opening with a
    // digit are quoted, each `"` doubled. Writing any of them bare reddens this.
    assert_eq!(column_ident("order"), "\"order\"");
    assert_eq!(column_ident("my col"), "\"my col\"");
    assert_eq!(column_ident("a\"b"), "\"a\"\"b\"");
    assert_eq!(column_ident("1st"), "\"1st\"");
    // A plain word DuckDB parses as something other than a column — a
    // constant — is quoted too, so it is read as the column it names.
    assert_eq!(column_ident("true"), "\"true\"");
}

#[test]
fn the_hide_writes_the_column_into_an_exclude_of_every_column() {
    let arguments = arguments(serde_json::json!({ "column": "note" }));
    let recording = Recording {
        name: "no_note",
        on: "orders",
        reads: &Reads::default(),
        arguments: &arguments,
    };
    assert_eq!(
        hide_column_sql(&recording),
        "CREATE OR REPLACE TABLE \"no_note\" AS\nSELECT * EXCLUDE (note)\nFROM orders;\n"
    );
}

#[test]
fn an_empty_or_blank_column_is_refused_naming_the_argument_and_the_operation() {
    let op = operation(HIDE_COLUMN).unwrap();
    for blank in ["", " "] {
        let err = op
            .admit(&arguments(serde_json::json!({ "column": blank })))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("the column `column` of `hide-column` is empty or blank"),
            "{blank:?} was refused with another message: {err}"
        );
    }
    assert!(
        op.admit(&arguments(serde_json::json!({ "column": "note" })))
            .is_ok(),
        "a column with a name was refused"
    );
}

#[test]
fn every_column_argument_says_whether_it_names_a_column_of_a_read_or_a_new_one() {
    let mut seen = 0;
    let check_shape = |at: String, shape: &serde_json::Value, tables: &[&str], seen: &mut usize| {
        if shape["x-kind"] != "column" {
            return;
        }
        *seen += 1;
        match (shape.get("x-of"), shape.get("x-new")) {
            (Some(of), None) => {
                let of = of.as_array().expect("`x-of` is a list");
                assert!(!of.is_empty(), "{at} has an empty `x-of`");
                for role in of {
                    assert!(
                        role.as_str().is_some_and(|r| tables.contains(&r)),
                        "{at} names {role} in `x-of`, which is no table it reads"
                    );
                }
            }
            (None, Some(new)) => {
                assert_eq!(new, true, "{at} has an `x-new` other than `true`");
            }
            (of, new) => {
                panic!("{at} needs exactly one of `x-of` and `x-new`, and has {of:?} and {new:?}")
            }
        }
    };
    for op in CATALOGUE {
        let tables: Vec<&str> = op
            .reads
            .iter()
            .filter(|role| role.kind == "table")
            .map(|role| role.name)
            .collect();
        let schema = (op.parameters)();
        let properties = schema["properties"].as_object().expect("properties");
        for (key, property) in properties {
            if property["type"] == "array" && property["items"]["type"] == "object" {
                if let Some(sub) = property["items"]["properties"].as_object() {
                    for (sub_key, sub_prop) in sub {
                        check_shape(
                            format!("`{}`'s `{key}[].{sub_key}`", op.long_name),
                            sub_prop,
                            &tables,
                            &mut seen,
                        );
                    }
                }
            } else {
                let shape = if property["type"] == "array" {
                    &property["items"]
                } else {
                    property
                };
                check_shape(
                    format!("`{}`'s `{key}`", op.long_name),
                    shape,
                    &tables,
                    &mut seen,
                );
            }
        }
    }
    assert_eq!(
        seen, 213,
        "the column arguments the catalogue holds changed"
    );
    let new_ones = |op: &str| -> Vec<String> {
        let schema = (operation(op).unwrap().parameters)();
        schema["properties"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, p)| p["x-new"] == true)
            .map(|(k, _)| k.clone())
            .collect()
    };
    assert_eq!(new_ones(RENAME_COLUMN), ["to"]);
    assert_eq!(new_ones(DERIVE_COLUMN), ["column"]);
    assert_eq!(new_ones(SAMPLE_ROWS), ["split_column"]);
    assert_eq!(new_ones(NUMBER_ROWS), ["column"]);
    assert_eq!(new_ones(EXPAND_ROWS), ["into"]);
    assert_eq!(new_ones(COMPARE_TABLES), ["status_column"]);
    assert_eq!(new_ones(JOIN_FUZZY), ["score_column"]);
    assert_eq!(new_ones(GROUP_MATCHES), ["group_column", "id_column"]);
    assert_eq!(new_ones(PICK_SURVIVOR), ["count_column"]);
    assert_eq!(new_ones(model_ops::FIND_SIMILAR), ["score_column"]);
    assert_eq!(
        new_ones(model_ops::FIND_OUTLIERS),
        ["flag_column", "score_column"]
    );
    assert!(new_ones(model_ops::FIND_ITEMSETS).is_empty());
    assert!(new_ones(model_ops::EVALUATE_MODEL).is_empty());
    assert_eq!(new_ones(model_ops::BUILD_FEATURES), ["into"]);
    assert!(new_ones(model_ops::WALK_GRAPH).is_empty());
    assert_eq!(
        new_ones(model_ops::FIT_REGRESSION),
        ["predicted_column", "residual_column"]
    );
    assert_eq!(
        new_ones(model_ops::CLASSIFY_NEIGHBOURS),
        ["prediction_column"]
    );
    assert_eq!(
        new_ones(model_ops::RESAMPLE_SERIES),
        ["inserted_column", "into"]
    );
    assert_eq!(new_ones(acquire_ddl_ops::GENERATE_ROWS), ["column"]);
    assert!(new_ones(acquire_ddl_ops::READ_DELIMITED).is_empty());
    assert!(new_ones(acquire_ddl_ops::LIST_FILES).is_empty());
    assert!(new_ones(acquire_ddl_ops::MANAGE_DDL).is_empty());
    assert!(new_ones(extension_ops::READ_COLUMNAR).is_empty());
    assert!(new_ones(reader_ops::READ_XML).is_empty());
    assert!(new_ones(simulate_ops::SIMULATE_ROWS).is_empty());
    assert!(new_ones(stats_ops::FIT_SURVIVAL).is_empty());
    assert_eq!(new_ones(stats_ops::EVALUATE_DISTRIBUTION), ["into"]);
    assert_eq!(new_ones(stats_ops::ESTIMATE_DENSITY), ["density_column"]);
    assert!(new_ones(extension_ops::READ_ELEMENTS).is_empty());
    assert_eq!(new_ones(extension_ops::PARSE_XML), ["into"]);
    assert_eq!(
        new_ones(extension_ops::TOKENISE_TEXT),
        ["into", "position_column", "token_column"]
    );
    assert!(new_ones(ml_ops::TRAIN_LINEAR_MODEL).is_empty());
    assert_eq!(
        new_ones(ml_ops::APPLY_MODEL),
        ["prediction_column", "probability_column"]
    );
    assert_eq!(
        new_ones(ml_ops::CALIBRATE_CONFIDENCE),
        ["prediction_column", "probability_column"]
    );
    assert_eq!(new_ones(ml_ops::CLUSTER_ROWS), ["cluster_column"]);
    assert!(new_ones(ml_ops::TEST_MEANS).is_empty());
    assert!(new_ones(ml_ops::TEST_GROUPS).is_empty());
    assert!(new_ones(ml_ops::TEST_COUNTS).is_empty());
    assert!(new_ones(extension_ops::PARSE_ADDRESS).is_empty());
    assert_eq!(new_ones(text_ops::EMBED_TEXT), ["into", "model_column"]);
    assert!(new_ones(text_ops::TRAIN_TEXT_CLASSIFIER).is_empty());
    assert_eq!(new_ones(text_ops::CLASSIFY_TEXT), ["into", "score_column"]);
    assert_eq!(new_ones(text_ops::SEARCH_TEXT), ["score_column"]);
    assert_eq!(new_ones(spatial_ops::MAKE_GEOMETRY), ["into"]);
    assert_eq!(new_ones(spatial_ops::MEASURE_GEOMETRY), ["into"]);
    assert_eq!(new_ones(spatial_ops::BUFFER_GEOMETRY), ["into"]);
    assert_eq!(new_ones(spatial_ops::TRANSFORM_GEOMETRY), ["into"]);
    assert!(new_ones(spatial_ops::OVERLAY_GEOMETRY).is_empty());
    assert_eq!(new_ones(spatial_ops::TEST_GEOMETRY_RELATION), ["into"]);
    assert_eq!(
        new_ones(spatial_ops::GEOCODE_ADDRESS),
        [
            "distance_column",
            "into",
            "match_count_column",
            "matched_on_column"
        ]
    );
    assert_eq!(
        new_ones(spatial_ops::GRID_CELL),
        ["boundary_column", "into"]
    );
    assert!(new_ones(spatial_ops::ROUTE_NETWORK).is_empty());
    assert!(new_ones(spatial_ops::JOIN_SPATIAL).is_empty());
    assert!(new_ones(HIDE_COLUMN).is_empty());
    assert!(new_ones(FILL_ROWS).is_empty());
    assert!(new_ones(PATCH_ROWS).is_empty());
    assert!(new_ones(SET_OPERATION).is_empty());
    assert!(new_ones(JOIN_RANGE).is_empty());
    assert!(new_ones(MERGE_TABLES).is_empty());
}

#[test]
fn the_rename_takes_a_required_column_and_to_and_no_other_key() {
    let schema = rename_column_parameters();

    assert_eq!(
        schema["required"],
        serde_json::json!(["column", "to"]),
        "`column` and `to` are not the required parameters"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is open to a key it does not name"
    );
    assert_eq!(
        schema["properties"].as_object().map(|p| p.len()),
        Some(2),
        "the schema takes a parameter besides `column` and `to`"
    );
    for key in ["column", "to"] {
        let property = &schema["properties"][key];
        assert_eq!(property["type"], "string", "`{key}` is not a string");
        assert_eq!(
            property["x-kind"], "column",
            "`{key}` does not say its value is a column name"
        );
        assert!(
            property["description"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty()),
            "`{key}` has no description: {property}"
        );
    }
}

#[test]
fn the_rename_copies_the_table_then_renames_the_column_with_an_alter() {
    let arguments = arguments(serde_json::json!({ "column": "note", "to": "order" }));
    let recording = Recording {
        name: "relabelled",
        on: "orders",
        reads: &Reads::default(),
        arguments: &arguments,
    };
    assert_eq!(
        rename_column_sql(&recording),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"relabelled\" AS\nSELECT *\nFROM orders;\nALTER TABLE \"relabelled\" RENAME COLUMN note TO \"order\";\nCOMMIT;\n"
    );
}

#[test]
fn an_empty_or_blank_new_name_is_refused_naming_the_argument_and_the_operation() {
    let op = operation(RENAME_COLUMN).unwrap();
    for blank in ["", " "] {
        let err = op
            .admit(&arguments(
                serde_json::json!({ "column": "note", "to": blank }),
            ))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("the column `to` of `rename-column` is empty or blank"),
            "{blank:?} was refused with another message: {err}"
        );
    }
    assert!(
        op.admit(&arguments(
            serde_json::json!({ "column": "note", "to": "label" })
        ))
        .is_ok(),
        "a rename to a name was refused"
    );
}

#[test]
fn the_derive_takes_a_required_column_and_expression_and_no_other_key() {
    let schema = derive_column_parameters();

    assert_eq!(
        schema["required"],
        serde_json::json!(["column", "expression"]),
        "`column` and `expression` are not the required parameters"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is open to a key it does not name"
    );
    assert_eq!(
        schema["properties"].as_object().map(|p| p.len()),
        Some(2),
        "the schema takes a parameter besides `column` and `expression`"
    );
    for (key, kind) in [("column", "column"), ("expression", "expression")] {
        let property = &schema["properties"][key];
        assert_eq!(property["type"], "string", "`{key}` is not a string");
        assert_eq!(property["x-kind"], kind, "`{key}` is not marked a {kind}");
        assert!(
            property["description"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty()),
            "`{key}` has no description: {property}"
        );
    }
    assert!(
        schema["properties"]["column"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("new column")),
        "`column` does not say it names the new column"
    );
}

#[test]
fn the_derive_adds_the_expression_under_a_temporary_name_then_renames_it_with_an_alter() {
    let arguments = arguments(serde_json::json!({
        "column": "order",
        "expression": "amount * 2",
    }));
    let recording = Recording {
        name: "doubled_orders",
        on: "orders",
        reads: &Reads::default(),
        arguments: &arguments,
    };
    assert_eq!(
        derive_column_sql(&recording),
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"doubled_orders\" AS\nSELECT *, amount * 2 AS __arc_derived\nFROM orders;\nALTER TABLE \"doubled_orders\" RENAME COLUMN __arc_derived TO \"order\";\nCOMMIT;\n"
    );
}

#[test]
fn an_expression_duckdb_reads_as_one_item_of_a_bare_select_is_admitted() {
    let op = operation(DERIVE_COLUMN).unwrap();
    for expression in [
        "amount * 2",
        "upper(note)",
        "CASE WHEN amount > 100 THEN 'big' ELSE 'small' END",
        "regexp_replace(note, 'a', 'b')",
        "EXISTS (SELECT * FROM orders)", // a star inside a subquery reads its own FROM
        "count(*) OVER ()",              // `count(*)` holds no star
    ] {
        let admitted = op.admit(&arguments(
            serde_json::json!({ "column": "derived", "expression": expression }),
        ));
        assert!(admitted.is_ok(), "{expression:?} was refused: {admitted:?}");
    }
}

#[test]
fn what_is_not_one_expression_is_refused_naming_the_argument() {
    let op = operation(DERIVE_COLUMN).unwrap();
    for expression in [
        "1 FROM orders",              // a select that reads a table
        "amount; DROP TABLE orders",  // a second statement
        "1) FROM orders WHERE (1",    // parentheses that close around the step
        "",                           // nothing at all
        "amount, note",               // two items
        "amount * 2 -- double",       // a comment that swallows the alias
        "amount AS __arc_probe -- c", // the alias supplied by the caller
        "1 UNION SELECT 2",           // a set operation, not a select
        "amount ORDER BY 1",          // a modifier
        "*",
        "orders.*",
        "* EXCLUDE (amount)",
        "* REPLACE (0 AS amount)",
        "COLUMNS(*)",
        "coalesce(COLUMNS('amount|id'), 0)",
        "unnest([1, 2])",
        "ALL 1", // the select's own `ALL`, which does not parse after the step's `*,`
    ] {
        let err = op
            .admit(&arguments(
                serde_json::json!({ "column": "derived", "expression": expression }),
            ))
            .expect_err(expression)
            .to_string();
        assert!(
            err.contains("`expression`"),
            "{expression:?}: the refusal does not name the argument: {err}"
        );
    }
}

#[test]
fn an_expression_that_is_not_one_is_refused_in_the_expression_wording() {
    let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, "amount, note")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("the expression `expression` of `derive-column` is not one SQL expression"),
        "{err}"
    );
}

#[test]
fn a_second_statement_in_an_expression_keeps_the_wording_a_clause_gives_it() {
    for expression in ["amount; SELECT 2", "amount; DROP TABLE orders"] {
        let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, expression)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "the expression `expression` holds a `;` outside a string or a comment, \
                     which would end the step's statement and begin another"
            ),
            "{expression:?}: {err}"
        );
    }
}

#[test]
fn a_star_or_an_unnest_is_refused_saying_what_it_would_do_to_the_step() {
    for (expression, reason) in [
        ("*", "expands to several columns"),
        ("orders.*", "expands to several columns"),
        ("* EXCLUDE (amount)", "expands to several columns"),
        ("* REPLACE (0 AS amount)", "expands to several columns"),
        ("COLUMNS(*)", "expands to several columns"),
        (
            "coalesce(COLUMNS('amount|id'), 0)",
            "expands to several columns",
        ),
        ("concat(*COLUMNS(*))", "expands to several columns"),
        ("unnest([1, 2])", "changes the number of rows"),
        ("UNLIST([1, 2]) + 1", "changes the number of rows"),
        (
            "generate_subscripts([1, 2], 1)",
            "changes the number of rows",
        ),
    ] {
        let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, expression)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!(
                "the expression `expression` of `derive-column` {reason}"
            )),
            "{expression:?} was refused with another message: {err}"
        );
    }
}

#[test]
fn a_type_duckdb_reads_as_the_one_type_of_a_cast_is_admitted() {
    let op = operation(CAST_COLUMN).unwrap();
    for type_name in ["VARCHAR", "DECIMAL(10, 2)", "INTEGER[]"] {
        let admitted = op.admit(&arguments(
            serde_json::json!({ "column": "amount", "type": type_name }),
        ));
        assert!(admitted.is_ok(), "{type_name:?} was refused: {admitted:?}");
    }
}

#[test]
fn what_is_not_one_type_is_refused_naming_the_argument() {
    let op = operation(CAST_COLUMN).unwrap();
    for type_name in [
        "INTEGER) AS x, (1",
        "INTEGER; DROP TABLE orders",
        "",
        "INTEGER) AS __arc_probe -- c",
        "INTEGER) -- c",
        "INTEGER)::DECIMAL(10,2",
        "INTEGER)::VARCHAR::DECIMAL(10,2",
        "INTEGER)::VARCHAR(1",
    ] {
        let err = op
            .admit(&arguments(
                serde_json::json!({ "column": "amount", "type": type_name }),
            ))
            .expect_err(type_name)
            .to_string();
        assert!(
            err.contains("`type`"),
            "{type_name:?}: the refusal does not name the argument: {err}"
        );
    }
}

#[test]
fn the_summary_takes_a_required_aggregates_an_optional_group_by_and_no_other_key() {
    let schema = summarise_rows_parameters();

    assert_eq!(
        schema["required"],
        serde_json::json!(["aggregates"]),
        "`aggregates` is not the one required parameter"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is open to a key it does not name"
    );
    assert_eq!(
        schema["properties"].as_object().map(|p| p.len()),
        Some(2),
        "the schema takes a parameter besides `aggregates` and `group_by`"
    );
    for key in ["aggregates", "group_by"] {
        let property = &schema["properties"][key];
        assert_eq!(property["type"], "string", "`{key}` is not a string");
        assert_eq!(
            property["x-kind"], "select-list",
            "`{key}` is not marked a select list"
        );
        assert!(
            property["description"]
                .as_str()
                .is_some_and(|d| d.contains("select list") && d.contains("alias")),
            "`{key}` does not say it is a select list that may carry aliases: {property}"
        );
    }
    assert!(
        schema["properties"]["group_by"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("GROUP BY 1, 2") && d.contains("GROUP BY ()")),
        "`group_by` does not say how the step groups with and without it"
    );
}

#[test]
fn the_summary_groups_by_the_places_of_its_group_by_or_by_nothing_without_one() {
    let grouped = arguments(serde_json::json!({
        "group_by": "amount > 100 AS big",
        "aggregates": "count(*) AS n",
    }));
    let recording = Recording {
        name: "order_counts",
        on: "orders",
        reads: &Reads::default(),
        arguments: &grouped,
    };
    assert_eq!(
        summarise_rows_sql(&recording),
        "CREATE OR REPLACE TABLE \"order_counts\" AS\nSELECT amount > 100 AS big, count(*) AS n\nFROM orders\nGROUP BY 1;\n"
    );
    let whole = arguments(serde_json::json!({ "aggregates": "count(*) AS n" }));
    let recording = Recording {
        name: "order_counts",
        on: "orders",
        reads: &Reads::default(),
        arguments: &whole,
    };
    assert_eq!(
        summarise_rows_sql(&recording),
        "CREATE OR REPLACE TABLE \"order_counts\" AS\nSELECT count(*) AS n\nFROM orders\nGROUP BY ();\n"
    );
    let two = arguments(serde_json::json!({
        "group_by": "amount > 100 AS big, concat(note, ',') AS tagged",
        "aggregates": "count(*) AS n",
    }));
    let recording = Recording {
        name: "order_counts",
        on: "orders",
        reads: &Reads::default(),
        arguments: &two,
    };
    assert!(
        summarise_rows_sql(&recording).contains("\nGROUP BY 1, 2;\n"),
        "a group_by of two items, one holding a comma in a string, is not grouped by two places"
    );
}

#[test]
fn a_select_list_duckdb_reads_as_the_items_of_a_bare_select_is_admitted() {
    let op = operation(SUMMARISE_ROWS).unwrap();
    for (aggregates, group_by) in [
        ("count(*) AS n, sum(amount) AS total", None),
        ("count(*)", Some("note")),
        ("count(*) AS n", Some("amount > 100 AS big, note")),
        (
            "count(*) AS n",
            Some("date_trunc('month', DATE '2026-01-02') AS month"),
        ),
        ("max(amount) FILTER (WHERE id > 1) AS top", None),
        ("count(*) AS n", Some("(SELECT max(id) FROM orders) AS m")),
    ] {
        let mut given = serde_json::json!({ "aggregates": aggregates });
        if let Some(group_by) = group_by {
            given["group_by"] = group_by.into();
        }
        let admitted = op.admit(&arguments(given));
        assert!(
            admitted.is_ok(),
            "{aggregates:?} by {group_by:?} was refused: {admitted:?}"
        );
    }
}

#[test]
fn what_is_not_one_select_list_is_refused_naming_the_argument() {
    let op = operation(SUMMARISE_ROWS).unwrap();
    for aggregates in [
        "count(*) FROM other",             // a select that reads a table
        "a UNION SELECT b",                // a set operation, not a select
        "count(*); DROP TABLE orders",     // a second statement
        "count(*) AS n -- all",            // a comment that swallows the sentinel item
        "",                                // nothing at all
        "count(*) AS n, 1 AS __arc_probe", // the sentinel supplied by the caller
        "*",                               // a star that widens the list to every column
        "count(*), orders.*",
        "COLUMNS('amount|id')",
        "unnest([1, 2]) AS u", // more rows for the summary
        "ALL count(*)",        // the select's own `ALL`, which does not parse after a `group_by`
    ] {
        let err = op
            .admit(&arguments(serde_json::json!({ "aggregates": aggregates })))
            .expect_err(aggregates)
            .to_string();
        assert!(
            err.contains("`aggregates`"),
            "{aggregates:?}: the refusal does not name the argument: {err}"
        );
    }
    for group_by in ["big -- by size", "*", "unnest([1, 2])", "note FROM other"] {
        let err = op
            .admit(&arguments(serde_json::json!({
                "aggregates": "count(*) AS n",
                "group_by": group_by,
            })))
            .expect_err(group_by)
            .to_string();
        assert!(
            err.contains("`group_by`"),
            "{group_by:?}: the refusal does not name the argument: {err}"
        );
    }
}

#[test]
fn a_constant_in_the_group_by_is_refused_naming_group_by() {
    let op = operation(SUMMARISE_ROWS).unwrap();
    for group_by in ["2", "'note'", "note, 2"] {
        let err = op
            .admit(&arguments(serde_json::json!({
                "aggregates": "count(*) AS n",
                "group_by": group_by,
            })))
            .expect_err(group_by)
            .to_string();
        assert!(
            err.contains(
                "the select list `group_by` of `summarise-rows` holds a constant, \
                     a number or a string that is the same value for every row, not a column, \
                     so it groups nothing (alone, it would make the whole table one group)"
            ),
            "{group_by:?} was refused with another message: {err}"
        );
    }
    for group_by in ["note", "amount > 100 AS big", "amount + 0"] {
        let admitted = op.admit(&arguments(serde_json::json!({
            "aggregates": "count(*) AS n",
            "group_by": group_by,
        })));
        assert!(admitted.is_ok(), "{group_by:?} was refused: {admitted:?}");
    }
}

#[test]
fn a_select_list_that_is_not_one_is_refused_in_the_select_list_wording() {
    for (list, reason) in [
        ("count(*) AS n -- all", "is not one SQL select list"),
        ("note, *", "has an item that expands to several columns"),
        ("unnest([1, 2])", "changes the number of rows"),
        (
            "generate_subscripts([1, 2], 1) AS i",
            "changes the number of rows",
        ),
    ] {
        let err = probed(SUMMARISE_ROWS, "group_by", SELECT_LIST, list)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!(
                "the select list `group_by` of `summarise-rows` {reason}"
            )),
            "{list:?} was refused with another message: {err}"
        );
    }
}

#[test]
fn the_dedupe_takes_a_key_and_an_order_each_needing_the_other_and_no_other_key() {
    let schema = dedupe_rows_parameters();

    assert_eq!(
        schema.get("required"),
        None,
        "the dedupe requires an argument, where both are optional"
    );
    assert_eq!(
        schema["dependentRequired"],
        serde_json::json!({ "key": ["order_by"], "order_by": ["key"] }),
        "`key` and `order_by` do not each need the other"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is open to a key it does not name"
    );
    assert_eq!(schema["properties"]["key"]["x-kind"], "partition");
    assert_eq!(schema["properties"]["order_by"]["x-kind"], "order");
    assert_eq!(
        schema["properties"]["order_by"]["x-directions"],
        sort_rows_parameters()["properties"]["order_by"]["x-directions"],
        "the dedupe's order does not offer the directions a sort's does"
    );
}

#[test]
fn the_dedupe_keeps_distinct_rows_or_the_first_of_each_key() {
    let whole = arguments(serde_json::json!({}));
    let recording = Recording {
        name: "unique_orders",
        on: "orders",
        reads: &Reads::default(),
        arguments: &whole,
    };
    assert_eq!(
        dedupe_rows_sql(&recording),
        "CREATE OR REPLACE TABLE \"unique_orders\" AS\nSELECT DISTINCT *\nFROM orders;\n"
    );
    let keyed = arguments(serde_json::json!({ "key": "note", "order_by": "amount desc" }));
    let recording = Recording {
        name: "unique_orders",
        on: "orders",
        reads: &Reads::default(),
        arguments: &keyed,
    };
    assert_eq!(
        dedupe_rows_sql(&recording),
        "CREATE OR REPLACE TABLE \"unique_orders\" AS\nSELECT *\nFROM orders\nQUALIFY row_number() OVER (PARTITION BY note ORDER BY amount desc\n) = 1;\n"
    );
}

#[test]
fn a_key_and_an_order_that_read_as_one_window_are_admitted() {
    let op = operation(DEDUPE_ROWS).unwrap();
    for (key, order_by) in [
        ("note", "amount desc"),
        ("lower(note), id", "amount, id desc NULLS LAST"),
        ("note", "amount desc -- the largest first"),
        ("note", "id * -1"),
        // constant by other means than a literal, which is the analyst's to avoid
        ("note", "(SELECT max(id) FROM orders)"),
    ] {
        let admitted = op.admit(&arguments(
            serde_json::json!({ "key": key, "order_by": order_by }),
        ));
        assert!(
            admitted.is_ok(),
            "{key:?} by {order_by:?} was refused: {admitted:?}"
        );
    }
    assert!(op.admit(&arguments(serde_json::json!({}))).is_ok());
}

#[test]
fn a_key_or_an_order_given_alone_is_refused_naming_both() {
    let op = operation(DEDUPE_ROWS).unwrap();
    for (given, needed) in [("key", "order_by"), ("order_by", "key")] {
        let err = op
            .admit(&arguments(serde_json::json!({ (given): "note" })))
            .expect_err(given)
            .to_string();
        assert!(
            err.contains(&format!(
                "`{given}` of `dedupe-rows` needs `{needed}` as well"
            )),
            "{given} alone was refused with another message: {err}"
        );
    }
}

#[test]
fn a_key_or_an_order_that_does_not_stay_in_the_window_is_refused() {
    let op = operation(DEDUPE_ROWS).unwrap();
    for (key, order_by, named) in [
        ("note AS n", "amount", "`order_by`"), // an alias, which PARTITION BY does not take
        ("note ORDER BY amount", "amount", "`key`"), // a clause of the key's own
        (
            "note) = 1 OR TRUE OR row_number() OVER (PARTITION BY note",
            "amount",
            "`key`",
        ), // a key that closes the window
        ("*", "amount", "`key`"),              // every column at once
        ("note -- by note", "amount", "`key`"), // a comment that swallows the order
        ("note", "amount LIMIT 1", "`order_by`"), // a clause after the order
        ("note", "amount) = 1 OR (1", "`order_by`"), // an order that closes the window
        ("note", "amount ROWS UNBOUNDED PRECEDING", "`order_by`"), // a frame
        ("note", "amount; DROP TABLE orders", "`order_by`"),
        (
            "note",
            "amount desc;",
            "the order `order_by` holds a `;` outside a string or a comment",
        ), // a `;` that ends the step inside the window
        (
            "1",
            "amount",
            "the partition key `key` of `dedupe-rows` holds a constant",
        ),
        (
            "note",
            "2 desc",
            "the order `order_by` of `dedupe-rows` holds a constant",
        ),
        (
            "note",
            "'x'",
            "the order `order_by` of `dedupe-rows` holds a constant",
        ),
    ] {
        let err = op
            .admit(&arguments(
                serde_json::json!({ "key": key, "order_by": order_by }),
            ))
            .expect_err(key)
            .to_string();
        assert!(
            err.contains(named),
            "{key:?} by {order_by:?}: the refusal does not name {named}: {err}"
        );
    }
}

#[test]
fn a_pair_that_is_not_one_window_is_refused_naming_both_arguments() {
    for (key, order_by) in [
        ("note AS n", "amount"),
        ("note", "amount LIMIT 1"),
        ("note", "amount) = 1 OR (1"),
        ("note", "amount ROWS UNBOUNDED PRECEDING"),
        ("note", "amount\n) AS __arc_probe --"),
    ] {
        let err = dedupe_rows_checks(&arguments(
            serde_json::json!({ "key": key, "order_by": order_by }),
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "the partition key `key` and the order `order_by` of `dedupe-rows` do not read as one `row_number()` window"
            ),
            "{key:?} by {order_by:?} was refused with another message: {err}"
        );
    }
}

#[test]
fn a_partition_key_that_is_not_one_is_refused_in_the_partition_key_wording() {
    for (key, reason) in [
        ("note -- by note", "is not one SQL partition key"),
        ("note, *", "has an item that expands to several columns"),
        ("unnest([1, 2])", "changes the number of rows"),
    ] {
        let err = probed(DEDUPE_ROWS, "key", PARTITION, key)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!(
                "the partition key `key` of `dedupe-rows` {reason}"
            )),
            "{key:?} was refused with another message: {err}"
        );
    }
}

#[test]
fn the_limit_takes_a_count_an_offset_and_an_optional_order() {
    let schema = limit_rows_parameters();
    assert!(schema.get("required").is_none());
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is open to a key it does not name"
    );
    for key in ["count", "offset"] {
        assert_eq!(schema["properties"][key]["type"], "integer", "{key}");
        assert_eq!(schema["properties"][key]["minimum"], 0, "{key}");
        assert_eq!(schema["properties"][key]["maximum"], i64::MAX, "{key}");
    }
    assert_eq!(schema["properties"]["order_by"]["x-kind"], "order");
    assert_eq!(
        schema["properties"]["order_by"]["x-directions"],
        sort_rows_parameters()["properties"]["order_by"]["x-directions"],
        "the limit's order does not offer the directions a sort's does"
    );
}

#[test]
fn the_limit_keeps_or_skips_rows_in_the_order_or_as_they_come() {
    for (given, query) in [
        (
            serde_json::json!({ "count": 2 }),
            "SELECT *\nFROM orders\nLIMIT 2",
        ),
        (
            serde_json::json!({ "count": 2, "order_by": "amount desc" }),
            "SELECT *\nFROM orders\nORDER BY amount desc\nLIMIT 2",
        ),
        (
            serde_json::json!({ "count": 0, "order_by": "amount -- c" }),
            "SELECT *\nFROM orders\nORDER BY amount -- c\nLIMIT 0",
        ),
        (
            serde_json::json!({ "count": 2, "offset": 3 }),
            "SELECT *\nFROM orders\nLIMIT 2 OFFSET 3",
        ),
        (
            serde_json::json!({ "count": 2, "offset": 3, "order_by": "amount desc" }),
            "SELECT *\nFROM orders\nORDER BY amount desc\nLIMIT 2 OFFSET 3",
        ),
        (
            serde_json::json!({ "offset": 3 }),
            "SELECT *\nFROM orders\nOFFSET 3",
        ),
        (
            serde_json::json!({ "offset": 3, "order_by": "amount -- c" }),
            "SELECT *\nFROM orders\nORDER BY amount -- c\nOFFSET 3",
        ),
    ] {
        let given = arguments(given);
        let recording = Recording {
            name: "top_orders",
            on: "orders",
            reads: &Reads::default(),
            arguments: &given,
        };
        assert_eq!(
            limit_rows_sql(&recording),
            format!("CREATE OR REPLACE TABLE \"top_orders\" AS\n{query};\n")
        );
    }
}

#[test]
fn decimal_number_parses_finite_numbers_and_rejects_non_numbers() {
    assert_eq!(decimal_number("25"), Some(serde_json::json!(25)));
    assert_eq!(decimal_number("12.5"), Some(serde_json::json!(12.5)));
    assert_eq!(decimal_number("0.25"), Some(serde_json::json!(0.25)));
    assert_eq!(decimal_number(".5"), Some(serde_json::json!(0.5)));
    assert_eq!(decimal_number("-1.5"), Some(serde_json::json!(-1.5)));
    assert_eq!(decimal_number("1e2"), Some(serde_json::json!(100.0)));
    assert_eq!(decimal_number("1e400"), Some(serde_json::json!(f64::MAX)));
    for bad in [
        "", " 1.5", "1.5 ", "ten", "NaN", "nan", "inf", "-inf", "infinity", ".",
    ] {
        assert_eq!(decimal_number(bad), None, "{bad:?}");
    }
}

#[test]
fn typed_arguments_turn_an_integer_argument_into_an_integer_and_leave_the_rest() {
    let typed = typed_arguments(
        LIMIT_ROWS,
        arguments(serde_json::json!({ "count": "2", "order_by": "1" })),
    )
    .unwrap();
    assert_eq!(
        serde_json::Value::Object(typed),
        serde_json::json!({ "count": 2, "order_by": "1" })
    );
    for (given, typed) in [
        ("+2", serde_json::json!(2)),
        (
            "9223372036854775808",
            serde_json::json!(9_223_372_036_854_775_808_u64),
        ),
        ("100000000000000000000", serde_json::json!(1e20)),
        (&"9".repeat(400), serde_json::json!(f64::MAX)),
        (
            &format!("-{}", "9".repeat(400)),
            serde_json::json!(-f64::MAX),
        ),
    ] {
        assert_eq!(
            typed_arguments(LIMIT_ROWS, arguments(serde_json::json!({ "count": given }))).unwrap()
                ["count"],
            typed,
            "{given:?}"
        );
    }
    for (operation, given) in [
        (LIMIT_ROWS, serde_json::json!({ "count": "ten" })),
        (LIMIT_ROWS, serde_json::json!({ "count": "2.5" })),
        (LIMIT_ROWS, serde_json::json!({ "count": " 2" })),
        (LIMIT_ROWS, serde_json::json!({ "count": "1e3" })),
        (LIMIT_ROWS, serde_json::json!({ "count": "+" })),
        (FILTER_ROWS, serde_json::json!({ "where": "2" })),
        ("no-such-operation", serde_json::json!({ "count": "2" })),
    ] {
        let typed = typed_arguments(operation, arguments(given.clone())).unwrap();
        assert_eq!(serde_json::Value::Object(typed), given, "{operation}");
    }
}

#[test]
fn a_count_below_its_minimum_or_not_an_integer_is_refused_naming_count() {
    let op = operation(LIMIT_ROWS).unwrap();
    for (given, named) in [
        (
            serde_json::json!({ "count": -1 }),
            "the argument `count` of `limit-rows` has a minimum of 0, not -1",
        ),
        (
            serde_json::json!({ "count": 9_223_372_036_854_775_808_u64 }),
            "the argument `count` of `limit-rows` has a maximum of 9223372036854775807, \
                 not 9223372036854775808",
        ),
        (
            serde_json::json!({ "count": 1e20 }),
            "the argument `count` of `limit-rows` has a maximum of 9223372036854775807",
        ),
        (
            serde_json::json!({ "count": f64::MAX }),
            "the argument `count` of `limit-rows` has a maximum of 9223372036854775807",
        ),
        (
            serde_json::json!({ "count": "ten" }),
            "the argument `count` of `limit-rows` is an integer",
        ),
        (
            serde_json::json!({ "count": 2.5 }),
            "the argument `count` of `limit-rows` is an integer",
        ),
        (
            serde_json::json!({ "offset": -1 }),
            "the argument `offset` of `limit-rows` has a minimum of 0, not -1",
        ),
        (
            serde_json::json!({ "offset": "ten" }),
            "the argument `offset` of `limit-rows` is an integer",
        ),
        (
            serde_json::json!({ "order_by": "amount" }),
            "`limit-rows` needs `count`, `offset`, or both, and neither was given",
        ),
        (
            serde_json::json!({}),
            "`limit-rows` needs `count`, `offset`, or both, and neither was given",
        ),
    ] {
        let err = op
            .admit(&arguments(given.clone()))
            .expect_err(named)
            .to_string();
        assert!(
            err.contains(named),
            "{given} was refused with another message: {err}"
        );
    }
}

#[test]
fn a_limit_order_is_admitted_unless_it_brings_a_clause_the_limit_cannot_follow() {
    let op = operation(LIMIT_ROWS).unwrap();
    for order_by in [
        "amount desc",
        "amount -- c",
        "2 desc",
        "amount, id desc NULLS LAST",
    ] {
        let admitted = op.admit(&arguments(
            serde_json::json!({ "count": 2, "order_by": order_by }),
        ));
        assert!(admitted.is_ok(), "{order_by:?} was refused: {admitted:?}");
    }
    assert!(
        op.admit(&arguments(serde_json::json!({ "count": 2 })))
            .is_ok()
    );
    assert!(
        op.admit(&arguments(serde_json::json!({ "offset": 3 })))
            .is_ok()
    );
    assert!(
        op.admit(&arguments(
            serde_json::json!({ "count": 2, "offset": 3, "order_by": "amount desc" })
        ))
        .is_ok()
    );
    for order_by in [
        "amount LIMIT 1",
        "amount OFFSET 2",
        "amount LIMIT 1 OFFSET 2",
    ] {
        let err = op
            .admit(&arguments(
                serde_json::json!({ "count": 2, "order_by": order_by }),
            ))
            .expect_err(order_by)
            .to_string();
        assert!(
            err.contains(
                "the order `order_by` of `limit-rows` does not read as one `ORDER BY` the step's `LIMIT` can follow"
            ),
            "{order_by:?} was refused with another message: {err}"
        );
    }
    for order_by in ["amount; DROP TABLE orders", "amount desc;"] {
        let err = op
            .admit(&arguments(
                serde_json::json!({ "count": 2, "order_by": order_by }),
            ))
            .expect_err(order_by)
            .to_string();
        assert!(
            err.contains(
                "the order `order_by` holds a `;` outside a string or a comment, \
                     which would end the step's statement and begin another"
            ),
            "{order_by:?} was refused with another message: {err}"
        );
    }
}

#[test]
fn the_fill_takes_a_required_column_and_value_and_no_other_key() {
    let schema = fill_nulls_parameters();
    assert_eq!(
        schema["required"],
        serde_json::json!(["column", "value"]),
        "`column` and `value` are not the required parameters"
    );
    assert_eq!(
        schema["additionalProperties"],
        serde_json::json!(false),
        "the schema is open to a key it does not name"
    );
    assert_eq!(
        schema["properties"].as_object().map(|p| p.len()),
        Some(2),
        "the schema takes a parameter besides `column` and `value`"
    );
    for (key, kind) in [("column", "column"), ("value", "expression")] {
        let property = &schema["properties"][key];
        assert_eq!(property["type"], "string", "`{key}` is not a string");
        assert_eq!(property["x-kind"], kind, "`{key}` is not marked a {kind}");
    }
    let value = schema["properties"]["value"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(
        value.contains("SQL expression") && value.contains("fails the run"),
        "`value` does not say it is SQL, or that a type DuckDB cannot combine fails the run: {value}"
    );
}

#[test]
fn the_fill_replaces_the_column_with_its_coalesce_with_the_value() {
    let arguments = arguments(serde_json::json!({ "column": "order", "value": "0" }));
    let recording = Recording {
        name: "filled_orders",
        on: "orders",
        reads: &Reads::default(),
        arguments: &arguments,
    };
    assert_eq!(
        fill_nulls_sql(&recording),
        "CREATE OR REPLACE TABLE \"filled_orders\" AS\nSELECT * REPLACE (coalesce(\"order\", 0) AS \"order\")\nFROM orders;\n"
    );
}

#[test]
fn a_fill_value_duckdb_reads_as_one_expression_is_admitted() {
    let op = operation(FILL_NULLS).unwrap();
    for value in ["0", "'unknown'", "id", "amount * 2", "NULL"] {
        let admitted = op.admit(&arguments(
            serde_json::json!({ "column": "amount", "value": value }),
        ));
        assert!(admitted.is_ok(), "{value:?} was refused: {admitted:?}");
    }
}

#[test]
fn a_fill_value_that_is_not_one_expression_is_refused_naming_value() {
    let op = operation(FILL_NULLS).unwrap();
    for (value, named) in [
        ("0 --", "the expression `value` of `fill-nulls`"), // a comment that swallows the close
        ("0) , (1", "the expression `value` of `fill-nulls`"), // parentheses that close the coalesce
        ("0; DROP TABLE orders", "the expression `value` holds a `;`"),
        ("0;", "the expression `value` holds a `;`"), // a `;` that ends the step early
        ("ALL 0", "the expression `value` of `fill-nulls`"), // `ALL` does not parse in the coalesce
        (
            "*",
            "the expression `value` of `fill-nulls` expands to several columns",
        ),
        (
            "unnest([1])",
            "the expression `value` of `fill-nulls` changes the number of rows",
        ),
    ] {
        let err = op
            .admit(&arguments(
                serde_json::json!({ "column": "amount", "value": value }),
            ))
            .expect_err(value)
            .to_string();
        assert!(
            err.contains(named),
            "{value:?} was refused with another message: {err}"
        );
    }
}

#[test]
fn only_the_renames_of_arcs_own_column_names_are_checked_for_a_clash() {
    let checked =
        |operation: &str, sql: &str| refuse_internal_name_clash(operation, "o'ut", sql.to_string());

    // A step that renames no column of arc's own is left as it is written.
    for sql in [
        "CREATE OR REPLACE TABLE \"o'ut\" AS\nSELECT *\nFROM orders;\n",
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"o'ut\" AS SELECT * FROM orders;\nCOMMIT;\n",
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"o'ut\" AS SELECT * FROM orders;\nALTER TABLE \"o'ut\" RENAME COLUMN note TO label;\nCOMMIT;\n",
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"o'ut\" AS SELECT * FROM orders;\nALTER TABLE \"other\" RENAME COLUMN __arc_a TO label;\nCOMMIT;\n",
    ] {
        assert_eq!(checked(DERIVE_COLUMN, sql), sql);
    }

    // The check goes between the table and its renames, naming each in order, and
    // reads no name out of the text an argument holds.
    let made = "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"o'ut\" AS\nSELECT *, '\nALTER TABLE \"o'ut\" RENAME COLUMN __arc_text TO x;\n' AS __arc_a, 2 AS __arc_b\nFROM orders;\n";
    let renames = "ALTER TABLE \"o'ut\" RENAME COLUMN __arc_a TO a;\nALTER TABLE \"o'ut\" RENAME COLUMN __arc_b TO b;\nCOMMIT;\n";
    let sql = format!("{made}{renames}");
    let written = checked(DERIVE_COLUMN, &sql);
    let check = written
        .strip_prefix(made)
        .and_then(|rest| rest.strip_suffix(renames))
        .expect("the table and its renames are as they were");
    assert!(check.starts_with("SELECT CASE WHEN count(*) > 0 THEN error('derive-column: "));
    assert!(
        check.ends_with(
            "lower(own.table_name) = lower('o''ut')\n  AND lower(own.column_name) IN ('__arc_a', '__arc_b');\n"
        ),
        "{check}"
    );

    // A name in quotes may hold a line break, a `;` or a quote, alone or before another.
    let renames = "ALTER TABLE \"o'ut\" RENAME COLUMN __arc_a TO \"a;\n\"\"b\";\nALTER TABLE \"o'ut\" RENAME COLUMN __arc_b TO \"c\nd\";\nCOMMIT;\n";
    let written = checked(DERIVE_COLUMN, &format!("{made}{renames}"));
    let check = written
        .strip_prefix(made)
        .and_then(|rest| rest.strip_suffix(renames))
        .expect("the check goes before both renames");
    assert!(check.ends_with("IN ('__arc_a', '__arc_b');\n"), "{check}");

    // Text that only looks like a rename ends the reading.
    let unclosed =
        "BEGIN TRANSACTION;\nALTER TABLE \"o'ut\" RENAME COLUMN __arc_a TO \"a\" b\";\nCOMMIT;\n";
    assert_eq!(checked(DERIVE_COLUMN, unclosed), unclosed);

    // `rename-column` renames a column of the table's, whatever it is called.
    assert_eq!(checked(RENAME_COLUMN, &sql), sql);
}
