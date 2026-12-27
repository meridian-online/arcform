//! Catalogue operations that join, compare or combine tables: `join-tables`,
//! `append-rows`, `join-positional`, `set-operation`, `compare-tables`,
//! `join-range`, `join-fuzzy`, `group-matches`, `merge-tables` and
//! `pick-survivor`.

use super::*;

/// The long name of the operation that joins a table to another, written once
/// as `FILTER_ROWS` is.
pub(super) const JOIN_TABLES: &str = "join-tables";

/// The long name of the operation that stacks other tables' rows under a
/// table's, written once as `FILTER_ROWS` is.
pub(super) const APPEND_ROWS: &str = "append-rows";

/// The long name of the operation that puts two tables side by side row by row,
/// written once as `FILTER_ROWS` is.
pub(super) const JOIN_POSITIONAL: &str = "join-positional";

/// The long name of the operation that intersects or subtracts two tables,
/// written once as `FILTER_ROWS` is.
pub(super) const SET_OPERATION: &str = "set-operation";

/// The long name of the operation that compares two tables for differences,
/// written once as `FILTER_ROWS` is.
pub(super) const COMPARE_TABLES: &str = "compare-tables";

/// The long name of the operation that joins two tables by as-of, range or
/// overlapping intervals, written once as `FILTER_ROWS` is.
pub(super) const JOIN_RANGE: &str = "join-range";

/// The long name of the operation that joins two tables on approximate string
/// similarity, written once as `FILTER_ROWS` is.
pub(super) const JOIN_FUZZY: &str = "join-fuzzy";

/// The long name of the operation that groups matched pairs into cluster ids,
/// written once as `FILTER_ROWS` is.
pub(super) const GROUP_MATCHES: &str = "group-matches";

/// The long name of the operation that merges an incoming table into a target
/// table, written once as `FILTER_ROWS` is.
pub(super) const MERGE_TABLES: &str = "merge-tables";

/// The long name of the operation that collapses each group of matched records
/// into one surviving record, written once as `FILTER_ROWS` is.
pub(super) const PICK_SURVIVOR: &str = "pick-survivor";

