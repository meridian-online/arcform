//! The checks an operation's arguments pass before its SQL is written: each value
//! against the operation's JSON Schema, and each piece of SQL against DuckDB's own
//! parse of it in the place the step writes it.

use std::cmp::Ordering;

use super::row_ops::LIMIT_ROWS;
use super::*;

/// Whether `node`, an item of DuckDB's tree, is a literal constant — a number,
/// a string or `NULL` — which is the same value for every row it is written
/// into. `summarise_rows_checks` and [`dedupe_rows_checks`](super::row_ops::dedupe_rows_checks) refuse one where it
/// would group nothing or tie every row.
pub(super) fn is_constant(node: &serde_json::Value) -> bool {
    node["class"] == "CONSTANT"
}

/// Checks that `order_by` parses as a bare `ORDER BY` clause with no trailing
/// `LIMIT`, `OFFSET`, set operation or statement terminator.
pub(super) fn probe_order_alone(operation: &str, key: &str, order_by: &str) -> Result<()> {
    ends_no_statement("SELECT 1 ORDER BY ", "order", key, order_by)?;
    let probe = format!("SELECT 1 ORDER BY {order_by}\nLIMIT 1");
    let limited = on_reader(|con| tree(con, &probe))
        .flatten()
        .is_some_and(|tree| {
            let statements = tree["statements"].as_array().map(Vec::as_slice);
            let Some([statement]) = statements else {
                return false;
            };
            let node = &statement["node"];
            let modifiers = node["modifiers"].as_array().map(Vec::as_slice);
            node["type"] == "SELECT_NODE"
                && matches!(
                    modifiers,
                    Some([order, limit])
                        if order["type"] == "ORDER_MODIFIER"
                            && limit["type"] == "LIMIT_MODIFIER"
                            && limit["offset"].is_null()
                )
        });
    if limited {
        Ok(())
    } else if operation == LIMIT_ROWS {
        Err(refused(format!(
            "the order `{key}` of `{operation}` does not read as one `ORDER BY` the step's \
             `LIMIT` can follow: {order_by}"
        )))
    } else {
        Err(refused(format!(
            "the order `{key}` of `{operation}` does not read as one bare `ORDER BY` clause: \
             {order_by}"
        )))
    }
}

/// Whether `partition`, already admitted as a `partition` key, stays inside a
/// `PARTITION BY` window clause with no alias, no escape into `ORDER BY` or a
/// frame, and no literal constant. Shared by operations that write a user
/// partition key into a window alongside their own ordering (`sample-rows`).
pub(super) fn probe_partition_in_window(operation: &str, key: &str, partition: &str) -> Result<()> {
    if partition.to_ascii_lowercase().contains(SENTINEL) {
        return Err(refused(format!(
            "the partition key `{key}` of `{operation}` holds `{SENTINEL}`, the name arc's check \
             of it reserves: {partition}"
        )));
    }
    let probe = format!(
        "SELECT row_number() OVER (PARTITION BY {partition}\nORDER BY __arc_k) AS {SENTINEL}"
    );
    let items = probe_items(&probe);
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == "row_number"
                && item["start"] == "UNBOUNDED_PRECEDING"
                && item["end"] == "CURRENT_ROW_RANGE"
                && item["exclude_clause"] == "NO_OTHER"
                && item["orders"].as_array().is_some_and(|orders| {
                    orders.len() == 1
                        && orders[0]["expression"]["class"] == "COLUMN_REF"
                        && orders[0]["expression"]["column_names"] == serde_json::json!(["__arc_k"])
                }) =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the partition key `{key}` of `{operation}` does not read as one `PARTITION BY` \
                 clause: {partition}"
            )));
        }
    };
    let mut partitions = window["partitions"].as_array().into_iter().flatten();
    if partitions.any(is_constant) {
        return Err(refused(format!(
            "the partition key `{key}` of `{operation}` holds a constant, which inside the window \
             is the same value for every row, not a column: {partition}"
        )));
    }
    Ok(())
}

