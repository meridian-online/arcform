//! Hold a Data Package descriptor to the Parquet it describes.
//!
//! `datapackage_describe` writes a descriptor from two halves: what FineType read off
//! the data, and what a person wrote in the overrides sidecar. The second half is a
//! claim nobody checked: a sidecar can declare a `minimum` the data goes below, a
//! primary key that repeats, or a foreign key whose values the referenced table does
//! not hold, and the descriptor would publish it. This module reads every such claim
//! back against the rows, as SQL generated from the descriptor, before the step writes
//! anything.
//!
//! What it holds, for the descriptor's one resource:
//!
//! 1. **Fields.** Every declared field is a column of the Parquet, every column is
//!    declared, and no field is declared twice.
//! 2. **Types.** Each field's Table Schema `type` can be read from the column's
//!    physical type without parsing it (`string` over BIGINT is as wrong as `integer`
//!    over VARCHAR).
//! 3. **Constraints.** `required`, `unique`, `pattern`, `minLength`, `maxLength`,
//!    `minimum`, `maximum` and `enum`, over every row. A constraint keyword it does not
//!    evaluate is refused rather than passed: an unchecked constraint must not read as
//!    a held one.
//! 4. **Primary key.** No row has a NULL in it, and no two rows share it.
//! 5. **Foreign keys.** Every row whose key columns are all set finds a row with the
//!    same values in the referenced fields. A reference to the same resource (`""`) is
//!    read from the same Parquet; a reference to another resource is read from the file
//!    the step's `references:` lists for it, and refused when there is none.
//!
//! Every disagreement is collected, so one run names them all.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::sql_string_literal as quote_str;

/// The constraint keywords this check evaluates. Anything else on a field is refused.
const SUPPORTED: &[&str] = &[
    "required",
    "unique",
    "pattern",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "enum",
];

const INTEGER_PHYSICAL: &[&str] = &[
    "TINYINT",
    "SMALLINT",
    "INTEGER",
    "BIGINT",
    "HUGEINT",
    "UTINYINT",
    "USMALLINT",
    "UINTEGER",
    "UBIGINT",
    "UHUGEINT",
];
const DATETIME_PHYSICAL: &[&str] = &[
    "TIMESTAMP",
    "TIMESTAMP WITH TIME ZONE",
    "TIMESTAMP_NS",
    "TIMESTAMP_MS",
    "TIMESTAMP_S",
];

/// The physical types a declared Table Schema `type` may be read from without parsing
/// or reinterpreting the stored value. `None` for `any`, which reads every type, and
/// for a type name Table Schema does not define, which the caller reports.
fn coercible(declared: &str) -> Option<Vec<&'static str>> {
    let mut v: Vec<&'static str> = Vec::new();
    match declared {
        // A UUID reads as one canonical text without parsing, and Table Schema has no
        // uuid type, so `string` is the honest description of one.
        "string" => v.extend(["VARCHAR", "UUID"]),
        "integer" | "year" => v.extend(INTEGER_PHYSICAL),
        "number" => {
            v.extend(INTEGER_PHYSICAL);
            v.extend(["FLOAT", "DOUBLE", "DECIMAL"]);
        }
        "boolean" => v.push("BOOLEAN"),
        "date" => v.push("DATE"),
        "time" => v.push("TIME"),
        "datetime" => v.extend(DATETIME_PHYSICAL),
        "yearmonth" => v.extend(["VARCHAR", "DATE"]),
        "duration" => v.push("INTERVAL"),
        "object" => v.extend(["STRUCT", "MAP", "JSON"]),
        "array" | "list" => v.push("LIST"),
        "geojson" => v.extend(["VARCHAR", "STRUCT", "JSON"]),
        "geopoint" => v.extend(["VARCHAR", "STRUCT", "LIST"]),
        _ => return None,
    }
    Some(v)
}

/// What `minLength` and `maxLength` measure: the element count of a LIST or MAP, as Table
/// Schema reads them on a collection, and the length of the text of anything else.
fn size_of(col: &str, full_type: &str) -> String {
    match normalise_physical(full_type).as_str() {
        "LIST" => format!("len({col})"),
        "MAP" => format!("cardinality({col})"),
        _ => format!("length(CAST({col} AS VARCHAR))"),
    }
}

/// Whether a normalised physical type is a number.
fn is_numeric(phys: &str) -> bool {
    INTEGER_PHYSICAL.contains(&phys) || ["FLOAT", "DOUBLE", "DECIMAL"].contains(&phys)
}

/// `DECIMAL(18,3)` → `DECIMAL`, `STRUCT(...)` → `STRUCT`, `VARCHAR[]` → `LIST`.
fn normalise_physical(t: &str) -> String {
    let t = t.trim().to_uppercase();
    if t.ends_with(']') {
        return "LIST".to_string();
    }
    t.split('(').next().unwrap_or("").trim().to_string()
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A JSON value as the text DuckDB's `CAST(<col> AS VARCHAR)` would render for it, so
/// an `enum` member compares with the column's own rendering.
fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A field name or an array of them, as Table Schema allows for keys.
fn names_of(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(a) if !a.is_empty() => a
            .iter()
            .map(|n| n.as_str().map(String::from))
            .collect::<Option<Vec<_>>>(),
        _ => None,
    }
}

