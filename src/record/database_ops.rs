//! Database-reading catalogue operations: `read-table` and `query-in-database`.
//!
//! Both sit in `Stage::Connect` and read no table of the Protocol:
//!
//! - `read-table` writes DuckDB SQL selecting all or chosen columns from an
//!   attached connection's table (`FROM <connection>.<schema>.<table>` or
//!   `FROM <connection>.<table>`), quoting any identifier DuckDB does not read
//!   bare. The step carries no `connection:` key because DuckDB runs it.
//! - `query-in-database` writes the caller's read-only query as given and sets
//!   `connection: <name>` on the step in `arcform.yaml` so `arc run` sends the
//!   query to that connection and lands its rows as the step's table.

use std::collections::HashSet;

use super::*;
use crate::connection::ConnectionType;
use crate::database::types::TableRef;

pub(super) const READ_TABLE: &str = "read-table";
pub(super) const QUERY_IN_DATABASE: &str = "query-in-database";

/// How database-operation argument checks use a Protocol manifest.
#[derive(Clone, Copy)]
pub(super) enum ManifestMode<'a> {
    /// Recording or updating a step against a Protocol manifest: the
    /// referenced connection must be declared, and `query-in-database` is
    /// validated strictly in that connection's own SQL dialect.
    Target(&'a Manifest),
    /// Building a model offline (`operation_model` / unit tests): no manifest
    /// is present, so `query-in-database` runs the conservative multi-dialect
    /// check.
    Offline,
    /// Verifying an already-recorded `-- operation:` header for `as_recorded`:
    /// `read-table` does not require the previously recorded connection to
    /// still exist in `arcform.yaml`, and `query-in-database` accepts a query
    /// valid in any supported dialect so unmodified models remain
    /// `as_recorded: true` even after a connection is renamed or its `type:`
    /// changes.
    ReadBack,
}

const ALL_PASSTHROUGH_DIALECTS: [ConnectionType; 9] = [
    ConnectionType::Athena,
    ConnectionType::Duckdb,
    ConnectionType::Postgres,
    ConnectionType::Mysql,
    ConnectionType::Mssql,
    ConnectionType::Bigquery,
    ConnectionType::Databricks,
    ConnectionType::Snowflake,
    ConnectionType::Redshift,
];

pub(super) const READ_TABLE_OP: Operation = Operation {
    long_name: READ_TABLE,
    stage: Stage::Connect,
    summary: "Makes a table from a table or view in a declared database connection.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: read_table_parameters,
    sql: read_table_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const QUERY_IN_DATABASE_OP: Operation = Operation {
    long_name: QUERY_IN_DATABASE,
    stage: Stage::Connect,
    summary: "Runs one read-only SQL query inside a declared database connection and lands its result as a table.",
    reads: &[],
    writes: &[STEP_TABLE],
    parameters: query_in_database_parameters,
    sql: query_in_database_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

/// Check that `name` is a syntactically valid connection name (`[a-z][a-z0-9_]*`,
/// not one of DuckDB's reserved catalogue names), without reading a manifest.
pub(super) fn valid_connection_name(name: &str) -> Result<()> {
    if crate::manifest::check_protocol_name(name).is_err() {
        return Err(refused(format!(
            "the connection name {name:?} must match [a-z][a-z0-9_]*: a lowercase letter, \
             then lowercase letters, digits or underscores"
        )));
    }
    if crate::connection::RESERVED_NAMES.contains(&name) {
        return Err(refused(format!(
            "the connection name `{name}` is a name DuckDB reserves for its own catalogue"
        )));
    }
    Ok(())
}

/// Refusal when `name` is not declared under `connections:` in `manifest`,
/// naming every connection that is declared (or saying none are).
pub(super) fn undeclared_connection(name: &str, manifest: &Manifest) -> Error {
    if manifest.connections.is_empty() {
        refused(format!(
            "connection `{name}` is not declared under `connections:` in arcform.yaml; \
             the protocol declares no connections"
        ))
    } else {
        let declared: Vec<&str> = manifest.connections.keys().map(String::as_str).collect();
        refused(format!(
            "connection `{name}` is not declared under `connections:` in arcform.yaml; \
             declared connections are {}",
            declared.join(", ")
        ))
    }
}

/// The `connection:` key written onto the step in `arcform.yaml` for a recorded
/// database operation: `Some(connection)` for `query-in-database`, and `None`
/// for `read-table` and every other operation.
pub(super) fn step_connection(
    long_name: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    if long_name == QUERY_IN_DATABASE {
        arguments
            .get("connection")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    } else {
        None
    }
}

/// The declared connection name referenced by `read-table` or
/// `query-in-database`, or `None` for any other operation.
pub(super) fn referenced_connection<'a>(
    long_name: &str,
    arguments: &'a serde_json::Map<String, serde_json::Value>,
) -> Option<&'a str> {
    if matches!(long_name, READ_TABLE | QUERY_IN_DATABASE) {
        arguments
            .get("connection")
            .and_then(serde_json::Value::as_str)
    } else {
        None
    }
}