impl Operation {
    /// Whether `arguments` are what the operation's `parameters` schema admits:
    /// each required argument present, no argument the schema does not name when
    /// it is closed, and each value of the type the schema gives it. A value
    /// annotated with a clause `x-kind` — a `condition` or an `order` — is also
    /// checked as that clause, through [`one_statement`]; one annotated with a
    /// probed `x-kind` — an `expression`, a `type`, a `select-list` or a
    /// `partition` — is checked in its probe, through [`probed`]; one annotated
    /// as a `column`, a name and not SQL, is checked only to be a name at all,
    /// not empty or blank, since [`column_ident`] carries any other name as
    /// written; and one annotated as a `path` or `output_path`, written as a
    /// literal, is checked to be not empty or blank and to hold no control
    /// character. An argument
    /// the schema's `dependentRequired` ties to others is refused without them,
    /// a value outside its property's `enum` is refused naming those it takes, a
    /// list is held to its property's `minItems` and `items`
    /// ([`Operation::admit_items`]), a number below its property's `minimum` or
    /// above its `maximum` is refused naming the argument and the bound, before
    /// its type is checked, so a whole number too large for an integer is
    /// refused as too large and not as no integer; and the operation's own
    /// `checks`, when it has them, run last, on the arguments together.
    #[cfg(test)]
    pub(super) fn admit(
        &self,
        arguments: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<()> {
        self.admit_with_mode(
            arguments,
            self.long_name,
            database_ops::ManifestMode::Offline,
        )
    }

    /// Like [`Operation::admit`], controlling how database-reading operations
    /// validate their `connection` and `query` via `mode`.
    pub(super) fn admit_with_mode(
        &self,
        arguments: &serde_json::Map<String, serde_json::Value>,
        step_name: &str,
        mode: database_ops::ManifestMode<'_>,
    ) -> Result<()> {
        let schema = (self.parameters)();
        self.admit_object(&schema, arguments, None)?;
        match self.long_name {
            database_ops::READ_TABLE => database_ops::check_read_table(arguments, mode),
            database_ops::QUERY_IN_DATABASE => {
                database_ops::check_query_in_database(arguments, step_name, mode)
            }
            _ => self.checks.map_or(Ok(()), |checks| checks(arguments)),
        }
    }

    /// Validates an object `arguments` against a JSON Schema `schema` object.
    /// When `prefix` is `None`, validates top-level arguments with the
    /// catalogue's top-level refusal wording; when `Some(label)`, qualifies
    /// nested item keys as `{label}.{key}`.
    fn admit_object(
        &self,
        schema: &serde_json::Value,
        arguments: &serde_json::Map<String, serde_json::Value>,
        prefix: Option<&str>,
    ) -> Result<()> {
        let empty = serde_json::Map::new();
        let properties = schema["properties"].as_object().unwrap_or(&empty);
        let taken = || {
            properties
                .keys()
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let named = |key: &str| match prefix {
            Some(p) => format!("{p}.{key}"),
            None => key.to_string(),
        };

        if schema["additionalProperties"] == serde_json::Value::Bool(false) {
            for key in arguments.keys() {
                if !properties.contains_key(key) {
                    let full = named(key);
                    return Err(refused(format!(
                        "`{}` takes no argument `{full}`; it takes {}",
                        self.long_name,
                        taken()
                    )));
                }
            }
        }
        let required = schema["required"].as_array().into_iter().flatten();
        for required in required.filter_map(serde_json::Value::as_str) {
            if !arguments.contains_key(required) {
                let full = named(required);
                return Err(refused(format!(
                    "`{}` needs the argument `{full}`, and none was given",
                    self.long_name
                )));
            }
        }
        let dependent = schema["dependentRequired"]
            .as_object()
            .into_iter()
            .flatten();
        for (given, needs) in dependent.filter(|(given, _)| arguments.contains_key(*given)) {
            let needs = needs.as_array().into_iter().flatten();
            for needed in needs.filter_map(serde_json::Value::as_str) {
                if !arguments.contains_key(needed) {
                    let given_name = named(given);
                    let needed_name = named(needed);
                    return Err(refused(format!(
                        "the argument `{given_name}` of `{}` needs `{needed_name}` as well, and none was given",
                        self.long_name
                    )));
                }
            }
        }
        for (key, value) in arguments {
            let Some(property) = properties.get(key) else {
                continue;
            };
            let full = named(key);
            for (bound, beyond, limit) in [
                ("minimum", Ordering::Less, &property["minimum"]),
                ("maximum", Ordering::Greater, &property["maximum"]),
            ] {
                if compare_numbers(value, limit) == Some(beyond) {
                    return Err(refused(format!(
                        "the argument `{full}` of `{}` has a {bound} of {limit}, not {value}",
                        self.long_name
                    )));
                }
            }
            if matches!(
                compare_numbers(value, &property["exclusiveMinimum"]),
                Some(Ordering::Less | Ordering::Equal)
            ) {
                return Err(refused(format!(
                    "the argument `{full}` of `{}` must be greater than {}, not {value}",
                    self.long_name, property["exclusiveMinimum"]
                )));
            }
            if matches!(
                compare_numbers(value, &property["exclusiveMaximum"]),
                Some(Ordering::Greater | Ordering::Equal)
            ) {
                return Err(refused(format!(
                    "the argument `{full}` of `{}` must be less than {}, not {value}",
                    self.long_name, property["exclusiveMaximum"]
                )));
            }
            if let Some(ty) = property["type"].as_str()
                && !is_of_type(value, ty)
            {
                return Err(refused(format!(
                    "the argument `{full}` of `{}` is {} {ty}, not {value}",
                    self.long_name,
                    article(ty)
                )));
            }
            if let Some(allowed) = property["enum"].as_array()
                && !allowed.contains(value)
            {
                let allowed: Vec<String> = allowed
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map_or_else(|| v.to_string(), |v| format!("`{v}`"))
                    })
                    .collect();
                return Err(refused(format!(
                    "the argument `{full}` of `{}` is one of {}, not {value}",
                    self.long_name,
                    allowed.join(", ")
                )));
            }
            if let Some(items) = value.as_array() {
                self.admit_items(&full, property, items)?;
            }
            if let Some(clause) = Clause::of(&property["x-kind"])
                && let Some(text) = value.as_str()
            {
                one_statement(&full, clause, text)?;
            }
            if let Some(probe) = Probe::of(&property["x-kind"])
                && let Some(text) = value.as_str()
            {
                probed(self.long_name, &full, probe, text)?;
            }
            if property["x-kind"] == "column"
                && value.as_str().is_some_and(|name| name.trim().is_empty())
            {
                return Err(refused(format!(
                    "the column `{full}` of `{}` is empty or blank",
                    self.long_name
                )));
            }
            if matches!(property["x-kind"].as_str(), Some("path" | "output_path"))
                && let Some(path) = value.as_str()
            {
                let wrong = if path.trim().is_empty() {
                    Some("is empty or blank")
                } else if path.chars().any(char::is_control) {
                    Some("holds a control character")
                } else {
                    None
                };
                if let Some(wrong) = wrong {
                    return Err(refused(format!(
                        "the path `{full}` of `{}` {wrong}",
                        self.long_name
                    )));
                }
            }
        }
        Ok(())
    }