/// The columns of `cols` that `physical` lacks, quoted and listed, or `None` when it has
/// them all. A key may name its columns as one string, which the merge's relational
/// check does not read, so the check here does not count on it.
fn missing_columns(cols: &[String], physical: &BTreeMap<String, String>) -> Option<String> {
    let missing: Vec<String> = cols
        .iter()
        .filter(|c| !physical.contains_key(*c))
        .map(|c| format!("'{c}'"))
        .collect();
    (!missing.is_empty()).then(|| missing.join(", "))
}

/// One probe in the single constraint scan: a SQL predicate that is true of a row
/// breaking the constraint.
struct Probe {
    field: String,
    rule: String,
    what: String,
    predicate: String,
    /// Whether the count is out of every row (`required`) or the non-null values.
    of_all_rows: bool,
}

/// Hold `descriptor` to the rows of `parquet`. `references` maps a foreign key's
/// referenced resource name to the Parquet holding it. `Ok(())` when every claim
/// holds, else every disagreement, one per line.
pub(crate) fn hold(
    descriptor: &Value,
    parquet: &Path,
    references: &BTreeMap<String, PathBuf>,
) -> Result<(), Vec<String>> {
    let conn = crate::scratch_duckdb::open_in_memory()
        .map_err(|e| vec![format!("could not open DuckDB to read the data: {e}")])?;
    // An offset-free datetime bound or enum member means the same instant on every host.
    // Without ICU there is no TimeZone setting and DuckDB already reads them as UTC.
    let _ = conn.execute_batch("SET TimeZone = 'UTC';");
    let source = format!(
        "read_parquet({})",
        quote_str(&parquet.display().to_string())
    );
    conn.execute_batch(&format!("CREATE TEMP VIEW _d AS SELECT * FROM {source};"))
        .map_err(|e| vec![format!("could not read {}: {e}", parquet.display())])?;
    let physical = columns(&conn, "_d").map_err(|e| {
        vec![format!(
            "could not read the columns of {}: {e}",
            parquet.display()
        )]
    })?;

    let resources = descriptor
        .get("resources")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if resources.len() != 1 {
        return Err(vec![format!(
            "the descriptor has {} resources; describe writes one, for the one Parquet it reads",
            resources.len()
        )]);
    }
    let schema = resources[0].get("schema").cloned().unwrap_or(Value::Null);
    let fields: Vec<&serde_json::Map<String, Value>> = schema
        .get("fields")
        .and_then(Value::as_array)
        .map(|f| f.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();

    let mut found: Vec<String> = Vec::new();

    // 1) Fields.
    let mut declared: Vec<&str> = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        match f.get("name").and_then(Value::as_str) {
            Some(n) => declared.push(n),
            None => found.push(format!("field {i}: declares no name")),
        }
    }
    let mut seen = BTreeSet::new();
    for n in &declared {
        if !seen.insert(*n) {
            found.push(format!("field '{n}': declared more than once"));
        }
    }
    for n in &declared {
        if !physical.contains_key(*n) {
            found.push(format!("field '{n}': not a column of the Parquet"));
        }
    }
    for col in physical.keys() {
        if !seen.contains(col.as_str()) {
            found.push(format!("column '{col}': in the Parquet but not declared"));
        }
    }

    // 2) Types, and 3) the constraint probes.
    let mut probes: Vec<Probe> = Vec::new();
    let mut unique: Vec<String> = Vec::new();
    for f in &fields {
        let Some(name) = f.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(full_type) = physical.get(name) else {
            continue;
        };
        let phys = normalise_physical(full_type);
        let declared_type = f.get("type").and_then(Value::as_str).unwrap_or("any");
        let readable = if declared_type == "any" {
            true
        } else {
            match coercible(declared_type) {
                Some(ok) if ok.contains(&phys.as_str()) => true,
                Some(_) => {
                    found.push(format!(
                        "field '{name}': type '{declared_type}' cannot be read from the column's \
                         physical type {phys}"
                    ));
                    false
                }
                None => {
                    found.push(format!(
                        "field '{name}': type '{declared_type}' is not a Table Schema type"
                    ));
                    false
                }
            }
        };
        let Some(constraints) = f.get("constraints") else {
            continue;
        };
        let Some(constraints) = constraints.as_object() else {
            found.push(format!("field '{name}': constraints is not an object"));
            continue;
        };
        field_probes(
            &conn,
            DeclaredField {
                name,
                declared_type,
                full_type,
                readable,
            },
            constraints,
            &mut probes,
            &mut unique,
            &mut found,
        );
    }
    found.extend(run_probes(&conn, &probes));
    for name in &unique {
        let col = quote_ident(name);
        let sql = format!(
            "SELECT count(*), sum(n), any_value(v) FROM (SELECT CAST({col} AS VARCHAR) AS v, \
             count(*) AS n FROM _d WHERE {col} IS NOT NULL GROUP BY {col} HAVING count(*) > 1)"
        );
        match conn.query_row(&sql, [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        }) {
            Ok((0, _, _)) => {}
            Ok((values, rows, example)) => found.push(format!(
                "field '{name}': constraints.unique: {values} value(s) repeat across {} row(s){}",
                rows.unwrap_or(0),
                example.map_or_else(String::new, |e| format!("; e.g. '{e}'"))
            )),
            Err(e) => found.push(format!(
                "field '{name}': constraints.unique: scan failed: {e}"
            )),
        }
    }

    // 4) Primary key.
    if let Some(pk) = schema.get("primaryKey") {
        match names_of(pk) {
            None => found.push(format!(
                "primaryKey {pk}: neither a field name nor a non-empty array of field names"
            )),
            Some(cols) => match missing_columns(&cols, &physical) {
                None => found.extend(primary_key(&conn, &cols)),
                Some(missing) => found.push(format!(
                    "primaryKey [{}]: names {missing}, not a column of the Parquet",
                    cols.join(", ")
                )),
            },
        }
    }

    // 5) Foreign keys.
    if let Some(fks) = schema.get("foreignKeys") {
        match fks.as_array() {
            Some(fks) => {
                for (i, fk) in fks.iter().enumerate() {
                    found.extend(foreign_key(&conn, i, fk, &physical, references));
                }
            }
            None => found.push("foreignKeys: not an array".to_string()),
        }
    }

    if found.is_empty() { Ok(()) } else { Err(found) }
}

