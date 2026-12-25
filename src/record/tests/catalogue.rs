//! The operation catalogue: names, sentences and what each description holds.

use super::*;

#[test]
fn the_sentence_check_refuses_what_is_not_one_sentence() {
    assert!(is_one_sentence("The table whose rows are kept."));
    for not_one in [
        "",
        "the table.",
        "The table",
        "The table. The rows.",
        "The table\nwhose rows.",
        "Is it? Yes.",
    ] {
        assert!(
            !is_one_sentence(not_one),
            "{not_one:?} was read as one sentence"
        );
    }
}

#[test]
fn every_long_name_is_lower_case_hyphenated_and_appears_once() {
    let mut seen = std::collections::BTreeSet::new();
    for op in operations() {
        assert!(
            !op.long_name.is_empty()
                && op
                    .long_name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '-'),
            "`{}` is not a lower case, hyphenated long name",
            op.long_name
        );
        assert!(
            seen.insert(op.long_name),
            "`{}` is held twice, so a lookup could not tell them apart",
            op.long_name
        );
        assert!(
            is_one_sentence(op.summary),
            "`{}` has no one-sentence summary: {:?}",
            op.long_name,
            op.summary
        );
    }
}

/// The name of every operation and every operator this build describes.
fn described_names() -> Vec<&'static str> {
    operations()
        .iter()
        .map(|op| op.long_name)
        .chain(crate::operator::catalog_names())
        .collect()
}

/// The kinds a role may be of: the five kinds of asset arc records, a column,
/// and `any`, for a role whose kind each value decides.
const ROLE_KINDS: [&str; 7] = [
    "table",
    "file",
    "directory",
    "pattern",
    "remote",
    "column",
    "any",
];

// Every description, of an operation or of an operator, is read the same way
// by a caller: the same five keys (and an operation's `stage`, `title`,
// `sentence` and `aliases`, or an operator's `wraps` and `example`), and each role in `reads` and `writes` named
// once, of a kind arc knows, with a sentence to print, an `of` that points back
// at an earlier read that holds columns, and `min_items` on a list alone. An
// operation reads nothing, or reads first one required table called `table`,
// which `on` fills; an operator may read nothing.
#[test]
fn not_held_points_operator_names_at_operator_record() {
    let err = not_held("parquet_export");
    let msg = err.to_string();
    assert!(msg.contains("arc operator record"), "{msg}");
    assert!(msg.contains("operator_record"), "{msg}");

    let unknown = not_held("no-such-op").to_string();
    assert!(
        unknown.contains("no operation called `no-such-op`"),
        "{unknown}"
    );
    assert!(unknown.contains("filter-rows"), "{unknown}");
}

