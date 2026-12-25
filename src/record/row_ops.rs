//! Catalogue operations on a table's rows: `filter-rows`, `sort-rows`,
//! `summarise-rows`, `dedupe-rows`, `limit-rows`, `sample-rows`, `number-rows`,
//! `fill-rows`, `expand-rows` and `patch-rows`.

use super::*;

/// The long name of the filter operation. The one place the name is written, so
/// renaming the operation is a change to this line alone.
pub(super) const FILTER_ROWS: &str = "filter-rows";

/// The long name of the sort operation. The one place the name is written, as
/// [`FILTER_ROWS`] is. The operation is called `sort-rows` though its argument's
/// field reads `order by`: the verb comes first, the clause is what it writes.
pub(super) const SORT_ROWS: &str = "sort-rows";

/// The long name of the operation that summarises the rows of a table, in groups
/// or as a whole, written once as [`FILTER_ROWS`] is.
pub(super) const SUMMARISE_ROWS: &str = "summarise-rows";

/// The long name of the operation that keeps one row of each set of duplicates,
/// written once as [`FILTER_ROWS`] is.
pub(super) const DEDUPE_ROWS: &str = "dedupe-rows";

/// The long name of the operation that keeps a given number of a table's rows,
/// the first in an order or as they come, written once as [`FILTER_ROWS`] is.
pub(super) const LIMIT_ROWS: &str = "limit-rows";

/// The long name of the operation that samples rows or labels a train/test
/// split, written once as [`FILTER_ROWS`] is.
pub(super) const SAMPLE_ROWS: &str = "sample-rows";

/// The long name of the operation that numbers or ranks rows, written once as
/// [`FILTER_ROWS`] is.
pub(super) const NUMBER_ROWS: &str = "number-rows";

/// The long name of the operation that fills missing values down or up across
/// rows (or blanks out repeated values), written once as [`FILTER_ROWS`] is.
pub(super) const FILL_ROWS: &str = "fill-rows";

/// The long name of the operation that expands each row into several rows from
/// a list column, delimited text or a range, written once as [`FILTER_ROWS`] is.
pub(super) const EXPAND_ROWS: &str = "expand-rows";

/// The long name of the operation that applies a patch table joined on key
/// columns, written once as [`FILTER_ROWS`] is.
pub(super) const PATCH_ROWS: &str = "patch-rows";