pub(super) const JOIN_TABLES_OP: Operation = Operation {
    long_name: JOIN_TABLES,
    stage: Stage::Model,
    summary: "Joins a table to another on a key, keeping the rows the join's kind keeps.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table joined to `other`, whose columns keep their names.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column the join may be on, which `using` or `condition` may name with others.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table joined to `table`, whose columns come through under `prefix`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: join_tables_parameters,
    sql: join_tables_sql,
    recognised: None,
    checks: Some(join_tables_checks),
    reads_checks: Some(join_tables_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const APPEND_ROWS_OP: Operation = Operation {
    long_name: APPEND_ROWS,
    stage: Stage::Model,
    summary: "Appends the rows of one or more tables to a table's, matching columns by name and keeping every row, duplicates included.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows come first, and whose columns the result starts with.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, for a caller that names one.",
        },
        Role {
            name: "other",
            kind: "table",
            list: true,
            required: true,
            of: None,
            min_items: Some(1),
            description: "The tables whose rows follow `table`'s, in the order given; a column one lacks is null in its rows.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: append_rows_parameters,
    sql: append_rows_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const JOIN_POSITIONAL_OP: Operation = Operation {
    long_name: JOIN_POSITIONAL,
    stage: Stage::Model,
    summary: "Combines two tables side by side, row by row, by their row positions.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose columns come first and keep their names.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `order_by` may name with others.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table aligned beside `table` row by row, whose columns come through under `prefix`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: join_positional_parameters,
    sql: join_positional_sql,
    recognised: None,
    checks: Some(join_positional_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SET_OPERATION_OP: Operation = Operation {
    long_name: SET_OPERATION,
    stage: Stage::Model,
    summary: "Keeps rows found in both tables (`intersect`) or rows in the first table absent from the second (`except`).",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The first table in the set operation, whose column names and types the result takes.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `columns` may name with others.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The second table intersected with or subtracted from `table`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: set_operation_parameters,
    sql: set_operation_sql,
    recognised: None,
    checks: Some(set_operation_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const COMPARE_TABLES_OP: Operation = Operation {
    long_name: COMPARE_TABLES,
    stage: Stage::Model,
    summary: "Compares two tables to flag added, removed and changed rows, list differing cells, or summarise differences.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The baseline table compared against `other`.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which `keys` or `columns` may name with others.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The second table compared against `table` to find additions, removals and changes.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: compare_tables_parameters,
    sql: compare_tables_sql,
    recognised: None,
    checks: Some(compare_tables_checks),
    reads_checks: Some(compare_tables_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const JOIN_RANGE_OP: Operation = Operation {
    long_name: JOIN_RANGE,
    stage: Stage::Model,
    summary: "Joins two tables by nearest ordered key (`asof`), value in range (`between`), or overlapping intervals (`overlap`).",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table joined to `other`, whose columns keep their names.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "An ordered key or interval-start column of `table`, which `on` names.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table joined to `table` on an as-of or range condition, whose columns come through under `prefix`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: join_range_parameters,
    sql: join_range_sql,
    recognised: None,
    checks: Some(join_range_checks),
    reads_checks: Some(join_range_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const JOIN_FUZZY_OP: Operation = Operation {
    long_name: JOIN_FUZZY,
    stage: Stage::Model,
    summary: "Joins two tables on approximate string similarity or edit distance, with optional normalisation, blocking keys and top-match selection.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table joined to `other`, whose columns keep their names.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The text column of `table` matched against `other`, which `left_column` names.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table joined to `table` on approximate text similarity, whose columns come through under `prefix`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: join_fuzzy_parameters,
    sql: join_fuzzy_sql,
    recognised: None,
    checks: Some(join_fuzzy_checks),
    reads_checks: Some(join_fuzzy_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const GROUP_MATCHES_OP: Operation = Operation {
    long_name: GROUP_MATCHES,
    stage: Stage::Model,
    summary: "Assigns one cluster id to each transitively connected group of matched record ids.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table of matched record pairs, each row linking two record ids.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A record id column in `table`, which `left_column` or `right_column` names.",
        },
        Role {
            name: "nodes",
            kind: "table",
            list: false,
            required: false,
            of: None,
            min_items: None,
            description: "An optional table of all record ids so unmatched records also receive a singleton group id.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: group_matches_parameters,
    sql: group_matches_sql,
    recognised: None,
    checks: Some(group_matches_checks),
    reads_checks: Some(group_matches_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const MERGE_TABLES_OP: Operation = Operation {
    long_name: MERGE_TABLES,
    stage: Stage::Model,
    summary: "Creates a merged table from a target and an incoming source by upsert, update, insert, sync flag, slice replacement or history tracking.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The baseline target table copied and merged into the step's output table.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of `table`, which `keys` or `columns` may name with others.",
        },
        Role {
            name: "other",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The incoming source table merged into `table`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: merge_tables_parameters,
    sql: merge_tables_sql,
    recognised: None,
    checks: Some(merge_tables_checks),
    reads_checks: Some(merge_tables_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const PICK_SURVIVOR_OP: Operation = Operation {
    long_name: PICK_SURVIVOR,
    stage: Stage::Model,
    summary: "Collapses each group of matched records into one surviving record using per-field survivorship rules.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table of grouped records collapsed into one surviving row per group.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A group key or field column of `table`, which `group_by` or `rules` names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: pick_survivor_parameters,
    sql: pick_survivor_sql,
    recognised: None,
    checks: Some(pick_survivor_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

/// The kinds of join [`JOIN_TABLES`] writes, in the order its `kind` lists
/// them, each as its own SQL keyword in upper case. The first is the default.
const JOIN_KINDS: [&str; 7] = ["left", "inner", "right", "full", "semi", "anti", "cross"];

/// The `parameters` schema of [`JOIN_TABLES`]: `kind`, one of [`JOIN_KINDS`],
/// `left` by default; `using`, a list of at least one column name; `condition`,
/// a SQL condition; and `prefix`. None is required, and which of `using` and
/// `condition` a join takes is [`join_tables_checks`]' to hold. Closed to any
/// other key, as [`hide_column_parameters`](super::column_ops::hide_column_parameters) is.
///
/// Each item of `using` is a name, not SQL, written through [`column_ident`],
/// and [`Operation::admit`] checks it as it checks a `column`. `condition` is
/// annotated as a `condition`, so admit holds it to one statement as it holds
/// `filter-rows`' `where`. `prefix` is written into a DuckDB rename pattern,
/// `AS '<prefix>\0'`, so [`join_tables_checks`] refuses what the pattern cannot
/// carry.
pub(super) fn join_tables_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "kind": {
                "type": "string",
                "enum": JOIN_KINDS,
                "default": JOIN_KINDS[0],
                "description": "Which rows the join keeps: `left` every row of `table`, `inner` the rows that match, \
                    `right` every row of `other`, `full` every row of both, `semi` the rows of `table` that match \
                    and `anti` those that do not, each with `table`'s columns alone, and `cross` every row of \
                    `table` with every row of `other`, on no key.",
            },
            "using": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "The columns the join is on, which both tables hold under the same name: \
                    names, not SQL, so a name that needs quotes is given without them. \
                    On the command line a comma separates them (`using=a,b`); a name holding a comma, or one \
                    opening with `[`, is given in a JSON list (`using=[\"north, south\",\"region\"]`). \
                    Every kind but `cross` takes this or `condition`.",
            },
            "condition": {
                "type": "string",
                "description": "When a row of `table` matches a row of `other`: any SQL condition naming both \
                    tables by their names (`orders.customer_id = customers.id`), recorded as written. \
                    Every kind but `cross` takes this or `using`.",
                "x-kind": "condition",
            },
            "prefix": {
                "type": "string",
                "description": "What each column of `other` is renamed with, put before its name; `<other>_` by default. \
                    The step cannot know which names clash, so the rule is fixed: `table`'s columns keep their names, \
                    every column of `other` comes through prefixed, and the `using` keys appear once, bare, first. \
                    A prefixed column that clashes with one `table` already has, as when `table` was joined to `other` before, \
                    is renamed with a `_1` suffix without an error; give another `prefix` to avoid it. \
                    A prefix that is empty or holds a `\\` or a control character is refused, and `semi` and `anti`, \
                    which keep `table`'s columns alone, take none.",
            }
        },
    })
}

/// The SQL step of [`JOIN_TABLES`]: a table named for the step, made by the
/// join of the table it is applied to, `t`, to the table in `other`, `o`, of
/// the `kind` given, `left` without one. Both tables are written as
/// [`from_ident`] writes them, the keys of `using` as [`column_ident`] does, and
/// the condition as given.
///
/// - `using`, on `left`, `inner`, `right` and `full`: `SELECT <keys>,
///   COLUMNS(t.* EXCLUDE (<keys>)), COLUMNS(o.* EXCLUDE (<keys>)) AS
///   '<prefix>\0' … USING (<keys>)`. The bare keys come first because on a
///   `right` or `full` join `t.*` gives a null key for a row only `other`
///   holds, and the bare key is DuckDB's coalesced one.
/// - `condition`, on the same four: `SELECT t.*, COLUMNS(o.*) AS '<prefix>\0'
///   … ON <condition>`.
/// - `semi` and `anti`, on either: `SELECT t.*`, `table`'s columns alone.
/// - `cross`: `SELECT t.*, COLUMNS(o.*) AS '<prefix>\0' … CROSS JOIN o`.
///
/// `COLUMNS(t.*)` names the table as `FROM` writes it, so a quoted name is
/// quoted in both. The prefix is [`join_prefix`].
pub(super) fn join_tables_sql(recording: &Recording) -> String {
    let kind = recording
        .arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(JOIN_KINDS[0]);
    let other = recording.reads.one("other");
    let (t, o) = (from_ident(recording.on), from_ident(other));
    let keys = recording
        .arguments
        .get("using")
        .and_then(serde_json::Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(serde_json::Value::as_str)
                .map(column_ident)
                .collect::<Vec<_>>()
                .join(", ")
        });
    let on = match &keys {
        Some(keys) => format!(" USING ({keys})"),
        None if kind == "cross" => String::new(),
        None => format!(" ON {}", recording.text("condition")),
    };
    let prefix = join_prefix(recording.arguments.get("prefix"), other);
    let select = match (kind, &keys) {
        ("semi" | "anti", _) => format!("{t}.*"),
        (_, Some(keys)) => format!(
            "{keys}, COLUMNS({t}.* EXCLUDE ({keys})), COLUMNS({o}.* EXCLUDE ({keys})) AS '{prefix}\\0'"
        ),
        (_, None) => format!("{t}.*, COLUMNS({o}.*) AS '{prefix}\\0'"),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {select}\nFROM {t}\n{} JOIN {o}{on};\n",
        quote_ident(recording.name),
        kind.to_ascii_uppercase(),
    )
}

/// The prefix of a [`JOIN_TABLES`] step as it is written inside the single
/// quotes of DuckDB's rename pattern `'<prefix>\0'`: the `prefix` given, its
/// `'` doubled, or `<other>_` without one, its `\` written `\\`, which the
/// pattern reads as one `\`, and its `'` doubled. A given prefix holding a
/// `\` is refused by [`join_tables_checks`] rather than escaped, so a prefix
/// reads the same in the arguments and in the step.
pub(super) fn join_prefix(given: Option<&serde_json::Value>, other: &str) -> String {
    match given.and_then(serde_json::Value::as_str) {
        Some(prefix) => prefix.replace('\'', "''"),
        None => format!("{other}_")
            .replace('\\', "\\\\")
            .replace('\'', "''"),
    }
}

/// Whether the arguments of [`JOIN_TABLES`] make one join: exactly one of
/// `using` and `condition` for every kind but `cross`, which takes neither; no
/// key twice in `using`, compared in any case as DuckDB folds a name; no
/// `prefix` on `semi` or `anti`, which keep `table`'s columns alone; a `prefix`
/// that is not empty and holds no `\` or control character, which the rename
/// pattern it is written into cannot carry as written; and a `condition` that,
/// once [`Operation::admit`] has held it to one statement, leaves `… JOIN <other>
/// ON <condition>` whole ([`ends_no_statement`]), so `a = b;` is refused for
/// the `;` that would end the step early.
fn join_tables_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let text = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    let kind = text("kind").unwrap_or(JOIN_KINDS[0]);
    let keyed = [arguments.contains_key("using"), text("condition").is_some()];
    let rule = "exactly one of `using` or `condition` is required for every kind but `cross`, \
                which takes neither";
    match (kind, keyed) {
        ("cross", [false, false]) => {}
        ("cross", _) => {
            return Err(refused(format!(
                "a `cross` join of `{JOIN_TABLES}` pairs every row of each table and is on no key: {rule}"
            )));
        }
        (_, [true, false] | [false, true]) => {}
        (_, keyed) => {
            let given = if keyed[0] {
                "both were given"
            } else {
                "neither was given"
            };
            return Err(refused(format!(
                "a `{kind}` join of `{JOIN_TABLES}` is on one key, and {given}: {rule}"
            )));
        }
    }
    let keys = arguments.get("using").and_then(serde_json::Value::as_array);
    let mut seen = std::collections::HashSet::new();
    for key in keys
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !seen.insert(key.to_lowercase()) {
            return Err(refused(format!(
                "the key `{key}` is in `using` of `{JOIN_TABLES}` twice, in any case, as DuckDB \
                 folds a name; a join is on each key once"
            )));
        }
    }
    if let Some(prefix) = text("prefix") {
        if matches!(kind, "semi" | "anti") {
            return Err(refused(format!(
                "the `prefix` of `{JOIN_TABLES}` has no effect on a `{kind}` join, which keeps \
                 `table`'s columns alone: {prefix}"
            )));
        }
        validate_prefix(JOIN_TABLES, prefix)?;
    }
    if let Some(condition) = text("condition") {
        ends_no_statement(
            "SELECT 1 FROM a JOIN b ON ",
            "condition",
            "condition",
            condition,
        )?;
    }
    Ok(())
}

/// Validates a `prefix` written into DuckDB's `AS '<prefix>\0'` rename pattern:
/// non-empty, no `\`, and no control characters.
pub(super) fn validate_prefix(operation: &str, prefix: &str) -> Result<()> {
    let fault = if prefix.is_empty() {
        Some("is empty")
    } else if prefix.contains('\\') {
        Some("holds a `\\`")
    } else if prefix.chars().any(char::is_control) {
        Some("holds a control character")
    } else {
        None
    };
    if let Some(fault) = fault {
        return Err(refused(format!(
            "the `prefix` of `{operation}` {fault}, which the rename pattern \
             `AS '<prefix>\\0'` it is written into cannot carry: {prefix:?}"
        )));
    }
    Ok(())
}

/// Whether the tables [`JOIN_TABLES`] reads make one join: `table` and `other`
/// are not one table, in any case, as [`made_by_a_step`] compares names. A
/// table joined to itself needs an alias for each side, which a condition would
/// have to name and arc does not write.
fn join_tables_reads_checks(
    reads: &Reads,
    _arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let (table, other) = (reads.one("table"), reads.one("other"));
    if table.to_lowercase() == other.to_lowercase() {
        return Err(refused(format!(
            "`{JOIN_TABLES}` reads `{other}` as both `table` and `other`; a table is not joined \
             to itself, since each side would need an alias"
        )));
    }
    Ok(())
}

/// The `parameters` schema of [`APPEND_ROWS`]: none. Closed to any key, as an
/// operator's `with:` schema is, so the tables it stacks are all it takes.
pub(super) fn append_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {},
    })
}

/// The SQL step of [`APPEND_ROWS`]: a table named for the step, made by the rows
/// of the table it is applied to followed by those of each table in `other`, in
/// the order given, as `UNION ALL BY NAME` stacks them: columns matched by name,
/// a column a table lacks null in its rows, and every row kept. Each table is
/// written as [`from_ident`] writes it, and one repeated, or `table` itself in
/// `other`, is stacked again.
pub(super) fn append_rows_sql(recording: &Recording) -> String {
    let selects: Vec<String> = std::iter::once(recording.on)
        .chain(recording.reads.list("other").iter().map(String::as_str))
        .map(|table| format!("SELECT * FROM {}", from_ident(table)))
        .collect();
    format!(
        "CREATE OR REPLACE TABLE {} AS\n{};\n",
        quote_ident(recording.name),
        selects.join("\nUNION ALL BY NAME\n"),
    )
}

/// The `parameters` schema of [`JOIN_POSITIONAL`]: optional `order_by` for
/// `table`, optional `other_order_by` for `other`, and optional `prefix` for
/// `other`'s columns. Closed to any other key.
fn join_positional_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "order_by": {
                "type": "string",
                "description": "Optional SQL `ORDER BY` clause ordering `table` before aligning rows by position.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "other_order_by": {
                "type": "string",
                "description": "Optional SQL `ORDER BY` clause ordering `other` before aligning rows by position.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "prefix": {
                "type": "string",
                "description": "What each column of `other` is renamed with, put before its name; `<other>_` by default. \
                    A prefix that is empty or holds a `\\` or a control character is refused.",
            }
        },
    })
}

/// The SQL step of [`JOIN_POSITIONAL`]: aligns `table` and `other` row by row
/// with DuckDB's `POSITIONAL JOIN`, optionally ordering each input first and
/// prefixing `other`'s columns with `prefix` (`<other>_` by default). Each order
/// is followed by a newline, so one ending in a `--` comment does not take the
/// bracket after it.
fn join_positional_sql(recording: &Recording) -> String {
    let other = recording.reads.one("other");
    let (t, o) = (from_ident(recording.on), from_ident(other));
    let left_src = match recording
        .arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    {
        Some(order) => format!("(SELECT * FROM {t} ORDER BY {order}\n) AS __arc_left"),
        None => format!("{t} AS __arc_left"),
    };
    let right_src = match recording
        .arguments
        .get("other_order_by")
        .and_then(serde_json::Value::as_str)
    {
        Some(order) => format!("(SELECT * FROM {o} ORDER BY {order}\n) AS __arc_right"),
        None => format!("{o} AS __arc_right"),
    };
    let prefix = join_prefix(recording.arguments.get("prefix"), other);
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT __arc_left.*, COLUMNS(__arc_right.*) AS '{prefix}\\0'\nFROM {left_src}\nPOSITIONAL JOIN {right_src};\n",
        quote_ident(recording.name),
    )
}

/// Checks `join-positional`'s optional `order_by`, `other_order_by`, and
/// `prefix`.
fn join_positional_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    if let Some(order) = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    {
        probe_order_alone(JOIN_POSITIONAL, "order_by", order)?;
    }
    if let Some(order) = arguments
        .get("other_order_by")
        .and_then(serde_json::Value::as_str)
    {
        probe_order_alone(JOIN_POSITIONAL, "other_order_by", order)?;
    }
    if let Some(prefix) = arguments.get("prefix").and_then(serde_json::Value::as_str) {
        validate_prefix(JOIN_POSITIONAL, prefix)?;
    }
    Ok(())
}

/// The kinds of set operation [`SET_OPERATION`] writes.
const SET_OPERATION_KINDS: [&str; 2] = ["intersect", "except"];

/// The `parameters` schema of [`SET_OPERATION`]: required `kind` (`intersect`
/// or `except`), optional boolean `all` (default `false`), and optional
/// `columns` projection. Closed to any other key.
fn set_operation_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["kind"],
        "properties": {
            "kind": {
                "type": "string",
                "enum": SET_OPERATION_KINDS,
                "description": "Which set operation to apply: `intersect` keeps rows appearing in both `table` and `other`, \
                    and `except` keeps rows in `table` that do not appear in `other`.",
            },
            "all": {
                "type": "boolean",
                "default": false,
                "description": "Whether to preserve duplicate multiplicities (`true` for `INTERSECT ALL` / `EXCEPT ALL`) \
                    or deduplicate as sets (`false`, default).",
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Optional columns projected in order from both `table` and `other` before applying the set operation; \
                    when omitted, all columns are compared by position (`SELECT *`).",
            }
        },
    })
}

