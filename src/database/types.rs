//! What `arc database` answers with: the tables of a database, one table's columns and
//! keys, and the files a sample was written to.
//!
//! These types hold no behaviour beyond reading and writing a table's name. They are
//! published through `arc::spec`, so a tool that asks arc about a database reads the
//! answer into the same types arc wrote it from.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A table as a reader names it: `orders`, `sales.orders` or `sales."Order Items"`.
///
/// Written and read with DuckDB's quoting: a part is wrapped in `"` when it holds
/// anything but letters, digits and `_`, or starts with a digit, and a `"` inside it is
/// doubled. A part's case is kept as written.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TableRef {
    /// The schema, or `None` to mean the connection's own: its `schema:`, else the
    /// database's default (`public`, `main`, or a MySQL connection's `database:`).
    pub schema: Option<String>,
    pub name: String,
}

impl TableRef {
    /// A table's name from its schema and its own name, each as it is, unquoted. Written
    /// out, it is `schema.name`, each part quoted where it needs to be.
    pub fn new(schema: Option<&str>, name: &str) -> Self {
        Self {
            schema: schema.map(str::to_string),
            name: name.to_string(),
        }
    }
}

/// One part of a name, quoted where DuckDB would need it quoted to read it back whole.
fn write_part(f: &mut fmt::Formatter<'_>, part: &str) -> fmt::Result {
    let plain = !part.is_empty()
        && !part.starts_with(|c: char| c.is_ascii_digit())
        && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        f.write_str(part)
    } else {
        write!(f, "\"{}\"", part.replace('"', "\"\""))
    }
}

impl fmt::Display for TableRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(schema) = &self.schema {
            write_part(f, schema)?;
            f.write_str(".")?;
        }
        write_part(f, &self.name)
    }
}

impl FromStr for TableRef {
    type Err = String;

    /// Read `name` or `schema.name`. A part in `"` may hold a dot, and `""` inside it is
    /// one `"`. Three parts or more, an empty part and an unclosed `"` are refused.
    fn from_str(text: &str) -> Result<Self, String> {
        let mut parts: Vec<String> = Vec::new();
        let mut chars = text.trim().chars().peekable();
        loop {
            let mut part = String::new();
            if chars.peek() == Some(&'"') {
                chars.next();
                loop {
                    match chars.next() {
                        Some('"') if chars.peek() == Some(&'"') => {
                            chars.next();
                            part.push('"');
                        }
                        Some('"') => break,
                        Some(c) => part.push(c),
                        None => {
                            return Err(format!("'{text}' opens a \" and does not close it"));
                        }
                    }
                }
                if !matches!(chars.peek(), None | Some('.')) {
                    return Err(format!(
                        "'{text}' has text straight after a closing \"; quote the whole part"
                    ));
                }
            } else {
                while let Some(c) = chars.next_if(|c| *c != '.') {
                    if c == '"' {
                        return Err(format!(
                            "'{text}' has a \" inside a part; quote the whole part, and \
                             double a \" within it"
                        ));
                    }
                    part.push(c);
                }
            }
            if part.is_empty() {
                return Err(format!(
                    "'{text}' has an empty part; name a table as name or schema.name"
                ));
            }
            parts.push(part);
            if chars.next().is_none() {
                break;
            }
        }
        let name = parts.pop().unwrap_or_default();
        let schema = parts.pop();
        if !parts.is_empty() {
            return Err(format!(
                "'{text}' has more than two parts; name a table as name or schema.name, \
                 and quote a part that holds a dot"
            ));
        }
        Ok(Self { schema, name })
    }
}

/// One table or view of a database, as `arc database tables` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableEntry {
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
    /// The column names, in order, so a search finds a column in any table. Empty where
    /// the database keeps none without reading rows.
    pub columns: Vec<String>,
    /// How many rows the database says the table holds: an estimate where it keeps one
    /// (`pg_class.reltuples`, `information_schema.tables`), a count by DuckDB's own
    /// scan for a table in a file, and `None` where it has neither, as for a view, or
    /// where the time limit ran out before the file's table was counted.
    pub estimated_rows: Option<u64>,
    /// The table's size on disk, indexes included, where the database keeps it.
    pub estimated_bytes: Option<u64>,
}

/// What kind of thing a [`TableEntry`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    Table,
    View,
    Collection,
}

/// One table's columns and keys, as `arc database describe` gives them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableDescription {
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<ColumnEntry>,
    pub primary_key: Vec<String>,
    /// Each set of columns the database keeps unique, the primary key aside.
    pub unique_keys: Vec<Vec<String>>,
    /// The links from this table to the tables it points at.
    pub foreign_keys: Vec<ForeignKey>,
    /// The links from other tables to this one.
    pub referenced_by: Vec<ForeignKey>,
    /// The names of the triggers on the table.
    pub triggers: Vec<String>,
    /// Whether a write to the table can be rolled back: false for a MySQL table whose
    /// engine is not InnoDB, a Databricks table whose format is neither Delta nor
    /// Iceberg, or a MongoDB collection on a standalone server.
    pub transactional: bool,
}