pub(super) const FILTER_ROWS_OP: Operation = Operation {
    long_name: FILTER_ROWS,
    stage: Stage::Shape,
    summary: "Keeps the rows of a table for which a SQL condition holds.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are kept.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column the condition is on; the condition may name others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: filter_rows_parameters,
    sql: filter_rows_sql,
    recognised: Some(filter_rows_recognised),
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SORT_ROWS_OP: Operation = Operation {
    long_name: SORT_ROWS,
    stage: Stage::Shape,
    summary: "Orders the rows of a table by a SQL `ORDER BY` clause.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are ordered.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column the order is by; the order may name others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: sort_rows_parameters,
    sql: sort_rows_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SUMMARISE_ROWS_OP: Operation = Operation {
    long_name: SUMMARISE_ROWS,
    stage: Stage::Shape,
    summary: "Summarises the rows of a table with SQL aggregates, one row for each group or one for the whole table.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are summarised.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column the rows are grouped by or summarised over, which `group_by` or `aggregates` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: summarise_rows_parameters,
    sql: summarise_rows_sql,
    recognised: None,
    checks: Some(summarise_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const DEDUPE_ROWS_OP: Operation = Operation {
    long_name: DEDUPE_ROWS,
    stage: Stage::Shape,
    summary: "Keeps one row of each set of duplicates in a table: one of each set of identical rows, or the first in an order of each key's rows.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose duplicate rows are dropped.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column the rows are told apart by, which `key` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: dedupe_rows_parameters,
    sql: dedupe_rows_sql,
    recognised: None,
    checks: Some(dedupe_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const LIMIT_ROWS_OP: Operation = Operation {
    long_name: LIMIT_ROWS,
    stage: Stage::Shape,
    summary: "Keeps or skips a given number of the rows of a table, in a SQL `ORDER BY` order or as they come.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are kept or skipped.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column the rows are ordered by, which `order_by` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: limit_rows_parameters,
    sql: limit_rows_sql,
    recognised: None,
    checks: Some(limit_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SAMPLE_ROWS_OP: Operation = Operation {
    long_name: SAMPLE_ROWS,
    stage: Stage::Shape,
    summary: "Takes a random or stratified sample of rows from a table, or adds a column labelling rows into training, validation and test splits.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are sampled or split.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column the sample or split may stratify by, which `stratify_by` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: sample_rows_parameters,
    sql: sample_rows_sql,
    recognised: None,
    checks: Some(sample_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const NUMBER_ROWS_OP: Operation = Operation {
    long_name: NUMBER_ROWS,
    stage: Stage::Shape,
    summary: "Adds a column numbering or ranking the rows of a table, in order or within groups.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are numbered or ranked.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column the rows are ordered or grouped by, which `order_by` or `partition_by` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: number_rows_parameters,
    sql: number_rows_sql,
    recognised: None,
    checks: Some(number_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const FILL_ROWS_OP: Operation = Operation {
    long_name: FILL_ROWS,
    stage: Stage::Shape,
    summary: "Fills missing values down or up across rows, or blanks out repeated values, in order or within groups.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are filled or blanked.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column to fill or blank, which `columns` names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: fill_rows_parameters,
    sql: fill_rows_sql,
    recognised: None,
    checks: Some(fill_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const EXPAND_ROWS_OP: Operation = Operation {
    long_name: EXPAND_ROWS,
    stage: Stage::Shape,
    summary: "Expands each row into several rows from a list column, delimited text or a per-row range.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are expanded.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A list or delimited text column to expand, which `column` names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: expand_rows_parameters,
    sql: expand_rows_sql,
    recognised: None,
    checks: Some(expand_rows_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const PATCH_ROWS_OP: Operation = Operation {
    long_name: PATCH_ROWS,
    stage: Stage::Shape,
    summary: "Applies a patch table joined on key columns to update cells, overwrite cells including nulls, delete rows or insert new rows.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose rows are patched.",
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
            name: "patch",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The patch table holding edits keyed by `keys`.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: patch_rows_parameters,
    sql: patch_rows_sql,
    recognised: None,
    checks: Some(patch_rows_checks),
    reads_checks: Some(patch_rows_reads_checks),
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

/// The `parameters` schema of [`FILTER_ROWS`]: one required string, `where`.
/// Closed to any other key, as an operator's `with:` schema is.
///
/// `where` is annotated rather than constrained. `x-kind` says what the value
/// is, and `x-comparisons` lists the comparisons offered by word; a JSON Schema
/// reader that does not know a key passes over it. The condition is recorded as
/// written, so the schema holds no `enum` and no `pattern` that would hold it
/// to the column or to the comparisons listed.
pub(super) fn filter_rows_parameters() -> serde_json::Value {
    let comparisons: Vec<serde_json::Value> = COMPARISONS
        .iter()
        .map(|c| serde_json::json!({ "word": c.word, "sign": c.sign }))
        .collect();
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "where": {
                "type": "string",
                "description": "Rows for which the condition holds are kept. \
                    The condition is any SQL condition on the table, recorded as written; \
                    the comparisons listed are the ones offered by word, not a limit.",
                "x-kind": "condition",
                "x-comparisons": comparisons,
            }
        },
        "required": ["where"],
    })
}

/// The SQL step of [`FILTER_ROWS`]: a table named for the step, holding the rows
/// of the table it is applied to for which the condition holds, made by
/// [`filter_rows_query`].
pub(super) fn filter_rows_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\n{};\n",
        quote_ident(recording.name),
        filter_rows_query(&from_ident(recording.on), recording.text("where")),
    )
}

/// The query a [`FILTER_ROWS`] step makes its table from: every column of the
/// table `from`, written as [`from_ident`] writes a table, and the rows for which
/// `condition` holds. The condition is written as given. [`filter_rows_sql`]
/// writes it into the step, and [`filter_rows_recognised`] asks DuckDB whether a
/// typed statement reads as it.
fn filter_rows_query(from: &str, condition: &str) -> String {
    format!("SELECT *\nFROM {from}\nWHERE {condition}")
}

/// The table and the arguments of [`FILTER_ROWS`], and no other read, when
/// `statement` is a filter of a table: when DuckDB reads it as the query the
/// operation's step writes, [`filter_rows_query`] of the table it reads and of
/// some condition cut from its own text, and reads it as the same query with
/// that condition inside parentheses. `None` when no condition is.
///
/// The table is the one DuckDB's tree names, written back through
/// [`from_ident_on`] as the step writes it, so a statement that reads a schema's
/// table, an alias or a file named in single quotes is not read as the
/// operation, and one that reads `"order"` is, the step writing the name in
/// quotes as the statement did. A file is told apart by its text alone: DuckDB
/// gives `FROM 'orders.csv'` the tree of a table called `orders.csv`, and its
/// text opens with the quote at the location DuckDB gives.
///
/// The condition is not cut out of the tree. DuckDB 2.0 gives a node its start
/// and its length, but the tree holds no node for a parenthesis, so a condition
/// that opens or closes with one would be cut short, and a comment inside it is in
/// no node at all. It is each text
/// [`conditions`] offers, tried in turn, and the first DuckDB reads to the same
/// statement is taken: so the condition is the text as typed, its parentheses,
/// strings and comments kept, and DuckDB decides where a string or a comment
/// ends. Each is tried twice, and taken when DuckDB reads both queries as the
/// statement. Inside parentheses, a candidate that runs on into a clause of its
/// own — `amount > 100 ORDER BY amount DESC`, a `LIMIT`, a `QUALIFY`, a
/// `WINDOW` — does not parse, where bare it would read as the statement it was
/// cut from. Bare, as the step writes it, a candidate whose `)` would close the
/// parentheses it is tried in — `amount > 100) ORDER BY (amount`, cut after a
/// `where` in a comment — does not parse, where inside them the query would
/// read as the statement, its `ORDER BY` included.
fn filter_rows_recognised(statement: &Statement) -> Option<Reading> {
    let from = &statement.tree["statements"][0]["node"]["from_table"];
    let written = from["query_location"]
        .as_u64()
        .and_then(|at| statement.text.as_bytes().get(at as usize));
    if written == Some(&b'\'') {
        return None;
    }
    from["table_name"].as_str().and_then(|on| {
        let from = from_ident_on(&statement.con, on);
        conditions(&statement.text)
            .take_while(|_| !(statement.stopped)())
            .find(|condition| {
                let enclosed = format!("(\n{condition}\n)");
                statement.reads_as(&filter_rows_query(&from, &enclosed))
                    && statement.reads_as(&filter_rows_query(&from, condition))
            })
            .map(|condition| {
                let arguments = [("where".to_string(), condition.into())];
                let reads = serde_json::Map::new();
                (on.to_string(), reads, arguments.into_iter().collect())
            })
    })
}

/// Each text a filter's condition can be in `text`: what follows each `where`,
/// in any case, cut at each `;`, `-` and `/` in it and at its end, and trimmed;
/// shortest first after each `where`, and each `where` in the order it is
/// written. Most are not a condition — a `where` in a name, a string or a
/// comment, a cut inside a string — and DuckDB, not this, says which is: see
/// [`filter_rows_recognised`]. A cut at a `;`, a `--` or a `/*` leaves a
/// statement's closing `;` and a comment after the condition out of it.
fn conditions(text: &str) -> impl Iterator<Item = &str> {
    let starts: Vec<usize> = text
        .to_ascii_lowercase()
        .match_indices("where")
        .map(|(at, keyword)| at + keyword.len())
        .collect();
    starts.into_iter().flat_map(move |start| {
        let after = &text[start..];
        after
            .match_indices([';', '-', '/'])
            .map(|(cut, _)| cut)
            .chain([after.len()])
            .map(move |cut| after[..cut].trim())
    })
}

/// The `parameters` schema of [`SORT_ROWS`]: one required string, `order_by`.
/// Closed to any other key, as [`filter_rows_parameters`] is.
///
/// `order_by` is annotated rather than constrained, and named by its key with no
/// `title`, the way `where` is. `x-kind` says the value is an order, and
/// `x-directions` lists the directions offered by word; a JSON Schema reader that
/// does not know a key passes over it. The order is recorded as written, so the
/// schema holds no `enum` and no `pattern` that would hold it to a column or to
/// the directions listed.
pub(super) fn sort_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "order_by": {
                "type": "string",
                "description": "The rows are put in the order this SQL `ORDER BY` clause gives, \
                    recorded as written; the order may name several columns, each with a direction. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            }
        },
        "required": ["order_by"],
    })
}

/// The SQL step of [`SORT_ROWS`]: a table named for the step, holding the rows of
/// the table it is applied to in the order the clause gives. The table read is
/// written as [`from_ident`] writes it, and the order as given.
pub(super) fn sort_rows_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM {}\nORDER BY {};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
        recording.text("order_by"),
    )
}

/// The `parameters` schema of [`SUMMARISE_ROWS`]: a required string,
/// `aggregates`, and an optional one, `group_by`. Closed to any other key, as
/// [`hide_column_parameters`](super::column_ops::hide_column_parameters) is.
///
/// Both are SQL select lists, recorded as written, so `x-kind` marks each a
/// `select-list` and [`Operation::admit`] holds it to one: DuckDB must read it, in
/// the probe [`SELECT_LIST`] writes, as the items of a select that reads no
/// table. Whether an item of `aggregates` is an aggregate is left to DuckDB when
/// the step runs: arc does not sort functions into aggregates and others.
pub(super) fn summarise_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "aggregates": {
                "type": "string",
                "description": "What each row of the summary holds: a SQL select list of aggregates, \
                    recorded as written, each item of which may carry an alias \
                    (`count(*) AS n, sum(amount) AS total`). \
                    A column neither aggregated nor in `group_by` fails the run.",
                "x-kind": "select-list",
            },
            "group_by": {
                "type": "string",
                "description": "What the rows are grouped by: a SQL select list, recorded as written, \
                    each item of which may carry an alias (`date_trunc('month', at) AS month`). \
                    The step groups by each item by its place (`GROUP BY 1, 2`) and gives one row for each group, \
                    the items first, so an aggregate here fails the run, \
                    and a constant (`2`, `'note'`) is refused, since it is the same value for every row and so groups nothing (alone, it would make the whole table one group); \
                    without it, the step gives one row for the whole table (`GROUP BY ()`).",
                "x-kind": "select-list",
            }
        },
        "required": ["aggregates"],
    })
}

/// The SQL step of [`SUMMARISE_ROWS`]: a table named for the step, holding the
/// `group_by` items and then the `aggregates`, grouped by each `group_by` item by
/// its place, `GROUP BY 1, 2, …`; or, without `group_by`, the `aggregates` alone
/// grouped by nothing, `GROUP BY ()`, one row for the whole table. The table read
/// is written as [`from_ident`] writes it, and both lists as given.
///
/// The grouping is written by place so that a grouping item may carry an alias
/// and is not written twice, and so that it holds the `group_by` items and nothing
/// else: DuckDB fails the run when an item of `aggregates` is a column neither
/// aggregated nor grouped, or when an item of `group_by` is an aggregate. The
/// number of places is the number of items DuckDB reads in `group_by`'s own probe,
/// asked again here through [`probe_items`], so it counts what the gate admitted
/// and not commas; a `group_by` whose probe gives no items, which the gate would
/// not have admitted, is grouped by `()`, so the function writes SQL for any
/// recording and DuckDB judges it when the step runs. `GROUP BY ()` holds a
/// window alone, `count(*) OVER ()`, to one row, and fails the run on a bare
/// column, as a grouping would. arc does not open the database when it records,
/// so neither failure can be refused then.
pub(super) fn summarise_rows_sql(recording: &Recording) -> String {
    let grouped = recording.arguments.get("group_by").and_then(|v| v.as_str());
    let (select, group_by) = match grouped {
        Some(group_by) => {
            // The probe's first and last items are its own, not `group_by`'s. A
            // `group_by` the gate has not admitted may give no probe at all, and
            // is grouped by nothing, which DuckDB then refuses on its own terms.
            let items = probe_items(&(SELECT_LIST.probe)(group_by))
                .map_or(0, |items| items.len().saturating_sub(2));
            let places: Vec<String> = (1..=items).map(|place| place.to_string()).collect();
            let places = if places.is_empty() {
                "()".to_string()
            } else {
                places.join(", ")
            };
            (format!("{group_by}, "), places)
        }
        None => (String::new(), "()".to_string()),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {select}{}\nFROM {}\nGROUP BY {group_by};\n",
        quote_ident(recording.name),
        recording.text("aggregates"),
        from_ident(recording.on),
    )
}

/// Whether each item of `group_by`, already admitted as a select list, is
/// something that differs from row to row: an item DuckDB reads as a literal
/// constant ([`is_constant`]), read in the [`SELECT_LIST`] probe the gate
/// admitted, is refused naming `group_by`. The step groups by each item's place,
/// so `group_by=2` writes `SELECT 2, … GROUP BY 1` and groups by the number `2`,
/// not by the second column, and `group_by='note'` by the string: each is the
/// same value for every row, so it groups nothing, and alone it would make the
/// summary one row for the whole table. Only a literal is refused, the likely mistake for a column's place or
/// name; an item constant by other means, `1+0`, is the analyst's to avoid.
/// Without `group_by` there is no grouping, and nothing to check.
fn summarise_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let Some(group_by) = arguments
        .get("group_by")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(());
    };
    let items = probe_items(&(SELECT_LIST.probe)(group_by)).unwrap_or_default();
    // The probe's first and last items are its own, not `group_by`'s.
    let listed = items.get(1..items.len().saturating_sub(1)).unwrap_or(&[]);
    if listed.iter().any(is_constant) {
        return Err(refused(format!(
            "the select list `group_by` of `{SUMMARISE_ROWS}` holds a constant, a number or a \
             string that is the same value for every row, not a column, so it groups nothing \
             (alone, it would make the whole table one group): {group_by}"
        )));
    }
    Ok(())
}

/// The `parameters` schema of [`DEDUPE_ROWS`]: two optional strings, `key` and
/// `order_by`, given together or not at all. Closed to any other key, as
/// [`hide_column_parameters`](super::column_ops::hide_column_parameters) is.
///
/// `dependentRequired` says each needs the other, and [`Operation::admit`] holds
/// the arguments to it. A key alone would keep an arbitrary row of each key, so
/// the step's table could differ from one run to the next; an order alone would
/// be a sort. `key` is SQL, recorded as written, so `x-kind` marks it a
/// `partition` and [`Operation::admit`] holds it to one: DuckDB must read it, in
/// the probe [`PARTITION`](super::arguments::PARTITION) writes, as the items of a select that reads no table.
/// `order_by` keeps [`sort_rows_parameters`]' annotation, an `order` with its
/// `x-directions`, and is checked as that clause; [`dedupe_rows_checks`] then
/// probes the two in the window the step writes.
pub(super) fn dedupe_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "key": {
                "type": "string",
                "description": "What tells one row's duplicates from another's: a SQL list of expressions, \
                    recorded as written, with no alias (`note`, `lower(note), id`). \
                    The step keeps one row for each key, the first in `order_by`, \
                    and `key` is given with `order_by` or not at all; \
                    without both, the step keeps one of each set of rows identical in every column (`SELECT DISTINCT *`).",
                "x-kind": "partition",
            },
            "order_by": {
                "type": "string",
                "description": "Which row of each key is kept: the first in the order this SQL `ORDER BY` clause gives, \
                    recorded as written, given with `key` or not at all. \
                    Where two rows of a key tie on the order, either may be kept. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            }
        },
        "dependentRequired": {
            "key": ["order_by"],
            "order_by": ["key"],
        },
    })
}