    /// Whether `items`, the list given for the argument `key`, is what its
    /// `property` admits: at least its `minItems`, each item within any numeric
    /// bounds and of the type its `items` gives, each `column` item not empty
    /// or blank, and each object item admitted against `items`'s schema.
    fn admit_items(
        &self,
        key: &str,
        property: &serde_json::Value,
        items: &[serde_json::Value],
    ) -> Result<()> {
        let long_name = self.long_name;
        let shape = &property["items"];
        if let Some(min_items) = property["minItems"].as_u64()
            && (items.len() as u64) < min_items
        {
            return Err(refused(format!(
                "the list `{key}` of `{long_name}` is shorter than its `minItems` of {min_items}: {}",
                serde_json::Value::from(items)
            )));
        }
        for (idx, item) in items.iter().enumerate() {
            for (bound, beyond, limit) in [
                ("minimum", Ordering::Less, &shape["minimum"]),
                ("maximum", Ordering::Greater, &shape["maximum"]),
            ] {
                if compare_numbers(item, limit) == Some(beyond) {
                    return Err(refused(format!(
                        "each item of the argument `{key}` of `{long_name}` has a {bound} of {limit}, not {item}"
                    )));
                }
            }
            for (bound, within, limit) in [
                ("greater", Ordering::Greater, &shape["exclusiveMinimum"]),
                ("less", Ordering::Less, &shape["exclusiveMaximum"]),
            ] {
                if compare_numbers(item, limit).is_some_and(|side| side != within) {
                    return Err(refused(format!(
                        "each item of the argument `{key}` of `{long_name}` must be {bound} than {limit}, not {item}"
                    )));
                }
            }
            if let Some(ty) = shape["type"].as_str()
                && !is_of_type(item, ty)
            {
                return Err(refused(format!(
                    "each item of the argument `{key}` of `{long_name}` is {} {ty}, not {item}",
                    article(ty)
                )));
            }
            if shape["x-kind"] == "column" && item.as_str().is_some_and(|n| n.trim().is_empty()) {
                return Err(refused(format!(
                    "the column `{key}` of `{long_name}` holds a name that is empty or blank: {}",
                    serde_json::Value::from(items)
                )));
            }
            if shape["type"] == "object"
                && let Some(obj) = item.as_object()
            {
                let item_label = format!("{key}[{idx}]");
                self.admit_object(shape, obj, Some(&item_label))?;
            }
        }
        Ok(())
    }

