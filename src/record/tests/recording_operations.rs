//! Recording an operation: its reads, clauses, quoting and refusals.

use super::*;

#[test]
fn an_argument_given_without_one_it_depends_on_is_refused_naming_both() {
    let op = operation_taking(|| {
        serde_json::json!({
            "type": "object",
            "properties": { "from": { "type": "string" }, "to": { "type": "string" } },
            "dependentRequired": { "from": ["to"] },
        })
    });
    assert!(
        op.admit(&arguments(serde_json::json!({ "to": "b" })))
            .is_ok()
    );
    assert!(
        op.admit(&arguments(serde_json::json!({ "from": "a", "to": "b" })))
            .is_ok()
    );
    let err = op
        .admit(&arguments(serde_json::json!({ "from": "a" })))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("the argument `from` of `test-op` needs `to` as well"),
        "the refusal does not name both arguments: {err}"
    );
}

/// The [`operation_taking`] test operation reading a table, then another
/// table, then a list of at least one table, then a column of the first: a
/// role of each shape [`Operation::admit_reads`] admits and refuses. Neither
/// table after the first is required, so a request may name either alone.
fn operation_reading() -> Operation {
    Operation {
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table first read.",
            },
            Role {
                name: "other",
                kind: "table",
                list: false,
                required: false,
                of: None,
                min_items: None,
                description: "One more table.",
            },
            Role {
                name: "others",
                kind: "table",
                list: true,
                required: false,
                of: None,
                min_items: Some(1),
                description: "A list of tables.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column of the first table.",
            },
        ],
        notes: Some(|_| vec!["The test operation read its tables.".to_string()]),
        ..operation_taking(|| serde_json::json!({ "type": "object" }))
    }
}

#[test]
fn on_alone_or_reads_table_alone_fills_the_table_role() {
    let op = operation_reading();
    for (on, given) in [
        (Some("orders"), serde_json::json!({})),
        (None, serde_json::json!({ "table": "orders" })),
    ] {
        let reads = op
            .admit_reads(on, &arguments(given.clone()))
            .unwrap_or_else(|e| panic!("on {on:?} with {given} is refused: {e}"));
        assert_eq!(reads.one("table"), "orders");
        assert_eq!(reads.tables().collect::<Vec<_>>(), ["orders"]);
    }
}

#[test]
fn on_beside_reads_table_is_refused_naming_both() {
    let err = operation_reading()
        .admit_reads(
            Some("orders"),
            &arguments(serde_json::json!({ "table": "orders" })),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("`on`") && err.contains("`table`"),
        "the refusal does not name `on` and `table`: {err}"
    );
}

#[test]
fn on_beside_another_role_is_admitted_and_every_table_is_read_in_role_order() {
    let reads = operation_reading()
        .admit_reads(
            Some("orders"),
            &arguments(serde_json::json!({ "others": ["a", "b"], "other": "customers" })),
        )
        .unwrap();
    assert_eq!(reads.one("table"), "orders");
    assert_eq!(reads.one("other"), "customers");
    assert_eq!(reads.list("others"), ["a", "b"]);
    assert_eq!(
        reads.tables().collect::<Vec<_>>(),
        ["orders", "customers", "a", "b"]
    );
    assert_eq!(reads.one("nope"), "", "a role not read gives no table");
    assert!(
        reads.list("nope").is_empty(),
        "a role not read gives no list"
    );
}

