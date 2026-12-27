//! Fast, type-aware table validation against JSON Schema in DuckDB.
//!
//! Used by both `arc table validate` / MCP `table_validate` (`src/inspect.rs`)
//! and the `finetype_validate@1` operator (`src/operator/finetype_validate.rs`).
//!
//! Why this exists instead of calling FineType's `finetype_validate()` SQL
//! macro directly:
//!
//! 1. **Type alignment.** `finetype_validate()` melts every column to `VARCHAR`
//!    and passes every cell as a JSON string, so JSON Schema `integer`,
//!    `number`, and `boolean` properties reject 100% of rows and numeric bounds
//!    (`minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`,
//!    `multipleOf`) are silently inert. Evaluating typed columns natively in
//!    DuckDB honours JSON Schema numeric and boolean types alongside FineType's
//!    string-pattern schemas.
//! 2. **Large-table speed.** `finetype_validate()` unpivots the whole table and
//!    calls `finetype_validate_text()` up to three times per cell, recompiling
//!    the JSON Schema and regex on every call (tens of seconds on 100k rows and
//!    minutes on millions). Evaluating standard JSON Schema constraints
//!    directly in DuckDB SQL validates millions of rows in a single vectorised
//!    scan in under a second. Columns that genuinely need FineType's extension
//!    (check-digit verification via `x-finetype-label`, non-RE2 regexes, or
//!    complex JSON Schema combinators) still route to `finetype_validate_text`,
//!    evaluated once per distinct non-null value.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use duckdb::Connection;
use serde_json::{Map, Value};

/// How many native/unconstrained columns to evaluate in a single DuckDB scan.
/// Keeps generated SQL bounded on very wide tables while validating typical
/// tables (10-40 columns) in a single pass.
const NATIVE_BATCH_SIZE: usize = 40;

/// One column of a validation report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FtColumnReport {
    pub(crate) column: String,
    pub(crate) total: i64,
    pub(crate) rejects: i64,
    pub(crate) message: String,
}

/// The full result of validating a view, retaining per-column plans so a caller
/// (such as `finetype_validate@1`) can sample offending values for drifting
/// columns using the exact same rules without re-parsing or re-probing.
pub(crate) struct ValidatedView {
    pub(crate) report: Vec<FtColumnReport>,
    plans: HashMap<String, ColumnPlan>,
}

/// Bounded offending-value sample for one drifting column:
/// `(values: Vec<(value, constraint_token, row_count)>, distinct_total)`.
pub(crate) type OffendingSample = (Vec<(String, String, i64)>, i64);

/// DuckDB column type family read from `DESCRIBE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuckTypeKind {
    Integer,
    Float,
    Decimal { precision: u8, scale: u8 },
    Boolean,
    Varchar,
    OtherScalar,
    Nested,
}

impl DuckTypeKind {
    fn from_duckdb_type(ty: &str) -> Self {
        let upper = ty.trim().to_ascii_uppercase();
        if upper.starts_with("STRUCT")
            || upper.starts_with("MAP")
            || upper.starts_with("UNION")
            || upper.ends_with(']')
        {
            return Self::Nested;
        }
        let base = upper.split('(').next().unwrap_or(&upper).trim();
        match base {
            "TINYINT" | "SMALLINT" | "INTEGER" | "INT" | "BIGINT" | "HUGEINT" | "UTINYINT"
            | "USMALLINT" | "UINTEGER" | "UBIGINT" | "UHUGEINT" => Self::Integer,
            "FLOAT" | "DOUBLE" => Self::Float,
            "DECIMAL" | "NUMERIC" => {
                let (precision, scale) = parse_decimal_precision_scale(&upper).unwrap_or((38, 0));
                Self::Decimal { precision, scale }
            }
            "BOOLEAN" | "BOOL" => Self::Boolean,
            "VARCHAR" => Self::Varchar,
            _ => Self::OtherScalar,
        }
    }

    fn is_numeric(self) -> bool {
        matches!(self, Self::Integer | Self::Float | Self::Decimal { .. })
    }
}

/// Extract `(precision, scale)` from a DuckDB `DECIMAL(p, s)` type string.
fn parse_decimal_precision_scale(upper: &str) -> Option<(u8, u8)> {
    let start = upper.find('(')?;
    let end = upper.rfind(')')?;
    let inner = &upper[start + 1..end];
    let mut parts = inner.split(',').map(str::trim);
    let precision: u8 = parts.next()?.parse().ok()?;
    let scale: u8 = parts.next().unwrap_or("0").parse().ok()?;
    Some((precision, scale))
}