/// The SQL step of [`DEDUPE_ROWS`]: a table named for the step. With `key` and
/// `order_by`, it holds every column of the rows the [`dedupe_rows_window`] numbers
/// first, one for each key; without them, one row of each set of rows identical in
/// every column, `SELECT DISTINCT *`. The table read is written as [`from_ident`]
/// writes it, and both arguments as given.
///
/// No tie-break over the whole row is added to the order: the order is the
/// analyst's statement of which row is kept, and where two rows of a key tie on
/// it, either may be.
pub(super) fn dedupe_rows_sql(recording: &Recording) -> String {
    let from = from_ident(recording.on);
    let query = match recording.arguments.get("key").and_then(|v| v.as_str()) {
        Some(key) => format!(
            "SELECT *\nFROM {from}\nQUALIFY {} = 1",
            dedupe_rows_window(key, recording.text("order_by"))
        ),
        None => format!("SELECT DISTINCT *\nFROM {from}"),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\n{query};\n",
        quote_ident(recording.name)
    )
}

/// The window a keyed [`DEDUPE_ROWS`] step numbers each key's rows in:
/// `row_number() OVER (PARTITION BY <key> ORDER BY <order_by>\n)`, both as given.
/// The newline before the `)` ends a `--` comment the order closes with, so the
/// comment cannot swallow the window's close. [`dedupe_rows_sql`] writes it into
/// the step, and [`dedupe_rows_checks`] into the probe of the two arguments.
fn dedupe_rows_window(key: &str, order_by: &str) -> String {
    format!("row_number() OVER (PARTITION BY {key} ORDER BY {order_by}\n)")
}

/// Whether `key` and `order_by`, each already admitted on its own, read together
/// as the one window the step writes: DuckDB must read
/// `SELECT <window> AS __arc_probe`, the [`dedupe_rows_window`] of the two, as a
/// bare select ([`bare_select`](super::arguments::bare_select)) of one `WINDOW` item, the function `row_number`,
/// called [`SENTINEL`], over the window's default frame. An alias in the key,
/// which `PARTITION BY` does not take, does not parse; an order that closes the
/// window, `amount) = 1 OR (1`, leaves an item that is not the window; and one
/// that runs on into a frame or a `LIMIT` gives a frame that is not the default,
/// or does not parse. An order whose `;` ends the statement, `amount desc;`, is
/// refused for the `;` first ([`ends_no_statement`]), in the words a clause's
/// gives it. Without either argument there is no window, and nothing to check.
///
/// A literal constant in either is refused too, naming the argument
/// ([`is_constant`]). Inside `OVER` a constant is the same value for every row,
/// not a column's place as a number is in `sort-rows`' order: `key=1` would
/// make the whole table one key, and `order_by=2 desc` or `order_by='x'` would tie
/// every row, so the row kept would be arbitrary. Only a literal is refused, the
/// likely mistake for a column's place; an order that is constant by other means,
/// an uncorrelated subquery (`(SELECT max(id) FROM orders)`) or `1+0`, is the
/// analyst's to avoid.
pub(super) fn dedupe_rows_checks(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let text = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    let (Some(key), Some(order_by)) = (text("key"), text("order_by")) else {
        return Ok(());
    };
    ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", order_by)?;
    let probe = format!("SELECT {} AS {SENTINEL}", dedupe_rows_window(key, order_by));
    let items = probe_items(&probe).filter(|_| !order_by.to_ascii_lowercase().contains(SENTINEL));
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == "row_number"
                && item["start"] == "UNBOUNDED_PRECEDING"
                && item["end"] == "CURRENT_ROW_RANGE"
                && item["exclude_clause"] == "NO_OTHER" =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the partition key `key` and the order `order_by` of `{DEDUPE_ROWS}` do not read as one \
                 `row_number()` window, `PARTITION BY` the key `ORDER BY` the order: {key} / {order_by}"
            )));
        }
    };
    let mut partitions = window["partitions"].as_array().into_iter().flatten();
    let mut orders = window["orders"].as_array().into_iter().flatten();
    for (noun, name, value, holds) in [
        ("partition key", "key", key, partitions.any(is_constant)),
        (
            "order",
            "order_by",
            order_by,
            orders.any(|order| is_constant(&order["expression"])),
        ),
    ] {
        if holds {
            return Err(refused(format!(
                "the {noun} `{name}` of `{DEDUPE_ROWS}` holds a constant, which inside the window \
                 is the same value for every row, not a column, so every row would tie: {value}"
            )));
        }
    }
    Ok(())
}