/// The SQL step of [`SET_OPERATION`]: `INTERSECT [ALL]` or `EXCEPT [ALL]`
/// between `table` and `other`, projecting `columns` when given or `*`
/// otherwise.
fn set_operation_sql(recording: &Recording) -> String {
    let kind = recording.text("kind").to_ascii_uppercase();
    let all = recording
        .arguments
        .get("all")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let op = if all { format!("{kind} ALL") } else { kind };
    let proj = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .map(|cols| {
            cols.iter()
                .filter_map(serde_json::Value::as_str)
                .map(column_ident)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_else(|| "*".to_string());
    let (t, o) = (
        from_ident(recording.on),
        from_ident(recording.reads.one("other")),
    );
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {proj}\nFROM {t}\n{op}\nSELECT {proj}\nFROM {o};\n",
        quote_ident(recording.name),
    )
}

/// Checks that `set-operation`'s optional `columns` lists each column once.
fn set_operation_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for col in arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !seen.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{SET_OPERATION}` twice, in any case, as \
                 DuckDB folds a name"
            )));
        }
    }
    Ok(())
}

/// The comparison modes [`COMPARE_TABLES`] writes.
const COMPARE_MODES: [&str; 3] = ["rows", "cells", "summary"];

/// The `parameters` schema of [`COMPARE_TABLES`]. Closed to any other key.
fn compare_tables_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": COMPARE_MODES,
                "default": COMPARE_MODES[0],
                "description": "What the comparison outputs: `rows` (default) flags each key as `added`, `removed`, `changed` or `same`; \
                    `cells` lists each differing cell (`column_name`, `old_value`, `new_value`) among matched keys; \
                    `summary` returns a single reconciliation row with counts and an `identical` flag.",
            },
            "keys": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Key columns present in both `table` and `other` that match rows across versions. \
                    Required for `rows` and `cells` modes; optional for `summary` mode (omitting `keys` compares full multisets via `EXCEPT ALL`). \
                    Null or duplicate keys in either table fail the run.",
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Non-key columns to compare across matched rows. Required for `cells` mode; \
                    optional in `rows` mode (emits `old_<col>` and `new_<col>` value columns alongside status) \
                    and keyed `summary` mode; refused in keyless `summary` mode.",
            },
            "include_same": {
                "type": "boolean",
                "default": false,
                "description": "In `rows` mode, keep unchanged (`same`) rows in the output when `true` or only differences when `false` (default). \
                    Refused in `cells` and `summary` modes.",
            },
            "status_column": {
                "type": "string",
                "default": "status",
                "description": "Name of the status column (`added`, `removed`, `changed`, `same`) in `rows` mode; `status` by default. \
                    Refused in `cells` and `summary` modes.",
                "x-kind": "column",
                "x-new": true,
            }
        },
    })
}

/// The SQL step of [`COMPARE_TABLES`]: keyed row-level diff (`rows`),
/// cell-by-cell diff (`cells`), or single-row summary (`summary`, keyed or
/// keyless multiset).
fn compare_tables_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let (t, o) = (
        from_ident(recording.on),
        from_ident(recording.reads.one("other")),
    );
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(COMPARE_MODES[0]);
    let raw_keys = string_list(recording.arguments, "keys");
    let raw_cols = string_list(recording.arguments, "columns");

    if mode == "summary" && raw_keys.is_empty() {
        return format!(
            "CREATE OR REPLACE TABLE {step} AS\n\
             WITH __arc_counts AS (\n  \
               SELECT (SELECT count(*) FROM {t}) AS rows_left,\n         \
                      (SELECT count(*) FROM {o}) AS rows_right,\n         \
                      (SELECT count(*) FROM (SELECT * FROM {t} EXCEPT ALL SELECT * FROM {o})) AS only_in_left,\n         \
                      (SELECT count(*) FROM (SELECT * FROM {o} EXCEPT ALL SELECT * FROM {t})) AS only_in_right\n\
             )\n\
             SELECT rows_left, rows_right, only_in_left, only_in_right,\n       \
                    (only_in_left = 0 AND only_in_right = 0) AS identical\n\
             FROM __arc_counts;\n"
        );
    }

    let keys: Vec<String> = raw_keys.iter().map(|k| column_ident(k)).collect();
    let keys_csv = keys.join(", ");
    let any_null_key = keys
        .iter()
        .map(|k| format!("{k} IS NULL"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let dup_guards = format!(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM {t} WHERE {any_null_key}) \
         THEN error('compare-tables: null keys in table') END;\n\
         SELECT CASE WHEN EXISTS (SELECT 1 FROM {o} WHERE {any_null_key}) \
         THEN error('compare-tables: null keys in other') END;\n\
         SELECT CASE WHEN EXISTS (SELECT 1 FROM {t} GROUP BY {keys_csv} HAVING count(*) > 1) \
         THEN error('compare-tables: duplicate keys in table') END;\n\
         SELECT CASE WHEN EXISTS (SELECT 1 FROM {o} GROUP BY {keys_csv} HAVING count(*) > 1) \
         THEN error('compare-tables: duplicate keys in other') END;"
    );

    if mode == "cells" {
        let cols: Vec<String> = raw_cols.iter().map(|c| column_ident(c)).collect();
        let cols_csv = cols.join(", ");
        let cast_cols = cols
            .iter()
            .map(|c| format!("CAST({c} AS VARCHAR) AS {c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let old_keys = keys
            .iter()
            .map(|k| format!("__arc_old_cells.{k}"))
            .collect::<Vec<_>>()
            .join(", ");
        let cell_key_eq = keys
            .iter()
            .map(|k| format!("__arc_old_cells.{k} = __arc_new_cells.{k}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        return format!(
            "BEGIN TRANSACTION;\n\
             {dup_guards}\n\
             CREATE OR REPLACE TABLE {step} AS\n\
             WITH __arc_old_cells AS (\n  \
               FROM (SELECT {keys_csv}, {cast_cols} FROM {t})\n  \
               UNPIVOT INCLUDE NULLS (__arc_val FOR __arc_col IN ({cols_csv}))\n\
             ),\n\
             __arc_new_cells AS (\n  \
               FROM (SELECT {keys_csv}, {cast_cols} FROM {o})\n  \
               UNPIVOT INCLUDE NULLS (__arc_val FOR __arc_col IN ({cols_csv}))\n\
             )\n\
             SELECT {old_keys}, __arc_old_cells.__arc_col AS column_name,\n       \
                    __arc_old_cells.__arc_val AS old_value,\n       \
                    __arc_new_cells.__arc_val AS new_value\n\
             FROM __arc_old_cells\n\
             JOIN __arc_new_cells ON {cell_key_eq} AND __arc_old_cells.__arc_col = __arc_new_cells.__arc_col\n\
             WHERE __arc_old_cells.__arc_val IS DISTINCT FROM __arc_new_cells.__arc_val;\n\
             COMMIT;\n"
        );
    }

    let key_eq = keys
        .iter()
        .map(|k| format!("__arc_old.{k} = __arc_new.{k}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let coalesced_keys = keys
        .iter()
        .map(|k| format!("coalesce(__arc_old.{k}, __arc_new.{k}) AS {k}"))
        .collect::<Vec<_>>()
        .join(", ");
    let (old_sub, new_sub, change_expr) = if raw_cols.is_empty() {
        (
            format!(
                "(SELECT 1 AS __arc_present, __arc_src AS __arc_row, * FROM {t} AS __arc_src) AS __arc_old"
            ),
            format!(
                "(SELECT 1 AS __arc_present, __arc_src AS __arc_row, * FROM {o} AS __arc_src) AS __arc_new"
            ),
            "__arc_old.__arc_row IS DISTINCT FROM __arc_new.__arc_row".to_string(),
        )
    } else {
        let cols: Vec<String> = raw_cols.iter().map(|c| column_ident(c)).collect();
        let cmp = if cols.len() == 1 {
            format!(
                "__arc_old.{} IS DISTINCT FROM __arc_new.{}",
                cols[0], cols[0]
            )
        } else {
            let lhs = cols
                .iter()
                .map(|c| format!("__arc_old.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            let rhs = cols
                .iter()
                .map(|c| format!("__arc_new.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({lhs}) IS DISTINCT FROM ({rhs})")
        };
        (
            format!("(SELECT 1 AS __arc_present, * FROM {t}) AS __arc_old"),
            format!("(SELECT 1 AS __arc_present, * FROM {o}) AS __arc_new"),
            cmp,
        )
    };

    // With no `columns` the whole row is read as `__arc_src`. The step's other columns
    // come before the table's, so they are misread only where a key or column names one.
    let whole = raw_cols.is_empty();
    let mut working: Vec<&str> = if whole { vec!["__arc_src"] } else { Vec::new() };
    let named = |name: &str| {
        let mut asked = raw_keys.iter().chain(&raw_cols);
        asked.any(|column| column.eq_ignore_ascii_case(name))
    };
    if named("__arc_present") {
        working.push("__arc_present");
    }
    if whole && named("__arc_row") {
        working.push("__arc_row");
    }
    let guard = refuse_working_columns(
        COMPARE_TABLES,
        &[
            (recording.on, &working),
            (recording.reads.one("other"), &working),
        ],
    );

    if mode == "summary" {
        return format!(
            "BEGIN TRANSACTION;\n\
             {dup_guards}\n\
             {guard}CREATE OR REPLACE TABLE {step} AS\n\
             WITH __arc_diff AS (\n  \
               SELECT CASE\n           \
                        WHEN __arc_old.__arc_present IS NULL THEN 'added'\n           \
                        WHEN __arc_new.__arc_present IS NULL THEN 'removed'\n           \
                        WHEN {change_expr} THEN 'changed'\n           \
                        ELSE 'same'\n         \
                      END AS __arc_status\n  \
               FROM {old_sub}\n  \
               FULL JOIN {new_sub}\n    \
                 ON {key_eq}\n\
             )\n\
             SELECT (SELECT count(*) FROM {t}) AS rows_left,\n       \
                    (SELECT count(*) FROM {o}) AS rows_right,\n       \
                    count(*) FILTER (WHERE __arc_status IN ('changed', 'same')) AS matched,\n       \
                    count(*) FILTER (WHERE __arc_status = 'changed') AS changed,\n       \
                    count(*) FILTER (WHERE __arc_status = 'same') AS same,\n       \
                    count(*) FILTER (WHERE __arc_status = 'removed') AS removed,\n       \
                    count(*) FILTER (WHERE __arc_status = 'added') AS added,\n       \
                    (count(*) FILTER (WHERE __arc_status <> 'same') = 0) AS identical\n\
             FROM __arc_diff;\n\
             COMMIT;\n"
        );
    }

    let status_col = column_ident(
        recording
            .arguments
            .get("status_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("status"),
    );
    let include_same = recording
        .arguments
        .get("include_same")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let value_cols = if raw_cols.is_empty() {
        String::new()
    } else {
        let pairs = raw_cols
            .iter()
            .map(|raw| {
                let c = column_ident(raw);
                let old_alias = column_ident(&format!("old_{raw}"));
                let new_alias = column_ident(&format!("new_{raw}"));
                format!("__arc_old.{c} AS {old_alias}, __arc_new.{c} AS {new_alias}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(", {pairs}")
    };
    let where_clause = if include_same {
        String::new()
    } else {
        format!("\nWHERE {status_col} <> 'same'")
    };
    format!(
        "BEGIN TRANSACTION;\n\
         {dup_guards}\n\
         {guard}CREATE OR REPLACE TABLE {step} AS\n\
         WITH __arc_diff AS (\n  \
           SELECT {coalesced_keys},\n         \
                  CASE\n           \
                    WHEN __arc_old.__arc_present IS NULL THEN 'added'\n           \
                    WHEN __arc_new.__arc_present IS NULL THEN 'removed'\n           \
                    WHEN {change_expr} THEN 'changed'\n           \
                    ELSE 'same'\n         \
                  END AS {status_col}{value_cols}\n  \
           FROM {old_sub}\n  \
           FULL JOIN {new_sub}\n    \
             ON {key_eq}\n\
         )\n\
         SELECT *\n\
         FROM __arc_diff{where_clause};\n\
         COMMIT;\n"
    )
}

/// Checks `compare-tables`' mode-specific arguments, uniqueness, and output
/// column collisions.
fn compare_tables_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(COMPARE_MODES[0]);
    let keys = string_list(arguments, "keys");
    let cols = string_list(arguments, "columns");

    match mode {
        "rows" => {
            if keys.is_empty() {
                return Err(refused(format!(
                    "`{COMPARE_TABLES}` in `rows` mode needs `keys`, and none was given"
                )));
            }
        }
        "cells" => {
            if keys.is_empty() {
                return Err(refused(format!(
                    "`{COMPARE_TABLES}` in `cells` mode needs `keys`, and none was given"
                )));
            }
            if cols.is_empty() {
                return Err(refused(format!(
                    "`{COMPARE_TABLES}` in `cells` mode needs `columns`, and none was given"
                )));
            }
            for forbidden in ["include_same", "status_column"] {
                if arguments.contains_key(forbidden) {
                    return Err(refused(format!(
                        "`{forbidden}` of `{COMPARE_TABLES}` applies only to `rows` mode, not `cells`"
                    )));
                }
            }
        }
        "summary" => {
            for forbidden in ["include_same", "status_column"] {
                if arguments.contains_key(forbidden) {
                    return Err(refused(format!(
                        "`{forbidden}` of `{COMPARE_TABLES}` applies only to `rows` mode, not `summary`"
                    )));
                }
            }
            if keys.is_empty() && !cols.is_empty() {
                return Err(refused(format!(
                    "`columns` of `{COMPARE_TABLES}` in `summary` mode needs `keys` as well"
                )));
            }
        }
        _ => {}
    }

    let mut key_set = std::collections::HashSet::new();
    for key in &keys {
        let folded = key.to_lowercase();
        if !key_set.insert(folded.clone()) {
            return Err(refused(format!(
                "the key `{key}` is in `keys` of `{COMPARE_TABLES}` twice, in any case, as \
                 DuckDB folds a name"
            )));
        }
        if mode == "cells" && matches!(folded.as_str(), "column_name" | "old_value" | "new_value") {
            return Err(refused(format!(
                "the key `{key}` of `{COMPARE_TABLES}` in `cells` mode collides with the fixed \
                 output column `{folded}`"
            )));
        }
    }

    let mut col_set = std::collections::HashSet::new();
    for col in &cols {
        let folded = col.to_lowercase();
        if !col_set.insert(folded.clone()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{COMPARE_TABLES}` twice, in any case, as \
                 DuckDB folds a name"
            )));
        }
        if key_set.contains(&folded) {
            return Err(refused(format!(
                "the column `{col}` of `{COMPARE_TABLES}` is in both `keys` and `columns`"
            )));
        }
    }

    if mode == "rows" {
        let status_raw = arguments
            .get("status_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("status");
        let status_folded = status_raw.to_lowercase();
        if key_set.contains(&status_folded) {
            return Err(refused(format!(
                "`status_column` `{status_raw}` of `{COMPARE_TABLES}` collides with a column in `keys`"
            )));
        }
        let mut out_names = key_set.clone();
        out_names.insert(status_folded);
        for col in &cols {
            for candidate in [format!("old_{col}"), format!("new_{col}")] {
                if !out_names.insert(candidate.to_lowercase()) {
                    return Err(refused(format!(
                        "the output column `{candidate}` of `{COMPARE_TABLES}` collides with another \
                         output column"
                    )));
                }
            }
        }
    }

    Ok(())
}