/// One column of a [`TableDescription`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnEntry {
    pub name: String,
    /// The type, as the database itself names it (`jsonb`, `numeric(10,2)`).
    #[serde(rename = "type")]
    pub r#type: String,
    /// Whether the column may be empty, where the database says.
    pub nullable: Option<bool>,
    /// The column's type is one DuckDB lacks, so its values land as text.
    pub as_text: bool,
    /// The statistics the database already keeps for the column, if any. Reading them
    /// reads no row of the table.
    pub stats: Option<ColumnStats>,
}

/// What a database keeps about a column's values without being asked: Postgres's
/// `pg_stats`, or a MySQL histogram someone created. Each is an estimate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnStats {
    /// The share of rows with no value, from 0 to 1.
    pub empty_share: Option<f64>,
    /// About how many different values there are.
    pub distinct: Option<f64>,
    /// The most common values, each with its share of rows, the most common first.
    pub common: Vec<(String, f64)>,
    pub min: Option<String>,
    pub max: Option<String>,
}

/// A link between two tables. `from` and `to` are each `schema.table`, written as a
/// [`TableRef`] writes itself; `columns` are `from`'s and `references` are `to`'s, in
/// matching order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    pub from: String,
    pub columns: Vec<String>,
    pub to: String,
    pub references: Vec<String>,
}

/// What `arc database sample` wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// The sampled table's file first, then one for each key whose parent rows were
    /// fetched. A table with two keys to one parent has a file for each.
    pub files: Vec<SampleFile>,
    /// How the rows were chosen: `tablesample system`, `key intervals`, `reservoir`,
    /// or `limit` (the first rows the database returned).
    pub method: String,
    /// The limit that stopped the sample before it finished, if one did. The files
    /// written before it stopped are still listed.
    pub stopped_by: Option<Limit>,
}

/// One Parquet file of a [`Sample`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleFile {
    /// The table the rows are from, as `schema.table`.
    pub table: String,
    pub path: PathBuf,
    pub rows: u64,
    /// For a parent's file, the sampled table whose keys chose its rows.
    pub parents_of: Option<String>,
    /// For a parent's file, the sampled table's columns whose values chose its rows.
    /// Empty for the sampled table's own file.
    pub columns: Vec<String>,
    /// For a parent's file, its own columns those values are found in, in matching order.
    pub references: Vec<String>,
}

/// A limit a request can stop at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Limit {
    Time,
    Bytes,
}

/// Where a browsing query runs: inside the database itself in its own SQL, or in DuckDB
/// SQL over the session's attached connections and, where given, the Protocol's own
/// tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueryIn {
    Database,
    DuckDb,
}

/// How much one request may read, and for how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub rows: u64,
    pub seconds: u64,
    /// The most bytes a database that bills by bytes read may bill for. Unused by a
    /// database that does not.
    pub bytes: u64,
}

impl Default for Limits {
    /// 1,000 rows, ten seconds, 1,000,000,000 bytes.
    fn default() -> Self {
        Self {
            rows: 1_000,
            seconds: 10,
            bytes: 1_000_000_000,
        }
    }
}

/// Why a request to a database failed. `message` holds no credential: each one the
/// connection was given is scrubbed from it before it is made.
///
/// Written as `{"error": "<code>", "message": "..."}`, which is what `arc database`
/// prints with `--json` when it fails, so a tool reads that output into this type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseError {
    #[serde(rename = "error")]
    pub code: DatabaseErrorCode,
    pub message: String,
}

impl DatabaseError {
    pub(crate) fn new(code: DatabaseErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for DatabaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DatabaseError {}

/// The kind of failure, as a caller branches on it. Written in snake case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseErrorCode {
    /// The database refused the user or the password, or a credential is not set.
    SignIn,
    /// Nothing answered at the address, or the file is not there.
    Unreachable,
    TimeLimit,
    ByteLimit,
    Cancelled,
    /// arc will not do what was asked: a type it cannot browse, a name it cannot read.
    Refused,
    /// The table is not in the database.
    NotFound,
    Failed,
}

impl DatabaseErrorCode {
    /// The code as it is written: `sign_in`, `not_found`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SignIn => "sign_in",
            Self::Unreachable => "unreachable",
            Self::TimeLimit => "time_limit",
            Self::ByteLimit => "byte_limit",
            Self::Cancelled => "cancelled",
            Self::Refused => "refused",
            Self::NotFound => "not_found",
            Self::Failed => "failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> TableRef {
        text.parse().unwrap()
    }