/// The `parameters` schema of [`LIMIT_ROWS`]: two optional integers, `count`
/// and `offset`, each at least `0` and at most the largest `BIGINT`, the type
/// of DuckDB's `LIMIT` and `OFFSET`, and one optional string, `order_by`.
/// Closed to any other key, as [`hide_column_parameters`](super::column_ops::hide_column_parameters) is.
///
/// At least one of `count` or `offset` must be given, held by
/// [`limit_rows_checks`]. Both are JSON integers, and [`Operation::admit`]
/// holds each to its type, its `minimum` and its `maximum`; the command line
/// gives every `--arg` as a string, and [`typed_arguments`] turns one that
/// reads as an integer into that integer first. `order_by` keeps
/// [`sort_rows_parameters`]' annotation, an `order` with its `x-directions`,
/// and is checked as that clause; [`limit_rows_checks`] then probes it with
/// the `LIMIT` the step writes after it.
pub(super) fn limit_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "count": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "How many rows the step keeps, a whole number from 0: the first this many in `order_by`'s order \
                    (after skipping `offset` rows when given). Without an order, the rows kept are whichever come first, \
                    which DuckDB does not promise to be the same rows from one run to the next. \
                    A table with fewer rows keeps them all. At least one of `count` or `offset` is required.",
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "How many leading rows the step skips, a whole number from 0, in `order_by`'s order \
                    (or whichever come first without an order). Given without `count`, skips this many rows and keeps \
                    every remaining row. At least one of `count` or `offset` is required.",
            },
            "order_by": {
                "type": "string",
                "description": "Which rows come first: the order this SQL `ORDER BY` clause gives, recorded as written; \
                    the step's table holds the rows kept in that order. Where rows tie on the order at the cut, \
                    which of them are kept may differ from one run to the next. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            }
        },
    })
}

/// The SQL step of [`LIMIT_ROWS`]: a table named for the step, holding `count`
/// rows after skipping `offset` rows of the table it is applied to, `ORDER BY`
/// the order when one is given. With `count` alone it writes `LIMIT <count>`,
/// with both `LIMIT <count> OFFSET <offset>`, and with `offset` alone
/// `OFFSET <offset>`. The table read is written as [`from_ident`] writes it,
/// the order as given, and the counts from their JSON integers. The `LIMIT` or
/// `OFFSET` opens a line of its own, which ends a `--` comment the order closes
/// with, so the comment cannot swallow the clause.
pub(super) fn limit_rows_sql(recording: &Recording) -> String {
    let order = match recording.arguments.get("order_by").and_then(|v| v.as_str()) {
        Some(order_by) => format!("ORDER BY {order_by}\n"),
        None => String::new(),
    };
    let slice = match (
        recording.arguments.get("count"),
        recording.arguments.get("offset"),
    ) {
        (Some(count), Some(offset)) => format!("LIMIT {count} OFFSET {offset}"),
        (Some(count), None) => format!("LIMIT {count}"),
        (None, Some(offset)) => format!("OFFSET {offset}"),
        (None, None) => String::new(),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM {}\n{order}{slice};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
    )
}

/// Whether `limit-rows`' arguments keep or skip rows and whether `order_by`,
/// already admitted as an order, stays an order once the step's `LIMIT` or
/// `OFFSET` follows it: at least one of `count` or `offset` must be given; and
/// when `order_by` is given, DuckDB must read `SELECT 1 ORDER BY <order_by>`, a
/// newline and `LIMIT 1`, as one select whose modifiers are one
/// `ORDER_MODIFIER` and then one `LIMIT_MODIFIER` with no `OFFSET`, and nothing
/// else. An order that brings a `LIMIT` of its own, `amount LIMIT 1`, does not
/// parse with `LIMIT 1` after it; one that brings an `OFFSET`, `amount OFFSET
/// 2`, parses into the probe's `LIMIT` with a non-null offset; and one that
/// ends its statement, `amount desc;`, is refused for its `;` first
/// ([`ends_no_statement`]). A constant is not refused: at the top of a
/// statement `ORDER BY 2` orders by the second column, as it does in
/// `sort-rows`.
fn limit_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    if !arguments.contains_key("count") && !arguments.contains_key("offset") {
        return Err(refused(format!(
            "`{LIMIT_ROWS}` needs `count`, `offset`, or both, and neither was given"
        )));
    }
    let Some(order_by) = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(());
    };
    probe_order_alone(LIMIT_ROWS, "order_by", order_by)
}

/// The sampling methods DuckDB's `USING SAMPLE` takes, as [`SAMPLE_ROWS`]
/// offers them.
pub(super) const SAMPLE_METHODS: [&str; 3] = ["reservoir", "bernoulli", "system"];

/// The `parameters` schema of [`SAMPLE_ROWS`]: `count` or `percent` for random
/// or stratified sampling, optional `method` (`reservoir`, `bernoulli`,
/// `system`), optional `seed` for repeatability, optional `stratify_by` for
/// per-group sampling or splitting, and optional `split_column` (with
/// `percent` and optional `validation_percent`) to label every row into
/// `'train'`, `'validation'` and `'test'` splits. Closed to any other key.
pub(super) fn sample_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "count": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "How many rows to draw, a whole number from 0 (total, or per group when `stratify_by` is set). \
                    Mutually exclusive with `percent` and `split_column`.",
            },
            "percent": {
                "type": "number",
                "minimum": 0,
                "maximum": 100,
                "description": "What percentage of rows to draw (from 0 to 100), or the training share when `split_column` is set. \
                    Mutually exclusive with `count`.",
            },
            "method": {
                "type": "string",
                "enum": SAMPLE_METHODS,
                "description": "The DuckDB `USING SAMPLE` method: `reservoir` (default for `count`), \
                    `bernoulli` (default for `percent`; cannot be used with `count`) or `system`. \
                    Not used with `stratify_by` or `split_column`.",
            },
            "seed": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "Seed for repeatable sampling (`REPEATABLE (<seed>)` or a seeded row hash), a whole number from 0.",
            },
            "stratify_by": {
                "type": "string",
                "description": "A SQL list of expressions to stratify by, recorded as written, with no alias (`product`, `region, product`). \
                    Sampling or splitting runs independently within each stratum; a constant is refused.",
                "x-kind": "partition",
            },
            "split_column": {
                "type": "string",
                "description": "When set, keeps every row and adds a new column of this name holding `'train'` or `'test'` \
                    (and `'validation'` when `validation_percent` is set), using `percent` as the training share. \
                    A name, not SQL; a name the table already has fails the run. \
                    The step adds the column as `__arc_split` first and then renames it.",
                "x-kind": "column",
                "x-new": true,
            },
            "validation_percent": {
                "type": "number",
                "exclusiveMinimum": 0,
                "maximum": 100,
                "description": "Validation share percentage for a three-way split (`'train'`, `'validation'`, `'test'`). \
                    Requires `split_column`, and `percent + validation_percent` must be at most 100.",
            }
        },
    })
}