/// Refuses comparing a table to itself in any case.
pub(super) fn compare_tables_reads_checks(
    reads: &Reads,
    _arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let (table, other) = (reads.one("table"), reads.one("other"));
    if table.to_lowercase() == other.to_lowercase() {
        return Err(refused(format!(
            "`{COMPARE_TABLES}` reads `{other}` as both `table` and `other`; a table is not \
             compared against itself"
        )));
    }
    Ok(())
}

/// The modes [`JOIN_RANGE`] writes.
const RANGE_MODES: [&str; 3] = ["asof", "between", "overlap"];

/// The join kinds [`JOIN_RANGE`] writes.
const RANGE_JOIN_KINDS: [&str; 2] = ["left", "inner"];

/// The as-of directions [`JOIN_RANGE`] writes.
const ASOF_DIRECTIONS: [&str; 5] = [
    "backward",
    "strictly_backward",
    "forward",
    "strictly_forward",
    "nearest",
];

/// The range boundary modes [`JOIN_RANGE`] writes.
const RANGE_BOUNDS: [&str; 2] = ["inclusive", "half_open"];

/// The `parameters` schema of [`JOIN_RANGE`]. Closed to any other key.
fn join_range_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["on"],
        "properties": {
            "mode": {
                "type": "string",
                "enum": RANGE_MODES,
                "default": RANGE_MODES[0],
                "description": "How rows match: `asof` (default) pairs each row of `table` with the nearest ordered row of `other`, \
                    `between` matches rows whose `on` value falls inside `other`'s `[range_start, range_end]` range, \
                    and `overlap` matches rows whose `[on, end_column]` interval overlaps `other`'s `[range_start, range_end]` interval.",
            },
            "kind": {
                "type": "string",
                "enum": RANGE_JOIN_KINDS,
                "default": RANGE_JOIN_KINDS[0],
                "description": "Which rows to keep: `left` (default) keeps every row of `table` with nulls where no row of `other` matches, \
                    and `inner` keeps only matched rows.",
            },
            "on": {
                "type": "string",
                "description": "The ordered key column of `table` (for `asof` and `between`) or interval start column of `table` (for `overlap`).",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "other_on": {
                "type": "string",
                "description": "The ordered key column of `other` in `asof` mode; defaults to `on`. Refused in `between` and `overlap` modes.",
                "x-kind": "column",
                "x-of": ["other"],
            },
            "direction": {
                "type": "string",
                "enum": ASOF_DIRECTIONS,
                "default": ASOF_DIRECTIONS[0],
                "description": "Direction of an `asof` join: `backward` (`>=`, latest at or before, default), \
                    `strictly_backward` (`>`), `forward` (`<=`, earliest at or after), `strictly_forward` (`<`), \
                    or `nearest` (closest on either side, breaking ties backward). Refused in `between` and `overlap` modes.",
            },
            "by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Optional exact-match grouping columns present in both `table` and `other` that must be equal before matching on the range.",
            },
            "tolerance": {
                "type": "string",
                "description": "Optional SQL expression giving the maximum allowed gap between `table.<on>` and `other.<other_on>` in `asof` mode \
                    (such as `INTERVAL '1 day'` for timestamps or `7` for dates/numbers). Refused in `between` and `overlap` modes.",
                "x-kind": "expression",
            },
            "end_column": {
                "type": "string",
                "description": "Interval end column of `table`, required for `overlap` mode and refused for `asof` and `between`.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "range_start": {
                "type": "string",
                "description": "Range or interval start column of `other`, required for `between` and `overlap` modes and refused for `asof`.",
                "x-kind": "column",
                "x-of": ["other"],
            },
            "range_end": {
                "type": "string",
                "description": "Range or interval end column of `other`, required for `between` and `overlap` modes and refused for `asof`.",
                "x-kind": "column",
                "x-of": ["other"],
            },
            "bounds": {
                "type": "string",
                "enum": RANGE_BOUNDS,
                "default": RANGE_BOUNDS[0],
                "description": "Boundary inclusivity for `between` and `overlap`: `inclusive` (default, `[start, end]`) \
                    or `half_open` (`[start, end)`). Refused for `asof`.",
            },
            "prefix": {
                "type": "string",
                "description": "What each column of `other` is renamed with, put before its name; `<other>_` by default. \
                    A prefix that is empty or holds a `\\` or a control character is refused.",
            }
        },
    })
}

/// Builds exact equality join predicates for `by` columns between `lhs_alias`
/// and `rhs_alias`.
fn by_equalities(by: &[&str], lhs_alias: &str, rhs_alias: &str) -> Vec<String> {
    by.iter()
        .map(|col| {
            let c = column_ident(col);
            format!("{lhs_alias}.{c} = {rhs_alias}.{c}")
        })
        .collect()
}

/// The SQL step of [`JOIN_RANGE`].
fn join_range_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let other = recording.reads.one("other");
    let (t, o) = (from_ident(recording.on), from_ident(other));
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(RANGE_MODES[0]);
    let kind = recording
        .arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(RANGE_JOIN_KINDS[0]);
    let join_kw = kind.to_ascii_uppercase();
    let prefix = join_prefix(recording.arguments.get("prefix"), other);
    let on = recording.column("on");
    let by = string_list(recording.arguments, "by");

    if mode == "asof" {
        let other_on_raw = recording
            .arguments
            .get("other_on")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_else(|| recording.text("on"));
        let other_on = column_ident(other_on_raw);
        let direction = recording
            .arguments
            .get("direction")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(ASOF_DIRECTIONS[0]);
        let tolerance = recording
            .arguments
            .get("tolerance")
            .and_then(serde_json::Value::as_str);

        let guard = refuse_working_columns(
            JOIN_RANGE,
            &[(recording.on, &["__arc_win_rid"]), (other, &["__arc_rid"])],
        );
        if direction != "nearest" && tolerance.is_none() {
            let op = match direction {
                "backward" => ">=",
                "strictly_backward" => ">",
                "forward" => "<=",
                "strictly_forward" => "<",
                _ => ">=",
            };
            let mut terms = by_equalities(&by, "__arc_left", "__arc_right");
            terms.push(format!("__arc_left.{on} {op} __arc_right.{other_on}"));
            return format!(
                "CREATE OR REPLACE TABLE {step} AS\n\
                 SELECT __arc_left.*, COLUMNS(__arc_right.*) AS '{prefix}\\0'\n\
                 FROM {t} AS __arc_left\n\
                 ASOF {join_kw} JOIN {o} AS __arc_right\n  \
                   ON {};\n",
                terms.join(" AND ")
            );
        }

        if direction != "nearest" {
            let tol = tolerance.unwrap();
            let (op, gap) = match direction {
                "backward" => (">=", format!("(__arc_left.{on} - __arc_m.{other_on})")),
                "strictly_backward" => (">", format!("(__arc_left.{on} - __arc_m.{other_on})")),
                "forward" => ("<=", format!("(__arc_m.{other_on} - __arc_left.{on})")),
                "strictly_forward" => ("<", format!("(__arc_m.{other_on} - __arc_left.{on})")),
                _ => (">=", format!("(__arc_left.{on} - __arc_m.{other_on})")),
            };
            let mut terms = by_equalities(&by, "__arc_left", "__arc_m");
            terms.push(format!("__arc_left.{on} {op} __arc_m.{other_on}"));
            return format!(
                "{guard}CREATE OR REPLACE TABLE {step} AS\n\
                 WITH __arc_r AS (\n  \
                   SELECT *, row_number() OVER () AS __arc_rid\n  \
                   FROM {o}\n\
                 ),\n\
                 __arc_picked AS (\n  \
                   SELECT __arc_left.*,\n         \
                          CASE WHEN __arc_m.__arc_rid IS NOT NULL AND {gap} <= ({tol}) THEN __arc_m.__arc_rid ELSE NULL END AS __arc_win_rid\n  \
                   FROM {t} AS __arc_left\n  \
                   ASOF LEFT JOIN __arc_r AS __arc_m\n    \
                     ON {}\n\
                 )\n\
                 SELECT __arc_picked.* EXCLUDE (__arc_win_rid), COLUMNS(__arc_r.* EXCLUDE (__arc_rid)) AS '{prefix}\\0'\n\
                 FROM __arc_picked\n\
                 {join_kw} JOIN __arc_r\n  \
                   ON __arc_r.__arc_rid = __arc_picked.__arc_win_rid;\n",
                terms.join(" AND ")
            );
        }

        let mut prev_terms = by_equalities(&by, "__arc_left", "__arc_prev");
        prev_terms.push(format!("__arc_left.{on} >= __arc_prev.{other_on}"));
        let mut next_terms = by_equalities(&by, "__arc_left", "__arc_next");
        next_terms.push(format!("__arc_left.{on} <= __arc_next.{other_on}"));
        let prev_gap = format!("(__arc_left.{on} - __arc_prev.{other_on})");
        let next_gap = format!("(__arc_next.{other_on} - __arc_left.{on})");
        let win_expr = match tolerance {
            Some(tol) => format!(
                "CASE\n           \
                   WHEN __arc_prev.__arc_rid IS NOT NULL AND {prev_gap} <= ({tol})\n                \
                        AND (__arc_next.__arc_rid IS NULL OR {next_gap} > ({tol}) OR {prev_gap} <= {next_gap})\n             \
                     THEN __arc_prev.__arc_rid\n           \
                   WHEN __arc_next.__arc_rid IS NOT NULL AND {next_gap} <= ({tol})\n             \
                     THEN __arc_next.__arc_rid\n           \
                   ELSE NULL\n         \
                 END"
            ),
            None => format!(
                "CASE\n           \
                   WHEN __arc_prev.__arc_rid IS NULL THEN __arc_next.__arc_rid\n           \
                   WHEN __arc_next.__arc_rid IS NULL THEN __arc_prev.__arc_rid\n           \
                   WHEN {next_gap} < {prev_gap} THEN __arc_next.__arc_rid\n           \
                   ELSE __arc_prev.__arc_rid\n         \
                 END"
            ),
        };
        return format!(
            "{guard}CREATE OR REPLACE TABLE {step} AS\n\
             WITH __arc_r AS (\n  \
               SELECT *, row_number() OVER () AS __arc_rid\n  \
               FROM {o}\n\
             ),\n\
             __arc_picked AS (\n  \
               SELECT __arc_left.*,\n         \
                      {win_expr} AS __arc_win_rid\n  \
               FROM {t} AS __arc_left\n  \
               ASOF LEFT JOIN __arc_r AS __arc_prev\n    \
                 ON {}\n  \
               ASOF LEFT JOIN __arc_r AS __arc_next\n    \
                 ON {}\n\
             )\n\
             SELECT __arc_picked.* EXCLUDE (__arc_win_rid), COLUMNS(__arc_r.* EXCLUDE (__arc_rid)) AS '{prefix}\\0'\n\
             FROM __arc_picked\n\
             {join_kw} JOIN __arc_r\n  \
               ON __arc_r.__arc_rid = __arc_picked.__arc_win_rid;\n",
            prev_terms.join(" AND "),
            next_terms.join(" AND "),
        );
    }

    let rs = recording.column("range_start");
    let re = recording.column("range_end");
    let bounds = recording
        .arguments
        .get("bounds")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(RANGE_BOUNDS[0]);
    let mut terms = by_equalities(&by, "__arc_left", "__arc_right");
    if mode == "between" {
        if bounds == "half_open" {
            terms.push(format!("__arc_left.{on} >= __arc_right.{rs}"));
            terms.push(format!("__arc_left.{on} < __arc_right.{re}"));
        } else {
            terms.push(format!("__arc_left.{on} >= __arc_right.{rs}"));
            terms.push(format!("__arc_left.{on} <= __arc_right.{re}"));
        }
    } else {
        let end = recording.column("end_column");
        if bounds == "half_open" {
            terms.push(format!("__arc_left.{on} < __arc_right.{re}"));
            terms.push(format!("__arc_right.{rs} < __arc_left.{end}"));
            // `[5, 5)` holds no value, so it overlaps nothing, though both of the
            // comparisons above can hold for it.
            terms.push(format!("__arc_left.{on} < __arc_left.{end}"));
            terms.push(format!("__arc_right.{rs} < __arc_right.{re}"));
        } else {
            terms.push(format!("__arc_left.{on} <= __arc_right.{re}"));
            terms.push(format!("__arc_right.{rs} <= __arc_left.{end}"));
        }
    }
    format!(
        "CREATE OR REPLACE TABLE {step} AS\n\
         SELECT __arc_left.*, COLUMNS(__arc_right.*) AS '{prefix}\\0'\n\
         FROM {t} AS __arc_left\n\
         {join_kw} JOIN {o} AS __arc_right\n  \
           ON {};\n",
        terms.join(" AND ")
    )
}