#[test]
fn each_read_the_operation_does_not_admit_is_refused_naming_its_role() {
    let op = operation_reading();
    for (on, given, named) in [
        (None, serde_json::json!({}), ["`table`", "none was given"]),
        (
            Some("orders"),
            serde_json::json!({ "nope": "x" }),
            ["`nope`", "reads no role"],
        ),
        (
            Some("orders"),
            serde_json::json!({ "other": ["a", "b"] }),
            ["`other`", "not a list"],
        ),
        (
            Some("orders"),
            serde_json::json!({ "others": "a" }),
            ["`others`", "a list"],
        ),
        (
            Some("orders"),
            serde_json::json!({ "others": [] }),
            ["`others`", "at least 1"],
        ),
        (
            Some("orders"),
            serde_json::json!({ "column": "x" }),
            ["`column`", "a request does not fill"],
        ),
        (
            Some("orders"),
            serde_json::json!({ "other": 7 }),
            ["`other`", "not 7"],
        ),
        (
            Some("orders"),
            serde_json::json!({ "others": ["a", 7] }),
            ["`others`", "not [\"a\",7]"],
        ),
    ] {
        let err = op
            .admit_reads(on, &arguments(given.clone()))
            .err()
            .unwrap_or_else(|| panic!("on {on:?} with {given} was admitted"))
            .to_string();
        for name in named {
            assert!(
                err.contains(name),
                "the refusal of {given} does not say {name}: {err}"
            );
        }
    }
}

#[test]
fn an_operation_that_reads_no_table_refuses_on_and_every_role() {
    let op = operation_taking(|| serde_json::json!({ "type": "object" }));
    let reads = op.admit_reads(None, &serde_json::Map::new()).unwrap();
    assert_eq!(reads.tables().count(), 0);
    for (on, given) in [
        (Some("orders"), serde_json::json!({})),
        (None, serde_json::json!({ "table": "orders" })),
    ] {
        let err = op
            .admit_reads(on, &arguments(given.clone()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`test-op` reads no table"),
            "on {on:?} with {given}: {err}"
        );
    }
}

#[test]
fn the_command_line_gives_a_list_role_a_list_and_a_single_role_given_twice_a_list_to_refuse() {
    let op = operation_reading();
    let pairs = |given: &[(&str, &str)]| -> Vec<(String, String)> {
        given
            .iter()
            .map(|(role, table)| (role.to_string(), table.to_string()))
            .collect()
    };
    assert_eq!(
        serde_json::Value::Object(op.typed_reads(&pairs(&[
            ("table", "orders"),
            ("others", "a"),
            ("other", "customers"),
            ("others", "b"),
        ]))),
        serde_json::json!({ "table": "orders", "others": ["a", "b"], "other": "customers" })
    );
    assert_eq!(
        serde_json::Value::Object(op.typed_reads(&pairs(&[("others", "a")]))),
        serde_json::json!({ "others": ["a"] }),
        "one value of a list role is a list of one"
    );
    let twice = op.typed_reads(&pairs(&[("other", "a"), ("other", "b")]));
    assert_eq!(
        serde_json::Value::Object(twice.clone()),
        serde_json::json!({ "other": ["a", "b"] })
    );
    let err = op
        .admit_reads(Some("orders"), &twice)
        .unwrap_err()
        .to_string();
    assert!(err.contains("`other`"), "{err}");
    assert_eq!(
        serde_json::Value::Object(typed_reads("filter-rows", &pairs(&[("table", "orders")]))),
        serde_json::json!({ "table": "orders" })
    );
}

#[test]
fn the_header_names_every_table_read_in_role_order_and_none_when_none_is_read() {
    let reads = operation_reading()
        .admit_reads(
            Some("orders"),
            &arguments(serde_json::json!({ "other": "customers" })),
        )
        .unwrap();
    assert_eq!(
        provenance("test-op", &reads),
        "test-op on orders, customers"
    );
    assert_eq!(provenance("test-op", &Reads::default()), "test-op");
}

#[test]
fn a_recording_checks_each_table_it_reads_names_them_all_and_carries_its_notes() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    shop_of_two_tables(&dir);
    let history = crate::history::LocalHistory::at_root(root.path().join("history"));
    let arguments = arguments(serde_json::json!({
        "where": "CREATE OR REPLACE TABLE \"both\" AS SELECT 1 AS id;",
    }));
    let request = |reads| OperationRequest {
        long_name: "test-op",
        on: Some("orders"),
        reads,
        name: "both",
        arguments: &arguments,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    };
    let op = operation_reading();

    let missing = serde_json::json!({ "others": ["customers", "missing"] });
    let before = std::fs::read(dir.join("arcform.yaml")).unwrap();
    let err = op
        .record(&dir, &request(missing.as_object().unwrap()), &history)
        .unwrap_err()
        .to_string();
    assert!(err.contains("`missing`"), "{err}");
    assert_eq!(std::fs::read(dir.join("arcform.yaml")).unwrap(), before);
    assert!(!dir.join("models/03_both.sql").exists());

    let given = serde_json::json!({ "other": "customers" });
    let recorded = op
        .record(&dir, &request(given.as_object().unwrap()), &history)
        .unwrap();
    assert_eq!(recorded.model, Path::new("models/03_both.sql"));
    assert_eq!(recorded.notes, ["The test operation read its tables."]);
    let model = std::fs::read_to_string(dir.join(&recorded.model)).unwrap();
    assert_eq!(
        model.lines().next(),
        Some("-- generated: test-op on orders, customers")
    );
}