/// The SQL step of [`SAMPLE_ROWS`]:
///
/// - Plain sample (no `stratify_by`, no `split_column`): `USING SAMPLE
///   <method>(<count> ROWS|<percent> PERCENT)[ REPEATABLE (<seed>)]`.
/// - Stratified sample (`stratify_by`, no `split_column`): `QUALIFY
///   row_number() OVER (PARTITION BY <stratify_by> ORDER BY <hash_or_rand>) <=
///   <count_or_round_share>`.
/// - Train/test or train/validation/test split (`split_column`): a transaction
///   computing `__arc_rn` and `__arc_n` once, labelling `__arc_split`, and
///   renaming it to `split_column` with `ALTER TABLE` so column clashes fail.
pub(super) fn sample_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let stratify = recording
        .arguments
        .get("stratify_by")
        .and_then(serde_json::Value::as_str);
    let seed = recording.arguments.get("seed");
    let split = recording.arguments.contains_key("split_column");
    // A seeded order hashes the whole row, as `__arc_src`, which a column of that name
    // would stand in for.
    let working: &[&str] = match (split, seed) {
        (true, Some(_)) => &["__arc_src", "__arc_rn", "__arc_n"],
        (true, None) => &["__arc_rand", "__arc_rn", "__arc_n"],
        (false, Some(_)) => &["__arc_src"],
        (false, None) => &["__arc_rand"],
    };
    let guard = refuse_working_columns(SAMPLE_ROWS, &[(recording.on, working)]);

    if split {
        let split_col = recording.column("split_column");
        let part = stratify
            .map(|s| format!("PARTITION BY {s}\n"))
            .unwrap_or_default();
        let train_pct = &recording.arguments["percent"];
        let case_expr = match recording.arguments.get("validation_percent") {
            Some(val_pct) => format!(
                "CASE WHEN __arc_rn <= round(__arc_n * {train_pct} / 100.0) THEN 'train' \
                 WHEN __arc_rn <= round(__arc_n * ({train_pct} + {val_pct}) / 100.0) THEN 'validation' \
                 ELSE 'test' END"
            ),
            None => format!(
                "CASE WHEN __arc_rn <= round(__arc_n * {train_pct} / 100.0) THEN 'train' \
                 ELSE 'test' END"
            ),
        };
        let query = match seed {
            Some(seed) => format!(
                "SELECT * EXCLUDE (__arc_rn, __arc_n), {case_expr} AS __arc_split\n\
                 FROM (\n\
                 SELECT __arc_src.*, row_number() OVER ({part}ORDER BY hash(__arc_src, {seed})) AS __arc_rn, \
                 count(*) OVER ({part}) AS __arc_n\n\
                 FROM {from} AS __arc_src\n\
                 )"
            ),
            None => format!(
                "SELECT * EXCLUDE (__arc_rand, __arc_rn, __arc_n), {case_expr} AS __arc_split\n\
                 FROM (\n\
                 SELECT *, row_number() OVER ({part}ORDER BY __arc_rand) AS __arc_rn, \
                 count(*) OVER ({part}) AS __arc_n\n\
                 FROM (\n\
                 SELECT __arc_src.*, random() AS __arc_rand\n\
                 FROM {from} AS __arc_src\n\
                 )\n\
                 )"
            ),
        };
        return format!(
            "BEGIN TRANSACTION;\n{guard}CREATE OR REPLACE TABLE {table} AS\n{query};\nALTER TABLE {table} RENAME COLUMN __arc_split TO {split_col};\nCOMMIT;\n"
        );
    }

    if let Some(stratify_by) = stratify {
        let part = format!("PARTITION BY {stratify_by}\n");
        let bound = match (
            recording.arguments.get("count"),
            recording.arguments.get("percent"),
        ) {
            (Some(count), _) => count.to_string(),
            (_, Some(percent)) => format!("round(count(*) OVER ({part}) * {percent} / 100.0)"),
            _ => String::new(),
        };
        let query = match seed {
            Some(seed) => format!(
                "SELECT __arc_src.*\nFROM {from} AS __arc_src\n\
                 QUALIFY row_number() OVER ({part}ORDER BY hash(__arc_src, {seed})) <= {bound}"
            ),
            None => format!(
                "SELECT * EXCLUDE (__arc_rand)\nFROM (\n\
                 SELECT __arc_src.*, random() AS __arc_rand\nFROM {from} AS __arc_src\n)\n\
                 QUALIFY row_number() OVER ({part}ORDER BY __arc_rand) <= {bound}"
            ),
        };
        return format!("{guard}CREATE OR REPLACE TABLE {table} AS\n{query};\n");
    }

    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str);
    let sample = match (
        recording.arguments.get("count"),
        recording.arguments.get("percent"),
    ) {
        (Some(count), _) => format!("{}({count} ROWS)", method.unwrap_or("reservoir")),
        (_, Some(percent)) => format!("{}({percent} PERCENT)", method.unwrap_or("bernoulli")),
        _ => String::new(),
    };
    let repeatable = match seed {
        Some(seed) => format!(" REPEATABLE ({seed})"),
        None => String::new(),
    };
    format!(
        "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nUSING SAMPLE {sample}{repeatable};\n"
    )
}