/// Checks `join-range`'s mode-specific arguments, `by` uniqueness, distinct
/// interval endpoints, and `prefix`.
fn join_range_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let text = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    let mode = text("mode").unwrap_or(RANGE_MODES[0]);
    let mut seen_by = std::collections::HashSet::new();
    for col in string_list(arguments, "by") {
        if !seen_by.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` is in `by` of `{JOIN_RANGE}` twice, in any case, as DuckDB \
                 folds a name"
            )));
        }
    }
    if let Some(prefix) = text("prefix") {
        validate_prefix(JOIN_RANGE, prefix)?;
    }
    match mode {
        "asof" => {
            for forbidden in ["end_column", "range_start", "range_end", "bounds"] {
                if arguments.contains_key(forbidden) {
                    return Err(refused(format!(
                        "`{forbidden}` of `{JOIN_RANGE}` does not apply to `asof` mode"
                    )));
                }
            }
        }
        "between" => {
            for forbidden in ["other_on", "direction", "tolerance", "end_column"] {
                if arguments.contains_key(forbidden) {
                    return Err(refused(format!(
                        "`{forbidden}` of `{JOIN_RANGE}` does not apply to `between` mode"
                    )));
                }
            }
            for needed in ["range_start", "range_end"] {
                if !arguments.contains_key(needed) {
                    return Err(refused(format!(
                        "`{JOIN_RANGE}` in `between` mode needs `{needed}`, and none was given"
                    )));
                }
            }
            if text("range_start").map(str::to_lowercase)
                == text("range_end").map(str::to_lowercase)
            {
                return Err(refused(format!(
                    "`range_start` and `range_end` of `{JOIN_RANGE}` must name different columns"
                )));
            }
        }
        "overlap" => {
            for forbidden in ["other_on", "direction", "tolerance"] {
                if arguments.contains_key(forbidden) {
                    return Err(refused(format!(
                        "`{forbidden}` of `{JOIN_RANGE}` does not apply to `overlap` mode"
                    )));
                }
            }
            for needed in ["end_column", "range_start", "range_end"] {
                if !arguments.contains_key(needed) {
                    return Err(refused(format!(
                        "`{JOIN_RANGE}` in `overlap` mode needs `{needed}`, and none was given"
                    )));
                }
            }
            if text("on").map(str::to_lowercase) == text("end_column").map(str::to_lowercase) {
                return Err(refused(format!(
                    "`on` and `end_column` of `{JOIN_RANGE}` must name different columns"
                )));
            }
            if text("range_start").map(str::to_lowercase)
                == text("range_end").map(str::to_lowercase)
            {
                return Err(refused(format!(
                    "`range_start` and `range_end` of `{JOIN_RANGE}` must name different columns"
                )));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Refuses range-joining a table to itself in any case.
pub(super) fn join_range_reads_checks(
    reads: &Reads,
    _arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let (table, other) = (reads.one("table"), reads.one("other"));
    if table.to_lowercase() == other.to_lowercase() {
        return Err(refused(format!(
            "`{JOIN_RANGE}` reads `{other}` as both `table` and `other`; a table is not range-joined \
             to itself"
        )));
    }
    Ok(())
}

/// The string similarity and edit-distance metrics [`JOIN_FUZZY`] supports.
const FUZZY_METRICS: [&str; 5] = [
    "jaro_winkler",
    "jaro",
    "jaccard",
    "levenshtein",
    "damerau_levenshtein",
];

/// The join kinds [`JOIN_FUZZY`] supports.
const FUZZY_JOIN_KINDS: [&str; 2] = ["inner", "left"];

/// The `parameters` schema of [`JOIN_FUZZY`]. Closed to any other key.
fn join_fuzzy_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["left_column", "threshold"],
        "properties": {
            "left_column": {
                "type": "string",
                "description": "The text column of `table` compared approximately against `other`.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "right_column": {
                "type": "string",
                "description": "The text column of `other` compared against `left_column`; defaults to `left_column`.",
                "x-kind": "column",
                "x-of": ["other"],
            },
            "metric": {
                "type": "string",
                "enum": FUZZY_METRICS,
                "default": FUZZY_METRICS[0],
                "description": "Similarity or edit-distance measure: `jaro_winkler` (default), `jaro` or `jaccard` \
                    (higher is better, threshold in `[0, 1]`), or `levenshtein` or `damerau_levenshtein` \
                    (lower is better, non-negative integer maximum edits).",
            },
            "threshold": {
                "type": "number",
                "description": "Minimum similarity (`0` to `1`) for similarity metrics, or maximum integer edit distance (`>= 0`) \
                    for `levenshtein` and `damerau_levenshtein`.",
            },
            "kind": {
                "type": "string",
                "enum": FUZZY_JOIN_KINDS,
                "default": FUZZY_JOIN_KINDS[0],
                "description": "Which rows to keep: `inner` (default) keeps only matching pairs, \
                    and `left` keeps every row of `table` with nulls where no row of `other` matches.",
            },
            "normalise": {
                "type": "boolean",
                "default": true,
                "description": "Whether to trim, lower-case and strip accents (`lower(strip_accents(trim(...)))`) \
                    before scoring (`true`, default) or compare text verbatim (`false`).",
            },
            "block_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Optional exact-match blocking columns present in both `table` and `other` that must be equal \
                    before computing string similarity.",
            },
            "best_only": {
                "type": "boolean",
                "default": false,
                "description": "When `true`, keep only the single best-scoring match per row of `table` \
                    (still preserving unmatched rows under `left` join).",
            },
            "score_column": {
                "type": "string",
                "description": "Optional new column name recording the computed similarity score or edit distance; \
                    a name colliding with an existing output column fails the run.",
                "x-kind": "column",
                "x-new": true,
            },
            "prefix": {
                "type": "string",
                "description": "What each column of `other` is renamed with, put before its name; `<other>_` by default. \
                    A prefix that is empty or holds a `\\` or a control character is refused.",
            }
        },
    })
}

/// Returns `(duckdb_function_name, is_similarity)` for a `join-fuzzy` metric.
fn fuzzy_metric_spec(metric: &str) -> (&'static str, bool) {
    match metric {
        "jaro_winkler" => ("jaro_winkler_similarity", true),
        "jaro" => ("jaro_similarity", true),
        "jaccard" => ("jaccard", true),
        "levenshtein" => ("levenshtein", false),
        "damerau_levenshtein" => ("damerau_levenshtein", false),
        _ => ("jaro_winkler_similarity", true),
    }
}

/// Formats a numeric JSON value cleanly for SQL output.
pub(super) fn format_sql_number(v: &serde_json::Value) -> String {
    if let Some(i) = v.as_i64() {
        i.to_string()
    } else if let Some(u) = v.as_u64() {
        u.to_string()
    } else if let Some(f) = v.as_f64() {
        if f.fract() == 0.0 && f.abs() < 1e15 {
            format!("{:.1}", f)
        } else {
            f.to_string()
        }
    } else {
        v.to_string()
    }
}

/// The SQL step of [`JOIN_FUZZY`].
fn join_fuzzy_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let other = recording.reads.one("other");
    let (t, o) = (from_ident(recording.on), from_ident(other));
    let left_col = recording.column("left_column");
    let right_col = column_ident(
        recording
            .arguments
            .get("right_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_else(|| recording.text("left_column")),
    );
    let metric = recording
        .arguments
        .get("metric")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(FUZZY_METRICS[0]);
    let (func, is_similarity) = fuzzy_metric_spec(metric);
    let threshold = &recording.arguments["threshold"];
    let thresh_sql = if is_similarity {
        format_sql_number(threshold)
    } else {
        let int_val = threshold
            .as_i64()
            .or_else(|| threshold.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| threshold.as_f64().map(|f| f as i64))
            .unwrap_or(0);
        int_val.to_string()
    };
    let kind = recording
        .arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(FUZZY_JOIN_KINDS[0]);
    let join_kw = kind.to_ascii_uppercase();
    let normalise = recording
        .arguments
        .get("normalise")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let block_by = string_list(recording.arguments, "block_by");
    let best_only = recording
        .arguments
        .get("best_only")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let score_column = recording
        .arguments
        .get("score_column")
        .and_then(serde_json::Value::as_str)
        .map(column_ident);
    let prefix = join_prefix(recording.arguments.get("prefix"), other);

    let norm = |alias: &str, col: &str| {
        if normalise {
            format!("lower(strip_accents(trim(CAST({alias}.{col} AS VARCHAR))))")
        } else {
            format!("CAST({alias}.{col} AS VARCHAR)")
        }
    };
    let score_expr = format!(
        "{func}({}, {})",
        norm("__arc_left", &left_col),
        norm("__arc_right", &right_col)
    );
    let cmp_op = if is_similarity { ">=" } else { "<=" };

    let mut on_terms = by_equalities(&block_by, "__arc_left", "__arc_right");
    on_terms.push(format!(
        "__arc_left.{left_col} IS NOT NULL AND __arc_right.{right_col} IS NOT NULL"
    ));
    on_terms.push(format!("{score_expr} {cmp_op} {thresh_sql}"));

    let score_select = if score_column.is_some() {
        format!(
            ", CASE WHEN __arc_left.{left_col} IS NOT NULL AND __arc_right.{right_col} IS NOT NULL THEN {score_expr} ELSE NULL END AS __arc_score"
        )
    } else {
        String::new()
    };

    let query = if best_only {
        let dir = if is_similarity { "DESC" } else { "ASC" };
        format!(
            "WITH __arc_left AS (\n  \
               SELECT *, row_number() OVER () AS __arc_lid\n  \
               FROM {t}\n\
             ),\n\
             __arc_right AS (\n  \
               SELECT *, row_number() OVER () AS __arc_rid\n  \
               FROM {o}\n\
             )\n\
             SELECT __arc_left.* EXCLUDE (__arc_lid), COLUMNS(__arc_right.* EXCLUDE (__arc_rid)) AS '{prefix}\\0'{score_select}\n\
             FROM __arc_left\n\
             {join_kw} JOIN __arc_right\n  \
               ON {}\n\
             QUALIFY row_number() OVER (PARTITION BY __arc_left.__arc_lid ORDER BY {score_expr} {dir} NULLS LAST, __arc_right.__arc_rid ASC) = 1",
            on_terms.join(" AND ")
        )
    } else {
        format!(
            "SELECT __arc_left.*, COLUMNS(__arc_right.*) AS '{prefix}\\0'{score_select}\n\
             FROM {t} AS __arc_left\n\
             {join_kw} JOIN {o} AS __arc_right\n  \
               ON {}",
            on_terms.join(" AND ")
        )
    };

    let guard = if best_only {
        refuse_working_columns(
            JOIN_FUZZY,
            &[(recording.on, &["__arc_lid"]), (other, &["__arc_rid"])],
        )
    } else {
        String::new()
    };
    if let Some(score_col) = score_column {
        format!(
            "BEGIN TRANSACTION;\n\
             {guard}CREATE OR REPLACE TABLE {step} AS\n\
             {query};\n\
             ALTER TABLE {step} RENAME COLUMN __arc_score TO {score_col};\n\
             COMMIT;\n"
        )
    } else {
        format!("{guard}CREATE OR REPLACE TABLE {step} AS\n{query};\n")
    }
}

/// Checks `join-fuzzy`'s threshold bounds for the chosen metric, `block_by`
/// uniqueness, and `prefix`.
fn join_fuzzy_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let metric = arguments
        .get("metric")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(FUZZY_METRICS[0]);
    let (_, is_similarity) = fuzzy_metric_spec(metric);
    if let Some(threshold) = arguments.get("threshold") {
        let Some(val) = threshold.as_f64() else {
            return Err(refused(format!(
                "the argument `threshold` of `{JOIN_FUZZY}` must be a finite number"
            )));
        };
        if !val.is_finite() {
            return Err(refused(format!(
                "the argument `threshold` of `{JOIN_FUZZY}` must be a finite number"
            )));
        }
        if is_similarity {
            if !(0.0..=1.0).contains(&val) {
                return Err(refused(format!(
                    "`threshold` of `{JOIN_FUZZY}` for similarity metric `{metric}` must be \
                     between 0 and 1, not {threshold}"
                )));
            }
        } else {
            let is_nonneg_int = threshold.as_i64().is_some_and(|n| n >= 0)
                || threshold.as_u64().is_some()
                || (val >= 0.0 && val.fract() == 0.0 && val <= i64::MAX as f64);
            if !is_nonneg_int {
                return Err(refused(format!(
                    "`threshold` of `{JOIN_FUZZY}` for edit-distance metric `{metric}` must be a \
                     non-negative integer, not {threshold}"
                )));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for col in string_list(arguments, "block_by") {
        if !seen.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` is in `block_by` of `{JOIN_FUZZY}` twice, in any case, as \
                 DuckDB folds a name"
            )));
        }
    }
    if let Some(prefix) = arguments.get("prefix").and_then(serde_json::Value::as_str) {
        validate_prefix(JOIN_FUZZY, prefix)?;
    }
    Ok(())
}