    #[test]
    fn a_name_is_read_with_and_without_a_schema() {
        assert_eq!(read("orders"), TableRef::new(None, "orders"));
        assert_eq!(read("sales.orders"), TableRef::new(Some("sales"), "orders"));
        assert_eq!(
            read(" Sales.Orders "),
            TableRef::new(Some("Sales"), "Orders")
        );
    }

    #[test]
    fn a_quoted_part_keeps_its_spaces_dots_and_quotes() {
        assert_eq!(
            read("sales.\"Order Items\""),
            TableRef::new(Some("sales"), "Order Items")
        );
        assert_eq!(
            read("\"a.b\".\"c\"\"d\""),
            TableRef::new(Some("a.b"), "c\"d")
        );
        assert_eq!(read("\"select\""), TableRef::new(None, "select"));
    }

    #[test]
    fn a_name_arc_cannot_read_is_refused_with_the_reason() {
        for (text, reason) in [
            ("a.b.c", "more than two parts"),
            ("", "empty part"),
            ("a.", "empty part"),
            (".b", "empty part"),
            ("\"open", "does not close"),
            ("\"a\"b", "straight after a closing"),
            ("a\"b", "inside a part"),
        ] {
            let err = text.parse::<TableRef>().unwrap_err();
            assert!(err.contains(reason), "{text}: {err}");
        }
    }

    #[test]
    fn a_name_is_written_so_that_it_reads_back_the_same() {
        for table in [
            TableRef::new(None, "orders"),
            TableRef::new(Some("main"), "Order Items"),
            TableRef::new(Some("a.b"), "c\"d"),
            TableRef::new(Some("2024"), "select"),
            TableRef::new(Some("été"), "naïve"),
        ] {
            assert_eq!(read(&table.to_string()), table, "{table}");
        }
        assert_eq!(
            TableRef::new(Some("main"), "Order Items").to_string(),
            "main.\"Order Items\""
        );
        assert_eq!(
            TableRef::new(Some("main"), "orders").to_string(),
            "main.orders"
        );
    }

    #[test]
    fn the_answers_are_written_with_the_names_a_reader_expects() {
        let entry = TableEntry {
            schema: Some("main".into()),
            name: "orders".into(),
            kind: TableKind::Table,
            columns: vec!["id".into()],
            estimated_rows: Some(3),
            estimated_bytes: None,
        };
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            serde_json::json!({
                "schema": "main", "name": "orders", "kind": "table", "columns": ["id"],
                "estimated_rows": 3, "estimated_bytes": null
            })
        );
        let column = ColumnEntry {
            name: "j".into(),
            r#type: "jsonb".into(),
            nullable: Some(true),
            as_text: true,
            stats: Some(ColumnStats {
                empty_share: Some(0.1),
                distinct: Some(2.0),
                common: vec![("north".into(), 0.6)],
                min: None,
                max: None,
            }),
        };
        assert_eq!(
            serde_json::to_value(&column).unwrap(),
            serde_json::json!({
                "name": "j", "type": "jsonb", "nullable": true, "as_text": true,
                "stats": {"empty_share": 0.1, "distinct": 2.0, "common": [["north", 0.6]],
                          "min": null, "max": null}
            })
        );
        assert_eq!(
            serde_json::to_value(Limit::Time).unwrap(),
            serde_json::json!("time")
        );
        assert_eq!(
            serde_json::to_value(QueryIn::Database).unwrap(),
            serde_json::json!("database")
        );
        assert_eq!(
            serde_json::to_value(QueryIn::DuckDb).unwrap(),
            serde_json::json!("duckdb")
        );
        assert_eq!(
            serde_json::from_str::<QueryIn>("\"database\"").unwrap(),
            QueryIn::Database
        );
        assert_eq!(
            serde_json::from_str::<QueryIn>("\"duckdb\"").unwrap(),
            QueryIn::DuckDb
        );
        let error = DatabaseError::new(DatabaseErrorCode::NotFound, "no table");
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            serde_json::json!({"error": "not_found", "message": "no table"})
        );
        assert_eq!(
            serde_json::from_str::<DatabaseError>(
                r#"{"error": "not_found", "message": "no table"}"#
            )
            .unwrap(),
            error
        );
        for code in [
            DatabaseErrorCode::SignIn,
            DatabaseErrorCode::Unreachable,
            DatabaseErrorCode::TimeLimit,
            DatabaseErrorCode::ByteLimit,
            DatabaseErrorCode::Cancelled,
            DatabaseErrorCode::Refused,
            DatabaseErrorCode::NotFound,
            DatabaseErrorCode::Failed,
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), code.as_str());
        }
        assert_eq!(
            Limits::default(),
            Limits {
                rows: 1_000,
                seconds: 10,
                bytes: 1_000_000_000
            }
        );
    }
}