/// If `val` is a plain positive decimal JSON number (no exponent) that fits
/// with `(col_precision, col_scale)` inside DuckDB's 38-digit `DECIMAL` limit,
/// return its SQL decimal literal so `(col % lit) = 0` stays exact fixed-point
/// without silently widening to `DOUBLE`.
fn exact_decimal_modulo_literal(val: &Value, col_precision: u8, col_scale: u8) -> Option<String> {
    let raw = val.as_number()?.to_string();
    if raw.starts_with('-') || raw.contains(['e', 'E']) {
        return None;
    }
    let (int_part, frac_part) = match raw.split_once('.') {
        Some((i, f)) => (i, f),
        None => (raw.as_str(), ""),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let m_int_digits = usize::from(int_part != "0") * int_part.trim_start_matches('0').len();
    let m_scale = frac_part.len();
    let col_int_digits = usize::from(col_precision.saturating_sub(col_scale));
    let needed_precision = col_int_digits.max(m_int_digits) + usize::from(col_scale).max(m_scale);
    if needed_precision <= 38 {
        Some(raw)
    } else {
        None
    }
}

/// A finite JSON number bound, keeping exact integer representation when
/// available so 64-bit integer columns are compared without `f64` rounding.
#[derive(Debug, Clone)]
enum NumBound {
    Int(i128),
    Float(f64),
}

impl NumBound {
    fn from_json(v: &Value) -> Option<Self> {
        let n = v.as_number()?;
        if let Some(i) = n.as_i64() {
            return Some(Self::Int(i128::from(i)));
        }
        if let Some(u) = n.as_u64() {
            return Some(Self::Int(i128::from(u)));
        }
        let f = n.as_f64()?;
        if f.is_finite() {
            Some(Self::Float(f))
        } else {
            None
        }
    }

    fn as_f64(&self) -> f64 {
        match *self {
            Self::Int(i) => i as f64,
            Self::Float(f) => f,
        }
    }

    fn is_positive(&self) -> bool {
        match *self {
            Self::Int(i) => i > 0,
            Self::Float(f) => f > 0.0,
        }
    }

    fn display_text(&self) -> String {
        match *self {
            Self::Int(i) => i.to_string(),
            Self::Float(f) => format!("{f}"),
        }
    }
}

/// Metadata kept beside a native column's SQL expression so we can format the
/// human-readable `sample_message` in Rust from `(clause, offending_value)`.
#[derive(Debug, Clone)]
struct MessageContext {
    expected_type: Option<&'static str>,
    quote_value: bool,
    minimum: Option<String>,
    maximum: Option<String>,
    exclusive_minimum: Option<String>,
    exclusive_maximum: Option<String>,
    multiple_of: Option<String>,
    min_length: Option<u64>,
    max_length: Option<u64>,
    pattern: Option<String>,
    const_display: Option<String>,
    enum_display: Option<String>,
}

impl MessageContext {
    fn format_message(&self, clause: &str, raw_value: &str) -> String {
        let val = if self.quote_value {
            format!("\"{raw_value}\"")
        } else {
            raw_value.to_string()
        };
        match clause {
            "type" => {
                let expected = self.expected_type.unwrap_or("value");
                format!("\"{raw_value}\" is not of type \"{expected}\"")
            }
            "minimum" => format!(
                "{val} is less than the minimum of {}",
                self.minimum.as_deref().unwrap_or("?")
            ),
            "maximum" => format!(
                "{val} is greater than the maximum of {}",
                self.maximum.as_deref().unwrap_or("?")
            ),
            "exclusive_minimum" => format!(
                "{val} is less than or equal to the minimum of {}",
                self.exclusive_minimum.as_deref().unwrap_or("?")
            ),
            "exclusive_maximum" => format!(
                "{val} is greater than or equal to the maximum of {}",
                self.exclusive_maximum.as_deref().unwrap_or("?")
            ),
            "multiple_of" => format!(
                "{val} is not a multiple of {}",
                self.multiple_of.as_deref().unwrap_or("?")
            ),
            "min_length" => format!(
                "\"{raw_value}\" is shorter than {} characters",
                self.min_length.unwrap_or(0)
            ),
            "max_length" => format!(
                "\"{raw_value}\" is longer than {} characters",
                self.max_length.unwrap_or(0)
            ),
            "pattern" => format!(
                "\"{raw_value}\" does not match \"{}\"",
                self.pattern.as_deref().unwrap_or("")
            ),
            "const" => format!(
                "{val} was expected to be {}",
                self.const_display.as_deref().unwrap_or("?")
            ),
            "enum" => format!(
                "{val} is not one of {}",
                self.enum_display.as_deref().unwrap_or("[]")
            ),
            other => format!("{val} failed constraint {other}"),
        }
    }
}

#[derive(Debug, Clone)]
enum ColumnPlan {
    /// Column has no active constraints: only `count(col)` is needed.
    Unconstrained,
    /// Column is validated natively in DuckDB SQL via `err_expr`, which
    /// evaluates to `NULL` for valid/null-skipped cells and to the canonical
    /// constraint token (`'type'`, `'minimum'`, `'pattern'`, `'enum'`, ...) for
    /// rejecting cells.
    Native {
        err_expr: String,
        msg_ctx: Box<MessageContext>,
    },
    /// Column requires FineType's DuckDB extension (`finetype_validate_text`),
    /// evaluated once per distinct non-null value. `strip_integral_fraction` is
    /// set when a numeric `Float`/`Decimal` column delegates its check digit as
    /// text, so integral values like `9780306406157.0` or `9780306406157.00`
    /// render without a trailing fractional suffix.
    Fallback {
        prop_json: String,
        kind: DuckTypeKind,
        strip_integral_fraction: bool,
    },
    /// Numeric or boolean column that enforces `type` and native bounds in
    /// DuckDB SQL first, then runs `finetype_validate_text` once per distinct
    /// passing value for extension-only checks (such as `x-finetype-label`
    /// check digits) with `type` rewritten to `"string"`.
    Hybrid {
        native_err_expr: String,
        msg_ctx: Box<MessageContext>,
        ext_prop_json: String,
        kind: DuckTypeKind,
    },
}

/// Escape single quotes for a SQL string literal.
fn sql_lit(s: &str) -> String {
    s.replace('\'', "''")
}

/// Quote a SQL identifier, doubling embedded double quotes.
fn sql_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// FineType null-skip predicate for a column:
/// - Typed non-text columns (`Integer`, `Float`, `Decimal`, `Boolean`) skip
///   only SQL `NULL`.
/// - `VARCHAR` and other scalar columns match FineType CLI/extension null
///   semantics: SQL `NULL`, empty string, ASCII-only whitespace (`' '`, `\t`,
///   `\r`, `\n`), or case-insensitive `"null"` after ASCII trimming. Unicode
///   whitespace such as NBSP (`\u{00a0}`) is data and is validated.
fn null_skip_sql(ident: &str, kind: DuckTypeKind) -> String {
    match kind {
        DuckTypeKind::Integer
        | DuckTypeKind::Float
        | DuckTypeKind::Decimal { .. }
        | DuckTypeKind::Boolean => format!("{ident} IS NULL"),
        DuckTypeKind::Varchar => {
            let trimmed = format!("trim({ident}, ' ' || chr(9) || chr(10) || chr(13))");
            format!("({ident} IS NULL OR {trimmed} = '' OR lower({trimmed}) = 'null')")
        }
        DuckTypeKind::OtherScalar | DuckTypeKind::Nested => {
            let trimmed = format!("trim({ident}::VARCHAR, ' ' || chr(9) || chr(10) || chr(13))");
            format!("({ident} IS NULL OR {trimmed} = '' OR lower({trimmed}) = 'null')")
        }
    }
}

/// Numeric comparison SQL for a column that has already passed its numeric type
/// check (or is natively numeric in DuckDB).
fn numeric_cmp_sql(
    ident: &str,
    kind: DuckTypeKind,
    integer_only: bool,
    op: &str,
    bound: &NumBound,
) -> String {
    match kind {
        DuckTypeKind::Integer => match bound {
            NumBound::Int(i) => format!("({ident} {op} ({i})::HUGEINT)"),
            NumBound::Float(f) => format!("(({ident})::DOUBLE {op} ({f:?})::DOUBLE)"),
        },
        DuckTypeKind::Decimal { .. } => match bound {
            NumBound::Int(i) => format!("({ident} {op} ({i}))"),
            NumBound::Float(f) => format!("(({ident})::DOUBLE {op} ({f:?})::DOUBLE)"),
        },
        DuckTypeKind::Float => {
            let f = bound.as_f64();
            format!("({ident} {op} ({f:?})::DOUBLE)")
        }
        DuckTypeKind::Varchar | DuckTypeKind::OtherScalar => {
            let f = bound.as_f64();
            if integer_only && let NumBound::Int(i) = bound {
                let h = format!("TRY_CAST(split_part({ident}::VARCHAR, '.', 1) AS HUGEINT)");
                format!(
                    "(CASE WHEN {h} IS NOT NULL THEN ({h} {op} ({i})::HUGEINT) \
                     ELSE (TRY_CAST({ident}::VARCHAR AS DOUBLE) {op} ({f:?})::DOUBLE) END)"
                )
            } else {
                format!("(TRY_CAST({ident}::VARCHAR AS DOUBLE) {op} ({f:?})::DOUBLE)")
            }
        }
        DuckTypeKind::Boolean | DuckTypeKind::Nested => "FALSE".to_string(),
    }
}

/// Numeric value as `DOUBLE` for floating-point `multipleOf`.
fn numeric_double_sql(ident: &str, kind: DuckTypeKind) -> String {
    match kind {
        DuckTypeKind::Integer | DuckTypeKind::Decimal { .. } => format!("({ident})::DOUBLE"),
        DuckTypeKind::Float => ident.to_string(),
        DuckTypeKind::Varchar | DuckTypeKind::OtherScalar => {
            format!("TRY_CAST({ident}::VARCHAR AS DOUBLE)")
        }
        DuckTypeKind::Boolean | DuckTypeKind::Nested => "NULL::DOUBLE".to_string(),
    }
}

/// Whether `key` is a pure JSON Schema annotation / FineType diagnostic
/// extension that imposes no validation constraint.
///
/// JSON Schema Draft 2020-12 defines `format` as annotation-only by default
/// (matching `finetype_validate_text`'s `jsonschema` validator), so properties
/// such as `{"type": "integer", "format": "int64"}` stay on the native path.
fn is_annotation_key(key: &str) -> bool {
    matches!(
        key,
        "$schema"
            | "$id"
            | "$comment"
            | "title"
            | "description"
            | "default"
            | "examples"
            | "format"
            | "readOnly"
            | "writeOnly"
            | "deprecated"
    ) || (key.starts_with("x-") && key != "x-finetype-label")
}

/// Whether `key` is a JSON Schema constraint keyword understood by the native
/// DuckDB planner.
fn is_known_constraint_key(key: &str) -> bool {
    matches!(
        key,
        "type"
            | "minimum"
            | "maximum"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "multipleOf"
            | "pattern"
            | "minLength"
            | "maxLength"
            | "enum"
            | "const"
            | "x-finetype-label"
    )
}

/// Unwrap the common nullable combinator form
/// `{"anyOf": [<schema>, {"type": "null"}]}` (or `oneOf`) when no sibling
/// constraints exist on the outer object.
fn unwrap_nullable_combinator(map: &Map<String, Value>) -> Option<&Map<String, Value>> {
    let (comb_key, combinator) = map
        .get("anyOf")
        .map(|v| ("anyOf", v))
        .or_else(|| map.get("oneOf").map(|v| ("oneOf", v)))?;
    let has_other_constraints = map.keys().any(|k| k != comb_key && !is_annotation_key(k));
    if has_other_constraints {
        return None;
    }
    let branches = combinator.as_array()?;
    if branches.len() != 2 {
        return None;
    }
    let is_null_branch = |v: &Value| {
        v.as_object().is_some_and(|o| {
            o.get("type").and_then(Value::as_str) == Some("null")
                && o.keys().all(|k| k == "type" || is_annotation_key(k))
        })
    };
    if is_null_branch(&branches[0]) {
        branches[1].as_object()
    } else if is_null_branch(&branches[1]) {
        branches[0].as_object()
    } else {
        None
    }
}

/// Ask the loaded FineType DuckDB extension whether `label` enforces a
/// check-digit directive, caching the answer per label for the current run.
fn label_has_checksum(
    conn: &Connection,
    label: &str,
    cache: &mut HashMap<String, bool>,
) -> std::result::Result<bool, String> {
    if let Some(&cached) = cache.get(label) {
        return Ok(cached);
    }
    let probe = serde_json::json!({
        "type": "string",
        "x-finetype-label": label,
    })
    .to_string();
    let sql = format!(
        "SELECT finetype_validate_text('?', '{}').valid",
        sql_lit(&probe)
    );
    let valid: bool = conn
        .query_row(&sql, [], |r| r.get(0))
        .map_err(|e| format!("probe finetype_validate_text for label {label}: {e}"))?;
    let has_checksum = !valid;
    cache.insert(label.to_string(), has_checksum);
    Ok(has_checksum)
}

/// Check whether DuckDB's RE2 engine compiles `pattern`.
fn pattern_supported_by_duckdb(conn: &Connection, pattern: &str) -> bool {
    let sql = format!("SELECT regexp_matches('', '{}')", sql_lit(pattern));
    conn.query_row(&sql, [], |r| r.get::<_, bool>(0)).is_ok()
}

/// Parse the JSON Schema `type` keyword into a set of valid type names, or
/// `Err(())` if malformed.
fn parse_type_keyword(val: &Value) -> std::result::Result<BTreeSet<&str>, ()> {
    let is_valid = |s: &str| {
        matches!(
            s,
            "string" | "integer" | "number" | "boolean" | "null" | "array" | "object"
        )
    };
    let mut out = BTreeSet::new();
    match val {
        Value::String(s) if is_valid(s) => {
            out.insert(s.as_str());
            Ok(out)
        }
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(());
                };
                if !is_valid(s) {
                    return Err(());
                }
                out.insert(s);
            }
            Ok(out)
        }
        _ => Err(()),
    }
}

/// Whether a schema value recursively mentions numeric or boolean JSON Schema
/// `type` or numeric bound keywords, which FineType's text-only
/// `finetype_validate_text` cannot evaluate accurately on `VARCHAR` cells.
fn schema_uses_typed_non_string_keywords(val: &Value) -> bool {
    let Some(map) = val.as_object() else {
        return false;
    };
    if let Some(ty) = map.get("type") {
        let mentions_non_string = match ty {
            Value::String(s) => matches!(s.as_str(), "integer" | "number" | "boolean"),
            Value::Array(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .any(|s| matches!(s, "integer" | "number" | "boolean")),
            _ => false,
        };
        if mentions_non_string {
            return true;
        }
    }
    if map.contains_key("minimum")
        || map.contains_key("maximum")
        || map.contains_key("exclusiveMinimum")
        || map.contains_key("exclusiveMaximum")
        || map.contains_key("multipleOf")
    {
        return true;
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(branches)) = map.get(key)
            && branches.iter().any(schema_uses_typed_non_string_keywords)
        {
            return true;
        }
    }
    for key in ["not", "if", "then", "else"] {
        if let Some(sub) = map.get(key)
            && schema_uses_typed_non_string_keywords(sub)
        {
            return true;
        }
    }
    false
}