/// Whether `sample-rows`' arguments form a valid random sample, stratified
/// sample or train/test split, and whether `stratify_by` stays inside its
/// `PARTITION BY` window clause with no constant.
fn sample_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let has_count = arguments.contains_key("count");
    let has_percent = arguments.contains_key("percent");
    let has_split = arguments.contains_key("split_column");
    let has_val = arguments.contains_key("validation_percent");
    let method = arguments.get("method").and_then(serde_json::Value::as_str);
    let stratify = arguments
        .get("stratify_by")
        .and_then(serde_json::Value::as_str);

    if has_split {
        if has_count {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `split_column` labels every row by `percent` and does not \
                 take `count`"
            )));
        }
        if !has_percent {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `split_column` needs `percent` for the training share"
            )));
        }
        if method.is_some() {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `split_column` does not use `USING SAMPLE`, so it takes no \
                 `method`"
            )));
        }
        if let (Some(train), Some(val)) = (
            arguments.get("percent").and_then(serde_json::Value::as_f64),
            arguments
                .get("validation_percent")
                .and_then(serde_json::Value::as_f64),
        ) && train + val > 100.0
        {
            return Err(refused(format!(
                "`percent` ({train}) and `validation_percent` ({val}) of `{SAMPLE_ROWS}` add up \
                 to more than 100"
            )));
        }
    } else {
        if has_val {
            return Err(refused(format!(
                "the argument `validation_percent` of `{SAMPLE_ROWS}` needs `split_column` as well"
            )));
        }
        match (has_count, has_percent) {
            (false, false) => {
                return Err(refused(format!(
                    "`{SAMPLE_ROWS}` needs `count` or `percent`, and neither was given"
                )));
            }
            (true, true) => {
                return Err(refused(format!(
                    "`{SAMPLE_ROWS}` takes `count` or `percent`, not both"
                )));
            }
            _ => {}
        }
        if stratify.is_some() && method.is_some() {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `stratify_by` does not use `USING SAMPLE`, so it takes no \
                 `method`"
            )));
        }
        if has_count && method == Some("bernoulli") {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` cannot use method `bernoulli` with `count`; use `reservoir` or \
                 `system`, or give `percent`"
            )));
        }
    }

    if let Some(stratify_by) = stratify {
        probe_partition_in_window(SAMPLE_ROWS, "stratify_by", stratify_by)?;
    }
    Ok(())
}

/// The numbering and ranking window functions [`NUMBER_ROWS`] offers, in the
/// order its `kind` enum lists them. The first is the default.
pub(super) const NUMBER_KINDS: [&str; 6] = [
    "row_number",
    "rank",
    "dense_rank",
    "ntile",
    "percent_rank",
    "cume_dist",
];

/// The `parameters` schema of [`NUMBER_ROWS`]: a required new column name
/// `column`, optional `kind` (`row_number` by default), optional `order_by`
/// (required for every kind but `row_number`), optional `partition_by`,
/// optional `buckets` (required for `ntile`), and optional `start` (for
/// `row_number`). Closed to any other key.
pub(super) fn number_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the new numbering or ranking column; a name, not SQL, \
                    so a name that needs quotes is given without them. A name the table already has fails the run. \
                    The step adds the column as `__arc_numbered` first and then renames it.",
                "x-kind": "column",
                "x-new": true,
            },
            "kind": {
                "type": "string",
                "enum": NUMBER_KINDS,
                "default": NUMBER_KINDS[0],
                "description": "Which numbering or ranking function to compute: `row_number` (1, 2, 3, …), \
                    `rank` (ties share a rank, next rank skips), `dense_rank` (ties share a rank, no gaps), \
                    `ntile` (equal-sized buckets 1..`buckets`), `percent_rank` (relative rank 0..1), \
                    or `cume_dist` (cumulative distribution 0..1).",
            },
            "order_by": {
                "type": "string",
                "description": "How rows are ordered when numbering or ranking: any SQL `ORDER BY` clause, \
                    recorded as written. Optional for `row_number` (without it, rows are numbered as DuckDB scans them); \
                    required for every other kind. A literal constant is refused. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "partition_by": {
                "type": "string",
                "description": "A SQL list of expressions to restart numbering or ranking within each group, \
                    recorded as written, with no alias (`region`, `region, product`). A literal constant is refused.",
                "x-kind": "partition",
            },
            "buckets": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "description": "Number of equal-sized buckets for `kind: ntile`, a whole number from 1. \
                    Required when `kind` is `ntile`, and refused for any other kind.",
            },
            "start": {
                "type": "integer",
                "minimum": i64::MIN,
                "maximum": i64::MAX,
                "description": "Starting number for `kind: row_number` (1 by default; e.g. 0 for zero-based row numbers). \
                    Refused for any other kind.",
            }
        },
        "required": ["column"],
    })
}

/// The SQL step of [`NUMBER_ROWS`]: a transaction that copies the table with
/// the window expression as `__arc_numbered` and renames it to `column` via
/// `ALTER TABLE`, so a clash with an existing column fails the run and leaves
/// no table behind.
pub(super) fn number_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let kind = recording
        .arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(NUMBER_KINDS[0]);
    let call = if kind == "ntile" {
        let buckets = recording
            .arguments
            .get("buckets")
            .map_or_else(String::new, ToString::to_string);
        format!("ntile({buckets})")
    } else {
        format!("{kind}()")
    };
    let spec = window_spec(
        recording
            .arguments
            .get("partition_by")
            .and_then(serde_json::Value::as_str),
        recording
            .arguments
            .get("order_by")
            .and_then(serde_json::Value::as_str),
        None,
    );
    let window = format!("{call} OVER ({spec})");
    let expr = match (
        kind,
        recording
            .arguments
            .get("start")
            .and_then(serde_json::Value::as_i64),
    ) {
        ("row_number", Some(start)) => match i128::from(start) - 1 {
            0 => window,
            delta if delta > 0 => format!("{window} + {delta}"),
            delta => format!("{window} - {}", delta.unsigned_abs()),
        },
        _ => window,
    };
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, {expr} AS __arc_numbered\nFROM {};\nALTER TABLE {table} RENAME COLUMN __arc_numbered TO {};\nCOMMIT;\n",
        from_ident(recording.on),
        recording.column("column"),
    )
}

/// Whether `number-rows`' arguments match its `kind` and whether its
/// `partition_by` and `order_by` read as one window with the default frame and
/// no literal constants.
fn number_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let kind = arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(NUMBER_KINDS[0]);
    let has_buckets = arguments.contains_key("buckets");
    let has_start = arguments.contains_key("start");
    let partition_by = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str);
    let order_by = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str);

    if kind == "ntile" && !has_buckets {
        return Err(refused(format!(
            "`{NUMBER_ROWS}` with kind `ntile` needs `buckets`"
        )));
    }
    if kind != "ntile" && has_buckets {
        return Err(refused(format!(
            "`buckets` of `{NUMBER_ROWS}` is only for kind `ntile`, not `{kind}`"
        )));
    }
    if kind != "row_number" && has_start {
        return Err(refused(format!(
            "`start` of `{NUMBER_ROWS}` is only for kind `row_number`, not `{kind}`"
        )));
    }
    if kind != "row_number" && order_by.is_none() {
        return Err(refused(format!(
            "`{NUMBER_ROWS}` with kind `{kind}` needs `order_by`"
        )));
    }

    if partition_by.is_some() || order_by.is_some() {
        let call = if kind == "ntile" {
            format!("ntile({})", arguments["buckets"])
        } else {
            format!("{kind}()")
        };
        probe_window(
            WindowProbe {
                operation: NUMBER_ROWS,
                call: &call,
                frame: None,
                expected_fn: kind,
                expected_start: "UNBOUNDED_PRECEDING",
                expected_end: "CURRENT_ROW_RANGE",
            },
            partition_by,
            order_by,
        )?;
    }
    Ok(())
}

/// The window expression [`probe_window`] checks, and what DuckDB's parser should read
/// it as.
struct WindowProbe<'a> {
    /// The operation recorded, named in a refusal.
    operation: &'a str,
    call: &'a str,
    frame: Option<&'a str>,
    expected_fn: &'a str,
    expected_start: &'a str,
    expected_end: &'a str,
}

/// Probe a window expression `SELECT {call} OVER ({spec}) AS __arc_probe` in
/// DuckDB's parser, verifying:
/// - `order_by` holds no `;` statement terminator (`ends_no_statement`);
/// - neither `partition_by` nor `order_by` names [`SENTINEL`];
/// - the probe parses as a bare select of one `WINDOW` node with the expected
///   function name and frame (`start`, `end`, `NO_OTHER`);
/// - `partitions` is empty when `partition_by` is absent and `orders` is empty
///   when `order_by` is absent (preventing one clause from smuggling the other);
/// - neither `partitions` nor `orders` holds a literal constant ([`is_constant`]).
fn probe_window(
    window: WindowProbe<'_>,
    partition_by: Option<&str>,
    order_by: Option<&str>,
) -> Result<()> {
    let WindowProbe {
        operation,
        call,
        frame,
        expected_fn,
        expected_start,
        expected_end,
    } = window;
    if let Some(o) = order_by {
        ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", o)?;
        if o.to_ascii_lowercase().contains(SENTINEL) {
            return Err(refused(format!(
                "the order `order_by` of `{operation}` holds `{SENTINEL}`, the name arc's check \
                 of it reserves: {o}"
            )));
        }
    }
    if let Some(p) = partition_by
        && p.to_ascii_lowercase().contains(SENTINEL)
    {
        return Err(refused(format!(
            "the partition key `partition_by` of `{operation}` holds `{SENTINEL}`, the name arc's \
             check of it reserves: {p}"
        )));
    }
    let spec = window_spec(partition_by, order_by, frame);
    let probe = format!("SELECT {call} OVER ({spec}) AS {SENTINEL}");
    let items = probe_items(&probe);
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == expected_fn
                && item["start"] == expected_start
                && item["end"] == expected_end
                && item["exclude_clause"] == "NO_OTHER"
                && (partition_by.is_some()
                    || item["partitions"].as_array().is_some_and(Vec::is_empty))
                && (order_by.is_some() || item["orders"].as_array().is_some_and(Vec::is_empty)) =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the window clauses of `{operation}` do not read as one `{expected_fn}` window"
            )));
        }
    };
    let mut partitions = window["partitions"].as_array().into_iter().flatten();
    if let Some(p) = partition_by
        && partitions.any(is_constant)
    {
        return Err(refused(format!(
            "the partition key `partition_by` of `{operation}` holds a constant, which inside the \
             window is the same value for every row, not a column: {p}"
        )));
    }
    let mut orders = window["orders"].as_array().into_iter().flatten();
    if let Some(o) = order_by
        && orders.any(|order| is_constant(&order["expression"]))
    {
        return Err(refused(format!(
            "the order `order_by` of `{operation}` holds a constant, which inside the window is \
             the same value for every row, not a column, so every row would tie: {o}"
        )));
    }
    Ok(())
}

/// The directions [`FILL_ROWS`] offers: forward fill (`down`), backward fill
/// (`up`), and erasing consecutive repeated values (`blank_down`). The first
/// is the default.
pub(super) const FILL_DIRECTIONS: [&str; 3] = ["down", "up", "blank_down"];

/// The `parameters` schema of [`FILL_ROWS`]: a required non-empty list of
/// column names `columns`, optional `direction` (`down` by default), optional
/// `order_by` and optional `partition_by`. Closed to any other key.
pub(super) fn fill_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns to fill or blank, as the table names them; names, not SQL, \
                    so a name that needs quotes is given without them. On the command line a comma separates \
                    them (`columns=region,product`), or give a JSON list (`columns=[\"north, south\"]`).",
            },
            "direction": {
                "type": "string",
                "enum": FILL_DIRECTIONS,
                "default": FILL_DIRECTIONS[0],
                "description": "How values propagate across rows: `down` fills each null from the nearest \
                    non-null value above it, `up` from the nearest non-null value below it, and `blank_down` \
                    replaces a value with null when it repeats the row immediately above it.",
            },
            "order_by": {
                "type": "string",
                "description": "How rows are ordered before filling or blanking: any SQL `ORDER BY` clause, \
                    recorded as written. Without an order, DuckDB fills in scan order, which it does not promise \
                    to be the same from one run to the next. A literal constant is refused. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "partition_by": {
                "type": "string",
                "description": "A SQL list of expressions to fill or blank within each group without crossing \
                    group boundaries, recorded as written, with no alias (`region`, `region, product`). \
                    A literal constant is refused.",
                "x-kind": "partition",
            }
        },
        "required": ["columns"],
    })
}