    /// The tables a request names for the operation to read, `on` and `reads`,
    /// as [`Reads`]: `on` fills the role `table`, and each key of `reads` names
    /// a role of kind `table` the operation reads, its value a table name for a
    /// single role or a list of names for a list.
    ///
    /// Refused, each naming the role: `on` beside `reads.table`, since both
    /// name the one table (`on` beside any other role is admitted); a role the
    /// operation does not read; a role of another kind, such as the `column` a
    /// table operation is asked from, which is supplied by where the operation
    /// is asked from and not by the request; a value that is neither a name
    /// nor a list of names; a list for a single role, and one name for a list;
    /// a list shorter than its role's `min_items`; and a required role left
    /// empty. An operation that reads no table refuses `on` and any role at
    /// all. Whether a step makes each table is not asked here: see
    /// [`made_by_a_step`].
    pub(super) fn admit_reads(
        &self,
        on: Option<&str>,
        reads: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Reads> {
        let long_name = self.long_name;
        let tables: Vec<&Role> = self.reads.iter().filter(|r| r.kind == "table").collect();
        if tables.is_empty() {
            if on.is_some() || !reads.is_empty() {
                return Err(refused(format!(
                    "`{long_name}` reads no table, so it takes no `on` and no table in `reads`"
                )));
            }
            return Ok(Reads::default());
        }
        if on.is_some() && reads.contains_key("table") {
            return Err(refused(format!(
                "`on` and `reads` both name the table `{long_name}` reads as `table`; give it in one"
            )));
        }
        let read = || {
            tables
                .iter()
                .map(|role| format!("`{}`", role.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        for role_name in reads.keys() {
            match self.reads.iter().find(|r| r.name == role_name) {
                None => {
                    return Err(refused(format!(
                        "`{long_name}` reads no role `{role_name}`; the tables it reads are in {}",
                        read()
                    )));
                }
                Some(role) if role.kind != "table" => {
                    return Err(refused(format!(
                        "the role `{role_name}` of `{long_name}` is a {}, which a request does \
                         not fill; the tables it reads are in {}",
                        role.kind,
                        read()
                    )));
                }
                Some(_) => {}
            }
        }

        let mut admitted = Vec::new();
        for role in tables {
            let on = on
                .filter(|_| role.name == "table")
                .map(serde_json::Value::from);
            let Some(value) = on.as_ref().or_else(|| reads.get(role.name)) else {
                if role.required {
                    let shorthand = if role.name == "table" {
                        ": `on` is required (`--on`), or `table` in `reads` (`--read table=`)"
                    } else {
                        ""
                    };
                    return Err(refused(format!(
                        "`{long_name}` reads a table in the role `{}`, and none was given{shorthand}",
                        role.name
                    )));
                }
                continue;
            };
            let named = match value {
                serde_json::Value::String(table) => Some((false, vec![table.clone()])),
                serde_json::Value::Array(items) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .map(|tables| (true, tables)),
                _ => None,
            };
            let Some((is_list, named)) = named else {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` takes a table name or a list of names, not \
                     {value}",
                    role.name
                )));
            };
            if is_list && !role.list {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` reads one table, not a list: {value}",
                    role.name
                )));
            }
            if !is_list && role.list {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` reads a list of tables, not one name: give \
                     [{value}]",
                    role.name
                )));
            }
            if let Some(min_items) = role.min_items
                && (named.len() as u64) < min_items
            {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` reads at least {min_items} tables, not {}",
                    role.name,
                    named.len()
                )));
            }
            admitted.push((role.name, named));
        }
        Ok(Reads(admitted))
    }
}

/// `value` compared with `bound`, two JSON numbers: exactly when both are
/// integers, so a `maximum` of the largest `BIGINT` holds against one past it,
/// and as floating point otherwise. `None` when either is not a number, as a
/// bound a property does not set is not.
fn compare_numbers(value: &serde_json::Value, bound: &serde_json::Value) -> Option<Ordering> {
    let integer = |v: &serde_json::Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    match (integer(value), integer(bound)) {
        (Some(value), Some(bound)) => Some(value.cmp(&bound)),
        _ => value.as_f64()?.partial_cmp(&bound.as_f64()?),
    }
}