/// Each column of `relation` with its physical type as DuckDB states it.
fn columns(conn: &duckdb::Connection, relation: &str) -> duckdb::Result<BTreeMap<String, String>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT column_name, column_type FROM (DESCRIBE SELECT * FROM {relation})"
    ))?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    rows.collect()
}

/// A field the descriptor declares, with its Parquet column's type.
#[derive(Clone, Copy)]
struct DeclaredField<'a> {
    name: &'a str,
    declared_type: &'a str,
    /// The column's physical type as DuckDB states it.
    full_type: &'a str,
    /// Whether `declared_type` can be read from `full_type`.
    readable: bool,
}

/// Turn one field's constraints into probes, and report any it cannot evaluate.
fn field_probes(
    conn: &duckdb::Connection,
    field: DeclaredField<'_>,
    constraints: &serde_json::Map<String, Value>,
    probes: &mut Vec<Probe>,
    unique: &mut Vec<String>,
    found: &mut Vec<String>,
) {
    let DeclaredField {
        name,
        declared_type,
        full_type,
        readable,
    } = field;
    let col = quote_ident(name);
    let text = format!("CAST({col} AS VARCHAR)");
    let mut probe = |rule: &str, what: String, predicate: String, of_all_rows: bool| {
        probes.push(Probe {
            field: name.to_string(),
            rule: rule.to_string(),
            what,
            predicate,
            of_all_rows,
        })
    };
    for (key, value) in constraints {
        let at = format!("field '{name}': constraints.{key}");
        match key.as_str() {
            "required" => match value {
                Value::Bool(true) => probe(
                    "required",
                    "missing though declared required".into(),
                    format!("{col} IS NULL"),
                    true,
                ),
                Value::Bool(false) => {}
                other => found.push(format!("{at}: {other} is not true or false")),
            },
            "unique" => match value {
                Value::Bool(true) => unique.push(name.to_string()),
                Value::Bool(false) => {}
                other => found.push(format!("{at}: {other} is not true or false")),
            },
            "pattern" => {
                let Some(pattern) = value.as_str() else {
                    found.push(format!("{at}: {value} is not a string"));
                    continue;
                };
                let compiles = conn.execute_batch(&format!(
                    "SELECT regexp_full_match('', {});",
                    quote_str(pattern)
                ));
                match compiles {
                    Ok(()) => probe(
                        "pattern",
                        format!("do not match {pattern}"),
                        format!(
                            "{col} IS NOT NULL AND NOT regexp_full_match({text}, {})",
                            quote_str(pattern)
                        ),
                        false,
                    ),
                    Err(e) => found.push(format!(
                        "{at}: {pattern} does not compile: {}",
                        e.to_string().lines().next().unwrap_or_default()
                    )),
                }
            }
            "minLength" | "maxLength" => {
                let Some(n) = value.as_u64() else {
                    found.push(format!("{at}: {value} is not a non-negative integer"));
                    continue;
                };
                let (op, word) = if key == "minLength" {
                    ("<", "shorter than")
                } else {
                    (">", "longer than")
                };
                probe(
                    key,
                    format!("{word} {key} {n}"),
                    format!(
                        "{col} IS NOT NULL AND {} {op} {n}",
                        size_of(&col, full_type)
                    ),
                    false,
                );
            }
            "minimum" | "maximum" => {
                let bound =
                    match range_literal(declared_type, &normalise_physical(full_type), value) {
                        Ok(b) => b,
                        Err(why) => {
                            found.push(format!("{at}: {why}"));
                            continue;
                        }
                    };
                if !readable {
                    continue; // the type disagreement is reported; comparing would fail the scan
                }
                let (op, word) = if key == "minimum" {
                    ("<", "below")
                } else {
                    (">", "above")
                };
                probe(
                    key,
                    format!("{word} {key} {}", as_text(value)),
                    format!("{col} IS NOT NULL AND {col} {op} {bound}"),
                    false,
                );
            }
            "enum" => {
                let Some(members) = value.as_array() else {
                    found.push(format!("{at}: {value} is not an array"));
                    continue;
                };
                let predicate = if members.is_empty() {
                    format!("{col} IS NOT NULL")
                } else if is_numeric(&normalise_physical(full_type)) {
                    // As DOUBLE on both sides: the member `1` matches a DOUBLE's 1.0 and a
                    // DECIMAL's 1.000, and `1.5` is not rounded to 2 as a cast into an
                    // integer column would round it. A member that is not a number is
                    // NULL, and `list_contains` skips a NULL rather than making the whole
                    // test unknown as `NOT IN` would.
                    let num = numeric_compare_type(&normalise_physical(full_type));
                    let list = members
                        .iter()
                        .map(|m| format!("TRY_CAST({} AS {num})", quote_str(&as_text(m))))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "{col} IS NOT NULL AND NOT list_contains([{list}], CAST({col} AS {num}))"
                    )
                } else if !matches!(normalise_physical(full_type).as_str(), "VARCHAR" | "UUID") {
                    // In the column's own type, so a date or boolean member matches however
                    // the column renders as text.
                    let list = members
                        .iter()
                        .map(|m| format!("TRY_CAST({} AS {full_type})", quote_str(&as_text(m))))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{col} IS NOT NULL AND NOT list_contains([{list}], {col})")
                } else {
                    let list = members
                        .iter()
                        .map(|m| quote_str(&as_text(m)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{col} IS NOT NULL AND {text} NOT IN ({list})")
                };
                probe(
                    "enum",
                    format!("outside the enum of {} member(s)", members.len()),
                    predicate,
                    false,
                );
            }
            _ => found.push(format!(
                "{at}: not a constraint this step evaluates ({}), so it refuses to call the \
                 field conformant",
                SUPPORTED.join(", ")
            )),
        }
    }
}

/// The SQL literal a `minimum` or `maximum` compares the column with, for the
/// declared type, or why there is none.
/// The type a numeric column compares in: FLOAT for a FLOAT column, whose stored 0.1
/// widened to DOUBLE is 0.10000000149…, and DOUBLE for every other number, so a bound
/// of 1.5 is not rounded into an integer column.
fn numeric_compare_type(phys: &str) -> &'static str {
    if phys == "FLOAT" { "FLOAT" } else { "DOUBLE" }
}