/// Render a cell value as `VARCHAR` for `finetype_validate_text`.
///
/// When `strip_integral_fraction` is true on a `Float` or `Decimal` column,
/// integral values (`9780306406157.0`, `9780306406157.00`) are formatted
/// without their trailing fractional part so check-digit verification sees
/// `"9780306406157"`.
fn ext_text_expr(val_expr: &str, kind: DuckTypeKind, strip_integral_fraction: bool) -> String {
    if !strip_integral_fraction {
        return format!("{val_expr}::VARCHAR");
    }
    match kind {
        DuckTypeKind::Float => format!(
            "CASE WHEN isfinite({val_expr}) AND {val_expr} = trunc({val_expr}) \
             AND TRY_CAST({val_expr} AS HUGEINT) IS NOT NULL \
             THEN TRY_CAST({val_expr} AS HUGEINT)::VARCHAR \
             ELSE {val_expr}::VARCHAR END"
        ),
        DuckTypeKind::Decimal { .. } => format!(
            "CASE WHEN {val_expr} = trunc({val_expr}) \
             AND TRY_CAST({val_expr} AS HUGEINT) IS NOT NULL \
             THEN TRY_CAST({val_expr} AS HUGEINT)::VARCHAR \
             ELSE {val_expr}::VARCHAR END"
        ),
        _ => format!("{val_expr}::VARCHAR"),
    }
}

/// Build the string-only schema fragment sent to `finetype_validate_text` for
/// check-digit verification on a column whose numeric/boolean type and bounds
/// are enforced natively in DuckDB.
fn checksum_ext_schema(label: &str) -> String {
    serde_json::json!({
        "type": "string",
        "x-finetype-label": label,
    })
    .to_string()
}

/// Plan how to validate one scalar column against its JSON Schema property.
fn plan_column(
    conn: &Connection,
    col_name: &str,
    kind: DuckTypeKind,
    raw_prop: Option<&Value>,
    checksum_cache: &mut HashMap<String, bool>,
) -> std::result::Result<ColumnPlan, String> {
    let Some(prop_val) = raw_prop else {
        return Ok(ColumnPlan::Unconstrained);
    };
    let Some(orig_map) = prop_val.as_object() else {
        // Non-object property (e.g. null) imposes no constraint, matching
        // `finetype_validate_text`'s no-constraint branch.
        return Ok(ColumnPlan::Unconstrained);
    };
    let fallback = || ColumnPlan::Fallback {
        prop_json: prop_val.to_string(),
        kind,
        strip_integral_fraction: false,
    };

    let map = unwrap_nullable_combinator(orig_map).unwrap_or(orig_map);

    // Any keyword outside the known set (e.g. allOf, not, $ref, or sibling
    // anyOf+oneOf): string schemas delegate cleanly to FineType's extension,
    // while numeric/boolean schemas are refused explicitly rather than letting
    // text-only `finetype_validate_text` reject 100% of valid typed rows.
    let unknown_keys: Vec<&str> = map
        .keys()
        .map(String::as_str)
        .filter(|k| !is_annotation_key(k) && !is_known_constraint_key(k))
        .collect();
    if !unknown_keys.is_empty() {
        if schema_uses_typed_non_string_keywords(prop_val) {
            return Err(format!(
                "column {col_name}: schema combines numeric/boolean constraints with \
                 unsupported keyword(s) ({}); simplify the property or check those rules in SQL",
                unknown_keys.join(", ")
            ));
        }
        return Ok(fallback());
    }

    // Check `x-finetype-label`: if the loaded FineType extension attaches a
    // check-digit verifier to this label, remember the label so string columns
    // delegate directly and numeric/boolean columns enforce type/bounds
    // natively before verifying the check digit as text.
    let checksum_label: Option<&str> = match map.get("x-finetype-label").and_then(Value::as_str) {
        Some(label) if label_has_checksum(conn, label, checksum_cache)? => Some(label),
        _ => None,
    };

    // Parse `type` when present.
    let non_null_types: Option<BTreeSet<&str>> = match map.get("type") {
        None => None,
        Some(v) => {
            let Ok(mut set) = parse_type_keyword(v) else {
                return Ok(fallback());
            };
            set.remove("null");
            if set.is_empty() {
                // `type: "null"` or `["null"]` rejects every non-null value.
                return Ok(fallback());
            }
            Some(set)
        }
    };

    let has_numeric_keywords = map.contains_key("minimum")
        || map.contains_key("maximum")
        || map.contains_key("exclusiveMinimum")
        || map.contains_key("exclusiveMaximum")
        || map.contains_key("multipleOf");

    let ident = sql_ident(col_name);

    let combine_with_checksum = |native: ColumnPlan, label: Option<&str>| match (native, label) {
        (plan, None) => plan,
        (ColumnPlan::Unconstrained, Some(lbl)) => ColumnPlan::Fallback {
            prop_json: checksum_ext_schema(lbl),
            kind,
            strip_integral_fraction: kind.is_numeric(),
        },
        (ColumnPlan::Native { err_expr, msg_ctx }, Some(lbl)) => ColumnPlan::Hybrid {
            native_err_expr: err_expr,
            msg_ctx,
            ext_prop_json: checksum_ext_schema(lbl),
            kind,
        },
        (other, Some(_)) => other,
    };

    match non_null_types {
        Some(ref types) if types.iter().all(|t| matches!(*t, "integer" | "number")) => {
            let integer_only = !types.contains("number");
            match plan_numeric_column(conn, &ident, kind, map, integer_only, false) {
                Ok(Some(plan)) => Ok(combine_with_checksum(plan, checksum_label)),
                Ok(None) => Ok(fallback()),
                Err(e) => Err(format!("column {col_name}: {e}")),
            }
        }
        Some(ref types) if types.len() == 1 && types.contains("boolean") => {
            match plan_boolean_column(&ident, kind, map) {
                Some(plan) => Ok(combine_with_checksum(plan, checksum_label)),
                None => Ok(fallback()),
            }
        }
        Some(ref types) if types.contains("string") => {
            if types.len() > 1 && has_numeric_keywords {
                return Err(format!(
                    "column {col_name}: schema combines a mixed `type` union with numeric \
                     bounds; split into a single numeric or string type, or check bounds in SQL"
                ));
            }
            if checksum_label.is_some() {
                return Ok(fallback());
            }
            Ok(plan_string_column(conn, &ident, kind, map).unwrap_or_else(fallback))
        }
        Some(_) => {
            // Multi-type unions without string (e.g. ["integer", "boolean"]), or "array"/"object".
            if schema_uses_typed_non_string_keywords(prop_val) {
                return Err(format!(
                    "column {col_name}: unsupported multi-type union combining numeric/boolean \
                     types; use a single type (or nullable union with \"null\")"
                ));
            }
            Ok(fallback())
        }
        None => {
            // No `type` keyword: infer mode from the column type and keywords.
            if kind.is_numeric()
                && (has_numeric_keywords
                    || map.get("const").is_some_and(Value::is_number)
                    || is_numeric_enum(map.get("enum")))
            {
                match plan_numeric_column(conn, &ident, kind, map, false, true) {
                    Ok(Some(plan)) => Ok(combine_with_checksum(plan, checksum_label)),
                    Ok(None) => Ok(fallback()),
                    Err(e) => Err(format!("column {col_name}: {e}")),
                }
            } else if kind == DuckTypeKind::Boolean
                && (map.get("const").is_some_and(Value::is_boolean)
                    || is_boolean_enum(map.get("enum")))
            {
                match plan_boolean_column(&ident, kind, map) {
                    Some(plan) => Ok(combine_with_checksum(plan, checksum_label)),
                    None => Ok(fallback()),
                }
            } else if has_numeric_keywords {
                // Numeric bounds on a non-numeric column without `type`:
                // delegate to extension for exact JSON Schema semantics.
                Ok(fallback())
            } else if checksum_label.is_some() {
                Ok(ColumnPlan::Fallback {
                    prop_json: prop_val.to_string(),
                    kind,
                    strip_integral_fraction: kind.is_numeric(),
                })
            } else {
                Ok(plan_string_column(conn, &ident, kind, map).unwrap_or_else(fallback))
            }
        }
    }
}

fn is_numeric_enum(val: Option<&Value>) -> bool {
    let Some(Value::Array(items)) = val else {
        return false;
    };
    let mut saw_number = false;
    for item in items {
        if item.is_null() {
            continue;
        }
        if item.is_number() {
            saw_number = true;
        } else {
            return false;
        }
    }
    saw_number
}

fn is_boolean_enum(val: Option<&Value>) -> bool {
    let Some(Value::Array(items)) = val else {
        return false;
    };
    let mut saw_bool = false;
    for item in items {
        if item.is_null() {
            continue;
        }
        if item.is_boolean() {
            saw_bool = true;
        } else {
            return false;
        }
    }
    saw_bool
}