const ORDER_BY: Clause = Clause {
    keyword: "ORDER BY",
    noun: "order",
};

#[test]
fn a_clause_is_chosen_by_x_kind_and_only_for_the_two_arc_checks() {
    let condition = Clause::of(&serde_json::json!("condition")).expect("condition is a clause");
    assert_eq!((condition.keyword, condition.noun), ("WHERE", "condition"));
    let order = Clause::of(&serde_json::json!("order")).expect("order is a clause");
    assert_eq!((order.keyword, order.noun), ("ORDER BY", "order"));
    // Any other annotation names no clause, so its value is not parse-checked;
    // this is also what pins the two arms above from being widened to a `_`
    // that would answer every x-kind.
    for other in [
        serde_json::json!("sort"),
        serde_json::json!(""),
        serde_json::json!(null),
        serde_json::json!(1),
    ] {
        assert!(Clause::of(&other).is_none(), "{other} was read as a clause");
    }
}

#[test]
fn an_open_schema_admits_an_argument_it_does_not_name() {
    let op = operation_taking(
        || serde_json::json!({ "type": "object", "properties": { "a": { "type": "string" } } }),
    );
    assert!(op.admit(&arguments(serde_json::json!({ "b": 1 }))).is_ok());
}

#[test]
fn a_value_of_the_wrong_type_is_refused_naming_the_argument_and_its_type() {
    let op = operation(FILTER_ROWS).unwrap();
    let err = op
        .admit(&arguments(serde_json::json!({ "where": 100 })))
        .unwrap_err()
        .to_string();
    assert!(err.contains("`where`") && err.contains("string"), "{err}");
}

#[test]
fn only_a_value_annotated_as_a_condition_is_held_to_one_statement() {
    let op = operation_taking(|| {
        serde_json::json!({
            "type": "object",
            "properties": {
                "label": { "type": "string" },
                "where": { "type": "string", "x-kind": "condition" },
            },
        })
    });
    // The same text — a `;` before a second, parseable statement — passes as
    // a plain `label` and is refused as a `where`, because only the value
    // annotated `x-kind: condition` is held to one statement.
    assert!(
        op.admit(&arguments(
            serde_json::json!({ "label": "a > 1; DROP TABLE t" })
        ))
        .is_ok()
    );
    assert!(
        op.admit(&arguments(
            serde_json::json!({ "where": "a > 1; DROP TABLE t" })
        ))
        .is_err()
    );
}