fn range_literal(declared_type: &str, phys: &str, value: &Value) -> Result<String, String> {
    match declared_type {
        "integer" | "number" | "year" => match value {
            Value::Number(n) => Ok(format!("CAST({n} AS {})", numeric_compare_type(phys))),
            other => Err(format!("{other} is not a number")),
        },
        "date" | "time" | "datetime" => {
            let Some(s) = value.as_str() else {
                return Err(format!("{value} is not a string"));
            };
            let cast = match declared_type {
                "date" => "DATE",
                "time" => "TIME",
                _ => "TIMESTAMP",
            };
            Ok(format!("CAST({} AS {cast})", quote_str(s)))
        }
        other => Err(format!(
            "this step evaluates minimum and maximum on integer, number, year, date, time and \
             datetime fields, not on type '{other}', so it refuses to call the field conformant"
        )),
    }
}

/// Run every probe in one pass over the data: how many rows break each, an example,
/// and what the count is out of.
fn run_probes(conn: &duckdb::Connection, probes: &[Probe]) -> Vec<String> {
    if probes.is_empty() {
        return Vec::new();
    }
    let mut selects = Vec::new();
    for p in probes {
        let col = quote_ident(&p.field);
        selects.push(format!("count(*) FILTER (WHERE {})", p.predicate));
        selects.push(format!(
            "any_value(CAST({col} AS VARCHAR)) FILTER (WHERE {})",
            p.predicate
        ));
        selects.push(format!("count({col})"));
    }
    selects.push("count(*)".to_string());
    let sql = format!("SELECT {} FROM _d", selects.join(", "));
    let row = conn.query_row(&sql, [], |r| {
        let mut out = Vec::with_capacity(probes.len());
        for i in 0..probes.len() {
            out.push((
                r.get::<_, i64>(i * 3)?,
                r.get::<_, Option<String>>(i * 3 + 1)?,
                r.get::<_, i64>(i * 3 + 2)?,
            ));
        }
        Ok((out, r.get::<_, i64>(probes.len() * 3)?))
    });
    let (counts, total) = match row {
        Ok(r) => r,
        Err(e) => return vec![format!("the constraint scan failed: {e}")],
    };
    probes
        .iter()
        .zip(counts)
        .filter(|(_, (n, _, _))| *n > 0)
        .map(|(p, (n, example, non_null))| {
            let out_of = if p.of_all_rows {
                format!("{n} of {total} row(s)")
            } else {
                format!("{n} of {non_null} non-null value(s)")
            };
            let example = example.map_or_else(String::new, |e| format!("; e.g. '{e}'"));
            format!(
                "field '{}': constraints.{}: {out_of} {}{example}",
                p.field, p.rule, p.what
            )
        })
        .collect()
}