/// Refuses fuzzy-joining a table to itself in any case.
pub(super) fn join_fuzzy_reads_checks(
    reads: &Reads,
    _arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let (table, other) = (reads.one("table"), reads.one("other"));
    if table.to_lowercase() == other.to_lowercase() {
        return Err(refused(format!(
            "`{JOIN_FUZZY}` reads `{other}` as both `table` and `other`; a table is not \
             fuzzy-joined to itself"
        )));
    }
    Ok(())
}

/// The `parameters` schema of [`GROUP_MATCHES`]. Closed to any other key.
fn group_matches_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["left_column", "right_column"],
        "properties": {
            "left_column": {
                "type": "string",
                "description": "First record-id column of each matched pair in `table`.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "right_column": {
                "type": "string",
                "description": "Second record-id column of each matched pair in `table`.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "id_column": {
                "type": "string",
                "default": "id",
                "description": "Name of the record-id column in the output table; `id` by default.",
                "x-kind": "column",
                "x-new": true,
            },
            "group_column": {
                "type": "string",
                "default": "group_id",
                "description": "Name of the cluster-id column in the output table (the least record id reachable from each record); `group_id` by default.",
                "x-kind": "column",
                "x-new": true,
            },
            "node_column": {
                "type": "string",
                "description": "Record-id column in the optional `nodes` table; required when `nodes` is read and refused otherwise.",
                "x-kind": "column",
                "x-of": ["nodes"],
            }
        },
    })
}

/// The SQL step of [`GROUP_MATCHES`]: computes undirected connected components
/// with `WITH RECURSIVE ... USING KEY`, keeping one row per record (`O(V)`
/// working state) while propagating the minimum reachable id across edges.
fn group_matches_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let t = from_ident(recording.on);
    let left = recording.column("left_column");
    let right = recording.column("right_column");
    let id_col = column_ident(
        recording
            .arguments
            .get("id_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("id"),
    );
    let group_col = column_ident(
        recording
            .arguments
            .get("group_column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("group_id"),
    );
    let nodes_union = match recording.reads.maybe_one("nodes") {
        Some(nodes_tbl) => {
            let n = from_ident(nodes_tbl);
            let node_col = recording.column("node_column");
            format!(
                "\n    UNION\n    SELECT {node_col} AS __arc_id FROM {n} WHERE {node_col} IS NOT NULL"
            )
        }
        None => String::new(),
    };
    format!(
        "CREATE OR REPLACE TABLE {step} AS\n\
         WITH RECURSIVE\n  \
           __arc_edges AS (\n    \
             SELECT {left} AS __arc_a, {right} AS __arc_b FROM {t} WHERE {left} IS NOT NULL AND {right} IS NOT NULL\n    \
             UNION\n    \
             SELECT {right} AS __arc_a, {left} AS __arc_b FROM {t} WHERE {left} IS NOT NULL AND {right} IS NOT NULL\n  \
           ),\n  \
           __arc_nodes AS (\n    \
             SELECT __arc_a AS __arc_id FROM __arc_edges{nodes_union}\n  \
           ),\n  \
           __arc_reach(__arc_id, __arc_group) USING KEY (__arc_id) AS (\n    \
             SELECT __arc_id, __arc_id FROM __arc_nodes\n    \
             UNION\n    \
             SELECT e.__arc_b, min(r.__arc_group)\n    \
             FROM __arc_reach AS r\n    \
             JOIN __arc_edges AS e ON e.__arc_a = r.__arc_id\n    \
             JOIN recurring.__arc_reach AS cur ON cur.__arc_id = e.__arc_b\n    \
             WHERE r.__arc_group < cur.__arc_group\n    \
             GROUP BY e.__arc_b\n  \
           )\n\
         SELECT __arc_id AS {id_col}, __arc_group AS {group_col}\n\
         FROM __arc_reach\n\
         ORDER BY __arc_id;\n"
    )
}

/// Checks that `left_column` differs from `right_column` and `id_column`
/// differs from `group_column`.
fn group_matches_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let text = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    if let (Some(l), Some(r)) = (text("left_column"), text("right_column"))
        && l.to_lowercase() == r.to_lowercase()
    {
        return Err(refused(format!(
            "`left_column` and `right_column` of `{GROUP_MATCHES}` must name different columns"
        )));
    }
    let id_col = text("id_column").unwrap_or("id");
    let group_col = text("group_column").unwrap_or("group_id");
    if id_col.to_lowercase() == group_col.to_lowercase() {
        return Err(refused(format!(
            "`id_column` and `group_column` of `{GROUP_MATCHES}` must name different output columns"
        )));
    }
    Ok(())
}

/// Requires `node_column` exactly when the optional `nodes` table role is read.
pub(super) fn group_matches_reads_checks(
    reads: &Reads,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let has_nodes = reads.maybe_one("nodes").is_some();
    let has_node_col = arguments.contains_key("node_column");
    if has_nodes && !has_node_col {
        return Err(refused(format!(
            "`{GROUP_MATCHES}` needs `node_column` when reading the `nodes` table role"
        )));
    }
    if !has_nodes && has_node_col {
        return Err(refused(format!(
            "`node_column` of `{GROUP_MATCHES}` requires reading the `nodes` table role"
        )));
    }
    Ok(())
}

/// The merge modes [`MERGE_TABLES`] supports.
const MERGE_MODES: [&str; 6] = [
    "upsert",
    "update_only",
    "insert_new",
    "sync_flag",
    "replace_slice",
    "history",
];

/// The `parameters` schema of [`MERGE_TABLES`]. Closed to any other key.
fn merge_tables_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": MERGE_MODES,
                "default": MERGE_MODES[0],
                "description": "Merge strategy: `upsert` (default, update matched keys and insert new keys), \
                    `update_only` (update matched keys only), `insert_new` (insert new keys only), \
                    `sync_flag` (insert, update or delete by a flag column on `other`), \
                    `replace_slice` (delete target rows in the partitions or range covered by `other` and insert `other`), \
                    or `history` (slowly changing dimension Type 2 closing changed open versions and inserting new ones).",
            },
            "keys": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Key columns matching rows between `table` and `other`. Required for every mode except `replace_slice` (where it is refused). \
                    Duplicate non-null keys in `other` fail the run; incoming rows in `other` whose key is NULL are ignored.",
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Non-key columns to update (optional in `upsert`, `update_only`, `sync_flag`; omitted updates all columns by name) \
                    or tracked attributes whose change opens a new version (required in `history`). Refused in `insert_new` and `replace_slice`.",
            },
            "flag_column": {
                "type": "string",
                "description": "Column in `other` naming the sync action per row; required for `sync_flag` and refused otherwise.",
                "x-kind": "column",
                "x-of": ["other"],
            },
            "insert_flag": {
                "type": "string",
                "default": "I",
                "description": "Flag value in `flag_column` meaning insert (`I` by default); applies only to `sync_flag`.",
            },
            "update_flag": {
                "type": "string",
                "default": "U",
                "description": "Flag value in `flag_column` meaning update (`U` by default); applies only to `sync_flag`.",
            },
            "delete_flag": {
                "type": "string",
                "default": "D",
                "description": "Flag value in `flag_column` meaning delete (`D` by default); applies only to `sync_flag`.",
            },
            "slice_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "Partition columns whose values present in `other` (including NULL) are replaced in `replace_slice` mode; \
                    mutually exclusive with `range_column` and refused for other modes.",
            },
            "range_column": {
                "type": "string",
                "description": "Ordered column whose `[min, max]` span in `other` is replaced in `replace_slice` mode; \
                    mutually exclusive with `slice_by` and refused for other modes.",
                "x-kind": "column",
                "x-of": ["table", "other"],
            },
            "effective_at": {
                "type": "string",
                "description": "SQL expression for the effective date or timestamp closing changed rows and opening new versions in `history` mode; \
                    required for `history` and refused otherwise. A NULL for a new or changed row fails the run before \
                    anything is written; an unchanged row, or one with a NULL key, is not checked.",
                "x-kind": "expression",
            },
            "valid_from_column": {
                "type": "string",
                "default": "valid_from",
                "description": "Validity start column in `table` for `history` mode (`valid_from` by default); refused otherwise.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "valid_to_column": {
                "type": "string",
                "default": "valid_to",
                "description": "Validity end column in `table` (`NULL` for current open rows) for `history` mode (`valid_to` by default); refused otherwise.",
                "x-kind": "column",
                "x-of": ["table"],
            }
        },
    })
}