#[test]
fn every_description_names_each_role_once_in_the_one_shape() {
    for name in described_names() {
        let description =
            describe(name).unwrap_or_else(|| panic!("`{name}` is held but has no description"));
        let mut keys: Vec<&str> = description
            .as_object()
            .expect("a description is an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        // Every description carries `kind` and `stage`. An operation adds
        // the catalogue's words and `extensions` when it uses non-static
        // DuckDB extensions; an operator adds `version`, `with_schema`,
        // `wraps`, and `example`, plus the catalogue's words when
        // explorer-facing.
        let expected: &[&str] = match operation(name) {
            Some(op) if op.extension_hint_json().is_some() => &[
                "aliases",
                "extensions",
                "kind",
                "long_name",
                "parameters",
                "reads",
                "sentence",
                "stage",
                "summary",
                "title",
                "writes",
            ],
            Some(_) => &[
                "aliases",
                "kind",
                "long_name",
                "parameters",
                "reads",
                "sentence",
                "stage",
                "summary",
                "title",
                "writes",
            ],
            None if crate::operator::explorer_facing(name) => &[
                "aliases",
                "example",
                "kind",
                "long_name",
                "parameters",
                "reads",
                "sentence",
                "stage",
                "summary",
                "title",
                "version",
                "with_schema",
                "wraps",
                "writes",
            ],
            None => &[
                "example",
                "kind",
                "long_name",
                "parameters",
                "reads",
                "stage",
                "summary",
                "version",
                "with_schema",
                "wraps",
                "writes",
            ],
        };
        assert_eq!(
            keys, expected,
            "`{name}`: the description holds a key the shape does not name:\n{description}"
        );
        assert_eq!(description["long_name"], name, "`{name}`: {description}");
        assert!(
            description["summary"].as_str().is_some_and(is_one_sentence),
            "`{name}` has no one-sentence summary: {}",
            description["summary"]
        );
        assert_eq!(
            description["parameters"]["type"], "object",
            "`{name}`: `parameters` is not an object schema"
        );

        let reads = description["reads"].as_array().expect("`reads` is a list");
        let writes = description["writes"]
            .as_array()
            .expect("`writes` is a list");
        if operation(name).is_some()
            && let Some(first) = reads.first()
        {
            assert_eq!(
                (
                    &first["name"],
                    &first["kind"],
                    &first["list"],
                    &first["required"]
                ),
                (
                    &serde_json::json!("table"),
                    &serde_json::json!("table"),
                    &serde_json::json!(false),
                    &serde_json::json!(true),
                ),
                "`{name}` is an operation that reads, and its first role is not one \
                     required table called `table`: {first}"
            );
        }
        for (direction, roles) in [("reads", reads), ("writes", writes)] {
            let mut seen: Vec<&str> = Vec::new();
            for role in roles {
                let role_name = role["name"].as_str().expect("a role has a name");
                let kind = role["kind"].as_str().expect("a role has a kind");
                let list = role["list"].as_bool().expect("`list` is a boolean");
                assert!(
                    role["required"].is_boolean(),
                    "`{name}` {direction} `{role_name}`: `required` is not a boolean"
                );
                assert!(
                    ROLE_KINDS.contains(&kind),
                    "`{name}` {direction} `{role_name}` has kind `{kind}`, which arc does not know"
                );
                assert!(
                    !seen.contains(&role_name),
                    "`{name}` {direction} `{role_name}` twice"
                );
                assert!(
                    role["description"].as_str().is_some_and(is_one_sentence),
                    "`{name}` {direction} `{role_name}`, which has no one-sentence description: {}",
                    role["description"]
                );
                let mut expected = vec!["description", "kind", "list", "name", "required"];
                if kind == "column" {
                    expected.push("of");
                }
                if list {
                    expected.push("min_items");
                }
                expected.sort_unstable();
                let mut held: Vec<&str> = role
                    .as_object()
                    .expect("a role is an object")
                    .keys()
                    .map(String::as_str)
                    .collect();
                held.sort_unstable();
                assert_eq!(
                    held, expected,
                    "`{name}` {direction} `{role_name}`: `of` belongs on a column alone and \
                         `min_items` on a list alone:\n{role}"
                );
                if kind == "column" {
                    let of = role["of"].as_str().expect("`of` is a string");
                    assert!(
                        reads
                            .iter()
                            .take_while(|r| *r != role)
                            .any(|r| r["name"] == of
                                && ["table", "file"].contains(&r["kind"].as_str().unwrap_or(""))),
                        "`{name}` {direction} the column `{role_name}` `of` `{of}`, which is no \
                             earlier read of a table or a file"
                    );
                }
                seen.push(role_name);
            }
        }
    }
}

/// A step is recorded from its tables and arguments alone, so no caller has to
/// name the column it asked from.
#[test]
fn a_column_an_operation_is_asked_from_is_never_required() {
    let mut columns = 0;
    for op in operations() {
        for role in op.reads.iter().filter(|role| role.kind == "column") {
            columns += 1;
            assert!(
                !role.required,
                "`{}` requires its `{}` role",
                op.long_name, role.name
            );
        }
    }
    assert!(columns > 0, "no operation reads a column");
}

// One lookup answers for both catalogues, so a name held in both would be
// answered as the operation and the operator would never be described.
#[test]
fn no_operation_is_called_what_an_operator_is_called() {
    for op in operations() {
        assert!(
            !crate::operator::catalog_names().contains(&op.long_name)
                && crate::operator::with_schema(op.long_name).is_none(),
            "`{}` is the long name of an operation and the name of an operator, so \
                 describing it can answer for only one of them",
            op.long_name
        );
    }
}

#[test]
fn an_operation_is_found_by_its_exact_long_name_and_no_other_spelling() {
    assert_eq!(
        operation(FILTER_ROWS).map(|op| op.long_name),
        Some(FILTER_ROWS)
    );
    for near_miss in ["", "Filter-Rows", "filter", "filter-rows ", "filter_rows"] {
        assert!(
            operation(near_miss).is_none(),
            "`{near_miss}` was found as if it were `{FILTER_ROWS}`"
        );
    }
}

#[test]
fn a_description_extends_the_listing_with_what_it_reads_and_writes_and_its_schema() {
    let op = operation(FILTER_ROWS).expect("the filter is held");
    let listing = op.listing();
    let description = op.description();

    assert_eq!(listing["long_name"], FILTER_ROWS);
    assert_eq!(description["long_name"], listing["long_name"]);
    assert_eq!(description["summary"], listing["summary"]);
    assert_eq!(listing["summary"], op.summary);
    assert_eq!(
        description["reads"],
        serde_json::json!([
            {
                "name": "table",
                "kind": "table",
                "list": false,
                "required": true,
                "description": op.reads[0].description,
            },
            {
                "name": "column",
                "kind": "column",
                "list": false,
                "required": false,
                "of": "table",
                "description": op.reads[1].description,
            },
        ]),
        "the filter reads a table, then a column of that table"
    );
    assert_eq!(
        description["writes"],
        serde_json::json!([
            {
                "name": "out",
                "kind": "table",
                "list": false,
                "required": true,
                "description": STEP_TABLE.description,
            },
        ]),
        "the filter writes the one table its step makes"
    );
    assert_eq!(description["parameters"], filter_rows_parameters());
    assert_eq!(describe(FILTER_ROWS), Some(description));
}