/// The indefinite article a refusal puts before the JSON Schema type `ty`.
fn article(ty: &str) -> &'static str {
    if ty.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

/// Whether `value` is of the JSON Schema type `ty`. A type the schema language
/// does not name admits any value.
pub(super) fn is_of_type(value: &serde_json::Value, ty: &str) -> bool {
    match ty {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

/// The SQL clause an annotated argument is written into, which fixes both the
/// probe [`one_statement`] parses it inside and the word a refusal calls it by.
/// `filter-rows`' `where` is a `WHERE` condition; `sort-rows`' `order_by` is an
/// `ORDER BY` order. A value whose `x-kind` names neither has no clause and is
/// not checked as one: a probed kind, such as an `expression`, is gated in its
/// probe by [`probed`], and a `column` is a name, not SQL, which
/// [`Operation::admit`] checks apart.
pub(super) struct Clause {
    /// The SQL keyword the value follows in the one-statement probe.
    pub(super) keyword: &'static str,
    /// What a refusal calls the value.
    pub(super) noun: &'static str,
}

impl Clause {
    /// The clause a value carrying this `x-kind` is written into, or `None` when
    /// the annotation names no clause arc parse-checks.
    pub(super) fn of(x_kind: &serde_json::Value) -> Option<Clause> {
        match x_kind.as_str() {
            Some("condition") => Some(Clause {
                keyword: "WHERE",
                noun: "condition",
            }),
            Some("order") => Some(Clause {
                keyword: "ORDER BY",
                noun: "order",
            }),
            _ => None,
        }
    }
}

/// A clause goes into the step's SQL verbatim, so arc records it only when DuckDB
/// reads `SELECT 1 <clause> <value>` as exactly one statement — `SELECT 1 WHERE
/// amount > 100` for a `filter-rows` condition, `SELECT 1 ORDER BY amount desc`
/// for a `sort-rows` order. The value is put after `clause.keyword` in that probe
/// and handed to [`duckdb_statement_count`], which asks DuckDB to split the text
/// into statements without binding or running any of them. The two other
/// outcomes are refused at record time, the directory untouched:
///
/// * DuckDB reads more than one statement — a `;` outside every string and
///   comment, with SQL after it, such as `amount > 100; DROP TABLE orders` or
///   `amount desc; DROP TABLE orders` — which would make the recorded step do
///   more than the operation.
/// * DuckDB cannot parse the probe at all (`duckdb_statement_count` is `0`).
///   `arc run` hands the recorded file to the `duckdb` CLI's `-f`, which runs
///   each statement it can read before it reaches the part it cannot, so a
///   runnable `;`-terminated prefix followed by an unparseable tail —
///   `amount > 100; DROP TABLE orders; zzz`, or the same closing with a `.`
///   dot-command — would still drop `orders` on a run
///   (`arc_run_runs_a_valid_prefix_before_an_unparseable_tail` in
///   `tests/operation_record.rs` shows the run doing exactly that). arc will
///   not record a value it cannot confirm is a single statement.
///
/// Because DuckDB's own parser draws the line, however it reads a string or a
/// comment — `E'\''` backslash escapes and a `--` comment ended by a carriage
/// return included — a `;` inside one stays in the one statement. A value ending
/// in a bare `;` with nothing after it, such as `amount > 100;`, is a single
/// statement and is recorded. Whether a value also binds to the table, rather
/// than only parsing as one statement, is a later parse's to judge, so
/// `amount > 100 UNION ALL SELECT * FROM orders` and `amount desc LIMIT 1` — each
/// one statement — are recorded as written.
pub(super) fn one_statement(key: &str, clause: Clause, value: &str) -> Result<()> {
    let probe = format!("SELECT 1 {} {value}", clause.keyword);
    match duckdb_statement_count(&probe) {
        1 => Ok(()),
        0 => Err(refused(format!(
            "the {} `{key}` is not one SQL statement DuckDB can parse, so arc cannot \
             record it as one: {value}",
            clause.noun
        ))),
        _ => Err(second_statement(clause.noun, key, value)),
    }
}

/// Whether `value`, written after `opening` as the step writes it, leaves the
/// statement it is written into whole: `Ok`, or the [`second_statement`] refusal
/// when it holds a `;` outside every string and comment that ends the statement.
/// DuckDB is asked twice, neither time binding or running anything: whether it
/// reads `<opening><value>` as more than one statement, a `;` with SQL after it;
/// and whether it reads two once a select is put on the line after, a `;` with
/// nothing after it, which in the step would end the statement before the SQL
/// the step writes after the value. A value with no such `;` does not parse with
/// the select after it, and counts `0` there. [`probed`] asks it of each probed
/// fragment after `SELECT `; [`dedupe_rows_checks`](super::row_ops::dedupe_rows_checks) and `limit_rows_checks` of
/// an order after `SELECT 1 ORDER BY `, before they probe it where the step
/// writes it, so `amount desc;` is refused for its `;`.
pub(super) fn ends_no_statement(opening: &str, noun: &str, key: &str, value: &str) -> Result<()> {
    let written = format!("{opening}{value}");
    if duckdb_statement_count(&written) > 1
        || duckdb_statement_count(&format!("{written}\nSELECT 1")) > 1
    {
        return Err(second_statement(noun, key, value));
    }
    Ok(())
}

/// The refusal of a value whose probe DuckDB reads as more than one statement:
/// a `;` outside every string and comment, with SQL after it, or, where the step
/// writes SQL after the value, with nothing after it. [`one_statement`] and
/// [`ends_no_statement`] give it in the one wording, `noun` saying what the value
/// is.
fn second_statement(noun: &str, key: &str, value: &str) -> Error {
    refused(format!(
        "the {noun} `{key}` holds a `;` outside a string or a comment, which would end \
         the step's statement and begin another: {value}"
    ))
}

/// The alias each probe ends in. A trailing `--` comment swallows it and a comma
/// list puts another item after it, so a probe whose last item is not called this
/// is one in which the value did not stay where the step puts it.
pub(super) const SENTINEL: &str = "__arc_probe";

/// A SQL fragment an annotated argument is, gated in a probe that reproduces what
/// follows the fragment in the step: what a refusal calls it, the probe it is
/// written into, and what the probe's select list must be for the fragment to be
/// admitted. A `condition` and an `order` are gated as a [`Clause`] instead, by
/// [`one_statement`] alone.
pub(super) struct Probe {
    /// What a refusal calls the value.
    noun: &'static str,
    /// The probe `value` is written into, ending in the [`SENTINEL`] alias.
    pub(super) probe: fn(value: &str) -> String,
    /// Whether the select list DuckDB reads in the probe is the one the fragment
    /// should give: `Ok`, or what the fragment is instead, as a refusal says it
    /// after the value's name.
    admits: fn(items: &[serde_json::Value]) -> std::result::Result<(), &'static str>,
}

/// What a refusal says of a fragment whose probe is not the one select its kind
/// gives, after the value's name.
const NOT_ONE: &str = "is not one SQL";

/// The probe of an `expression`: `SELECT 1, <value> AS __arc_probe`, which must
/// read as exactly two items, the probe's own `1` and then one called
/// [`SENTINEL`] that is one value for each row ([`one_value_per_row`]). The value
/// follows a comma, as it does in each step that writes one — `SELECT *, <value>`
/// in `derive-column`, `coalesce(<column>, <value>)` in `fill-nulls` — so a
/// leading `ALL`, which DuckDB reads as the select's own `SELECT ALL` when the
/// value opens the list, does not parse here as it does not in the step.
/// `1 FROM orders` and `a UNION SELECT b` are not a bare select, `amount, note`
/// is three items, and `amount * 2 -- double` leaves the last item without the
/// alias.
pub(super) const EXPRESSION: Probe = Probe {
    noun: "expression",
    probe: |value| format!("SELECT 1, {value} AS {SENTINEL}"),
    admits: |items| match items {
        [_, item] if item["alias"] == SENTINEL => {
            one_value_per_row(item).map_err(|spread| match spread {
                Spread::Columns => "expands to several columns, where the step adds one",
                Spread::Rows => "changes the number of rows, where the step keeps every row",
            })
        }
        _ => Err(NOT_ONE),
    },
};

/// The probe of a `select-list`: `SELECT 1, <value>, 1 AS __arc_probe`, which
/// must read as at least three items: the probe's own `1`, then the value's, each
/// one value for each row ([`one_value_per_row`]), and last one called
/// [`SENTINEL`]. The value may list several items, each with an alias. It follows
/// a comma, as `summarise-rows`' `aggregates` does after a `group_by`, so a
/// leading `ALL`, which DuckDB reads as the select's own `SELECT ALL` when the
/// value opens the list, is refused; a list that opens the step's select could
/// take one, but gains nothing by it. `count(*) FROM other` and
/// `a UNION SELECT b` are not a bare select, and `count(*) AS n -- all` swallows
/// the sentinel item. A star would widen the list to every column of the table,
/// and an `unnest` would change the number of rows the step groups or
/// summarises, so each is refused. The number of items DuckDB reads between the
/// probe's own two is the number [`summarise_rows_sql`](super::row_ops::summarise_rows_sql) groups by.
pub(super) const SELECT_LIST: Probe = Probe {
    noun: "select list",
    probe: |value| format!("SELECT 1, {value}, 1 AS {SENTINEL}"),
    admits: |items| match items {
        [_, listed @ .., last] if !listed.is_empty() && last["alias"] == SENTINEL => listed
            .iter()
            .try_for_each(one_value_per_row)
            .map_err(|spread| match spread {
                Spread::Columns => {
                    "has an item that expands to several columns, where each item gives one"
                }
                Spread::Rows => "changes the number of rows the step reads",
            }),
        _ => Err(NOT_ONE),
    },
};

/// The probe of a `partition` key: the [`SELECT_LIST`] probe and its check, in
/// the words of a partition key. A `)` that would close the window the key is
/// written into does not parse in it, a clause such as `ORDER BY` is not a bare
/// select, and a star or an `unnest` is refused as in a select list. An alias,
/// which a select list takes and `PARTITION BY` does not, passes here and is
/// refused by [`dedupe_rows_checks`](super::row_ops::dedupe_rows_checks), which probes the key in its window.
pub(super) const PARTITION: Probe = Probe {
    noun: "partition key",
    ..SELECT_LIST
};

/// The probe of a `type`: `SELECT CAST(NULL AS <value>) AS __arc_probe`, which
/// must read as exactly one item, a `CAST`, called [`SENTINEL`], whose child is
/// the probe's own `NULL`. `INTEGER) AS x, (1` closes the cast and adds an item,
/// so the select lists two; `INTEGER) --` leaves the item without the alias; and
/// `INTEGER)::DECIMAL(10,2` is one `CAST` item too, but of a cast, so the step
/// would convert through `INTEGER` first. None is a type.
const TYPE: Probe = Probe {
    noun: "type",
    probe: |value| format!("SELECT CAST(NULL AS {value}) AS {SENTINEL}"),
    admits: |items| match items {
        [item]
            if item["alias"] == SENTINEL
                && item["class"] == "CAST"
                && item["child"]["class"] == "CONSTANT" =>
        {
            Ok(())
        }
        _ => Err(NOT_ONE),
    },
};

/// Whether `node`, an item of DuckDB's tree, gives one value for each row it is
/// written into: `Ok`, or why not. A star — `*`, `orders.*`, `* EXCLUDE (..)`,
/// `COLUMNS(..)`, alone or inside a function — and a `*COLUMNS(..)` unpacked into
/// a call read as one item in the probe but expand to several columns in the
/// step; an `unnest`, an `unlist` or a `generate_subscripts` gives several rows
/// for one, the last a row for each index of a list. A subquery is not
/// looked inside: its star reads its own `FROM`, and it gives one value, so
/// `EXISTS (SELECT * FROM orders)` is admitted. `count(*)` holds no star node.
/// Each probe that walks an item says in its own words what the [`Spread`] would
/// do to its step.
pub(super) fn one_value_per_row(node: &serde_json::Value) -> std::result::Result<(), Spread> {
    match node {
        serde_json::Value::Object(fields) => {
            if node["class"] == "SUBQUERY" {
                return Ok(());
            }
            if node["class"] == "STAR" || node["type"] == "OPERATOR_UNPACK" {
                return Err(Spread::Columns);
            }
            if node["class"] == "FUNCTION"
                && node["function_name"].as_str().is_some_and(|name| {
                    ["unnest", "unlist", "generate_subscripts"]
                        .iter()
                        .any(|spreading| name.eq_ignore_ascii_case(spreading))
                })
            {
                return Err(Spread::Rows);
            }
            fields.values().try_for_each(one_value_per_row)
        }
        serde_json::Value::Array(items) => items.iter().try_for_each(one_value_per_row),
        _ => Ok(()),
    }
}

/// How an item that is not one value for each row spreads, as
/// [`one_value_per_row`] finds it.
pub(super) enum Spread {
    /// A star or an unpacked `COLUMNS(..)`: one item in the probe, several
    /// columns in the step.
    Columns,
    /// An `unnest`, an `unlist` or a `generate_subscripts`: several rows for one.
    Rows,
}

impl Probe {
    /// The probe a value carrying this `x-kind` is gated in, or `None` when the
    /// annotation names no fragment arc probes.
    fn of(x_kind: &serde_json::Value) -> Option<Probe> {
        match x_kind.as_str() {
            Some("expression") => Some(EXPRESSION),
            Some("type") => Some(TYPE),
            Some("select-list") => Some(SELECT_LIST),
            Some("partition") => Some(PARTITION),
            _ => None,
        }
    }
}

/// Whether `value`, the argument `key` of the operation `operation`, is the one
/// fragment `probe` gates. Refused, the directory untouched, when:
///
/// * it holds [`SENTINEL`], in any case, since a value that supplies the alias
///   itself could hide what follows it behind a comment and still pass;
/// * it holds a `;` that ends `SELECT <value>`, with SQL after it or with
///   nothing ([`ends_no_statement`]), in the wording [`one_statement`] gives the
///   same `;`. The value is counted on its own and not in its probe, since what
///   the probe puts after it can stop a second statement from parsing —
///   `amount; DROP TABLE orders AS __arc_probe` — and the `;` would then be
///   refused as something else;
/// * DuckDB cannot parse the probe, or reads it as anything but a bare select
///   ([`bare_select`]) whose select list `probe.admits`, with the reason
///   `admits` gives.
pub(super) fn probed(operation: &str, key: &str, probe: Probe, value: &str) -> Result<()> {
    if value.to_ascii_lowercase().contains(SENTINEL) {
        return Err(refused(format!(
            "the {} `{key}` of `{operation}` holds `{SENTINEL}`, the name arc's check of it \
             reserves: {value}",
            probe.noun
        )));
    }
    ends_no_statement("SELECT ", probe.noun, key, value)?;
    let noun = probe.noun;
    let admitted = probe_items(&(probe.probe)(value))
        .ok_or(NOT_ONE)
        .and_then(|items| (probe.admits)(&items));
    admitted.map_err(|reason| {
        let reason = if reason == NOT_ONE {
            format!("{NOT_ONE} {noun}")
        } else {
            reason.to_string()
        };
        refused(format!(
            "the {noun} `{key}` of `{operation}` {reason}: {value}"
        ))
    })
}

/// The select list of `probe`, when DuckDB reads it as one statement whose tree
/// [`bare_select`] accepts; `None` when DuckDB cannot parse it, reads more than
/// one statement in it, or reads a select that does more than list its items. It
/// is asked on the thread's [`on_reader`] database, and binds and runs nothing.
/// The statements are counted in the tree itself: DuckDB gives a tree for each
/// statement of a text that is all selects, and an error for a text that does not
/// parse or holds anything else, so no second parse is needed.
pub(super) fn probe_items(probe: &str) -> Option<Vec<serde_json::Value>> {
    let tree = on_reader(|con| tree(con, probe))??;
    if !bare_select(&tree) {
        return None;
    }
    tree["statements"][0]["node"]["select_list"]
        .as_array()
        .cloned()
}

/// Whether `tree`, DuckDB's tree of a text, is one statement that is a bare
/// select: a `SELECT_NODE` that reads no table and has no `WHERE`, `GROUP BY`,
/// `HAVING`, `QUALIFY`, sample, modifier (`ORDER BY`, `LIMIT`, `DISTINCT`) or
/// CTE. `false` for any other tree, a parse error's included. A `GROUP BY ALL`
/// leaves the grouping lists empty and is told by the node's aggregate handling,
/// which a bare select leaves standard.
pub(super) fn bare_select(tree: &serde_json::Value) -> bool {
    let Some([statement]) = tree["statements"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let node = &statement["node"];
    let empty = |field: &serde_json::Value| field.as_array().is_some_and(Vec::is_empty);
    node["type"] == "SELECT_NODE"
        && node["from_table"]["type"] == "EMPTY"
        && ["where_clause", "having", "qualify", "sample"]
            .iter()
            .all(|field| node[field].is_null())
        && ["group_expressions", "group_sets", "modifiers"]
            .iter()
            .all(|field| empty(&node[field]))
        && empty(&node["cte_map"]["map"])
        && node["aggregate_handling"] == "STANDARD_HANDLING"
}