#[test]
fn a_terminator_is_found_where_duckdb_ends_a_statement() {
    // Refused: DuckDB parses a second statement, so the `;` is a real
    // terminator — a `;` outside every string and comment with more SQL
    // after it. This is what would make the recorded step more than the
    // operation.
    for condition in [
        "a > 1; DROP TABLE orders",
        "a > 1;\nDROP TABLE orders", // a newline does not hide the terminator
        "1 = 1; SELECT 42",
    ] {
        assert!(
            one_statement("where", WHERE, condition).is_err(),
            "{condition:?} was admitted"
        );
    }
    // Recorded: DuckDB parses exactly one statement. A `;` inside a string
    // or a comment stays there, whatever DuckDB's own rule for where that
    // string or comment ends; a bare trailing `;`, and an empty statement
    // after it, add no second statement. Whether such a condition binds is a
    // later parse's to judge.
    for condition in [
        "a = ';'",
        "a > 1 -- ;",
        "a > 1 /* ; */",
        "\"a;b\" > 1",
        "$$;$$ = a",
        "a > 1;",  // bare trailing terminator: one statement, nothing after
        "a > 1;;", // ... and an empty statement after it is still nothing
        "amount > 100 UNION ALL SELECT * FROM orders", // one statement; a bind is a later parse's
    ] {
        assert!(
            one_statement("where", WHERE, condition).is_ok(),
            "{condition:?} was refused"
        );
    }
}

/// A probe DuckDB cannot parse at all counts `0`, and is refused, not
/// recorded. `arc run` runs the statements the `duckdb` CLI can read in a
/// step's file before it reaches the one it cannot, so a runnable
/// `;`-terminated prefix with an unparseable tail — a bare word, or a `.`
/// dot-command — would drop a table on a run though the probe as a whole
/// does not parse. Round two read a `0` as one statement's worth of text and
/// admitted these; round three refuses them, since arc cannot confirm they
/// are one statement.
#[test]
fn a_probe_duckdb_cannot_parse_at_all_is_refused() {
    for condition in [
        "amount > 100; DROP TABLE orders; zzz", // runnable DROP, unparseable word after
        "amount > 100; DROP TABLE orders;\n.print done", // ... a `.` dot-command after
        "a = 'b;",                              // an unterminated string
        "a > 1; /*", // a runnable prefix, then an unterminated block comment
    ] {
        let refusal = one_statement("where", WHERE, condition);
        assert!(refusal.is_err(), "{condition:?} was admitted");
        let message = refusal.unwrap_err().to_string();
        assert!(
            message.contains("`where`"),
            "{condition:?}: the refusal does not name the argument"
        );
        // The count-0 message, distinct from the more-than-one-statement one:
        // deleting the `0` arm would route these through the `;` message and
        // redden here, not just leave them refused.
        assert!(
            message.contains("is not one SQL statement DuckDB can parse"),
            "{condition:?}: the refusal is not the cannot-parse one: {message}"
        );
    }
}

#[test]
fn quote_ident_doubles_an_embedded_quote() {
    // The step's name is always quoted, even a plain one, so the model's
    // CREATE line reads `CREATE OR REPLACE TABLE "big_orders" AS`.
    assert_eq!(quote_ident("big_orders"), "\"big_orders\"");
    // A `"` in the name — `valid_step_name` admits one — is doubled, so the
    // CREATE parses. Removing the doubling reddens this (the mutation that
    // survived round one); a bare `"a"b"` would not parse as one identifier.
    assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
}

#[test]
fn the_from_table_is_quoted_only_when_a_bare_name_would_not_carry_it() {
    // A plain identifier is written bare, so the model's line reads
    // `FROM orders` and DuckDB folds the reference as it did before.
    assert_eq!(from_ident("orders"), "orders");
    assert_eq!(from_ident("big_orders"), "big_orders");
    // A name a step could only have made quoted is quoted here, each `"`
    // doubled, so it cannot break out of the `FROM`. Writing it bare — the
    // round-one behaviour — reddens each of these.
    assert_eq!(from_ident("weird; drop"), "\"weird; drop\"");
    assert_eq!(from_ident("a\"b"), "\"a\"\"b\"");
    assert_eq!(from_ident("has space"), "\"has space\"");
    assert_eq!(from_ident("1st"), "\"1st\"");
    // A reserved word is a name of only plain characters that DuckDB does not
    // read bare as a table, so it is quoted, in either case. Writing it bare
    // reddens each of these.
    assert_eq!(from_ident("order"), "\"order\"");
    assert_eq!(from_ident("ORDER"), "\"ORDER\"");
    // A word DuckDB lists as a keyword and reads bare as a table is written
    // as an ordinary name is. Quoting each keyword reddens each of these.
    assert_eq!(from_ident("data"), "data");
    assert_eq!(from_ident("Data"), "Data");
}