/// Build the native DuckDB validation plan for a numeric (`integer`/`number`)
/// column. Returns `Ok(None)` if any keyword is malformed (causing the caller
/// to fall back to the extension so it emits a `schema error:`), or `Err` if an
/// untyped numeric schema mixes numeric bounds with a non-RE2 regex pattern.
/// When `also_check_string_rules` is true (untyped schema on a numeric column),
/// any co-present `minLength`, `maxLength`, and `pattern` keywords are enforced
/// against the column's text representation in the same `CASE` expression so
/// adding a numeric bound never silently drops string rules.
fn plan_numeric_column(
    conn: &Connection,
    ident: &str,
    kind: DuckTypeKind,
    map: &Map<String, Value>,
    integer_only: bool,
    also_check_string_rules: bool,
) -> std::result::Result<Option<ColumnPlan>, String> {
    let expected_type = if integer_only { "integer" } else { "number" };
    let mut msg_ctx = MessageContext {
        expected_type: Some(expected_type),
        quote_value: false,
        minimum: None,
        maximum: None,
        exclusive_minimum: None,
        exclusive_maximum: None,
        multiple_of: None,
        min_length: None,
        max_length: None,
        pattern: None,
        const_display: None,
        enum_display: None,
    };

    let mut checks: Vec<(String, &'static str)> = Vec::new();

    // 1. Type check
    match kind {
        DuckTypeKind::Integer => {
            // Every non-NULL value in an integer column is a finite integer.
        }
        DuckTypeKind::Decimal { .. } => {
            if integer_only {
                checks.push((format!("NOT ({ident} = trunc({ident}))"), "type"));
            }
        }
        DuckTypeKind::Float => {
            if integer_only {
                checks.push((
                    format!("NOT (isfinite({ident}) AND {ident} = trunc({ident}))"),
                    "type",
                ));
            } else {
                checks.push((format!("NOT isfinite({ident})"), "type"));
            }
        }
        DuckTypeKind::Boolean => {
            checks.push(("TRUE".to_string(), "type"));
        }
        DuckTypeKind::Varchar | DuckTypeKind::OtherScalar => {
            let re = if integer_only {
                "^-?[0-9]+(\\.0+)?$"
            } else {
                "^-?[0-9]+(\\.[0-9]+)?([eE][+-]?[0-9]+)?$"
            };
            checks.push((
                format!(
                    "NOT (regexp_full_match({ident}::VARCHAR, '{re}') \
                     AND TRY_CAST({ident}::VARCHAR AS DOUBLE) IS NOT NULL \
                     AND isfinite(TRY_CAST({ident}::VARCHAR AS DOUBLE)))"
                ),
                "type",
            ));
        }
        DuckTypeKind::Nested => return Ok(None),
    }

    // 2. Range bounds
    if let Some(v) = map.get("minimum") {
        let Some(b) = NumBound::from_json(v) else {
            return Ok(None);
        };
        msg_ctx.minimum = Some(b.display_text());
        checks.push((
            format!(
                "NOT {}",
                numeric_cmp_sql(ident, kind, integer_only, ">=", &b)
            ),
            "minimum",
        ));
    }
    if let Some(v) = map.get("maximum") {
        let Some(b) = NumBound::from_json(v) else {
            return Ok(None);
        };
        msg_ctx.maximum = Some(b.display_text());
        checks.push((
            format!(
                "NOT {}",
                numeric_cmp_sql(ident, kind, integer_only, "<=", &b)
            ),
            "maximum",
        ));
    }
    if let Some(v) = map.get("exclusiveMinimum") {
        let Some(b) = NumBound::from_json(v) else {
            return Ok(None);
        };
        msg_ctx.exclusive_minimum = Some(b.display_text());
        checks.push((
            format!(
                "NOT {}",
                numeric_cmp_sql(ident, kind, integer_only, ">", &b)
            ),
            "exclusive_minimum",
        ));
    }
    if let Some(v) = map.get("exclusiveMaximum") {
        let Some(b) = NumBound::from_json(v) else {
            return Ok(None);
        };
        msg_ctx.exclusive_maximum = Some(b.display_text());
        checks.push((
            format!(
                "NOT {}",
                numeric_cmp_sql(ident, kind, integer_only, "<", &b)
            ),
            "exclusive_maximum",
        ));
    }
    if let Some(v) = map.get("multipleOf") {
        let Some(b) = NumBound::from_json(v) else {
            return Ok(None);
        };
        if !b.is_positive() {
            return Ok(None);
        }
        msg_ctx.multiple_of = Some(b.display_text());
        let cond = match (kind, &b) {
            (DuckTypeKind::Integer, NumBound::Int(m)) => {
                format!("NOT (({ident} % ({m})::HUGEINT) = 0)")
            }
            (DuckTypeKind::Decimal { precision, scale }, _)
                if exact_decimal_modulo_literal(v, precision, scale).is_some() =>
            {
                let lit = exact_decimal_modulo_literal(v, precision, scale).unwrap();
                format!("NOT (({ident} % {lit}) = 0)")
            }
            _ => {
                let d = numeric_double_sql(ident, kind);
                let m = b.as_f64();
                let q = format!("({d} / ({m:?})::DOUBLE)");
                // IEEE-754 double ULP-scaled tolerance (16 * f64::EPSILON):
                // absorbs binary division rounding for exact decimal multiples
                // across magnitudes (e.g. 500000.22 / 0.01, 6e9 / 0.01) while
                // still rejecting half-step non-multiples (6e9 + 0.005, 1e8 +
                // 0.00005) and near-integer non-multiples (1.0000000005, 5e-10).
                format!(
                    "NOT (isfinite({q}) AND \
                     abs({q} - round({q})) <= \
                     16.0 * 2.220446049250313e-16 * greatest(1.0, abs({q})))"
                )
            }
        };
        checks.push((cond, "multiple_of"));
    }

    // 3. `const`
    if let Some(c) = map.get("const") {
        msg_ctx.const_display = Some(c.to_string());
        if let Some(b) = NumBound::from_json(c) {
            if integer_only && matches!(b, NumBound::Float(f) if f.fract() != 0.0) {
                checks.push(("TRUE".to_string(), "const"));
            } else {
                checks.push((
                    format!(
                        "NOT {}",
                        numeric_cmp_sql(ident, kind, integer_only, "=", &b)
                    ),
                    "const",
                ));
            }
        } else if also_check_string_rules && let Some(s) = c.as_str() {
            checks.push((
                format!("NOT ({ident}::VARCHAR = '{}')", sql_lit(s)),
                "const",
            ));
        } else {
            checks.push(("TRUE".to_string(), "const"));
        }
    }

    // 4. `enum`
    if let Some(e) = map.get("enum") {
        let Some(items) = e.as_array() else {
            return Ok(None);
        };
        if items.is_empty() {
            return Ok(None);
        }
        msg_ctx.enum_display = Some(e.to_string());
        let mut num_members: Vec<NumBound> = Vec::new();
        for item in items {
            if let Some(b) = NumBound::from_json(item) {
                if integer_only && matches!(b, NumBound::Float(f) if f.fract() != 0.0) {
                    continue;
                }
                num_members.push(b);
            }
        }
        if num_members.is_empty() && also_check_string_rules {
            let folded: Option<Vec<String>> = items
                .iter()
                .filter(|v| !v.is_null())
                .map(|v| {
                    v.as_str()
                        .map(|s| format!("'{}'", sql_lit(&s.to_lowercase())))
                })
                .collect();
            match folded {
                Some(vals) if !vals.is_empty() => checks.push((
                    format!("NOT (lower({ident}::VARCHAR) IN ({}))", vals.join(", ")),
                    "enum",
                )),
                _ => checks.push(("TRUE".to_string(), "enum")),
            }
        } else if num_members.is_empty() {
            checks.push(("TRUE".to_string(), "enum"));
        } else if kind == DuckTypeKind::Integer
            && num_members.iter().all(|b| matches!(b, NumBound::Int(_)))
        {
            let list: Vec<String> = num_members
                .iter()
                .map(|b| match b {
                    NumBound::Int(i) => format!("({i})::HUGEINT"),
                    NumBound::Float(_) => unreachable!(),
                })
                .collect();
            checks.push((format!("NOT ({ident} IN ({}))", list.join(", ")), "enum"));
        } else {
            let alts: Vec<String> = num_members
                .iter()
                .map(|b| numeric_cmp_sql(ident, kind, integer_only, "=", b))
                .collect();
            checks.push((format!("NOT ({})", alts.join(" OR ")), "enum"));
        }
    }

    // 5. Co-present string rules on an untyped numeric column (so adding a
    // numeric bound never silently drops `pattern` / `minLength` / `maxLength`).
    if also_check_string_rules {
        let val_expr = format!("{ident}::VARCHAR");
        if let Some(v) = map.get("minLength") {
            let Some(n) = v.as_u64() else {
                return Ok(None);
            };
            msg_ctx.min_length = Some(n);
            checks.push((format!("NOT (length({val_expr}) >= {n})"), "min_length"));
        }
        if let Some(v) = map.get("maxLength") {
            let Some(n) = v.as_u64() else {
                return Ok(None);
            };
            msg_ctx.max_length = Some(n);
            checks.push((format!("NOT (length({val_expr}) <= {n})"), "max_length"));
        }
        if let Some(v) = map.get("pattern") {
            let Some(pat) = v.as_str() else {
                return Ok(None);
            };
            if !pattern_supported_by_duckdb(conn, pat) {
                return Err(
                    "schema combines numeric constraints with a regex pattern unsupported by \
                     DuckDB RE2; simplify the pattern or split the check into SQL"
                        .to_string(),
                );
            }
            msg_ctx.pattern = Some(pat.to_string());
            checks.push((
                format!("NOT regexp_matches({val_expr}, '{}')", sql_lit(pat)),
                "pattern",
            ));
        }
    }

    if checks.is_empty() {
        return Ok(Some(ColumnPlan::Unconstrained));
    }

    let err_expr = build_case_expr(&null_skip_sql(ident, kind), &checks);
    Ok(Some(ColumnPlan::Native {
        err_expr,
        msg_ctx: Box::new(msg_ctx),
    }))
}

/// Build the native DuckDB validation plan for a `boolean` column.
fn plan_boolean_column(
    ident: &str,
    kind: DuckTypeKind,
    map: &Map<String, Value>,
) -> Option<ColumnPlan> {
    let mut msg_ctx = MessageContext {
        expected_type: Some("boolean"),
        quote_value: false,
        minimum: None,
        maximum: None,
        exclusive_minimum: None,
        exclusive_maximum: None,
        multiple_of: None,
        min_length: None,
        max_length: None,
        pattern: None,
        const_display: None,
        enum_display: None,
    };

    let mut checks: Vec<(String, &'static str)> = Vec::new();
    let bool_expr = match kind {
        DuckTypeKind::Boolean => ident.to_string(),
        DuckTypeKind::Varchar => {
            checks.push((format!("NOT (lower({ident}) IN ('true', 'false'))"), "type"));
            format!("(lower({ident}) = 'true')")
        }
        DuckTypeKind::Integer
        | DuckTypeKind::Float
        | DuckTypeKind::Decimal { .. }
        | DuckTypeKind::OtherScalar => {
            checks.push(("TRUE".to_string(), "type"));
            "FALSE".to_string()
        }
        DuckTypeKind::Nested => return None,
    };

    if let Some(c) = map.get("const") {
        msg_ctx.const_display = Some(c.to_string());
        match c.as_bool() {
            Some(true) => checks.push((format!("NOT ({bool_expr} = TRUE)"), "const")),
            Some(false) => checks.push((format!("NOT ({bool_expr} = FALSE)"), "const")),
            None => checks.push(("TRUE".to_string(), "const")),
        }
    }

    if let Some(e) = map.get("enum") {
        let items = e.as_array()?;
        if items.is_empty() {
            return None;
        }
        msg_ctx.enum_display = Some(e.to_string());
        let has_true = items.iter().any(|v| v.as_bool() == Some(true));
        let has_false = items.iter().any(|v| v.as_bool() == Some(false));
        match (has_true, has_false) {
            (true, true) => {}
            (true, false) => checks.push((format!("NOT ({bool_expr} = TRUE)"), "enum")),
            (false, true) => checks.push((format!("NOT ({bool_expr} = FALSE)"), "enum")),
            (false, false) => checks.push(("TRUE".to_string(), "enum")),
        }
    }

    if checks.is_empty() {
        return Some(ColumnPlan::Unconstrained);
    }

    let err_expr = build_case_expr(&null_skip_sql(ident, kind), &checks);
    Some(ColumnPlan::Native {
        err_expr,
        msg_ctx: Box::new(msg_ctx),
    })
}

/// Build the native DuckDB validation plan for a `string` (or untyped) column.
/// Returns `None` if any keyword is malformed or uses a pattern RE2 cannot
/// compile, delegating the column to the extension fallback.
fn plan_string_column(
    conn: &Connection,
    ident: &str,
    kind: DuckTypeKind,
    map: &Map<String, Value>,
) -> Option<ColumnPlan> {
    let mut msg_ctx = MessageContext {
        expected_type: Some("string"),
        quote_value: true,
        minimum: None,
        maximum: None,
        exclusive_minimum: None,
        exclusive_maximum: None,
        multiple_of: None,
        min_length: None,
        max_length: None,
        pattern: None,
        const_display: None,
        enum_display: None,
    };

    let val_expr = match kind {
        DuckTypeKind::Varchar => ident.to_string(),
        _ => format!("{ident}::VARCHAR"),
    };

    let mut checks: Vec<(String, &'static str)> = Vec::new();

    if let Some(v) = map.get("minLength") {
        let n = v.as_u64()?;
        msg_ctx.min_length = Some(n);
        checks.push((format!("NOT (length({val_expr}) >= {n})"), "min_length"));
    }
    if let Some(v) = map.get("maxLength") {
        let n = v.as_u64()?;
        msg_ctx.max_length = Some(n);
        checks.push((format!("NOT (length({val_expr}) <= {n})"), "max_length"));
    }
    if let Some(v) = map.get("pattern") {
        let pat = v.as_str()?;
        if !pattern_supported_by_duckdb(conn, pat) {
            return None;
        }
        msg_ctx.pattern = Some(pat.to_string());
        checks.push((
            format!("NOT regexp_matches({val_expr}, '{}')", sql_lit(pat)),
            "pattern",
        ));
    }
    if let Some(c) = map.get("const") {
        msg_ctx.const_display = Some(c.to_string());
        if let Some(s) = c.as_str() {
            checks.push((format!("NOT ({val_expr} = '{}')", sql_lit(s)), "const"));
        } else {
            checks.push(("TRUE".to_string(), "const"));
        }
    }
    if let Some(e) = map.get("enum") {
        let items = e.as_array()?;
        if items.is_empty() {
            return None;
        }
        msg_ctx.enum_display = Some(e.to_string());
        let mut folded: Vec<String> = Vec::new();
        for item in items {
            if item.is_null() {
                continue;
            }
            // Fall back if enum mixes non-string members with type: "string".
            let s = item.as_str()?;
            folded.push(format!("'{}'", sql_lit(&s.to_lowercase())));
        }
        if folded.is_empty() {
            checks.push(("TRUE".to_string(), "enum"));
        } else {
            checks.push((
                format!("NOT (lower({val_expr}) IN ({}))", folded.join(", ")),
                "enum",
            ));
        }
    }

    if checks.is_empty() {
        return Some(ColumnPlan::Unconstrained);
    }

    let err_expr = build_case_expr(&null_skip_sql(ident, kind), &checks);
    Some(ColumnPlan::Native {
        err_expr,
        msg_ctx: Box::new(msg_ctx),
    })
}

fn build_case_expr(null_skip: &str, checks: &[(String, &'static str)]) -> String {
    let mut sql = format!("CASE WHEN {null_skip} THEN NULL");
    for (cond, clause) in checks {
        sql.push_str(&format!(" WHEN {cond} THEN '{clause}'"));
    }
    sql.push_str(" ELSE NULL END");
    sql
}

/// Inspect `view` and validate every column against the JSON Schema file at
/// `schema`, returning both the sorted per-column report and the per-column
/// plans for subsequent offending-value sampling.
pub(crate) fn validate_view(
    conn: &Connection,
    view: &str,
    schema: &Path,
) -> std::result::Result<ValidatedView, String> {
    validate_view_with_batch_size(conn, view, schema, NATIVE_BATCH_SIZE)
}

fn validate_view_with_batch_size(
    conn: &Connection,
    view: &str,
    schema: &Path,
    batch_size: usize,
) -> std::result::Result<ValidatedView, String> {
    let batch_size = batch_size.max(1);
    let raw = std::fs::read_to_string(schema)
        .map_err(|e| format!("read schema {}: {e}", schema.display()))?;
    let schema_json: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse schema {}: {e}", schema.display()))?;
    let Some(root) = schema_json.as_object() else {
        return Err(format!("schema {} must be a JSON object", schema.display()));
    };
    let empty_props = Map::new();
    let properties = match root.get("properties") {
        None | Some(Value::Null) => &empty_props,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err(format!(
                "schema {} has a non-object `properties` field",
                schema.display()
            ));
        }
    };

    let view_ident = sql_ident(view);
    let cols = describe_view(conn, &view_ident)?;

    let mut report: Vec<FtColumnReport> = Vec::with_capacity(cols.len());
    let mut plans: HashMap<String, ColumnPlan> = HashMap::with_capacity(cols.len());
    let mut native_batch: Vec<(String, ColumnPlan)> = Vec::new();
    let mut fallbacks: Vec<(String, String, DuckTypeKind, bool)> = Vec::new();
    let mut hybrids: Vec<(String, String, Box<MessageContext>, String, DuckTypeKind)> = Vec::new();
    let mut checksum_cache: HashMap<String, bool> = HashMap::new();

    for (col_name, col_type) in cols {
        let kind = DuckTypeKind::from_duckdb_type(&col_type);
        if kind == DuckTypeKind::Nested {
            report.push(FtColumnReport {
                column: col_name,
                total: 0,
                rejects: 0,
                message: format!(
                    "nested {col_type} column — unnest / to_json / extract before validating"
                ),
            });
            continue;
        }
        let plan = plan_column(
            conn,
            &col_name,
            kind,
            properties.get(&col_name),
            &mut checksum_cache,
        )?;
        match &plan {
            ColumnPlan::Unconstrained | ColumnPlan::Native { .. } => {
                native_batch.push((col_name.clone(), plan.clone()));
            }
            ColumnPlan::Fallback {
                prop_json,
                kind,
                strip_integral_fraction,
            } => {
                fallbacks.push((
                    col_name.clone(),
                    prop_json.clone(),
                    *kind,
                    *strip_integral_fraction,
                ));
            }
            ColumnPlan::Hybrid {
                native_err_expr,
                msg_ctx,
                ext_prop_json,
                kind,
            } => {
                hybrids.push((
                    col_name.clone(),
                    native_err_expr.clone(),
                    msg_ctx.clone(),
                    ext_prop_json.clone(),
                    *kind,
                ));
            }
        }
        plans.insert(col_name, plan);
    }

    for chunk in native_batch.chunks(batch_size) {
        let chunk_reports = run_native_batch(conn, &view_ident, chunk)?;
        report.extend(chunk_reports);
    }

    for (col_name, prop_json, kind, strip_integral_fraction) in fallbacks {
        let col_report = run_fallback_column(
            conn,
            &view_ident,
            &col_name,
            &prop_json,
            kind,
            strip_integral_fraction,
        )?;
        report.push(col_report);
    }

    for (col_name, native_err_expr, msg_ctx, ext_prop_json, kind) in hybrids {
        let col_report = run_hybrid_column(
            conn,
            &view_ident,
            &col_name,
            &native_err_expr,
            &msg_ctx,
            &ext_prop_json,
            kind,
        )?;
        report.push(col_report);
    }

    report.sort_by(|a, b| {
        b.rejects
            .cmp(&a.rejects)
            .then_with(|| a.column.cmp(&b.column))
    });

    Ok(ValidatedView { report, plans })
}

/// Convenience wrapper returning only the per-column report.
pub(crate) fn ft_validate_report(
    conn: &Connection,
    view: &str,
    schema: &Path,
) -> std::result::Result<Vec<FtColumnReport>, String> {
    validate_view(conn, view, schema).map(|v| v.report)
}

impl ValidatedView {
    /// Sample up to `limit` distinct offending `(value, clause, row_count)`
    /// tuples for one drifting column, ordered most-frequent first, plus the
    /// total number of distinct `(value, clause)` pairs that failed.
    pub(crate) fn sample_offending_values(
        &self,
        conn: &Connection,
        view: &str,
        column: &str,
        limit: usize,
    ) -> std::result::Result<OffendingSample, String> {
        let view_ident = sql_ident(view);
        let ident = sql_ident(column);
        let sql = match self.plans.get(column) {
            Some(ColumnPlan::Native { err_expr, .. }) => format!(
                "WITH bad AS (\
                   SELECT {ident}::VARCHAR AS v, ({err_expr}) AS clause FROM {view_ident}\
                 ), d AS (\
                   SELECT v, clause, count(*)::BIGINT AS n \
                   FROM bad WHERE clause IS NOT NULL GROUP BY v, clause\
                 ) \
                 SELECT v, clause, n, (SELECT count(*) FROM d)::BIGINT \
                 FROM d ORDER BY n DESC, v LIMIT {limit}"
            ),
            Some(ColumnPlan::Fallback {
                prop_json,
                kind,
                strip_integral_fraction,
            }) => {
                let v_expr = ext_text_expr(&ident, *kind, *strip_integral_fraction);
                format!(
                    "WITH uniq AS (\
                       SELECT {v_expr} AS v, count(*)::BIGINT AS n \
                       FROM {view_ident} WHERE {ident} IS NOT NULL GROUP BY 1\
                     ), checked AS MATERIALIZED (\
                       SELECT v, n, finetype_validate_text(v, '{prop}') AS r FROM uniq\
                     ), d AS (\
                       SELECT v, r['constraint'] AS clause, n FROM checked WHERE NOT r['valid']\
                     ) \
                     SELECT v, clause, n, (SELECT count(*) FROM d)::BIGINT \
                     FROM d ORDER BY n DESC, v LIMIT {limit}",
                    prop = sql_lit(prop_json),
                )
            }
            Some(ColumnPlan::Hybrid {
                native_err_expr,
                ext_prop_json,
                kind,
                ..
            }) => {
                let ext_v = ext_text_expr("raw_val", *kind, kind.is_numeric());
                format!(
                    "WITH staged AS (\
                       SELECT {ident} AS raw_val, ({native_err_expr}) AS native_clause \
                       FROM {view_ident} WHERE {ident} IS NOT NULL\
                     ), native_bad AS (\
                       SELECT raw_val::VARCHAR AS v, native_clause AS clause, count(*)::BIGINT AS n \
                       FROM staged WHERE native_clause IS NOT NULL GROUP BY raw_val::VARCHAR, native_clause\
                     ), ext_uniq AS (\
                       SELECT {ext_v} AS v, count(*)::BIGINT AS n \
                       FROM staged WHERE native_clause IS NULL GROUP BY 1\
                     ), ext_checked AS MATERIALIZED (\
                       SELECT v, n, finetype_validate_text(v, '{prop}') AS r FROM ext_uniq\
                     ), ext_bad AS (\
                       SELECT v, r['constraint'] AS clause, n FROM ext_checked WHERE NOT r['valid']\
                     ), d AS (\
                       SELECT v, clause, n FROM native_bad \
                       UNION ALL \
                       SELECT v, clause, n FROM ext_bad\
                     ) \
                     SELECT v, clause, n, (SELECT count(*) FROM d)::BIGINT \
                     FROM d ORDER BY n DESC, v LIMIT {limit}",
                    prop = sql_lit(ext_prop_json),
                )
            }
            Some(ColumnPlan::Unconstrained) | None => {
                return Ok((Vec::new(), 0));
            }
        };

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| format!("prepare value sample: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(1)?
                        .unwrap_or_else(|| "?".into()),
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| format!("run value sample: {e}"))?;

        let mut values = Vec::new();
        let mut distinct_total = 0i64;
        for row in rows {
            let (v, clause, n, total) = row.map_err(|e| format!("read value sample: {e}"))?;
            distinct_total = total;
            values.push((v, clause, n));
        }
        Ok((values, distinct_total))
    }
}

fn describe_view(
    conn: &Connection,
    view_ident: &str,
) -> std::result::Result<Vec<(String, String)>, String> {
    let sql = format!("SELECT column_name, column_type FROM (DESCRIBE {view_ident})");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("describe {view_ident}: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| format!("query describe {view_ident}: {e}"))?;
    rows.map(|r| r.map_err(|e| format!("read describe {view_ident}: {e}")))
        .collect()
}

/// Evaluate a batch of `Unconstrained` and `Native` columns in one table scan.
fn run_native_batch(
    conn: &Connection,
    view_ident: &str,
    batch: &[(String, ColumnPlan)],
) -> std::result::Result<Vec<FtColumnReport>, String> {
    if batch.is_empty() {
        return Ok(Vec::new());
    }

    let mut inner_cols: Vec<String> = Vec::new();
    let mut mid_cols: Vec<String> = Vec::new();
    let mut outer_cols: Vec<String> = Vec::new();

    for (idx, (col_name, plan)) in batch.iter().enumerate() {
        let ident = sql_ident(col_name);
        match plan {
            ColumnPlan::Unconstrained => {
                inner_cols.push(format!("{ident} AS raw_{idx}"));
                mid_cols.push(format!("count(raw_{idx})::BIGINT AS total_{idx}"));
                outer_cols.push(format!(
                    "total_{idx}, 0::BIGINT AS rejects_{idx}, \
                     NULL::VARCHAR AS clause_{idx}, NULL::VARCHAR AS val_{idx}"
                ));
            }
            ColumnPlan::Native { err_expr, .. } => {
                inner_cols.push(format!("{ident} AS raw_{idx}"));
                inner_cols.push(format!("({err_expr}) AS err_{idx}"));
                mid_cols.push(format!("count(raw_{idx})::BIGINT AS total_{idx}"));
                mid_cols.push(format!(
                    "count(*) FILTER (WHERE err_{idx} IS NOT NULL)::BIGINT AS rejects_{idx}"
                ));
                mid_cols.push(format!(
                    "any_value(struct_pack(c := err_{idx}, v := CASE WHEN err_{idx} IS NOT NULL \
                     THEN raw_{idx}::VARCHAR END)) FILTER (WHERE err_{idx} IS NOT NULL) AS sample_{idx}"
                ));
                outer_cols.push(format!(
                    "total_{idx}, rejects_{idx}, \
                     sample_{idx}.c AS clause_{idx}, sample_{idx}.v AS val_{idx}"
                ));
            }
            ColumnPlan::Fallback { .. } | ColumnPlan::Hybrid { .. } => {
                unreachable!("fallback and hybrid columns run separately")
            }
        }
    }

    let sql = format!(
        "SELECT {} FROM (SELECT {} FROM (SELECT {} FROM {view_ident}))",
        outer_cols.join(", "),
        mid_cols.join(", "),
        inner_cols.join(", "),
    );

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare native validation: {e}"))?;
    let mut reports = Vec::with_capacity(batch.len());
    stmt.query_row([], |row| {
        for (idx, (col_name, plan)) in batch.iter().enumerate() {
            let base = idx * 4;
            let total: i64 = row.get(base)?;
            let rejects: i64 = row.get(base + 1)?;
            let clause: Option<String> = row.get(base + 2)?;
            let val: Option<String> = row.get(base + 3)?;
            let message = match (plan, clause, val) {
                (ColumnPlan::Native { msg_ctx, .. }, Some(c), Some(v)) if rejects > 0 => {
                    msg_ctx.format_message(&c, &v)
                }
                _ => String::new(),
            };
            reports.push(FtColumnReport {
                column: col_name.clone(),
                total,
                rejects,
                message,
            });
        }
        Ok(())
    })
    .map_err(|e| format!("run native validation: {e}"))?;

    Ok(reports)
}

/// Evaluate one `Fallback` column through FineType's `finetype_validate_text`,
/// calling the extension strictly once per distinct non-null value.
fn run_fallback_column(
    conn: &Connection,
    view_ident: &str,
    col_name: &str,
    prop_json: &str,
    kind: DuckTypeKind,
    strip_integral_fraction: bool,
) -> std::result::Result<FtColumnReport, String> {
    let ident = sql_ident(col_name);
    let v_expr = ext_text_expr(&ident, kind, strip_integral_fraction);
    let sql = format!(
        "WITH uniq AS (\
           SELECT {v_expr} AS v, count(*)::BIGINT AS n \
           FROM {view_ident} WHERE {ident} IS NOT NULL GROUP BY 1\
         ), checked AS MATERIALIZED (\
           SELECT v, n, finetype_validate_text(v, '{prop}') AS r FROM uniq\
         ) \
         SELECT \
           coalesce(sum(n), 0)::BIGINT AS total, \
           coalesce(sum(n) FILTER (WHERE NOT r['valid']), 0)::BIGINT AS rejects, \
           coalesce(any_value(r['message']) FILTER (WHERE NOT r['valid']), '') AS sample_message \
         FROM checked",
        prop = sql_lit(prop_json),
    );
    conn.query_row(&sql, [], |row| {
        Ok(FtColumnReport {
            column: col_name.to_string(),
            total: row.get(0)?,
            rejects: row.get(1)?,
            message: row.get(2)?,
        })
    })
    .map_err(|e| format!("run finetype_validate fallback on {col_name}: {e}"))
}

/// Evaluate a `Hybrid` column: native DuckDB numeric/boolean checks first,
/// followed by per-distinct-value `finetype_validate_text` on rows that cleared
/// the native check (so rows failing native checks are never double-counted or
/// rejected on text-only `type` mismatches).
fn run_hybrid_column(
    conn: &Connection,
    view_ident: &str,
    col_name: &str,
    native_err_expr: &str,
    msg_ctx: &MessageContext,
    ext_prop_json: &str,
    kind: DuckTypeKind,
) -> std::result::Result<FtColumnReport, String> {
    let ident = sql_ident(col_name);
    let ext_v = ext_text_expr("raw_val", kind, kind.is_numeric());
    let sql = format!(
        "WITH staged AS (\
           SELECT {ident} AS raw_val, ({native_err_expr}) AS native_clause FROM {view_ident}\
         ), native_agg AS (\
           SELECT \
             count(raw_val)::BIGINT AS total, \
             count(*) FILTER (WHERE native_clause IS NOT NULL)::BIGINT AS native_rejects, \
             any_value(struct_pack(c := native_clause, v := CASE WHEN native_clause IS NOT NULL \
               THEN raw_val::VARCHAR END)) FILTER (WHERE native_clause IS NOT NULL) AS native_sample \
           FROM staged\
         ), ext_uniq AS (\
           SELECT {ext_v} AS v, count(*)::BIGINT AS n \
           FROM staged WHERE raw_val IS NOT NULL AND native_clause IS NULL GROUP BY 1\
         ), ext_checked AS MATERIALIZED (\
           SELECT v, n, finetype_validate_text(v, '{prop}') AS r FROM ext_uniq\
         ), ext_agg AS (\
           SELECT \
             coalesce(sum(n) FILTER (WHERE NOT r['valid']), 0)::BIGINT AS ext_rejects, \
             coalesce(any_value(r['message']) FILTER (WHERE NOT r['valid']), '') AS ext_msg \
           FROM ext_checked\
         ) \
         SELECT \
           native_agg.total, \
           (native_agg.native_rejects + ext_agg.ext_rejects)::BIGINT, \
           native_agg.native_rejects, \
           native_agg.native_sample.c, \
           native_agg.native_sample.v, \
           ext_agg.ext_msg \
         FROM native_agg, ext_agg",
        prop = sql_lit(ext_prop_json),
    );
    conn.query_row(&sql, [], |row| {
        let total: i64 = row.get(0)?;
        let rejects: i64 = row.get(1)?;
        let native_rejects: i64 = row.get(2)?;
        let native_clause: Option<String> = row.get(3)?;
        let native_val: Option<String> = row.get(4)?;
        let ext_msg: String = row.get(5)?;
        let message = if native_rejects > 0 {
            match (native_clause, native_val) {
                (Some(c), Some(v)) => msg_ctx.format_message(&c, &v),
                _ => ext_msg,
            }
        } else {
            ext_msg
        };
        Ok(FtColumnReport {
            column: col_name.to_string(),
            total,
            rejects,
            message,
        })
    })
    .map_err(|e| format!("run hybrid validation on {col_name}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate_sql(setup: &str, schema_json: &str) -> ValidatedView {
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        std::fs::write(&schema_path, schema_json).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(setup).unwrap();
        validate_view(&conn, "_v", &schema_path).unwrap()
    }

    fn by_col<'a>(view: &'a ValidatedView, name: &str) -> &'a FtColumnReport {
        view.report
            .iter()
            .find(|c| c.column == name)
            .unwrap_or_else(|| panic!("no column {name} in {:?}", view.report))
    }

    #[test]
    fn numeric_integer_and_number_schemas_pass_and_enforce_bounds() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            (1::BIGINT, 10.50::DOUBLE, 1.0::DOUBLE, 25.00::DECIMAL(10,2)), \
            (2::BIGINT, 0.0::DOUBLE, 2.0::DOUBLE, 100.00::DECIMAL(10,2)), \
            (NULL::BIGINT, NULL::DOUBLE, NULL::DOUBLE, NULL::DECIMAL(10,2)) \
        ) t(vendor_id, fare, pax, dec_amt);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "vendor_id": {"type": "integer", "minimum": 1, "maximum": 6, "enum": [1, 2]},
                "fare": {"type": "number", "minimum": 0, "maximum": 500},
                "pax": {"type": ["integer", "null"], "minimum": 1},
                "dec_amt": {"type": "number", "multipleOf": 0.25}
            }
        }"#;
        let res = validate_sql(setup, schema);
        for col in ["vendor_id", "fare", "pax", "dec_amt"] {
            let c = by_col(&res, col);
            assert_eq!(c.total, 2, "{col}: {c:?}");
            assert_eq!(c.rejects, 0, "{col}: {c:?}");
            assert!(c.message.is_empty(), "{col}: {c:?}");
        }
    }

    #[test]
    fn numeric_rejects_fractional_infinity_nan_and_out_of_bounds() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            (0::BIGINT, -5.0::DOUBLE, 1.5::DOUBLE, 'NaN'::DOUBLE, 'Infinity'::DOUBLE), \
            (2::BIGINT, 10.0::DOUBLE, 2.0::DOUBLE, 1.0::DOUBLE, 2.0::DOUBLE) \
        ) t(vendor_id, fare, frac_int, has_nan, has_inf);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "vendor_id": {"type": "integer", "minimum": 1},
                "fare": {"type": "number", "exclusiveMinimum": 0},
                "frac_int": {"type": "integer"},
                "has_nan": {"type": "number"},
                "has_inf": {"type": "number"}
            }
        }"#;
        let res = validate_sql(setup, schema);
        assert_eq!(by_col(&res, "vendor_id").rejects, 1);
        assert!(by_col(&res, "vendor_id").message.contains("minimum of 1"));
        assert_eq!(by_col(&res, "fare").rejects, 1);
        assert!(by_col(&res, "fare").message.contains("minimum of 0"));
        assert_eq!(by_col(&res, "frac_int").rejects, 1);
        assert!(by_col(&res, "frac_int").message.contains("integer"));
        assert_eq!(by_col(&res, "has_nan").rejects, 1);
        assert!(by_col(&res, "has_nan").message.contains("number"));
        assert_eq!(by_col(&res, "has_inf").rejects, 1);
        assert!(by_col(&res, "has_inf").message.contains("number"));
    }

    #[test]
    fn varchar_columns_validate_numeric_boolean_and_null_skip_semantics() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            ('42', '3.14', 'true'), \
            ('-7', '-0.5', 'FALSE'), \
            ('', '   ', 'null'), \
            ('3.5', 'abc', 'maybe'), \
            ('\u{00a0}', '\u{00a0}', '\u{00a0}') \
        ) t(i_txt, n_txt, b_txt);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "i_txt": {"type": "integer"},
                "n_txt": {"type": "number"},
                "b_txt": {"type": "boolean"}
            }
        }"#;
        let res = validate_sql(setup, schema);
        // 5 non-SQL-NULL rows; '' / '   ' / 'null' skip as valid; bad value + NBSP reject (= 2).
        for col in ["i_txt", "n_txt", "b_txt"] {
            let c = by_col(&res, col);
            assert_eq!(c.total, 5, "{col}: {c:?}");
            assert_eq!(c.rejects, 2, "{col}: {c:?}");
        }
    }

    #[test]
    fn boolean_column_rejects_numeric_type_and_enforces_const_enum() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            (true, true), \
            (false, true) \
        ) t(flag, as_int);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "flag": {"type": "boolean", "const": true},
                "as_int": {"type": "integer"}
            }
        }"#;
        let res = validate_sql(setup, schema);
        assert_eq!(by_col(&res, "flag").rejects, 1);
        assert!(by_col(&res, "flag").message.contains("expected to be true"));
        assert_eq!(by_col(&res, "as_int").rejects, 2);
        assert!(by_col(&res, "as_int").message.contains("integer"));
    }

    #[test]
    fn nullable_any_of_numeric_schema_validates_natively() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES (10::BIGINT), (NULL::BIGINT), (-1::BIGINT)) t(n);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "n": {"anyOf": [{"type": "integer", "minimum": 0}, {"type": "null"}]}
            }
        }"#;
        let res = validate_sql(setup, schema);
        let c = by_col(&res, "n");
        assert_eq!(c.total, 2);
        assert_eq!(c.rejects, 1);
        assert!(c.message.contains("minimum of 0"));
    }

    #[test]
    fn string_enum_is_case_insensitive_and_nested_columns_skip() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            ('Open', [1, 2], {'a': 1}), \
            ('CLOSED', [3], {'a': 2}), \
            ('other', [4], {'a': 3}) \
        ) t(status, tags, meta);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "status": {"type": "string", "enum": ["open", "closed"]}
            }
        }"#;
        let res = validate_sql(setup, schema);
        let status = by_col(&res, "status");
        assert_eq!(status.total, 3);
        assert_eq!(status.rejects, 1);
        assert!(status.message.contains("not one of"));
        let tags = by_col(&res, "tags");
        assert_eq!(tags.rejects, 0);
        assert!(tags.message.contains("nested"));
        let meta = by_col(&res, "meta");
        assert_eq!(meta.rejects, 0);
        assert!(meta.message.contains("nested"));
    }

    #[test]
    fn empty_table_reports_zero_total_and_zero_rejects() {
        let setup =
            "CREATE TEMP TABLE _t (a BIGINT, b VARCHAR); CREATE TEMP VIEW _v AS SELECT * FROM _t;";
        let schema = r#"{
            "type": "object",
            "properties": {
                "a": {"type": "integer", "minimum": 1},
                "b": {"type": "string", "minLength": 2}
            }
        }"#;
        let res = validate_sql(setup, schema);
        assert_eq!(by_col(&res, "a").total, 0);
        assert_eq!(by_col(&res, "a").rejects, 0);
        assert_eq!(by_col(&res, "b").total, 0);
        assert_eq!(by_col(&res, "b").rejects, 0);
    }

    #[test]
    fn sample_offending_values_works_for_numeric_and_string_columns() {
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        std::fs::write(
            &schema_path,
            r#"{
                "type": "object",
                "properties": {
                    "amt": {"type": "number", "minimum": 0}
                }
            }"#,
        )
        .unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
             (10.0), (-5.0), (-5.0), (-1.0)) t(amt);",
        )
        .unwrap();
        let validated = validate_view(&conn, "_v", &schema_path).unwrap();
        assert_eq!(by_col(&validated, "amt").rejects, 3);
        let (vals, distinct) = validated
            .sample_offending_values(&conn, "_v", "amt", 5)
            .unwrap();
        assert_eq!(distinct, 2);
        assert_eq!(vals[0], ("-5.0".to_string(), "minimum".to_string(), 2));
        assert_eq!(vals[1], ("-1.0".to_string(), "minimum".to_string(), 1));
    }

    #[test]
    fn validates_300k_rows_multi_column_well_under_mcp_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        std::fs::write(
            &schema_path,
            r#"{
                "type": "object",
                "properties": {
                    "vendor_id": {"type": "integer", "minimum": 1, "maximum": 6},
                    "fare": {"type": "number", "minimum": 0, "maximum": 500},
                    "flag": {"type": "string", "enum": ["Y", "N"]},
                    "ts": {"type": "string", "pattern": "^\\d{4}-\\d{2}-\\d{2} \\d{2}:\\d{2}:\\d{2}$"}
                }
            }"#,
        )
        .unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TEMP VIEW _v AS SELECT \
               (range % 6 + 1)::BIGINT AS vendor_id, \
               (range % 1000) / 10.0 AS fare, \
               CASE WHEN range % 2 = 0 THEN 'Y' ELSE 'N' END AS flag, \
               strftime(TIMESTAMP '2024-01-01 00:00:00' + INTERVAL (range) SECOND, '%Y-%m-%d %H:%M:%S') AS ts \
             FROM range(300000);",
        )
        .unwrap();
        let start = std::time::Instant::now();
        let validated = validate_view(&conn, "_v", &schema_path).unwrap();
        let elapsed = start.elapsed();
        for col in ["vendor_id", "fare", "flag", "ts"] {
            let c = by_col(&validated, col);
            assert_eq!(c.total, 300_000, "{col}");
            assert_eq!(c.rejects, 0, "{col}");
        }
        assert!(
            elapsed.as_secs() < 15,
            "300k-row validation took {:?}, far too close to MCP's 60s timeout",
            elapsed
        );
    }

    #[test]
    fn multiple_of_exact_decimal_and_magnitude_scaled_double() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            (500000.22::DECIMAL(10, 2), 1000000.19::DOUBLE, 6000000000.00::DOUBLE, 100000000.0001::DOUBLE, 100.00::DECIMAL(38, 2), 100.0000::DECIMAL(38, 4), 1.0::DOUBLE, 0.0::DOUBLE), \
            (500000.225::DECIMAL(12, 3), 1000000.195::DOUBLE, 6000000000.005::DOUBLE, 100000000.00005::DOUBLE, 100.00::DECIMAL(38, 2), 100.0005::DECIMAL(38, 4), 1.0000000005::DOUBLE, 5e-10::DOUBLE) \
        ) t(dec_cent, dbl_cent, dbl_large_cent, dbl_large_bps, dec_wide_ok, dec_wide_bad, near_one, tiny_non_zero);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "dec_cent": {"type": "number", "multipleOf": 0.01},
                "dbl_cent": {"type": "number", "multipleOf": 0.01},
                "dbl_large_cent": {"type": "number", "multipleOf": 0.01},
                "dbl_large_bps": {"type": "number", "multipleOf": 0.0001},
                "dec_wide_ok": {"type": "number", "multipleOf": 0.001},
                "dec_wide_bad": {"type": "number", "multipleOf": 0.001},
                "near_one": {"type": "number", "multipleOf": 1},
                "tiny_non_zero": {"type": "number", "multipleOf": 1}
            }
        }"#;
        let res = validate_sql(setup, schema);
        assert_eq!(by_col(&res, "dec_wide_ok").rejects, 0);
        // Row 1 passes every column; row 2 violates every other column.
        for col in [
            "dec_cent",
            "dbl_cent",
            "dbl_large_cent",
            "dbl_large_bps",
            "dec_wide_bad",
            "near_one",
            "tiny_non_zero",
        ] {
            let c = by_col(&res, col);
            assert_eq!(c.total, 2, "{col}: {c:?}");
            assert_eq!(c.rejects, 1, "{col}: {c:?}");
            assert!(c.message.contains("multiple of"), "{col}: {c:?}");
        }
    }

    #[test]
    fn untyped_numeric_column_enforces_both_numeric_and_string_rules() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            (12345::BIGINT, 1::BIGINT, 1::BIGINT), \
            (123::BIGINT, 2::BIGINT, 1::BIGINT), \
            (-1234::BIGINT, 3::BIGINT, 2::BIGINT) \
        ) t(zip, code, pinned);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "zip": {"minimum": 0, "pattern": "^[0-9]{5}$"},
                "code": {"minimum": 0, "enum": ["1", "2"]},
                "pinned": {"minimum": 0, "const": "1"}
            }
        }"#;
        let res = validate_sql(setup, schema);
        let zip = by_col(&res, "zip");
        assert_eq!(zip.total, 3, "{zip:?}");
        // 12345 passes both; 123 fails pattern; -1234 fails minimum.
        assert_eq!(zip.rejects, 2, "{zip:?}");
        // 1 and 2 pass both minimum and string enum; 3 fails enum.
        assert_eq!(by_col(&res, "code").rejects, 1);
        // 1 passes both minimum and string const; 2 fails const.
        assert_eq!(by_col(&res, "pinned").rejects, 1);
    }

    #[test]
    fn sibling_any_of_and_one_of_does_not_unwrap_and_handles_typed_vs_string_safely() {
        let numeric_prop = serde_json::json!({
            "anyOf": [{"type": "integer"}, {"type": "null"}],
            "oneOf": [{"minimum": 100}, {"maximum": -100}]
        });
        assert!(
            unwrap_nullable_combinator(numeric_prop.as_object().unwrap()).is_none(),
            "combining anyOf and oneOf must not drop oneOf"
        );
        let conn = Connection::open_in_memory().unwrap();
        let mut cache = HashMap::new();
        // Numeric schema with unsupported combinators refuses cleanly instead of
        // handing `type: integer` to text-only `finetype_validate_text`.
        let err = plan_column(
            &conn,
            "x",
            DuckTypeKind::Integer,
            Some(&numeric_prop),
            &mut cache,
        )
        .unwrap_err();
        assert!(
            err.contains("unsupported keyword"),
            "expected explicit refusal for numeric combinator, got: {err}"
        );

        // String schema with sibling anyOf+oneOf still delegates to Fallback.
        let string_prop = serde_json::json!({
            "anyOf": [{"type": "string"}, {"type": "null"}],
            "oneOf": [{"minLength": 2}, {"pattern": "^X$"}]
        });
        let plan = plan_column(
            &conn,
            "s",
            DuckTypeKind::Varchar,
            Some(&string_prop),
            &mut cache,
        )
        .unwrap();
        assert!(
            matches!(plan, ColumnPlan::Fallback { .. }),
            "expected Fallback for string combinators, got {plan:?}"
        );
    }

    #[test]
    fn numeric_format_annotation_and_mixed_string_union_validate_natively() {
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            (1::BIGINT, 12.5::DOUBLE, 42::BIGINT), \
            (2::BIGINT, 0.0::DOUBLE, 99::BIGINT) \
        ) t(id, amount, flexible);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "id": {"type": "integer", "format": "int64", "minimum": 1},
                "amount": {"type": "number", "format": "double", "minimum": 0},
                "flexible": {"type": ["integer", "string"]}
            }
        }"#;
        let res = validate_sql(setup, schema);
        for col in ["id", "amount", "flexible"] {
            let c = by_col(&res, col);
            assert_eq!(c.total, 2, "{col}: {c:?}");
            assert_eq!(c.rejects, 0, "{col}: {c:?}");
        }
    }

    #[test]
    fn multi_batch_native_validation_maps_each_column_accurately() {
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        std::fs::write(
            &schema_path,
            r#"{
                "type": "object",
                "properties": {
                    "c0": {"type": "integer", "minimum": 1},
                    "c1": {"type": "integer", "minimum": 2},
                    "c2": {"type": "integer", "minimum": 3},
                    "c3": {"type": "integer", "minimum": 4},
                    "c4": {"type": "integer", "minimum": 5}
                }
            }"#,
        )
        .unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TEMP VIEW _v AS SELECT \
               range::BIGINT AS c0, \
               range::BIGINT AS c1, \
               range::BIGINT AS c2, \
               range::BIGINT AS c3, \
               range::BIGINT AS c4 \
             FROM range(1, 6);",
        )
        .unwrap();
        // Batch size of 2 across 5 columns crosses three batches (2 + 2 + 1).
        let validated = validate_view_with_batch_size(&conn, "_v", &schema_path, 2).unwrap();
        for (idx, (col, expected_rejects, bound)) in [
            ("c0", 0, None),
            ("c1", 1, Some("minimum of 2")),
            ("c2", 2, Some("minimum of 3")),
            ("c3", 3, Some("minimum of 4")),
            ("c4", 4, Some("minimum of 5")),
        ]
        .into_iter()
        .enumerate()
        {
            let c = by_col(&validated, col);
            assert_eq!(c.total, 5, "col {idx} ({col}): {c:?}");
            assert_eq!(c.rejects, expected_rejects, "col {idx} ({col}): {c:?}");
            match bound {
                None => assert!(c.message.is_empty(), "{col}: {c:?}"),
                Some(b) => assert!(c.message.contains(b), "{col}: expected {b}, got {c:?}"),
            }
        }
    }

    #[test]
    fn annotation_keys_untyped_numeric_boolean_enums_and_non_positive_multiple_of() {
        // Annotations (description, title, x-finetype-pii) stay on the native path,
        // and untyped schemas on numeric/boolean columns infer the right mode natively.
        let setup = "CREATE TEMP VIEW _v AS SELECT * FROM (VALUES \
            (1::BIGINT, 10.5::DOUBLE, true), \
            (9::BIGINT, -1.0::DOUBLE, false) \
        ) t(code, amt, flag);";
        let schema = r#"{
            "type": "object",
            "properties": {
                "code": {"description": "valid codes", "x-finetype-pii": false, "enum": [1, 2, null]},
                "amt": {"title": "amount", "minimum": 0},
                "flag": {"enum": [true, null]}
            }
        }"#;
        let res = validate_sql(setup, schema);
        for col in ["code", "amt", "flag"] {
            let c = by_col(&res, col);
            assert_eq!(c.total, 2, "{col}: {c:?}");
            assert_eq!(c.rejects, 1, "{col}: {c:?}");
        }

        // Non-positive `multipleOf` is invalid JSON Schema and must route to Fallback.
        let conn = Connection::open_in_memory().unwrap();
        let mut cache = HashMap::new();
        for bad in [serde_json::json!(0), serde_json::json!(-2)] {
            let prop = serde_json::json!({"type": "integer", "multipleOf": bad});
            let plan =
                plan_column(&conn, "x", DuckTypeKind::Integer, Some(&prop), &mut cache).unwrap();
            assert!(
                matches!(plan, ColumnPlan::Fallback { .. }),
                "multipleOf {bad} must route to Fallback, got {plan:?}"
            );
        }
    }
}