/// The SQL step of [`FILL_ROWS`]: replaces each column in `columns` in place
/// via `SELECT * REPLACE (...)` with `last_value(... IGNORE NULLS)` (`down`),
/// `first_value(... IGNORE NULLS)` (`up`), or a `lag(...)` comparison
/// (`blank_down`).
pub(super) fn fill_rows_sql(recording: &Recording) -> String {
    let direction = recording
        .arguments
        .get("direction")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(FILL_DIRECTIONS[0]);
    let partition_by = recording
        .arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str);
    let order_by = recording
        .arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str);
    let frame = match direction {
        "down" => Some("ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"),
        "up" => Some("ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING"),
        _ => None,
    };
    let spec = window_spec(partition_by, order_by, frame);
    let replacements: Vec<String> = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(|col| {
            let c = column_ident(col);
            match direction {
                "down" => format!("last_value({c} IGNORE NULLS) OVER ({spec}) AS {c}"),
                "up" => format!("first_value({c} IGNORE NULLS) OVER ({spec}) AS {c}"),
                _ => format!(
                    "CASE WHEN row_number() OVER ({spec}) > 1 AND {c} IS NOT DISTINCT FROM lag({c}) OVER ({spec}) THEN NULL ELSE {c} END AS {c}"
                ),
            }
        })
        .collect();
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * REPLACE ({})\nFROM {};\n",
        quote_ident(recording.name),
        replacements.join(", "),
        from_ident(recording.on),
    )
}

/// Whether `fill-rows`' columns are distinct (case-insensitive) and whether
/// `partition_by` and `order_by` read as one window with the expected frame
/// and no literal constants.
fn fill_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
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
                "the column `{col}` is in `columns` of `{FILL_ROWS}` twice, in any case, as \
                 DuckDB folds a name; each column is filled once"
            )));
        }
    }
    let partition_by = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str);
    let order_by = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str);
    if partition_by.is_some() || order_by.is_some() {
        let direction = arguments
            .get("direction")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(FILL_DIRECTIONS[0]);
        let (call, expected_fn, frame, start, end) = match direction {
            "down" => (
                "last_value(x IGNORE NULLS)",
                "last_value",
                Some("ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"),
                "UNBOUNDED_PRECEDING",
                "CURRENT_ROW_ROWS",
            ),
            "up" => (
                "first_value(x IGNORE NULLS)",
                "first_value",
                Some("ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING"),
                "CURRENT_ROW_ROWS",
                "UNBOUNDED_FOLLOWING",
            ),
            _ => (
                "lag(x)",
                "lag",
                None,
                "UNBOUNDED_PRECEDING",
                "CURRENT_ROW_RANGE",
            ),
        };
        probe_window(
            WindowProbe {
                operation: FILL_ROWS,
                call,
                frame,
                expected_fn,
                expected_start: start,
                expected_end: end,
            },
            partition_by,
            order_by,
        )?;
    }
    Ok(())
}

/// The `parameters` schema of [`EXPAND_ROWS`]: either column expansion
/// (`column`, optional `separator`, optional `into`) or range expansion
/// (`range_start`, `range_stop`, optional `range_step`, required `into`), both
/// with optional `keep_empty`. Closed to any other key.
fn expand_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The list/array column to unnest into rows, or (with `separator`) the text column \
                    to split and unnest; a name, not SQL. Mutually exclusive with `range_start`/`range_stop`/`range_step`.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "separator": {
                "type": "string",
                "description": "Literal delimiter string to split `column` on with `string_split` before unnesting \
                    (`|`, `, `). Requires `column`.",
            },
            "range_start": {
                "type": "string",
                "description": "Start SQL expression for a per-row `generate_series` range (`1`, `start_date`). \
                    Given with `range_stop` and `into`; mutually exclusive with `column`.",
                "x-kind": "expression",
            },
            "range_stop": {
                "type": "string",
                "description": "Inclusive stop SQL expression for a per-row `generate_series` range (`3`, `copies`, `end_date`). \
                    Given with `range_start` and `into`; mutually exclusive with `column`.",
                "x-kind": "expression",
            },
            "range_step": {
                "type": "string",
                "description": "Optional step SQL expression for `generate_series` (`1`, `INTERVAL 1 DAY`). \
                    Requires `range_start` and `range_stop`.",
                "x-kind": "expression",
            },
            "into": {
                "type": "string",
                "description": "Name of a new column to hold each expanded value; a name, not SQL. \
                    Optional in `column` mode (when omitted, replaces `column` in place); required in range mode. \
                    A name the table already has fails the run; added as `__arc_expanded` first and renamed.",
                "x-kind": "column",
                "x-new": true,
            },
            "keep_empty": {
                "type": "boolean",
                "default": false,
                "description": "When `true`, rows whose list, split or range is empty or null are kept as one row \
                    with a null expanded value instead of dropped.",
            }
        },
    })
}

/// The SQL step of [`EXPAND_ROWS`]: unnests a list column, a `string_split`
/// result, or a `generate_series` range, optionally preserving empty/null rows
/// with `CASE WHEN len(...) > 0 THEN ... ELSE [NULL] END`. Writes
/// `SELECT * REPLACE` when expanding `column` in place, or a transaction with
/// `ALTER TABLE ... RENAME COLUMN __arc_expanded TO <into>` when adding a new
/// column.
pub(super) fn expand_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let keep_empty = recording
        .arguments
        .get("keep_empty")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let inner = if recording.arguments.contains_key("column") {
        let col = recording.column("column");
        match recording
            .arguments
            .get("separator")
            .and_then(serde_json::Value::as_str)
        {
            Some(sep) => format!("string_split({col}, '{}')", sep.replace('\'', "''")),
            None => col,
        }
    } else {
        let start = recording.text("range_start");
        let stop = recording.text("range_stop");
        match recording
            .arguments
            .get("range_step")
            .and_then(serde_json::Value::as_str)
        {
            Some(step) => format!("generate_series({start}, {stop}, {step})"),
            None => format!("generate_series({start}, {stop})"),
        }
    };
    let list_expr = if keep_empty {
        format!("CASE WHEN len({inner}) > 0 THEN {inner} ELSE [NULL] END")
    } else {
        inner
    };
    if recording.arguments.contains_key("into") {
        let into = recording.column("into");
        format!(
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, unnest({list_expr}) AS __arc_expanded\nFROM {from};\nALTER TABLE {table} RENAME COLUMN __arc_expanded TO {into};\nCOMMIT;\n"
        )
    } else {
        let col = recording.column("column");
        format!(
            "CREATE OR REPLACE TABLE {table} AS\nSELECT * REPLACE (unnest({list_expr}) AS {col})\nFROM {from};\n"
        )
    }
}

/// Whether `expand-rows`' arguments pick exactly one mode (column or range),
/// hold a safe `separator`, and form one `generate_series(...)` expression in
/// range mode.
fn expand_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let has_col = arguments.contains_key("column");
    let has_sep = arguments.contains_key("separator");
    let has_start = arguments.contains_key("range_start");
    let has_stop = arguments.contains_key("range_stop");
    let has_step = arguments.contains_key("range_step");
    let has_into = arguments.contains_key("into");
    let has_range = has_start || has_stop || has_step;

    if has_col && has_range {
        return Err(refused(format!(
            "`{EXPAND_ROWS}` expands either `column` or a range (`range_start` and `range_stop`), \
             not both"
        )));
    }
    if !has_col && !has_range {
        return Err(refused(format!(
            "`{EXPAND_ROWS}` needs either `column` or both `range_start` and `range_stop`"
        )));
    }
    if has_sep && !has_col {
        return Err(refused(format!(
            "`separator` of `{EXPAND_ROWS}` needs `column` as well"
        )));
    }
    if let Some(sep) = arguments
        .get("separator")
        .and_then(serde_json::Value::as_str)
        && sep.contains('\0')
    {
        return Err(refused(format!(
            "`separator` of `{EXPAND_ROWS}` holds a NUL byte"
        )));
    }
    if has_range {
        if !has_start || !has_stop {
            return Err(refused(format!(
                "`{EXPAND_ROWS}` range mode needs both `range_start` and `range_stop`"
            )));
        }
        if !has_into {
            return Err(refused(format!(
                "`{EXPAND_ROWS}` range mode needs `into` to name the new column"
            )));
        }
        let start = arguments["range_start"].as_str().unwrap_or_default();
        let stop = arguments["range_stop"].as_str().unwrap_or_default();
        let call = match arguments
            .get("range_step")
            .and_then(serde_json::Value::as_str)
        {
            Some(step) => format!("generate_series({start}, {stop}, {step})"),
            None => format!("generate_series({start}, {stop})"),
        };
        let probe = format!("SELECT 1, {call} AS {SENTINEL}");
        let ok = probe_items(&probe).is_some_and(|items| {
            matches!(
                items.as_slice(),
                [_, item]
                    if item["alias"] == SENTINEL
                        && item["class"] == "FUNCTION"
                        && item["function_name"] == "generate_series"
                        && one_value_per_row(item).is_ok()
            )
        });
        if !ok {
            return Err(refused(format!(
                "the range expressions of `{EXPAND_ROWS}` do not read as one `generate_series` \
                 call: {call}"
            )));
        }
    }
    Ok(())
}