/// A rendering of the key columns of one row, for an example: `'a'`, or `('a', NULL)`.
fn key_text(cols: &[String], alias: &str) -> String {
    let parts: Vec<String> = cols
        .iter()
        .map(|c| {
            let q = format!("{alias}{}", quote_ident(c));
            format!(
                "CASE WHEN {q} IS NULL THEN 'NULL' ELSE '''' || CAST({q} AS VARCHAR) || '''' END"
            )
        })
        .collect();
    if parts.len() == 1 {
        parts[0].clone()
    } else {
        format!("'(' || {} || ')'", parts.join(" || ', ' || "))
    }
}

/// A primary key has no NULL in any of its columns and no two rows share it.
fn primary_key(conn: &duckdb::Connection, cols: &[String]) -> Vec<String> {
    let quoted: Vec<String> = cols.iter().map(|c| quote_ident(c)).collect();
    let list = quoted.join(", ");
    let incomplete = quoted
        .iter()
        .map(|c| format!("{c} IS NULL"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let shown = format!("[{}]", cols.join(", "));
    let mut found = Vec::new();
    let sql = format!(
        "SELECT count(*), any_value({}) FROM _d WHERE {incomplete}",
        key_text(cols, "")
    );
    match conn.query_row(&sql, [], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
    }) {
        Ok((0, _)) => {}
        Ok((n, example)) => found.push(format!(
            "primaryKey {shown}: {n} row(s) have a NULL in the key{}",
            example.map_or_else(String::new, |e| format!("; e.g. {e}"))
        )),
        Err(e) => found.push(format!("primaryKey {shown}: scan failed: {e}")),
    }
    let sql = format!(
        "SELECT count(*), sum(n), any_value(k) FROM (SELECT {} AS k, count(*) AS n FROM _d \
         WHERE NOT ({incomplete}) GROUP BY {list} HAVING count(*) > 1)",
        key_text(cols, "")
    );
    match conn.query_row(&sql, [], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) {
        Ok((0, _, _)) => {}
        Ok((keys, rows, example)) => found.push(format!(
            "primaryKey {shown}: {keys} key value(s) are shared by {} row(s){}",
            rows.unwrap_or(0),
            example.map_or_else(String::new, |e| format!("; e.g. {e}"))
        )),
        Err(e) => found.push(format!("primaryKey {shown}: scan failed: {e}")),
    }
    found
}

/// Every row whose key columns are all set finds a row in the referenced resource
/// holding the same values.
fn foreign_key(
    conn: &duckdb::Connection,
    i: usize,
    fk: &Value,
    physical: &BTreeMap<String, String>,
    references: &BTreeMap<String, PathBuf>,
) -> Vec<String> {
    let at = format!("foreignKeys[{i}]");
    let Some(left) = fk.get("fields").and_then(names_of) else {
        return vec![format!(
            "{at}: fields is neither a field name nor an array of them"
        )];
    };
    let Some(reference) = fk.get("reference").and_then(Value::as_object) else {
        return vec![format!("{at}: has no reference object")];
    };
    let Some(right) = reference.get("fields").and_then(names_of) else {
        return vec![format!(
            "{at}: reference.fields is neither a field name nor an array of them"
        )];
    };
    if left.len() != right.len() {
        return vec![format!(
            "{at}: names {} field(s) but references {}",
            left.len(),
            right.len()
        )];
    }
    if let Some(missing) = missing_columns(&left, physical) {
        return vec![format!(
            "{at}: names {missing}, not a column of the Parquet"
        )];
    }
    let resource = reference
        .get("resource")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (target, shown) = if resource.is_empty() {
        ("_d".to_string(), "this resource".to_string())
    } else {
        match references.get(resource) {
            Some(path) => (
                format!("read_parquet({})", quote_str(&path.display().to_string())),
                format!("resource '{resource}' ({})", path.display()),
            ),
            None => {
                return vec![format!(
                    "{at}: references resource '{resource}', which the step cannot read; list \
                     its Parquet under `references:` in the step's `with:`"
                )];
            }
        }
    };
    let right_cols = match columns(conn, &target) {
        Ok(c) => c,
        Err(e) => return vec![format!("{at}: could not read {shown}: {e}")],
    };
    let missing: Vec<&String> = right
        .iter()
        .filter(|c| !right_cols.contains_key(*c))
        .collect();
    if !missing.is_empty() {
        return vec![format!(
            "{at}: {shown} has no column {}",
            missing
                .iter()
                .map(|c| format!("'{c}'"))
                .collect::<Vec<_>>()
                .join(", ")
        )];
    }
    let set = left
        .iter()
        .map(|c| format!("l.{} IS NOT NULL", quote_ident(c)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let on = left
        .iter()
        .zip(&right)
        .map(|(l, r)| format!("r.{} = l.{}", quote_ident(r), quote_ident(l)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let example = key_text(&left, "l.");
    let sql = format!(
        "SELECT count(*), any_value({example}) FROM _d AS l WHERE {set} AND NOT EXISTS \
         (SELECT 1 FROM {target} AS r WHERE {on})"
    );
    match conn.query_row(&sql, [], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
    }) {
        Ok((0, _)) => Vec::new(),
        Ok((n, e)) => vec![format!(
            "{at} [{}] -> {shown} [{}]: {n} row(s) hold a key the referenced fields do not{}",
            left.join(", "),
            right.join(", "),
            e.map_or_else(String::new, |e| format!("; e.g. {e}"))
        )],
        Err(e) => vec![format!("{at}: scan failed: {e}")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Parquet of `rows`, written by DuckDB from `select`, in a fresh directory.
    fn parquet(select: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.parquet");
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY ({select}) TO '{}' (FORMAT parquet);",
            path.display().to_string().replace('\'', "''")
        ))
        .unwrap();
        (dir, path)
    }

    fn descriptor(fields: Value, extra: Value) -> Value {
        let mut schema = json!({ "fields": fields });
        if let (Some(s), Some(e)) = (schema.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                s.insert(k.clone(), v.clone());
            }
        }
        json!({ "resources": [{ "name": "t", "schema": schema }] })
    }

    const ROWS: &str = "SELECT * FROM (VALUES (1, 'aa', 10.5), (2, 'bb', 20.0), (3, NULL, 30.0)) \
                        AS t(id, code, amount)";

    fn fields() -> Value {
        json!([
            { "name": "id", "type": "integer" },
            { "name": "code", "type": "string" },
            { "name": "amount", "type": "number" }
        ])
    }

    fn hold_one(d: &Value, select: &str) -> Result<(), Vec<String>> {
        let (_dir, path) = parquet(select);
        hold(d, &path, &BTreeMap::new())
    }

    fn with_constraints(field: usize, c: Value) -> Value {
        let mut f = fields();
        f[field]["constraints"] = c;
        descriptor(f, json!({}))
    }

    #[test]
    fn a_descriptor_the_data_keeps_holds() {
        let d = descriptor(
            json!([
                { "name": "id", "type": "integer", "constraints": { "required": true, "unique": true, "minimum": 1, "maximum": 3 } },
                { "name": "code", "type": "string", "constraints": { "pattern": "[a-z]{2}", "minLength": 2, "maxLength": 2, "enum": ["aa", "bb"] } },
                { "name": "amount", "type": "number", "constraints": { "minimum": 10.5 } }
            ]),
            json!({ "primaryKey": ["id"], "foreignKeys": [{ "fields": "id", "reference": { "resource": "", "fields": "id" } }] }),
        );
        assert_eq!(hold_one(&d, ROWS), Ok(()));
    }

    #[test]
    fn each_broken_constraint_is_refused_on_its_own() {
        let cases = [
            (
                1,
                json!({ "required": true }),
                "constraints.required: 1 of 3 row(s)",
            ),
            (
                1,
                json!({ "pattern": "a+" }),
                "constraints.pattern: 1 of 2 non-null value(s) do not match a+; e.g. 'bb'",
            ),
            (
                1,
                json!({ "minLength": 3 }),
                "constraints.minLength: 2 of 2",
            ),
            (
                1,
                json!({ "maxLength": 1 }),
                "constraints.maxLength: 2 of 2",
            ),
            (
                0,
                json!({ "minimum": 2 }),
                "constraints.minimum: 1 of 3 non-null value(s) below minimum 2; e.g. '1'",
            ),
            (
                2,
                json!({ "maximum": 20 }),
                "constraints.maximum: 1 of 3 non-null value(s) above maximum 20",
            ),
            (
                1,
                json!({ "enum": ["aa"] }),
                "constraints.enum: 1 of 2 non-null value(s) outside the enum of 1 member(s); e.g. 'bb'",
            ),
        ];
        for (field, c, want) in cases {
            let err = hold_one(&with_constraints(field, c.clone()), ROWS).unwrap_err();
            assert_eq!(err.len(), 1, "{c}: {err:?}");
            assert!(err[0].contains(want), "{c}: {err:?}");
            // The same constraint loosened to what the data holds passes: the refusal
            // came from the break, not from the constraint being present.
        }
        for (field, c) in [
            (1, json!({ "required": false })),
            (1, json!({ "pattern": "[ab]+" })),
            (1, json!({ "minLength": 2 })),
            (1, json!({ "maxLength": 2 })),
            (0, json!({ "minimum": 1 })),
            (2, json!({ "maximum": 30 })),
            (1, json!({ "enum": ["aa", "bb"] })),
        ] {
            assert_eq!(
                hold_one(&with_constraints(field, c.clone()), ROWS),
                Ok(()),
                "{c}"
            );
        }
    }

    #[test]
    fn a_repeated_unique_value_is_refused() {
        let rows = "SELECT * FROM (VALUES (1, 'aa', 1.0), (2, 'aa', 2.0)) AS t(id, code, amount)";
        let err = hold_one(&with_constraints(1, json!({ "unique": true })), rows).unwrap_err();
        assert_eq!(
            err,
            ["field 'code': constraints.unique: 1 value(s) repeat across 2 row(s); e.g. 'aa'"]
        );
        assert_eq!(
            hold_one(&with_constraints(1, json!({ "unique": true })), ROWS),
            Ok(())
        );
    }

    #[test]
    fn a_broken_primary_key_is_refused_for_nulls_and_repeats() {
        let d = descriptor(fields(), json!({ "primaryKey": ["code"] }));
        let err = hold_one(&d, ROWS).unwrap_err();
        assert_eq!(
            err,
            ["primaryKey [code]: 1 row(s) have a NULL in the key; e.g. NULL"]
        );

        let d = descriptor(fields(), json!({ "primaryKey": ["id", "code"] }));
        let rows = "SELECT * FROM (VALUES (1, 'aa', 1.0), (1, 'aa', 2.0), (2, 'aa', 3.0)) AS t(id, code, amount)";
        let err = hold_one(&d, rows).unwrap_err();
        assert_eq!(
            err,
            ["primaryKey [id, code]: 1 key value(s) are shared by 2 row(s); e.g. ('1', 'aa')"]
        );
        assert_eq!(
            hold_one(&descriptor(fields(), json!({ "primaryKey": "id" })), ROWS),
            Ok(())
        );
    }

    #[test]
    fn a_foreign_key_the_referenced_data_lacks_is_refused() {
        let (_other_dir, other) = parquet("SELECT * FROM (VALUES ('aa'), ('cc')) AS t(code)");
        let fk = json!({ "foreignKeys": [{ "fields": ["code"], "reference": { "resource": "codes", "fields": ["code"] } }] });
        let d = descriptor(fields(), fk);
        let (_dir, path) = parquet(ROWS);
        let refs = BTreeMap::from([("codes".to_string(), other.clone())]);
        let err = hold(&d, &path, &refs).unwrap_err();
        assert_eq!(err.len(), 1, "{err:?}");
        assert!(
            err[0].contains("1 row(s) hold a key the referenced fields do not; e.g. 'bb'"),
            "{err:?}"
        );

        // The same key over a referenced table that holds every value passes.
        let (_full_dir, full) = parquet("SELECT * FROM (VALUES ('aa'), ('bb')) AS t(code)");
        let refs = BTreeMap::from([("codes".to_string(), full)]);
        assert_eq!(hold(&d, &path, &refs), Ok(()));

        // With no file for the referenced resource, the key is refused, not passed.
        let err = hold(&d, &path, &BTreeMap::new()).unwrap_err();
        assert!(
            err[0].contains("references resource 'codes', which the step cannot read"),
            "{err:?}"
        );
    }

    #[test]
    fn a_self_referencing_foreign_key_reads_the_same_data() {
        let rows = "SELECT * FROM (VALUES (1, NULL), (2, 1), (3, 9)) AS t(id, parent)";
        let d = descriptor(
            json!([{ "name": "id", "type": "integer" }, { "name": "parent", "type": "integer" }]),
            json!({ "foreignKeys": [{ "fields": "parent", "reference": { "resource": "", "fields": "id" } }] }),
        );
        let err = hold_one(&d, rows).unwrap_err();
        assert_eq!(err.len(), 1, "{err:?}");
        assert!(
            err[0].contains("1 row(s) hold a key the referenced fields do not; e.g. '9'"),
            "{err:?}"
        );
    }

    #[test]
    fn a_key_naming_a_missing_column_as_one_string_is_refused() {
        let err = hold_one(
            &descriptor(fields(), json!({ "primaryKey": "ghost" })),
            ROWS,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ["primaryKey [ghost]: names 'ghost', not a column of the Parquet"]
        );
        let fk = json!({ "foreignKeys": [{ "fields": "ghost", "reference": { "resource": "", "fields": "id" } }] });
        let err = hold_one(&descriptor(fields(), fk), ROWS).unwrap_err();
        assert_eq!(
            err,
            ["foreignKeys[0]: names 'ghost', not a column of the Parquet"]
        );
    }

    #[test]
    fn an_enum_compares_in_the_columns_own_type() {
        // 10.5, 20.0 and 30.0 render as text as "10.5", "20.0" and "30.0"; the members
        // 20 and 30 must still match them.
        let keeps = with_constraints(2, json!({ "enum": [10.5, 20, 30] }));
        assert_eq!(hold_one(&keeps, ROWS), Ok(()));
        let breaks = with_constraints(2, json!({ "enum": [10.5, 20, "not a number"] }));
        let err = hold_one(&breaks, ROWS).unwrap_err();
        assert_eq!(err.len(), 1, "{err:?}");
        assert!(
            err[0].contains("1 of 3 non-null value(s) outside the enum of 3 member(s)"),
            "{err:?}"
        );
        let decimal = "SELECT CAST(1.5 AS DECIMAL(18,3)) AS amount";
        let d = descriptor(
            json!([{ "name": "amount", "type": "number", "constraints": { "enum": [1.5] } }]),
            json!({}),
        );
        assert_eq!(hold_one(&d, decimal), Ok(()));
        // A fractional member is not rounded into an integer column.
        let d = descriptor(
            json!([{ "name": "n", "type": "number", "constraints": { "enum": [1.5] } }]),
            json!({}),
        );
        let err = hold_one(&d, "SELECT CAST(2 AS BIGINT) AS n").unwrap_err();
        assert!(
            err[0].contains("1 of 1 non-null value(s) outside the enum"),
            "{err:?}"
        );
        // A date member matches in the column's type.
        let d = descriptor(
            json!([{ "name": "d", "type": "date", "constraints": { "enum": ["2026-01-02"] } }]),
            json!({}),
        );
        assert_eq!(hold_one(&d, "SELECT DATE '2026-01-02' AS d"), Ok(()));
    }

    #[test]
    fn a_float_column_compares_in_float() {
        let rows = "SELECT CAST(0.1 AS FLOAT) AS x";
        for c in [
            json!({ "maximum": 0.1 }),
            json!({ "minimum": 0.1 }),
            json!({ "enum": [0.1] }),
        ] {
            let d = descriptor(
                json!([{ "name": "x", "type": "number", "constraints": c.clone() }]),
                json!({}),
            );
            assert_eq!(hold_one(&d, rows), Ok(()), "{c}");
        }
        let d = descriptor(
            json!([{ "name": "x", "type": "number", "constraints": { "maximum": 0.05 } }]),
            json!({}),
        );
        assert!(hold_one(&d, rows).is_err());
    }

    #[test]
    fn a_uuid_column_reads_as_a_string() {
        let d = descriptor(json!([{ "name": "id", "type": "string" }]), json!({}));
        assert_eq!(hold_one(&d, "SELECT gen_random_uuid() AS id"), Ok(()));
        // Its enum compares the text a reader sees, so case counts.
        let rows = "SELECT CAST('0f8fad5b-d9cb-469f-a165-70867728950e' AS UUID) AS id";
        let enum_of = |m: &str| {
            descriptor(
                json!([{ "name": "id", "type": "string", "constraints": { "enum": [m] } }]),
                json!({}),
            )
        };
        assert_eq!(
            hold_one(&enum_of("0f8fad5b-d9cb-469f-a165-70867728950e"), rows),
            Ok(())
        );
        assert!(hold_one(&enum_of("0F8FAD5B-D9CB-469F-A165-70867728950E"), rows).is_err());
    }

    #[test]
    fn a_list_length_counts_its_elements() {
        let rows = "SELECT [1, 2] AS xs";
        let with = |c: Value| {
            descriptor(
                json!([{ "name": "xs", "type": "array", "constraints": c }]),
                json!({}),
            )
        };
        assert_eq!(
            hold_one(&with(json!({ "maxLength": 2, "minLength": 2 })), rows),
            Ok(())
        );
        assert!(hold_one(&with(json!({ "maxLength": 1 })), rows).is_err());
    }

    #[test]
    fn a_field_set_or_type_that_disagrees_with_the_columns_is_refused() {
        let d = descriptor(
            json!([{ "name": "id", "type": "string" }, { "name": "code", "type": "string" }, { "name": "gone", "type": "string" }]),
            json!({}),
        );
        let err = hold_one(&d, ROWS).unwrap_err();
        assert_eq!(
            err,
            [
                "field 'gone': not a column of the Parquet",
                "column 'amount': in the Parquet but not declared",
                "field 'id': type 'string' cannot be read from the column's physical type INTEGER",
            ]
        );
    }

    #[test]
    fn a_constraint_it_does_not_evaluate_is_refused_not_passed() {
        let err =
            hold_one(&with_constraints(1, json!({ "exclusiveMinimum": 1 })), ROWS).unwrap_err();
        assert_eq!(err.len(), 1);
        assert!(
            err[0].starts_with("field 'code': constraints.exclusiveMinimum: not a constraint"),
            "{err:?}"
        );
        let err = hold_one(&with_constraints(1, json!({ "minimum": "a" })), ROWS).unwrap_err();
        assert!(err[0].contains("not on type 'string'"), "{err:?}");
        let err = hold_one(&with_constraints(1, json!({ "pattern": "(" })), ROWS).unwrap_err();
        assert!(err[0].contains("does not compile"), "{err:?}");
    }
}