/// Each word `duckdb_keywords()` lists, as listed and in upper case, names a
/// column, and a hide of it is a step DuckDB runs that leaves out that column
/// and no other. A column written bare where DuckDB does not read it bare as
/// that column reddens this, with the word and the step it wrote.
#[test]
fn a_hide_of_a_column_named_with_each_keyword_duckdb_lists_leaves_out_that_column() {
    let con = crate::scratch_duckdb::open_in_memory().unwrap();
    let listed: Vec<String> = con
        .prepare("SELECT keyword_name FROM duckdb_keywords()")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|word| word.unwrap())
        .collect();
    for word in listed
        .iter()
        .flat_map(|word| [word.clone(), word.to_uppercase()])
    {
        let named = if word.eq_ignore_ascii_case("kept") {
            "other"
        } else {
            "kept"
        };
        con.execute_batch(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT 7 AS \"{named}\", 8 AS \"{word}\""
        ))
        .unwrap_or_else(|e| panic!("DuckDB makes no column called {word:?}: {e}"));
        let arguments = serde_json::json!({ "column": word })
            .as_object()
            .unwrap()
            .clone();
        let step = hide_column_sql(&Recording {
            name: "hidden",
            on: "t",
            reads: &Reads::default(),
            arguments: &arguments,
        });
        con.execute_batch(&step).unwrap_or_else(|e| {
            panic!("hide-column of a column named {word:?} does not run:\n{step}\n{e}")
        });
        let columns: Vec<String> = con
            .prepare("SELECT name FROM pragma_table_info('hidden')")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|name| name.unwrap())
            .collect();
        assert_eq!(
            columns,
            [named],
            "hide-column of a column named {word:?} left the wrong columns:\n{step}"
        );
    }
}

/// Each word `duckdb_keywords()` lists, as listed and in upper case, names a
/// column, and a rename of it is a step DuckDB runs: with the word as the old
/// name, from a table made with it, and as the new name, for a column called
/// something else. Either way the columns that result are the two, the renamed
/// one in its place. A name written bare where DuckDB does not read it bare as
/// that column reddens this, with the word and the step it wrote.
#[test]
fn a_rename_of_a_column_named_with_each_keyword_duckdb_lists_renames_that_column() {
    let con = crate::scratch_duckdb::open_in_memory().unwrap();
    let listed: Vec<String> = con
        .prepare("SELECT keyword_name FROM duckdb_keywords()")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|word| word.unwrap())
        .collect();
    for word in listed
        .iter()
        .flat_map(|word| [word.clone(), word.to_uppercase()])
    {
        let other = if word.eq_ignore_ascii_case("kept") {
            "other"
        } else {
            "kept"
        };
        // (the table's columns, the column renamed, its new name, the result)
        let cases = [
            (
                [word.as_str(), other],
                word.as_str(),
                "fresh",
                ["fresh", other],
            ),
            ([other, "old"], "old", word.as_str(), [other, word.as_str()]),
        ];
        for (made, column, to, expected) in cases {
            con.execute_batch(&format!(
                "CREATE OR REPLACE TABLE t AS SELECT 7 AS \"{}\", 8 AS \"{}\"",
                made[0], made[1]
            ))
            .unwrap_or_else(|e| panic!("DuckDB makes no column called {word:?}: {e}"));
            let arguments = serde_json::json!({ "column": column, "to": to })
                .as_object()
                .unwrap()
                .clone();
            let step = rename_column_sql(&Recording {
                name: "renamed",
                on: "t",
                reads: &Reads::default(),
                arguments: &arguments,
            });
            con.execute_batch(&step).unwrap_or_else(|e| {
                panic!("rename-column of {column:?} to {to:?} does not run:\n{step}\n{e}")
            });
            let columns: Vec<String> = con
                .prepare("SELECT name FROM pragma_table_info('renamed')")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|name| name.unwrap())
                .collect();
            assert_eq!(
                columns, expected,
                "rename-column of {column:?} to {to:?} left the wrong columns:\n{step}"
            );
        }
    }
}