/// The `parameters` schema of [`PATCH_ROWS`]: required `keys` (column names
/// shared by `table` and `patch`), optional `columns` (columns of `table`
/// updated from `patch`), and optional `action_column` (column of `patch`
/// holding `'update'`, `'replace'`, `'delete'` or `'insert'`). At least one of
/// `columns` or `action_column` must be given. Closed to any other key.
fn patch_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "keys": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "patch"] },
                "minItems": 1,
                "description": "Key columns present in both `table` and `patch` that match rows to edit; \
                    names, not SQL. Duplicate non-insert keys in `patch` fail the run.",
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "patch"] },
                "minItems": 1,
                "description": "Columns of `table` to overwrite from `patch` when matched: a non-null value in \
                    `patch` replaces `table`'s value while null leaves it unchanged (or sets null under \
                    `action_column = 'replace'`). Required unless `action_column` is given for delete/insert-only patches.",
            },
            "action_column": {
                "type": "string",
                "description": "Optional column of `patch` naming the edit action for each row: `'update'` \
                    (or null, default: coalesce non-null cells in `columns`), `'replace'` (overwrite cells in \
                    `columns` including with null), `'delete'` (remove the matching row), or `'insert'` \
                    (append the patch row, excluding `action_column`, matched by column name via `UNION ALL BY NAME`; \
                    extra columns on `patch` widen the output). Any other action value, or `'update'`/`'replace'`/null \
                    when `columns` is omitted, fails the run.",
                "x-kind": "column",
                "x-of": ["patch"],
            }
        },
        "required": ["keys"],
    })
}

/// The SQL step of [`PATCH_ROWS`]: left-joins `table` (`__arc_base`) to
/// `patch` (`__arc_patch`) on `keys` and updates `columns` in place with
/// `REPLACE`. When `action_column` is set, `'insert'` rows are held out of the
/// join and appended with `UNION ALL BY NAME`, `'delete'` rows are filtered
/// out, and `'replace'` overwrites `columns` without coalescing.
pub(super) fn patch_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let base = from_ident(recording.on);
    let patch = from_ident(recording.reads.one("patch"));
    let keys = recording
        .arguments
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(column_ident)
        .collect::<Vec<_>>()
        .join(", ");
    let cols: Vec<String> = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(column_ident)
        .collect();

    if recording.arguments.contains_key("action_column") {
        let act = recording.column("action_column");
        let (action_guard, select_base) = if cols.is_empty() {
            (
                format!(
                    "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} WHERE {act} IS NULL OR {act} NOT IN ('delete', 'insert')) \
                     THEN error('patch-rows: action requires columns unless every patch row is delete or insert') END;"
                ),
                "__arc_base.*".to_string(),
            )
        } else {
            let replaces = cols
                .iter()
                .map(|c| {
                    format!(
                        "CASE WHEN __arc_patch.{act} = 'replace' THEN __arc_patch.{c} ELSE coalesce(__arc_patch.{c}, __arc_base.{c}) END AS {c}"
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            (
                format!(
                    "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} WHERE {act} IS NOT NULL AND {act} NOT IN ('update', 'replace', 'delete', 'insert')) \
                     THEN error('patch-rows: unknown action value (expected update, replace, delete, insert or NULL)') END;"
                ),
                format!("__arc_base.* REPLACE ({replaces})"),
            )
        };
        let dup_guard = format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} WHERE {act} IS DISTINCT FROM 'insert' GROUP BY {keys} HAVING count(*) > 1) \
             THEN error('patch-rows: duplicate keys in patch table') END;"
        );
        format!(
            "BEGIN TRANSACTION;\n\
             {action_guard}\n\
             {dup_guard}\n\
             CREATE OR REPLACE TABLE {table} AS\n\
             SELECT {select_base}\n\
             FROM {base} AS __arc_base\n\
             LEFT JOIN (SELECT * FROM {patch} WHERE {act} IS DISTINCT FROM 'insert') AS __arc_patch USING ({keys})\n\
             WHERE __arc_patch.{act} IS DISTINCT FROM 'delete'\n\
             UNION ALL BY NAME\n\
             SELECT * EXCLUDE ({act})\n\
             FROM {patch}\n\
             WHERE {act} = 'insert';\n\
             COMMIT;\n"
        )
    } else {
        let dup_guard = format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} GROUP BY {keys} HAVING count(*) > 1) \
             THEN error('patch-rows: duplicate keys in patch table') END;"
        );
        let replaces = cols
            .iter()
            .map(|c| format!("coalesce(__arc_patch.{c}, __arc_base.{c}) AS {c}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "BEGIN TRANSACTION;\n\
             {dup_guard}\n\
             CREATE OR REPLACE TABLE {table} AS\n\
             SELECT __arc_base.* REPLACE ({replaces})\n\
             FROM {base} AS __arc_base\n\
             LEFT JOIN {patch} AS __arc_patch USING ({keys});\n\
             COMMIT;\n"
        )
    }
}

/// Whether `patch-rows`' arguments specify at least one of `columns` or
/// `action_column`, have no duplicate column names in `keys` or `columns`, and
/// keep `keys`, `columns`, and `action_column` disjoint (case-insensitive).
fn patch_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let has_cols = arguments.contains_key("columns");
    let action = arguments
        .get("action_column")
        .and_then(serde_json::Value::as_str);
    if !has_cols && action.is_none() {
        return Err(refused(format!(
            "`{PATCH_ROWS}` needs `columns`, `action_column`, or both, and neither was given"
        )));
    }
    let mut key_set = std::collections::HashSet::new();
    for key in arguments
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !key_set.insert(key.to_lowercase()) {
            return Err(refused(format!(
                "the key `{key}` is in `keys` of `{PATCH_ROWS}` twice, in any case, as DuckDB \
                 folds a name; a patch joins on each key once"
            )));
        }
    }
    let mut col_set = std::collections::HashSet::new();
    for col in arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        let folded = col.to_lowercase();
        if !col_set.insert(folded.clone()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{PATCH_ROWS}` twice, in any case, as \
                 DuckDB folds a name; each column is patched once"
            )));
        }
        if key_set.contains(&folded) {
            return Err(refused(format!(
                "the column `{col}` of `{PATCH_ROWS}` is in both `keys` and `columns`; a key \
                 column identifies rows and cannot be patched in place"
            )));
        }
    }
    if let Some(act) = action {
        let folded = act.to_lowercase();
        if key_set.contains(&folded) {
            return Err(refused(format!(
                "`action_column` `{act}` of `{PATCH_ROWS}` is also in `keys`"
            )));
        }
        if col_set.contains(&folded) {
            return Err(refused(format!(
                "`action_column` `{act}` of `{PATCH_ROWS}` is also in `columns`"
            )));
        }
    }
    Ok(())
}

/// Whether the tables [`PATCH_ROWS`] reads are distinct: `table` and `patch`
/// cannot name the same table in any case.
pub(super) fn patch_rows_reads_checks(
    reads: &Reads,
    _arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let (table, patch) = (reads.one("table"), reads.one("patch"));
    if table.to_lowercase() == patch.to_lowercase() {
        return Err(refused(format!(
            "`{PATCH_ROWS}` reads `{patch}` as both `table` and `patch`; a table is not patched \
             against itself"
        )));
    }
    Ok(())
}