// ------------------------------------------------------------------ read-table

fn read_table_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["connection", "table"],
        "properties": {
            "connection": {
                "type": "string",
                "description": "The name of a database connection declared under `connections:` in arcform.yaml.",
            },
            "table": {
                "type": "string",
                "description": "The table or view to read from the connection, as `name` or `schema.name` (quote a part containing spaces or dots with double quotes).",
            },
            "columns": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "string",
                    "x-kind": "column",
                    "x-new": true,
                },
                "description": "Columns to read from the table, in order; omit to read all columns.",
            },
        },
    })
}

pub(super) fn check_read_table(
    arguments: &serde_json::Map<String, serde_json::Value>,
    mode: ManifestMode<'_>,
) -> Result<()> {
    let connection = arguments
        .get("connection")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    valid_connection_name(connection)?;

    let table = arguments
        .get("table")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if table.chars().any(char::is_control) {
        return Err(refused(format!(
            "the argument `table` of `{READ_TABLE}` holds a control character"
        )));
    }
    table.parse::<TableRef>().map_err(|detail| {
        refused(format!(
            "the argument `table` of `{READ_TABLE}` is invalid: {detail}"
        ))
    })?;

    let mut seen = HashSet::new();
    for col in string_list(arguments, "columns") {
        if col.chars().any(char::is_control) {
            return Err(refused(format!(
                "the column `{col}` in `columns` of `{READ_TABLE}` holds a control character"
            )));
        }
        if !seen.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{READ_TABLE}` twice, in any case, \
                 as DuckDB folds a name; name each column once"
            )));
        }
    }
    if let ManifestMode::Target(manifest) = mode {
        let Some(conn) = manifest.connections.get(connection) else {
            return Err(undeclared_connection(connection, manifest));
        };
        if conn.r#type == ConnectionType::Mongodb {
            return Err(refused(crate::connection::mongodb_sql_refusal(connection)));
        }
    }
    Ok(())
}

fn read_table_sql(recording: &Recording) -> String {
    let connection = from_ident(recording.text("connection"));
    let table_ref: TableRef = recording
        .text("table")
        .parse()
        .expect("admitted read-table `table`");
    let from = match table_ref.schema.as_deref() {
        Some(schema) => format!(
            "{connection}.{}.{}",
            from_ident(schema),
            from_ident(&table_ref.name)
        ),
        None => format!("{connection}.{}", from_ident(&table_ref.name)),
    };
    let cols = string_list(recording.arguments, "columns");
    let projection = if cols.is_empty() {
        "*".to_string()
    } else {
        cols.into_iter()
            .map(column_ident)
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {projection}\nFROM {from};\n",
        quote_ident(recording.name),
    )
}

// ----------------------------------------------------------- query-in-database

fn query_in_database_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["connection", "query"],
        "properties": {
            "connection": {
                "type": "string",
                "description": "The name of a database connection declared under `connections:` in arcform.yaml.",
            },
            "query": {
                "type": "string",
                "description": "One read-only SQL query (`SELECT` or `WITH ... SELECT`) written in that connection's own SQL dialect.",
            },
        },
    })
}

/// Validate `query-in-database` arguments: checks the connection name syntax,
/// refuses leading UTF-8 BOM, empty text, and NUL bytes, and validates `query`
/// according to `mode`: strictly in the declared connection's dialect for
/// [`ManifestMode::Target`], conservatively across every dialect for
/// [`ManifestMode::Offline`], or accepting any supported dialect for
/// [`ManifestMode::ReadBack`].
pub(super) fn check_query_in_database(
    arguments: &serde_json::Map<String, serde_json::Value>,
    step_name: &str,
    mode: ManifestMode<'_>,
) -> Result<()> {
    let connection = arguments
        .get("connection")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    valid_connection_name(connection)?;

    let query = arguments
        .get("query")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if query.starts_with('\u{feff}') {
        return Err(refused(format!(
            "the argument `query` of `{QUERY_IN_DATABASE}` starts with a UTF-8 byte-order mark \
             (BOM); remove the leading BOM"
        )));
    }
    if query.trim().is_empty() {
        return Err(refused(format!(
            "the argument `query` of `{QUERY_IN_DATABASE}` is empty or blank"
        )));
    }
    if query.contains('\0') {
        return Err(refused(format!(
            "the argument `query` of `{QUERY_IN_DATABASE}` contains a NUL byte"
        )));
    }

    match mode {
        ManifestMode::Target(manifest) => {
            let Some(conn) = manifest.connections.get(connection) else {
                return Err(undeclared_connection(connection, manifest));
            };
            if conn.r#type == ConnectionType::Mongodb {
                return Err(refused(crate::connection::mongodb_sql_refusal(connection)));
            }
            crate::connection::extract_passthrough_select(query, step_name, conn.r#type)?;
            Ok(())
        }
        ManifestMode::ReadBack => {
            if ALL_PASSTHROUGH_DIALECTS.iter().any(|&kind| {
                crate::connection::extract_passthrough_select(query, step_name, kind).is_ok()
            }) {
                Ok(())
            } else {
                Err(refused(format!(
                    "the argument `query` of `{QUERY_IN_DATABASE}` could not be read as a \
                     read-only SQL query in any supported dialect"
                )))
            }
        }
        ManifestMode::Offline => {
            // Without a Protocol manifest (e.g. `operation_model`), the
            // connection's dialect is unknown. Check with
            // `extract_passthrough_select` across every dialect arc runs
            // without short-circuiting: any non-parse, non-empty refusal
            // (writes, CREATE TABLE, multi-statement scripts, SELECT ... INTO,
            // or unplaceable version-hint cuts) fails immediately even if
            // another dialect treats the syntax as a comment. A query passes
            // offline only when at least one dialect accepts it and none raises
            // such a refusal.
            let mut any_ok = false;
            let mut first_err = None;
            for kind in ALL_PASSTHROUGH_DIALECTS {
                match crate::connection::extract_passthrough_select_classified(
                    query, step_name, kind,
                ) {
                    Ok(_) => any_ok = true,
                    Err(crate::connection::PassthroughRejection::Semantic(err)) => {
                        return Err(err);
                    }
                    Err(crate::connection::PassthroughRejection::DialectSyntax(err)) => {
                        first_err.get_or_insert(err);
                    }
                }
            }
            if any_ok {
                Ok(())
            } else {
                let detail = first_err
                    .map(|e| e.to_string())
                    .and_then(|msg| msg.split_once("SQL: ").map(|(_, rest)| rest.to_string()));
                let reason = match detail {
                    Some(detail) => format!(
                        "the argument `query` of `{QUERY_IN_DATABASE}` could not be read as a \
                         read-only SQL query in any supported dialect: {detail}"
                    ),
                    None => format!(
                        "the argument `query` of `{QUERY_IN_DATABASE}` could not be read as a \
                         read-only SQL query in any supported dialect"
                    ),
                };
                Err(refused(reason))
            }
        }
    }
}

fn query_in_database_sql(recording: &Recording) -> String {
    recording.text("query").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_query_in_database_accepts_postgres_and_mysql_syntax_without_mssql_veto() {
        let mut args = serde_json::Map::new();
        args.insert("connection".to_string(), serde_json::json!("app_db"));
        for valid in [
            "SELECT payload #- '{a}' FROM records",
            "SELECT min(price) AS open, max(price) AS close FROM trades",
            "SELECT $$it's$$ AS note FROM t",
        ] {
            args.insert("query".to_string(), serde_json::json!(valid));
            check_query_in_database(&args, "recent", ManifestMode::Offline)
                .unwrap_or_else(|e| panic!("{valid} must pass offline validation: {e}"));
        }

        for unsafe_sql in ["DELETE FROM records", "SELECT 1; DELETE FROM records"] {
            args.insert("query".to_string(), serde_json::json!(unsafe_sql));
            assert!(
                check_query_in_database(&args, "recent", ManifestMode::Offline).is_err(),
                "{unsafe_sql} must still be refused offline"
            );
        }
    }
}