/// Escapes a string literal for SQL single-quoted contexts.
pub(super) fn sql_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The SQL step of [`MERGE_TABLES`].
fn merge_tables_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let (t, o) = (
        from_ident(recording.on),
        from_ident(recording.reads.one("other")),
    );
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(MERGE_MODES[0]);

    if mode == "replace_slice" {
        let delete_sql = if let Some(range_raw) = recording
            .arguments
            .get("range_column")
            .and_then(serde_json::Value::as_str)
        {
            let rc = column_ident(range_raw);
            format!(
                "DELETE FROM {step} AS __arc_target\n\
                 WHERE __arc_target.{rc} BETWEEN (SELECT min({rc}) FROM {o}) AND (SELECT max({rc}) FROM {o});"
            )
        } else {
            let slice_cols: Vec<String> = string_list(recording.arguments, "slice_by")
                .into_iter()
                .map(column_ident)
                .collect();
            let pred = slice_cols
                .iter()
                .map(|c| format!("__arc_source.{c} IS NOT DISTINCT FROM __arc_target.{c}"))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!(
                "DELETE FROM {step} AS __arc_target\n\
                 WHERE EXISTS (SELECT 1 FROM {o} AS __arc_source WHERE {pred});"
            )
        };
        return format!(
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE {step} AS SELECT * FROM {t};\n\
             {delete_sql}\n\
             INSERT INTO {step} BY NAME SELECT * FROM {o};\n\
             COMMIT;\n"
        );
    }

    let keys: Vec<String> = string_list(recording.arguments, "keys")
        .into_iter()
        .map(column_ident)
        .collect();
    let cols: Vec<String> = string_list(recording.arguments, "columns")
        .into_iter()
        .map(column_ident)
        .collect();
    let keys_csv = keys.join(", ");
    let not_null_keys = keys
        .iter()
        .map(|k| format!("{k} IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let src_not_null_keys = keys
        .iter()
        .map(|k| format!("__arc_source.{k} IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let key_eq = keys
        .iter()
        .map(|k| format!("__arc_target.{k} = __arc_source.{k}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let dup_guard = format!(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM {o} WHERE {not_null_keys} GROUP BY {keys_csv} HAVING count(*) > 1) \
         THEN error('merge-tables: duplicate keys in other') END;"
    );

    if mode == "history" {
        let eff = recording.text("effective_at");
        let vf = column_ident(
            recording
                .arguments
                .get("valid_from_column")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("valid_from"),
        );
        let vt = column_ident(
            recording
                .arguments
                .get("valid_to_column")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("valid_to"),
        );
        let src_cols = cols
            .iter()
            .map(|c| format!("__arc_source.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let distinct_cmp = if cols.len() == 1 {
            format!(
                "__arc_target.{} IS DISTINCT FROM __arc_source.{}",
                cols[0], cols[0]
            )
        } else {
            let lhs = cols
                .iter()
                .map(|c| format!("__arc_target.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({lhs}) IS DISTINCT FROM ({src_cols})")
        };
        let cur_key_eq = keys
            .iter()
            .map(|k| format!("__arc_cur.{k} = __arc_source.{k}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let cur_not_distinct = if cols.len() == 1 {
            format!(
                "__arc_cur.{} IS NOT DISTINCT FROM __arc_source.{}",
                cols[0], cols[0]
            )
        } else {
            let lhs = cols
                .iter()
                .map(|c| format!("__arc_cur.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({lhs}) IS NOT DISTINCT FROM ({src_cols})")
        };
        // The incoming rows that open a version, read from `table` before anything is
        // written. A NULL date would leave the version it should close open.
        let date_guard = format!(
            "SELECT CASE WHEN EXISTS (\n  \
               SELECT 1 FROM {o} AS __arc_source\n  \
               WHERE {src_not_null_keys}\n    \
                 AND NOT EXISTS (\n      \
                   SELECT 1 FROM {t} AS __arc_cur\n      \
                   WHERE __arc_cur.{vt} IS NULL\n        \
                     AND {cur_key_eq}\n        \
                     AND ({cur_not_distinct})\n    \
                 )\n    \
                 AND ({eff}) IS NULL\n\
             ) THEN error('merge-tables: effective_at is NULL for a new or changed row') END;"
        );
        return format!(
            "BEGIN TRANSACTION;\n\
             {dup_guard}\n\
             {date_guard}\n\
             CREATE OR REPLACE TABLE {step} AS SELECT * FROM {t};\n\
             UPDATE {step} AS __arc_target\n\
             SET {vt} = {eff}\n\
             FROM {o} AS __arc_source\n\
             WHERE __arc_target.{vt} IS NULL\n  \
               AND {key_eq}\n  \
               AND ({distinct_cmp});\n\
             INSERT INTO {step} BY NAME\n\
             SELECT __arc_source.*, {eff} AS {vf}, NULL AS {vt}\n\
             FROM {o} AS __arc_source\n\
             WHERE {src_not_null_keys}\n  \
               AND NOT EXISTS (\n    \
                 SELECT 1 FROM {step} AS __arc_cur\n    \
                 WHERE __arc_cur.{vt} IS NULL\n      \
                   AND {cur_key_eq}\n      \
                   AND ({cur_not_distinct})\n  \
               );\n\
             COMMIT;\n"
        );
    }

    let update_clause = if cols.is_empty() {
        "UPDATE BY NAME".to_string()
    } else {
        let sets = cols
            .iter()
            .map(|c| format!("{c} = __arc_source.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("UPDATE SET {sets}")
    };

    if mode == "sync_flag" {
        let flag = recording.column("flag_column");
        let ins = sql_literal(
            recording
                .arguments
                .get("insert_flag")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("I"),
        );
        let upd = sql_literal(
            recording
                .arguments
                .get("update_flag")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("U"),
        );
        let del = sql_literal(
            recording
                .arguments
                .get("delete_flag")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("D"),
        );
        let flag_guard = format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM {o} WHERE {not_null_keys} AND ({flag} IS NULL OR {flag} NOT IN ({ins}, {upd}, {del}))) \
             THEN error('merge-tables: unknown sync flag value') END;"
        );
        return format!(
            "BEGIN TRANSACTION;\n\
             {flag_guard}\n\
             {dup_guard}\n\
             CREATE OR REPLACE TABLE {step} AS SELECT * FROM {t};\n\
             MERGE INTO {step} AS __arc_target\n\
             USING (SELECT * EXCLUDE ({flag}) FROM {o} WHERE {flag} = {upd}) AS __arc_source\n  \
               ON {key_eq}\n\
             WHEN MATCHED THEN {update_clause};\n\
             MERGE INTO {step} AS __arc_target\n\
             USING (SELECT {keys_csv} FROM {o} WHERE {flag} = {del}) AS __arc_source\n  \
               ON {key_eq}\n\
             WHEN MATCHED THEN DELETE;\n\
             MERGE INTO {step} AS __arc_target\n\
             USING (SELECT * EXCLUDE ({flag}) FROM {o} WHERE {flag} = {ins} AND {not_null_keys}) AS __arc_source\n  \
               ON {key_eq}\n\
             WHEN NOT MATCHED THEN INSERT BY NAME;\n\
             COMMIT;\n"
        );
    }

    let merge_body = match mode {
        "update_only" => format!(
            "MERGE INTO {step} AS __arc_target\n\
             USING {o} AS __arc_source\n  \
               ON {key_eq}\n\
             WHEN MATCHED THEN {update_clause};"
        ),
        "insert_new" => format!(
            "MERGE INTO {step} AS __arc_target\n\
             USING (SELECT * FROM {o} WHERE {not_null_keys}) AS __arc_source\n  \
               ON {key_eq}\n\
             WHEN NOT MATCHED THEN INSERT BY NAME;"
        ),
        _ => format!(
            "MERGE INTO {step} AS __arc_target\n\
             USING (SELECT * FROM {o} WHERE {not_null_keys}) AS __arc_source\n  \
               ON {key_eq}\n\
             WHEN MATCHED THEN {update_clause}\n\
             WHEN NOT MATCHED THEN INSERT BY NAME;"
        ),
    };
    format!(
        "BEGIN TRANSACTION;\n\
         {dup_guard}\n\
         CREATE OR REPLACE TABLE {step} AS SELECT * FROM {t};\n\
         {merge_body}\n\
         COMMIT;\n"
    )
}

/// Checks `merge-tables`' mode-specific arguments, uniqueness, and flag values.
fn merge_tables_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let text = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    let mode = text("mode").unwrap_or(MERGE_MODES[0]);
    let keys = string_list(arguments, "keys");
    let cols = string_list(arguments, "columns");
    let slice_by = string_list(arguments, "slice_by");

    let sync_only = ["flag_column", "insert_flag", "update_flag", "delete_flag"];
    let slice_only = ["slice_by", "range_column"];
    let history_only = ["effective_at", "valid_from_column", "valid_to_column"];

    if mode != "sync_flag" {
        for key in sync_only {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "`{key}` of `{MERGE_TABLES}` applies only to `sync_flag` mode, not `{mode}`"
                )));
            }
        }
    }
    if mode != "replace_slice" {
        for key in slice_only {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "`{key}` of `{MERGE_TABLES}` applies only to `replace_slice` mode, not `{mode}`"
                )));
            }
        }
    }
    if mode != "history" {
        for key in history_only {
            if arguments.contains_key(key) {
                return Err(refused(format!(
                    "`{key}` of `{MERGE_TABLES}` applies only to `history` mode, not `{mode}`"
                )));
            }
        }
    }

    if mode == "replace_slice" {
        if !keys.is_empty() {
            return Err(refused(format!(
                "`keys` of `{MERGE_TABLES}` does not apply to `replace_slice` mode; use `slice_by` or `range_column`"
            )));
        }
        if !cols.is_empty() {
            return Err(refused(format!(
                "`columns` of `{MERGE_TABLES}` does not apply to `replace_slice` mode"
            )));
        }
        let has_slice = !slice_by.is_empty();
        let has_range = arguments.contains_key("range_column");
        if has_slice == has_range {
            return Err(refused(format!(
                "`{MERGE_TABLES}` in `replace_slice` mode needs exactly one of `slice_by` or `range_column`"
            )));
        }
        let mut seen = std::collections::HashSet::new();
        for c in &slice_by {
            if !seen.insert(c.to_lowercase()) {
                return Err(refused(format!(
                    "the column `{c}` is in `slice_by` of `{MERGE_TABLES}` twice, in any case, as DuckDB folds a name"
                )));
            }
        }
        return Ok(());
    }

    if keys.is_empty() {
        return Err(refused(format!(
            "`{MERGE_TABLES}` in `{mode}` mode needs `keys`, and none was given"
        )));
    }
    if mode == "insert_new" && !cols.is_empty() {
        return Err(refused(format!(
            "`columns` of `{MERGE_TABLES}` does not apply to `insert_new` mode"
        )));
    }

    let mut key_set = std::collections::HashSet::new();
    for k in &keys {
        if !key_set.insert(k.to_lowercase()) {
            return Err(refused(format!(
                "the key `{k}` is in `keys` of `{MERGE_TABLES}` twice, in any case, as DuckDB folds a name"
            )));
        }
    }
    let mut col_set = std::collections::HashSet::new();
    for c in &cols {
        let folded = c.to_lowercase();
        if !col_set.insert(folded.clone()) {
            return Err(refused(format!(
                "the column `{c}` is in `columns` of `{MERGE_TABLES}` twice, in any case, as DuckDB folds a name"
            )));
        }
        if key_set.contains(&folded) {
            return Err(refused(format!(
                "the column `{c}` of `{MERGE_TABLES}` is in both `keys` and `columns`"
            )));
        }
    }

    if mode == "sync_flag" {
        let Some(flag_col) = text("flag_column") else {
            return Err(refused(format!(
                "`{MERGE_TABLES}` in `sync_flag` mode needs `flag_column`, and none was given"
            )));
        };
        let flag_folded = flag_col.to_lowercase();
        if key_set.contains(&flag_folded) || col_set.contains(&flag_folded) {
            return Err(refused(format!(
                "`flag_column` `{flag_col}` of `{MERGE_TABLES}` must not appear in `keys` or `columns`"
            )));
        }
        let ins = text("insert_flag").unwrap_or("I");
        let upd = text("update_flag").unwrap_or("U");
        let del = text("delete_flag").unwrap_or("D");
        for (name, val) in [
            ("insert_flag", ins),
            ("update_flag", upd),
            ("delete_flag", del),
        ] {
            if val.is_empty() || val.chars().any(char::is_control) {
                return Err(refused(format!(
                    "`{name}` of `{MERGE_TABLES}` must be non-empty and hold no control characters"
                )));
            }
        }
        if ins == upd || ins == del || upd == del {
            return Err(refused(format!(
                "`insert_flag`, `update_flag` and `delete_flag` of `{MERGE_TABLES}` must be distinct"
            )));
        }
    }

    if mode == "history" {
        if !arguments.contains_key("effective_at") {
            return Err(refused(format!(
                "`{MERGE_TABLES}` in `history` mode needs `effective_at`, and none was given"
            )));
        }
        if cols.is_empty() {
            return Err(refused(format!(
                "`{MERGE_TABLES}` in `history` mode needs `columns` to track for changes, and none was given"
            )));
        }
        let vf = text("valid_from_column").unwrap_or("valid_from");
        let vt = text("valid_to_column").unwrap_or("valid_to");
        if vf.to_lowercase() == vt.to_lowercase() {
            return Err(refused(format!(
                "`valid_from_column` and `valid_to_column` of `{MERGE_TABLES}` must name different columns"
            )));
        }
        for (name, val) in [("valid_from_column", vf), ("valid_to_column", vt)] {
            let folded = val.to_lowercase();
            if key_set.contains(&folded) || col_set.contains(&folded) {
                return Err(refused(format!(
                    "`{name}` `{val}` of `{MERGE_TABLES}` must not appear in `keys` or `columns`"
                )));
            }
        }
    }

    Ok(())
}