/// Each word `duckdb_keywords()` lists, as listed and in upper case, names a
/// table, and a filter and a sort recorded on it are steps DuckDB runs and
/// that read that table. The list is asked of the DuckDB arc is linked with,
/// so a word DuckDB adds is in it. A name written bare where DuckDB does not
/// read it bare reddens this, with the word and the step it wrote.
#[test]
fn a_filter_and_a_sort_on_a_table_named_with_each_keyword_duckdb_lists_read_that_table() {
    let con = crate::scratch_duckdb::open_in_memory().unwrap();
    let listed: Vec<String> = con
        .prepare("SELECT keyword_name FROM duckdb_keywords()")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|word| word.unwrap())
        .collect();
    for named in ["order", "data"] {
        assert!(
            listed.iter().any(|word| word == named),
            "duckdb_keywords() lists no `{named}`, so this test reads no reserved word and no \
                 word DuckDB reads bare"
        );
    }
    let arguments = serde_json::json!({ "where": "amount > 1", "order_by": "amount" })
        .as_object()
        .unwrap()
        .clone();
    type Writes = fn(&Recording) -> String;
    let operations: [(&str, Writes); 2] = [
        ("filter-rows", filter_rows_sql),
        ("sort-rows", sort_rows_sql),
    ];
    for word in listed
        .iter()
        .flat_map(|word| [word.clone(), word.to_uppercase()])
    {
        con.execute_batch(&format!(
            "CREATE OR REPLACE TABLE \"{word}\" AS SELECT 7 AS amount, '{word}' AS marker"
        ))
        .unwrap_or_else(|e| panic!("DuckDB makes no table called {word:?}: {e}"));
        for (operation, sql) in operations {
            let step = sql(&Recording {
                name: "kept",
                on: &word,
                reads: &Reads::default(),
                arguments: &arguments,
            });
            con.execute_batch(&step).unwrap_or_else(|e| {
                panic!("{operation} on a table named {word:?} does not run:\n{step}\n{e}")
            });
            let marker: String = con
                .query_row("SELECT marker FROM kept", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                marker, word,
                "{operation} on a table named {word:?} read another table:\n{step}"
            );
            con.execute_batch("DROP TABLE kept").unwrap();
        }
    }
}

/// The two inputs round one admitted, because its `statement_byte_ranges`
/// splitter read a string escape and a comment end differently from DuckDB.
/// DuckDB's own parser ends the `E'\''` string at the escaped-then-closed
/// quote and the `--` comment at the carriage return, so each carries a
/// top-level `;` and a second statement, and each is refused. The lower-case
/// `e'...'` is the same string literal.
#[test]
fn the_forms_a_hand_written_splitter_missed_are_refused() {
    for condition in [
        r"note = E'\'' ; DROP TABLE orders ; --'",
        r"note = e'\'' ; DROP TABLE orders ; --'",
        "amount > 100 --\r; DROP TABLE orders",
    ] {
        assert!(
            one_statement("where", WHERE, condition).is_err(),
            "{condition:?} was admitted"
        );
    }
}