/// Refuses merging a table into itself in any case.
pub(super) fn merge_tables_reads_checks(
    reads: &Reads,
    _arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let (table, other) = (reads.one("table"), reads.one("other"));
    if table.to_lowercase() == other.to_lowercase() {
        return Err(refused(format!(
            "`{MERGE_TABLES}` reads `{other}` as both `table` and `other`; a table is not merged \
             into itself"
        )));
    }
    Ok(())
}

/// The per-field survivorship strategies [`PICK_SURVIVOR`] supports.
const SURVIVOR_STRATEGIES: [&str; 12] = [
    "latest", "earliest", "max", "min", "first", "last", "longest", "shortest", "mode", "concat",
    "sum", "avg",
];

/// The `parameters` schema of [`PICK_SURVIVOR`]. Closed to any other key.
fn pick_survivor_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["group_by", "rules"],
        "properties": {
            "group_by": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "Group key column(s) defining each cluster of matched records in `table`.",
            },
            "rules": {
                "type": "array",
                "minItems": 1,
                "description": "Per-field survivorship rules collapsing each group into one value per field.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["column", "strategy"],
                    "properties": {
                        "column": {
                            "type": "string",
                            "description": "Source column in `table` to resolve.",
                            "x-kind": "column",
                            "x-of": ["table"],
                        },
                        "strategy": {
                            "type": "string",
                            "enum": SURVIVOR_STRATEGIES,
                            "description": "How the surviving value is chosen: `latest` (`arg_max`), `earliest` (`arg_min`), \
                                `max`, `min`, `first`, `last`, `longest`, `shortest`, `mode`, `concat` (`string_agg` distinct), \
                                `sum`, or `avg`.",
                        },
                        "as": {
                            "type": "string",
                            "description": "Optional output column name; defaults to `column`.",
                            "x-kind": "column",
                            "x-new": true,
                        },
                        "order_by": {
                            "type": "string",
                            "description": "Ordering expression for `latest`, `earliest`, `first` or `last` (required via `order_by` or `default_order_by`); \
                                refused for other strategies.",
                            "x-kind": "expression",
                        },
                        "ignore_nulls": {
                            "type": "boolean",
                            "default": true,
                            "description": "When `true` (default), ignores NULL values via `FILTER (WHERE <col> IS NOT NULL)` so a newer NULL does not overwrite a known value. \
                                When `false`, `latest`/`earliest` use `arg_max_null`/`arg_min_null`; refused for `longest`/`shortest`.",
                        },
                        "separator": {
                            "type": "string",
                            "default": ", ",
                            "description": "Delimiter for `concat` (`, ` by default); refused for other strategies.",
                        }
                    }
                }
            },
            "default_order_by": {
                "type": "string",
                "description": "Default ordering expression used by `latest`, `earliest`, `first` and `last` rules that omit their own `order_by`.",
                "x-kind": "expression",
            },
            "count_column": {
                "type": "string",
                "description": "Optional output column name holding `count(*)`, the number of records merged into each survivor.",
                "x-kind": "column",
                "x-new": true,
            }
        },
    })
}

/// The SQL step of [`PICK_SURVIVOR`].
fn pick_survivor_sql(recording: &Recording) -> String {
    let step = quote_ident(recording.name);
    let t = from_ident(recording.on);
    let group_by = string_list(recording.arguments, "group_by");
    let default_order = recording
        .arguments
        .get("default_order_by")
        .and_then(serde_json::Value::as_str);

    let mut select_items: Vec<String> = group_by.iter().map(|c| column_ident(c)).collect();
    let group_positions = (1..=group_by.len())
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");

    for rule in recording
        .arguments
        .get("rules")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let raw_col = rule["column"].as_str().unwrap_or_default();
        let col = column_ident(raw_col);
        let strategy = rule["strategy"].as_str().unwrap_or_default();
        let out_col = column_ident(rule["as"].as_str().unwrap_or(raw_col));
        let ord = rule["order_by"].as_str().or(default_order);
        let ignore_nulls = rule["ignore_nulls"].as_bool().unwrap_or(true);
        let filter = if ignore_nulls {
            format!(" FILTER (WHERE {col} IS NOT NULL)")
        } else {
            String::new()
        };
        let expr = match strategy {
            "latest" => {
                if ignore_nulls {
                    format!("arg_max({col}, {}){filter}", ord.unwrap_or_default())
                } else {
                    format!("arg_max_null({col}, {})", ord.unwrap_or_default())
                }
            }
            "earliest" => {
                if ignore_nulls {
                    format!("arg_min({col}, {}){filter}", ord.unwrap_or_default())
                } else {
                    format!("arg_min_null({col}, {})", ord.unwrap_or_default())
                }
            }
            "max" => format!("max({col}){filter}"),
            "min" => format!("min({col}){filter}"),
            "first" => match ord {
                Some(o) => format!("first({col} ORDER BY {o}){filter}"),
                None => format!("first({col}){filter}"),
            },
            "last" => match ord {
                Some(o) => format!("last({col} ORDER BY {o}){filter}"),
                None => format!("last({col}){filter}"),
            },
            "longest" => format!("arg_max({col}, length(CAST({col} AS VARCHAR))){filter}"),
            "shortest" => format!("arg_min({col}, length(CAST({col} AS VARCHAR))){filter}"),
            "mode" => format!("mode({col}){filter}"),
            "concat" => {
                let sep = sql_literal(rule["separator"].as_str().unwrap_or(", "));
                format!(
                    "string_agg(DISTINCT CAST({col} AS VARCHAR), {sep} ORDER BY CAST({col} AS VARCHAR)){filter}"
                )
            }
            "sum" => format!("sum({col}){filter}"),
            "avg" => format!("avg({col}){filter}"),
            _ => format!("first({col}){filter}"),
        };
        select_items.push(format!("{expr} AS {out_col}"));
    }

    if let Some(count_col) = recording
        .arguments
        .get("count_column")
        .and_then(serde_json::Value::as_str)
    {
        select_items.push(format!("count(*) AS {}", column_ident(count_col)));
    }

    format!(
        "CREATE OR REPLACE TABLE {step} AS\n\
         SELECT {}\n\
         FROM {t}\n\
         GROUP BY {group_positions};\n",
        select_items.join(",\n       ")
    )
}

/// Checks `pick-survivor`'s `group_by` uniqueness, per-rule strategy
/// requirements (`order_by`, `separator`), and output column uniqueness.
fn pick_survivor_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let default_order = arguments
        .get("default_order_by")
        .and_then(serde_json::Value::as_str);
    let mut out_names = std::collections::HashSet::new();
    for g in string_list(arguments, "group_by") {
        if !out_names.insert(g.to_lowercase()) {
            return Err(refused(format!(
                "the column `{g}` is in `group_by` of `{PICK_SURVIVOR}` twice, in any case, as \
                 DuckDB folds a name"
            )));
        }
    }
    for (idx, rule) in arguments
        .get("rules")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let raw_col = rule["column"].as_str().unwrap_or_default();
        let strategy = rule["strategy"].as_str().unwrap_or_default();
        let out_name = rule["as"].as_str().unwrap_or(raw_col);
        let has_rule_order = rule.get("order_by").is_some();
        let has_sep = rule.get("separator").is_some();

        if matches!(strategy, "latest" | "earliest" | "first" | "last")
            && !has_rule_order
            && default_order.is_none()
        {
            return Err(refused(format!(
                "`rules[{idx}]` of `{PICK_SURVIVOR}` uses `{strategy}`, which needs `order_by` or `default_order_by`"
            )));
        }
        if rule["ignore_nulls"].as_bool() == Some(false)
            && matches!(strategy, "longest" | "shortest")
        {
            return Err(refused(format!(
                "`rules[{idx}].ignore_nulls` of `{PICK_SURVIVOR}` cannot be `false` for `{strategy}` \
                 because `length(NULL)` is NULL"
            )));
        }
        if has_rule_order && !matches!(strategy, "latest" | "earliest" | "first" | "last") {
            return Err(refused(format!(
                "`rules[{idx}].order_by` of `{PICK_SURVIVOR}` applies only to `latest`, `earliest`, `first` or `last`, not `{strategy}`"
            )));
        }
        if has_sep {
            if strategy != "concat" {
                return Err(refused(format!(
                    "`rules[{idx}].separator` of `{PICK_SURVIVOR}` applies only to `concat`, not `{strategy}`"
                )));
            }
            if rule["separator"]
                .as_str()
                .is_some_and(|s| s.chars().any(char::is_control))
            {
                return Err(refused(format!(
                    "`rules[{idx}].separator` of `{PICK_SURVIVOR}` must not hold control characters"
                )));
            }
        }
        if !out_names.insert(out_name.to_lowercase()) {
            return Err(refused(format!(
                "output column `{out_name}` of `{PICK_SURVIVOR}` (`rules[{idx}]`) collides with \
                 another output column"
            )));
        }
    }
    if let Some(count_col) = arguments
        .get("count_column")
        .and_then(serde_json::Value::as_str)
        && !out_names.insert(count_col.to_lowercase())
    {
        return Err(refused(format!(
            "`count_column` `{count_col}` of `{PICK_SURVIVOR}` collides with another output column"
        )));
    }
    Ok(())
}