/// An order is held to one statement by the `ORDER BY` probe, not the `WHERE`
/// one: `amount desc` parses after `ORDER BY` and would not after `WHERE`, so
/// the clause is what admits it. A refusal calls it an order and names its
/// argument, and the two refusals are told apart by their wording.
#[test]
fn an_order_is_held_to_one_statement_by_its_own_probe_and_named_an_order() {
    // Recorded: DuckDB parses `SELECT 1 ORDER BY <order>` as one statement,
    // including a multi-column order and one carrying a `;` inside a comment
    // or a trailing `LIMIT` a later parse would judge.
    for order in [
        "amount desc",
        "region, amount desc",
        "amount desc LIMIT 1",
        "amount desc /* ; */",
        "note = 'a;b', amount desc",
    ] {
        assert!(
            one_statement("order_by", ORDER_BY, order).is_ok(),
            "{order:?} was refused"
        );
    }

    // Refused as more than one statement — a real terminator.
    let two = one_statement("order_by", ORDER_BY, "amount desc; DROP TABLE orders")
        .unwrap_err()
        .to_string();
    assert!(
        two.contains("the order `order_by`") && two.contains("`;`"),
        "a terminator refusal names the order and the `;`: {two}"
    );

    // Refused as a probe DuckDB cannot parse whole (count 0), with the message
    // distinct from the terminator one so its arm is pinned.
    let zero = one_statement("order_by", ORDER_BY, "amount desc; DROP TABLE orders; zzz")
        .unwrap_err()
        .to_string();
    assert!(
        zero.contains("the order `order_by`")
            && zero.contains("is not one SQL statement DuckDB can parse"),
        "a cannot-parse refusal names the order and says it cannot parse: {zero}"
    );
}

#[test]
fn each_json_schema_type_admits_its_own_values_only() {
    let values = [
        ("string", serde_json::json!("a")),
        ("boolean", serde_json::json!(true)),
        ("integer", serde_json::json!(3)),
        ("number", serde_json::json!(2.5)),
        ("array", serde_json::json!([])),
        ("object", serde_json::json!({})),
        ("null", serde_json::Value::Null),
    ];
    for (ty, _) in &values {
        for (other, value) in &values {
            let admitted = is_of_type(value, ty);
            let expected = ty == other || (*ty == "number" && *other == "integer");
            assert_eq!(admitted, expected, "{value} as a {ty}");
        }
    }
    assert!(is_of_type(&serde_json::json!(u64::MAX), "integer"));
    assert!(is_of_type(&serde_json::json!("a"), "no-such-type"));
}

#[test]
fn the_table_is_one_a_step_makes_in_any_case_and_not_a_file_it_writes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    std::fs::write(
        dir.path().join(MANIFEST_FILENAME),
        "name: shop\nsteps:\n  - name: orders\n    sql: models/orders.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("models/orders.sql"),
        "CREATE TABLE orders AS SELECT 1 AS id;\nCOPY orders TO 'build/orders.csv';\n",
    )
    .unwrap();
    assert!(made_by_a_step(dir.path(), "orders").is_ok());
    assert!(made_by_a_step(dir.path(), "ORDERS").is_ok());
    let err = made_by_a_step(dir.path(), "build/orders.csv").unwrap_err();
    assert!(err.to_string().contains("`build/orders.csv`"), "{err}");
}

#[test]
fn explicit_request_connection_must_be_declared_in_manifest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(MANIFEST_FILENAME),
        "name: shop\nconnections:\n  shop_db:\n    type: sqlite\n    path: data/shop.sqlite\nsteps: []\n",
    )
    .unwrap();
    let history = crate::history::LocalHistory::at_root(dir.path().join("history"));
    let mut args = serde_json::Map::new();
    args.insert("path".to_string(), serde_json::json!("data/orders.csv"));
    let empty_reads = serde_json::Map::new();
    let err = record_operation(
        dir.path(),
        &OperationRequest {
            long_name: "read-file",
            on: None,
            reads: &empty_reads,
            name: "step_one",
            arguments: &args,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: Some("missing_db"),
        },
        &history,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("missing_db"), "{err}");
    assert!(err.contains("shop_db"), "{err}");
}
