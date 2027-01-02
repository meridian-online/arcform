//! Passthrough SQL: a step on a connection holds one query written in that connection's
//! own dialect, and arc runs it there and lands the result as a table in the Protocol's
//! own DuckDB database.
//!
//! [`extract_passthrough_query`] reads the step's file and finds the query and the local
//! table it lands in; [`render_passthrough_sql`] and [`render_check_passthrough_expr`]
//! write the DuckDB SQL that runs it. The query is cut from the file's own bytes, never
//! written back out from a parse, so vendor syntax the parser reads loosely reaches the
//! remote engine exactly as its author wrote it. Pure: no database, no filesystem.

use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, ObjectName, Query, SelectItem, SetExpr, Statement, TableFactor, Visit, Visitor,
};
use sqlparser::dialect::Dialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Location, Token, Tokenizer, Whitespace};

use super::{Connection, ConnectionType};
use crate::error::{Error, Result};
use crate::introspect::{dialect_for_engine, parse_sql_guarded};

/// What a passthrough step runs remotely, and the local table its result lands in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PassthroughQuery {
    /// The table created in the Protocol's DuckDB database: the step's name for a bare
    /// query, or the last part of a `CREATE TABLE ... AS` target, its case as written.
    pub target_table: String,
    /// The query, cut verbatim from the file: no leading or trailing comments, whitespace
    /// or `;`.
    pub remote_sql: String,
}

/// What every refusal says a passthrough step may hold.
const HOLDS: &str = "a step on a connection holds one SELECT or CREATE TABLE ... AS SELECT \
                     query, which runs on the connection and lands as a table in the \
                     Protocol's own DuckDB database";

/// What every refusal says a `query-in-database` step may hold (SELECT-only).
const HOLDS_SELECT: &str = "a step on a connection holds one SELECT or WITH ... SELECT \
                            query, which runs on the connection and lands as a table in the \
                            Protocol's own DuckDB database";

/// What every refusal says to do instead of writing to the remote database.
const INSTEAD: &str = "to write to a remote database, use a publish step, or a DuckDB SQL \
                       step on a connection set read_only: false";

fn refuse(step_name: &str, found: &str) -> Error {
    refuse_with_holds(step_name, HOLDS, found)
}

fn refuse_with_holds(step_name: &str, holds: &str, found: &str) -> Error {
    Error::SqlReader(format!(
        "step '{step_name}': {holds}, and its SQL {found}; {INSTEAD}"
    ))
}

/// Why [`extract_passthrough_select_classified`] refused a query in one dialect:
/// either a dialect-specific syntax/token refusal (which another dialect may still
/// accept in offline multi-dialect validation) or a semantic refusal (writes,
/// multi-statement scripts, `CREATE TABLE`, `SELECT ... INTO`, or unplaceable cuts).
pub(crate) enum PassthroughRejection {
    DialectSyntax(Error),
    Semantic(Error),
}

impl PassthroughRejection {
    pub(crate) fn into_error(self) -> Error {
        match self {
            Self::DialectSyntax(e) | Self::Semantic(e) => e,
        }
    }
}

/// Read a passthrough step's SQL in `conn_type`'s dialect and return the one query it
/// sends to the connection and the local table that query's result lands in.
///
/// Accepted: one `SELECT` (or `WITH ... SELECT`), landing as `step_name`; or one
/// `CREATE [OR REPLACE] TABLE <target> AS <query>`, landing as `<target>`'s last part.
/// Refused: no statement, more than one, any other kind of statement, a `SELECT ... INTO`,
/// and a `CREATE TABLE` whose meaning a local `CREATE OR REPLACE TABLE` would change
/// (`TEMP`, `IF NOT EXISTS`, a column list, no query).
pub(crate) fn extract_passthrough_query(
    sql: &str,
    step_name: &str,
    conn_type: ConnectionType,
) -> Result<PassthroughQuery> {
    extract_passthrough_inner(sql, step_name, conn_type, true)
        .map_err(PassthroughRejection::into_error)
}

/// Like [`extract_passthrough_query`], but admits only a single read-only query
/// (`SELECT` or `WITH ... SELECT`) and refuses `CREATE TABLE ... AS SELECT`, so
/// an operation whose step writes `STEP_TABLE` (`query-in-database`) always
/// lands its rows under `step_name`.
pub(crate) fn extract_passthrough_select(
    sql: &str,
    step_name: &str,
    conn_type: ConnectionType,
) -> Result<PassthroughQuery> {
    extract_passthrough_inner(sql, step_name, conn_type, false)
        .map_err(PassthroughRejection::into_error)
}

/// Like [`extract_passthrough_select`], distinguishing dialect-specific syntax refusals
/// from semantic refusals for offline multi-dialect validation.
pub(crate) fn extract_passthrough_select_classified(
    sql: &str,
    step_name: &str,
    conn_type: ConnectionType,
) -> std::result::Result<PassthroughQuery, PassthroughRejection> {
    extract_passthrough_inner(sql, step_name, conn_type, false)
}

fn extract_passthrough_inner(
    sql: &str,
    step_name: &str,
    conn_type: ConnectionType,
    allow_create_table: bool,
) -> std::result::Result<PassthroughQuery, PassthroughRejection> {
    let holds = if allow_create_table {
        HOLDS
    } else {
        HOLDS_SELECT
    };
    let refuse_here = |found: &str| refuse_with_holds(step_name, holds, found);
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let dialect = dialect_for_engine(conn_type.passthrough_dialect());
    let unreadable = |e: &dyn std::fmt::Display| {
        PassthroughRejection::DialectSyntax(refuse_here(&format!(
            "could not be read as {} SQL: {e}",
            conn_type.canonical_name()
        )))
    };
    let statements = parse_sql_guarded(dialect.as_ref(), sql).map_err(|e| unreadable(&e))?;
    let statement = match statements.as_slice() {
        [] => {
            return Err(PassthroughRejection::DialectSyntax(refuse_here(
                "holds no statement",
            )));
        }
        [one] => one,
        many => {
            return Err(PassthroughRejection::Semantic(refuse_here(&format!(
                "holds {} statements",
                many.len()
            ))));
        }
    };
    let placed = placed_tokens(sql, dialect.as_ref());
    let cut_matches = |slice: &str, expected: &Query| {
        matches!(
            parse_sql_guarded(dialect.as_ref(), slice).as_deref(),
            Ok([Statement::Query(cut)]) if cut.to_string() == expected.to_string()
        )
    };

    match statement {
        Statement::Query(query) => {
            refuse_writes(step_name, holds, query).map_err(PassthroughRejection::Semantic)?;
            if conn_type == ConnectionType::Mssql
                && let ControlFlow::Break(found) = query.visit(&mut FindMssqlReservedAlias)
            {
                return Err(PassthroughRejection::DialectSyntax(refuse_here(&found)));
            }
            let Some(all_code) = placed.as_deref() else {
                return Err(PassthroughRejection::Semantic(refuse_here(
                    "holds a query whose ends arc could not place in the file",
                )));
            };
            if conn_type == ConnectionType::Mssql
                && let Err(found) = check_mssql_tokens(sql, dialect.as_ref(), all_code)
            {
                return Err(PassthroughRejection::DialectSyntax(refuse_here(&found)));
            }
            let (code, leading_semi_end, trailing_semi_start) = trim_semicolons(all_code);
            let (Some(first), Some(last)) = (code.first(), code.last()) else {
                return Err(PassthroughRejection::DialectSyntax(refuse_here(
                    "holds no statement",
                )));
            };
            let start = first.start;
            let end = last.end;
            let ends_clear = leading_semi_end.is_none_or(|semi| semi <= start)
                && trailing_semi_start.is_none_or(|semi| end <= semi);
            let slice = ends_clear
                .then(|| sql.get(start..end))
                .flatten()
                .filter(|slice| cut_matches(slice, query));
            let Some(slice) = slice else {
                return Err(PassthroughRejection::Semantic(refuse_here(
                    "holds a query whose ends arc could not place in the file",
                )));
            };
            Ok(PassthroughQuery {
                target_table: step_name.to_string(),
                remote_sql: slice.to_string(),
            })
        }
        Statement::CreateTable(_) if !allow_create_table => {
            Err(PassthroughRejection::Semantic(refuse_here(
                "is a CREATE TABLE statement; give only the SELECT or WITH ... SELECT query, \
                 and arc lands its result under the step's name",
            )))
        }
        Statement::CreateTable(ct) => {
            let Some(query) = &ct.query else {
                return Err(PassthroughRejection::Semantic(refuse(
                    step_name,
                    "is a CREATE TABLE with no query, which creates an empty table on the \
                     connection",
                )));
            };
            let changed = if ct.temporary || ct.global.is_some() {
                Some("TEMP, and a temporary table would not outlive the step")
            } else if ct.if_not_exists {
                Some("IF NOT EXISTS, and arc always replaces the table")
            } else if !ct.columns.is_empty() || !ct.constraints.is_empty() {
                Some("a column list, which arc would not apply to the table it creates")
            } else if ct.external || ct.dynamic {
                Some("EXTERNAL or DYNAMIC, which a table landing in DuckDB cannot be")
            } else {
                None
            };
            if let Some(changed) = changed {
                return Err(PassthroughRejection::Semantic(refuse(
                    step_name,
                    &format!("is a CREATE TABLE ... AS with {changed}"),
                )));
            }
            refuse_writes(step_name, HOLDS, query).map_err(PassthroughRejection::Semantic)?;
            if conn_type == ConnectionType::Mssql
                && let ControlFlow::Break(found) = query.visit(&mut FindMssqlReservedAlias)
            {
                return Err(PassthroughRejection::DialectSyntax(refuse_here(&found)));
            }
            let Some(target) = ct.name.0.last().and_then(|part| part.as_ident()) else {
                return Err(PassthroughRejection::Semantic(refuse(
                    step_name,
                    "is a CREATE TABLE ... AS whose table name arc cannot read",
                )));
            };
            let Some(all_code) = placed.as_deref() else {
                return Err(PassthroughRejection::Semantic(refuse(
                    step_name,
                    "is a CREATE TABLE ... AS whose query arc could not find in the file",
                )));
            };
            if conn_type == ConnectionType::Mssql
                && let Err(found) = check_mssql_tokens(sql, dialect.as_ref(), all_code)
            {
                return Err(PassthroughRejection::DialectSyntax(refuse(
                    step_name, &found,
                )));
            }
            let slice = {
                let (code, _, trailing_semi_start) = trim_semicolons(all_code);
                let end = code.last().map(|t| t.end);
                end.filter(|end| trailing_semi_start.is_none_or(|semi| *end <= semi))
                    .and_then(|end| {
                        let start = query_start(code)?;
                        sql.get(start..end)
                            .filter(|slice| cut_matches(slice, query))
                    })
            };
            let Some(slice) = slice else {
                return Err(PassthroughRejection::Semantic(refuse(
                    step_name,
                    "is a CREATE TABLE ... AS whose query arc could not find in the file",
                )));
            };
            Ok(PassthroughQuery {
                target_table: target.value.clone(),
                remote_sql: slice.to_string(),
            })
        }
        other => Err(PassthroughRejection::Semantic(refuse_here(&format!(
            "is {} statement",
            with_article(&statement_kind(other))
        )))),
    }
}

/// Read a browsing query in `conn_type`'s own SQL dialect and return the single read-only
/// `SELECT` (or `WITH ... SELECT`) query, cut verbatim from `sql` without leading/trailing
/// whitespace, comments or semicolons. Refuses empty text, multiple statements, any DDL or
/// DML (`CREATE TABLE ... AS`, `DELETE`, `INSERT`, `UPDATE`, `COPY`, etc.), `SELECT ... INTO`,
/// and data-modifying CTEs.
pub(crate) fn extract_single_select(
    sql: &str,
    conn_type: ConnectionType,
) -> std::result::Result<String, String> {
    let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let dialect = dialect_for_engine(conn_type.dialect_name());
    let statements = parse_sql_guarded(dialect.as_ref(), sql).map_err(|e| {
        format!(
            "query could not be read as {} SQL: {e}",
            conn_type.canonical_name()
        )
    })?;
    let statement = match statements.as_slice() {
        [] => return Err("query holds no SQL statement".to_string()),
        [one] => one,
        many => {
            return Err(format!(
                "expected one SELECT statement, found {} statements",
                many.len()
            ));
        }
    };
    match statement {
        Statement::Query(query) => {
            if let ControlFlow::Break(found) = query.visit(&mut FindWrite) {
                return Err(format!("query {found}; only a read-only SELECT is allowed"));
            }
            if let ControlFlow::Break(found) = query.visit(&mut FindLock) {
                return Err(format!("query {found}; only a read-only SELECT is allowed"));
            }
            if conn_type == ConnectionType::Mssql
                && let ControlFlow::Break(found) = query.visit(&mut FindMssqlReservedAlias)
            {
                return Err(format!("query {found}; only a read-only SELECT is allowed"));
            }
            if conn_type == ConnectionType::Mssql
                && let ControlFlow::Break(found) = query.visit(&mut FindMssqlRemoteRowset)
            {
                return Err(format!("query {found}; only a read-only SELECT is allowed"));
            }
            let Some(all_code) = placed_tokens(sql, dialect.as_ref()) else {
                return Err("query ends could not be placed in the SQL text".to_string());
            };
            if conn_type == ConnectionType::Mssql
                && let Err(found) = check_mssql_tokens(sql, dialect.as_ref(), &all_code)
            {
                return Err(format!("query {found}; only a read-only SELECT is allowed"));
            }
            let (code, leading_semi_end, trailing_semi_start) = trim_semicolons(&all_code);
            let (Some(first), Some(last)) = (code.first(), code.last()) else {
                return Err("query holds no SQL statement".to_string());
            };
            let start = first.start;
            let end = last.end;
            let ends_clear = leading_semi_end.is_none_or(|semi| semi <= start)
                && trailing_semi_start.is_none_or(|semi| end <= semi);
            let slice = ends_clear
                .then(|| sql.get(start..end))
                .flatten()
                .filter(|slice| {
                    matches!(
                        parse_sql_guarded(dialect.as_ref(), slice).as_deref(),
                        Ok([Statement::Query(cut)]) if cut.to_string() == query.to_string()
                    )
                });
            let Some(slice) = slice else {
                return Err("query ends could not be placed in the SQL text".to_string());
            };
            Ok(slice.to_string())
        }
        other => Err(format!(
            "query is {} statement; only one SELECT is allowed",
            with_article(&statement_kind(other))
        )),
    }
}

/// Refuse `query` when it writes anywhere inside it: an `INSERT`, `UPDATE`, `DELETE` or
/// `MERGE` as its body (`WITH x AS (...) DELETE FROM t` parses as a query), the same in
/// any CTE or subquery at any depth (`WITH d AS (DELETE ... RETURNING *) SELECT ...`), or
/// a `SELECT ... INTO`, which creates a table on the connection.
/// Whether `query` writes anywhere inside it, as [`refuse_writes`] finds.
pub(crate) fn query_writes(query: &Query) -> bool {
    query.visit(&mut FindWrite).is_break()
}

fn refuse_writes(step_name: &str, holds: &str, query: &Query) -> Result<()> {
    match query.visit(&mut FindWrite) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(found) => Err(refuse_with_holds(step_name, holds, &found)),
    }
}

/// Visits every query and statement inside a query, and stops at the first that writes.
struct FindWrite;

impl Visitor for FindWrite {
    type Break = String;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<String> {
        if selects_into(&query.body) {
            return ControlFlow::Break(
                "is a SELECT ... INTO, which creates a table on the connection".into(),
            );
        }
        ControlFlow::Continue(())
    }

    // A statement inside a query is only ever the write of a body such as
    // `SetExpr::Insert`; the visitor reaches every one, in CTEs and subqueries too.
    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<String> {
        ControlFlow::Break(format!(
            "holds a query that writes, with {}, on the connection",
            with_article(&statement_kind(statement))
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TsqlRegionKind {
    String,
    DoubleQuoted,
    BracketQuoted,
    BlockComment,
    LineComment,
}

/// Scan `sql` using T-SQL's own delimited-region rules (`'...'` / `N'...'` with `''`,
/// `"..."` with `""`, `[...]` with `]]`, nested `/* ... */`, and `--` up to `\r`, `\n`,
/// or EOF), returning `(kind, start_byte, end_byte)` for every region. `LineComment`
/// ends before its `\r`/`\n` line terminator.
fn scan_tsql_regions(
    sql: &str,
) -> std::result::Result<Vec<(TsqlRegionKind, usize, usize)>, String> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut regions = Vec::new();
    while i < len {
        match bytes[i] {
            b'N' | b'n' if i + 1 < len && bytes[i + 1] == b'\'' => {
                let prev_ident = sql[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$'));
                let start = if prev_ident { i + 1 } else { i };
                i += 2;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'\'' {
                        if i + 1 < len && bytes[i + 1] == b'\'' {
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return Err("has an unclosed string literal".to_string());
                }
                regions.push((TsqlRegionKind::String, start, i));
            }
            b'\'' => {
                let start = i;
                i += 1;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'\'' {
                        if i + 1 < len && bytes[i + 1] == b'\'' {
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return Err("has an unclosed string literal".to_string());
                }
                regions.push((TsqlRegionKind::String, start, i));
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'"' {
                        if i + 1 < len && bytes[i + 1] == b'"' {
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return Err("has an unclosed quoted identifier".to_string());
                }
                regions.push((TsqlRegionKind::DoubleQuoted, start, i));
            }
            b'[' => {
                let start = i;
                i += 1;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b']' {
                        if i + 1 < len && bytes[i + 1] == b']' {
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return Err("has an unclosed bracketed identifier".to_string());
                }
                regions.push((TsqlRegionKind::BracketQuoted, start, i));
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                let start = i;
                i += 2;
                let mut depth = 1usize;
                while i < len && depth > 0 {
                    if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if depth != 0 {
                    return Err("has an unclosed block comment".to_string());
                }
                regions.push((TsqlRegionKind::BlockComment, start, i));
            }
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                let start = i;
                i += 2;
                while i < len && bytes[i] != b'\r' && bytes[i] != b'\n' {
                    i += 1;
                }
                let end = i;
                if i < len && bytes[i] == b'\r' {
                    i += 1;
                    if i < len && bytes[i] == b'\n' {
                        i += 1;
                    }
                } else if i < len && bytes[i] == b'\n' {
                    i += 1;
                }
                regions.push((TsqlRegionKind::LineComment, start, end));
            }
            _ => i += 1,
        }
    }
    Ok(regions)
}

/// Refuse SQL Server queries where `sqlparser` and T-SQL disagree on string, quoted
/// identifier, or comment boundaries, or where `sqlparser` accepts non-T-SQL literal /
/// operator tokens (`x'...'`, `$tag$...$tag$`, `#-`, etc.) that SQL Server would read
/// differently and potentially execute as a second statement in the batch.
fn check_mssql_tokens(
    sql: &str,
    dialect: &dyn Dialect,
    tokens: &[PlacedToken],
) -> std::result::Result<(), String> {
    let tsql_regions = scan_tsql_regions(sql)?;
    let offsets = ByteOffsets::new(sql);
    let raw_tokens = Tokenizer::new(dialect, sql)
        .tokenize_with_location()
        .map_err(|e| format!("could not be tokenised as mssql SQL: {e}"))?;
    let mut parser_regions = Vec::new();
    for (idx, tok) in raw_tokens.iter().enumerate() {
        let start = offsets.of(tok.span.start);
        let end = offsets.of(tok.span.end);
        match &tok.token {
            Token::SingleQuotedString(_) | Token::NationalStringLiteral(_) => {
                parser_regions.push((TsqlRegionKind::String, start, end));
            }
            Token::DoubleQuotedString(_) => {
                parser_regions.push((TsqlRegionKind::DoubleQuoted, start, end));
            }
            Token::Word(w) => match w.quote_style {
                Some('"') => parser_regions.push((TsqlRegionKind::DoubleQuoted, start, end)),
                Some('[') => parser_regions.push((TsqlRegionKind::BracketQuoted, start, end)),
                Some(q) => {
                    return Err(format!(
                        "uses a {q}-quoted identifier, which T-SQL does not support"
                    ));
                }
                None => {
                    if !w
                        .value
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$'))
                    {
                        return Err(format!(
                            "uses an unquoted identifier '{}' outside T-SQL's identifier set",
                            w.value
                        ));
                    }
                }
            },
            Token::Whitespace(Whitespace::MultiLineComment(_)) => {
                parser_regions.push((TsqlRegionKind::BlockComment, start, end));
            }
            Token::Whitespace(Whitespace::SingleLineComment { comment, .. }) => {
                let raw = sql.get(start..end).unwrap_or_default();
                let trimmed_end = if raw.ends_with("\r\n") {
                    end - 2
                } else if raw.ends_with('\n')
                    || (raw.ends_with('\r')
                        && matches!(
                            raw_tokens.get(idx + 1).map(|t| &t.token),
                            Some(Token::Whitespace(Whitespace::Newline))
                        ))
                {
                    end - 1
                } else {
                    end
                };
                if sql
                    .get(start..trimmed_end)
                    .unwrap_or(comment.as_str())
                    .contains('\r')
                {
                    return Err(
                        "contains a bare carriage return inside a single-line comment, which ends \
                         a T-SQL comment early"
                            .to_string(),
                    );
                }
                parser_regions.push((TsqlRegionKind::LineComment, start, trimmed_end));
            }
            Token::HashMinus => {
                return Err("uses the `#-` operator, which T-SQL does not support".to_string());
            }
            _ => {}
        }
    }
    for placed in tokens {
        let forbidden = match &placed.token {
            Token::HexStringLiteral(_) => {
                let raw = sql.get(placed.start..placed.end).unwrap_or_default();
                (!(raw.starts_with("0x") || raw.starts_with("0X")))
                    .then_some("hex string literal (x'...')")
            }
            Token::DollarQuotedString(_) => Some("dollar-quoted string literal ($...$)"),
            Token::EscapedStringLiteral(_) => Some("escaped string literal (E'...')"),
            Token::UnicodeStringLiteral(_) => Some("unicode string literal (U&'...')"),
            Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_) => Some("byte string literal"),
            Token::SingleQuotedRawStringLiteral(_)
            | Token::DoubleQuotedRawStringLiteral(_)
            | Token::TripleSingleQuotedRawStringLiteral(_)
            | Token::TripleDoubleQuotedRawStringLiteral(_) => Some("raw string literal"),
            Token::TripleSingleQuotedString(_) | Token::TripleDoubleQuotedString(_) => {
                Some("triple-quoted string literal")
            }
            _ => None,
        };
        if let Some(kind) = forbidden {
            return Err(format!("uses a {kind}, which T-SQL does not support"));
        }
    }
    if parser_regions != tsql_regions {
        return Err(
            "has string, quoted identifier, or comment boundaries that T-SQL and arc read \
             differently"
                .to_string(),
        );
    }
    Ok(())
}

/// Visits every query inside a SQL Server `SELECT` and refuses unquoted aliases whose
/// word is a T-SQL reserved statement keyword (such as `SHUTDOWN`), which sqlparser
/// accepts as an implicit alias (`SELECT 1 SHUTDOWN`) while SQL Server executes as a
/// second statement.
struct FindMssqlReservedAlias;

fn is_mssql_reserved_statement_word(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ALTER"
            | "BACKUP"
            | "BEGIN"
            | "BREAK"
            | "BULK"
            | "CHECKPOINT"
            | "CLOSE"
            | "COMMIT"
            | "CONTINUE"
            | "CREATE"
            | "DBCC"
            | "DEALLOCATE"
            | "DECLARE"
            | "DELETE"
            | "DENY"
            | "DROP"
            | "DUMP"
            | "EXEC"
            | "EXECUTE"
            | "FETCH"
            | "GO"
            | "GOTO"
            | "GRANT"
            | "IF"
            | "INSERT"
            | "KILL"
            | "LOAD"
            | "MERGE"
            | "OPEN"
            | "PRINT"
            | "RAISERROR"
            | "READTEXT"
            | "RECONFIGURE"
            | "RESTORE"
            | "RETURN"
            | "REVERT"
            | "REVOKE"
            | "ROLLBACK"
            | "SAVE"
            | "SETUSER"
            | "SHUTDOWN"
            | "TRUNCATE"
            | "UPDATE"
            | "UPDATETEXT"
            | "USE"
            | "WAITFOR"
            | "WHILE"
            | "WRITETEXT"
    )
}

fn check_mssql_alias(alias: &sqlparser::ast::Ident) -> ControlFlow<String> {
    if alias.quote_style.is_none() && is_mssql_reserved_statement_word(&alias.value) {
        return ControlFlow::Break(format!(
            "uses T-SQL reserved keyword '{}' as an unquoted alias",
            alias.value
        ));
    }
    ControlFlow::Continue(())
}

fn check_table_factor_alias(factor: &TableFactor) -> ControlFlow<String> {
    let alias = match factor {
        TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::UNNEST { alias, .. }
        | TableFactor::JsonTable { alias, .. }
        | TableFactor::OpenJsonTable { alias, .. }
        | TableFactor::NestedJoin { alias, .. }
        | TableFactor::Pivot { alias, .. }
        | TableFactor::Unpivot { alias, .. }
        | TableFactor::MatchRecognize { alias, .. }
        | TableFactor::Function { alias, .. } => alias.as_ref(),
        _ => None,
    };
    if let Some(alias) = alias {
        check_mssql_alias(&alias.name)?;
    }
    ControlFlow::Continue(())
}

fn check_set_expr_mssql_aliases(body: &SetExpr) -> ControlFlow<String> {
    match body {
        SetExpr::Select(select) => {
            for item in &select.projection {
                if let SelectItem::ExprWithAlias { alias, .. } = item {
                    check_mssql_alias(alias)?;
                }
            }
            ControlFlow::Continue(())
        }
        SetExpr::SetOperation { left, right, .. } => {
            check_set_expr_mssql_aliases(left)?;
            check_set_expr_mssql_aliases(right)
        }
        _ => ControlFlow::Continue(()),
    }
}

impl Visitor for FindMssqlReservedAlias {
    type Break = String;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<String> {
        check_set_expr_mssql_aliases(&query.body)
    }

    fn pre_visit_table_factor(&mut self, table_factor: &TableFactor) -> ControlFlow<String> {
        check_table_factor_alias(table_factor)
    }
}

/// Visits every table factor and function call inside a SQL Server browsing `SELECT` and
/// refuses T-SQL remote rowset functions (`OPENQUERY`, `OPENROWSET`, `OPENDATASOURCE`)
/// that pass arbitrary SQL text to another server where arc cannot verify it is read-only.
struct FindMssqlRemoteRowset;

fn mssql_remote_rowset_name(name: &ObjectName) -> Option<String> {
    let [part] = name.0.as_slice() else {
        return None;
    };
    let ident = part.as_ident()?;
    let upper = ident.value.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "OPENQUERY" | "OPENROWSET" | "OPENDATASOURCE"
    )
    .then_some(upper)
}

impl Visitor for FindMssqlRemoteRowset {
    type Break = String;

    fn pre_visit_table_factor(&mut self, table_factor: &TableFactor) -> ControlFlow<String> {
        if let TableFactor::Table {
            name,
            args: Some(_),
            ..
        }
        | TableFactor::Function { name, .. } = table_factor
            && let Some(func) = mssql_remote_rowset_name(name)
        {
            return ControlFlow::Break(format!(
                "calls {func}, which sends SQL on to another server that arc cannot check"
            ));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<String> {
        if let Expr::Function(func) = expr
            && let Some(name) = mssql_remote_rowset_name(&func.name)
        {
            return ControlFlow::Break(format!(
                "calls {name}, which sends SQL on to another server that arc cannot check"
            ));
        }
        ControlFlow::Continue(())
    }
}

/// Visits every query inside a browsing `SELECT` and stops at the first row-locking
/// clause (`FOR UPDATE`, `FOR SHARE`, `LOCK IN SHARE MODE`), at top level or nested.
struct FindLock;

impl Visitor for FindLock {
    type Break = String;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<String> {
        if !query.locks.is_empty() {
            return ControlFlow::Break(
                "carries a row-locking clause (FOR UPDATE / FOR SHARE), which locks rows on \
                 the connection"
                    .into(),
            );
        }
        ControlFlow::Continue(())
    }
}

/// Whether `body` is, or holds through a set operation, a `SELECT ... INTO`.
fn selects_into(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.into.is_some(),
        SetExpr::SetOperation { left, right, .. } => selects_into(left) || selects_into(right),
        _ => false,
    }
}

/// `kind` with `a` or `an` before it.
fn with_article(kind: &str) -> String {
    let article = if kind.starts_with(['A', 'E', 'I', 'O', 'U']) {
        "an"
    } else {
        "a"
    };
    format!("{article} {kind}")
}

/// One non-whitespace token of a passthrough file and the `[start, end)` bytes in the
/// file that carry it. For a token inside a MySQL-style version hint (`/*! … */`), those
/// bytes are the whole hint comment, because sqlparser-rs misplaces tokens inside one and
/// slicing into the comment would send broken SQL.
pub(crate) struct PlacedToken {
    pub(crate) token: Token,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// The non-whitespace tokens of `sql` in `dialect`, each carrying its `[start, end)` bytes
/// in `sql`. When `dialect` expands `/*! … */` version hints and `sql` may hold one, each
/// hint comment is located whole by masking `/*!` to `/* ` (the same three ASCII bytes, so
/// every line, column and byte offset stays aligned with `sql`), and its inner tokens all
/// take the whole comment's span. Returns `None` if `sql` cannot be tokenised or a hint
/// comment cannot be closed and placed cleanly.
pub(crate) fn placed_tokens(sql: &str, dialect: &dyn Dialect) -> Option<Vec<PlacedToken>> {
    let offsets = ByteOffsets::new(sql);
    if !dialect.supports_multiline_comment_hints() || !sql.contains("/*!") {
        let tokens = Tokenizer::new(dialect, sql).tokenize_with_location().ok()?;
        return Some(
            tokens
                .into_iter()
                .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
                .map(|t| PlacedToken {
                    token: t.token,
                    start: offsets.of(t.span.start),
                    end: offsets.of(t.span.end),
                })
                .collect(),
        );
    }

    let masked = sql.replace("/*!", "/* ");
    let tokens = Tokenizer::new(dialect, &masked)
        .tokenize_with_location()
        .ok()?;
    let mut placed = Vec::with_capacity(tokens.len());
    for t in tokens {
        match t.token {
            Token::Whitespace(Whitespace::MultiLineComment(_)) => {
                let c_start = offsets.of(t.span.start);
                let c_end = offsets.of(t.span.end);
                let Some(comment) = sql
                    .get(c_start..c_end)
                    .and_then(|raw| raw.strip_prefix("/*!"))
                    .and_then(|rest| rest.strip_suffix("*/"))
                else {
                    continue;
                };
                let hint_content = comment.trim_start_matches(|c: char| c.is_ascii_digit());
                // sqlparser-rs's hint expander does not recursively expand nested `/*!`
                // comments; mask any nested opener so the inner tokens match its parse.
                let inner_masked = hint_content.replace("/*!", "/* ");
                for inner in Tokenizer::new(dialect, &inner_masked).tokenize().ok()? {
                    if !matches!(inner, Token::Whitespace(_) | Token::EOF) {
                        placed.push(PlacedToken {
                            token: inner,
                            start: c_start,
                            end: c_end,
                        });
                    }
                }
            }
            Token::Whitespace(_) | Token::EOF => {}
            token => placed.push(PlacedToken {
                token,
                start: offsets.of(t.span.start),
                end: offsets.of(t.span.end),
            }),
        }
    }
    Some(placed)
}

/// Drops leading and trailing `;` tokens from `code`, returning the inner slice along with
/// the end byte of the last dropped leading `;` and the start byte of the first dropped
/// trailing `;`, so callers can refuse a cut that would share a hint comment with one.
fn trim_semicolons(code: &[PlacedToken]) -> (&[PlacedToken], Option<usize>, Option<usize>) {
    let mut start = 0;
    let mut leading_semi_end = None;
    while code.get(start).is_some_and(|t| t.token == Token::SemiColon) {
        leading_semi_end = Some(code[start].end);
        start += 1;
    }
    let mut end = code.len();
    let mut trailing_semi_start = None;
    while end > start && code[end - 1].token == Token::SemiColon {
        trailing_semi_start = Some(code[end - 1].start);
        end -= 1;
    }
    (&code[start..end], leading_semi_end, trailing_semi_start)
}

/// The byte offset in `sql` where the query of a `CREATE TABLE ... AS <query>` starts: the
/// first token after the first unquoted `AS` outside any parentheses, which is the one
/// before the query whatever column list or options precede it. Returns `None` when `AS`
/// and the token after it share a hint comment and cannot be split.
fn query_start(code: &[PlacedToken]) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in code.iter().enumerate() {
        match &t.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(w) if depth == 0 && w.quote_style.is_none() && w.keyword == Keyword::AS => {
                return code
                    .get(i + 1)
                    .filter(|next| next.start >= t.end)
                    .map(|next| next.start);
            }
            _ => {}
        }
    }
    None
}

/// Where the tokenizer's locations are in a text, in bytes. The tokenizer counts lines from
/// 1, starting one after each `\n`, and columns from 1 in characters, a `\r` among them, so
/// an offset is found by walking its line's characters, never by adding the column to a byte
/// count.
pub(crate) struct ByteOffsets<'a> {
    sql: &'a str,
    /// The byte each line starts at.
    lines: Vec<usize>,
}

impl<'a> ByteOffsets<'a> {
    pub(crate) fn new(sql: &'a str) -> Self {
        let after_each_newline = sql.match_indices('\n').map(|(at, _)| at + 1);
        Self {
            sql,
            lines: std::iter::once(0).chain(after_each_newline).collect(),
        }
    }

    /// The byte `at` is, or the end of the text for a location past it.
    pub(crate) fn of(&self, at: Location) -> usize {
        let index = |from_one: u64| (from_one as usize).saturating_sub(1);
        let end = self.sql.len();
        let start = self.lines.get(index(at.line)).map_or(end, |start| *start);
        self.sql[start..]
            .char_indices()
            .nth(index(at.column))
            .map_or(end, |(within, _)| start + within)
    }
}

/// The kind of `statement` in SQL's words, from its variant's name: `CreateView` is
/// `CREATE VIEW`.
fn statement_kind(statement: &Statement) -> String {
    let debug = format!("{statement:?}");
    let variant: String = debug
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    let mut kind = String::new();
    for c in variant.chars() {
        if c.is_ascii_uppercase() && !kind.is_empty() {
            kind.push(' ');
        }
        kind.push(c.to_ascii_uppercase());
    }
    kind
}

/// `value` as a DuckDB string literal: the one escape is a doubled `'`. Dollar signs,
/// backslashes, comments and semicolons inside are text to DuckDB and go through as they are.
fn sql_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `value` as a DuckDB quoted identifier, any `"` in it doubled.
fn sql_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Whether `sql` opens with the word `SELECT`, which Databricks can only read as a query:
/// its grammar has no statement that starts so and writes.
fn opens_with_select(sql: &str) -> bool {
    let sql = sql.trim_start();
    sql.get(..6)
        .is_some_and(|word| word.eq_ignore_ascii_case("select"))
        && !sql[6..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
}

/// `sql`, a query arc read as one that only reads, in a form Databricks cannot take for
/// anything else. `databricks_query` runs a write even on a connection attached
/// `READ_ONLY`, and Databricks ends some strings and comments where sqlparser-rs does not,
/// so a `WITH` query arc reads as a `SELECT` could be an `INSERT` there. One that opens
/// with `SELECT` cannot be, so any other query is read through one.
pub(crate) fn databricks_read(sql: &str) -> String {
    if opens_with_select(sql) {
        sql.to_string()
    } else {
        format!("SELECT * FROM (\n{sql}\n) AS __arc_q")
    }
}

/// Why DuckDB SQL an author wrote may not run: it calls `databricks_query` on a read-only
/// Databricks connection with something that could write. The extension refuses
/// `databricks_execute` there itself, and lets this through.
pub(crate) fn databricks_write_refusal(
    connections: &indexmap::IndexMap<String, Connection>,
    sql: &str,
) -> Option<String> {
    let read_only: Vec<&String> = connections
        .iter()
        .filter(|(_, c)| c.r#type == ConnectionType::Databricks && c.read_only != Some(false))
        .map(|(name, _)| name)
        .collect();
    let first = read_only.first()?;
    let refusal = |name: &str| {
        format!(
            "connection '{name}' is read-only, and databricks_query would still run a \
             statement that writes there. Give it one query that starts with SELECT, \
             written out as a string, or put the query in a step of its own with \
             connection: {name}"
        )
    };
    if !sql.to_ascii_lowercase().contains("databricks_query") {
        return None;
    }
    let dialect = dialect_for_engine("duckdb");
    let Ok(tokens) = Tokenizer::new(dialect.as_ref(), sql).tokenize() else {
        return Some(refusal(first));
    };
    let code: Vec<&Token> = tokens
        .iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    let text = |token: Option<&&Token>| match token {
        Some(Token::SingleQuotedString(value)) => Some(value.clone()),
        Some(Token::DollarQuotedString(value)) => Some(value.value.clone()),
        _ => None,
    };
    for (at, token) in code.iter().enumerate() {
        let Token::Word(word) = token else { continue };
        if !word.value.eq_ignore_ascii_case("databricks_query")
            || code.get(at + 1) != Some(&&Token::LParen)
        {
            continue;
        }
        let alias = text(code.get(at + 2)).filter(|_| code.get(at + 3) == Some(&&Token::Comma));
        // A name arc cannot read might be any of them.
        let name = match &alias {
            Some(alias) => match read_only.iter().find(|n| n.eq_ignore_ascii_case(alias)) {
                Some(name) => name.as_str(),
                None => continue,
            },
            None => first.as_str(),
        };
        let reads = text(code.get(at + 4))
            .filter(|_| code.get(at + 5) == Some(&&Token::RParen))
            .is_some_and(|query| opens_with_select(&query));
        if alias.is_none() || !reads {
            return Some(refusal(name));
        }
    }
    None
}

/// Refuse a direct `snowflake_query(...)` call in DuckDB SQL that could write to a
/// read-only Snowflake connection (`read_only != Some(false)`, including an implicit
/// `engine: snowflake` / `_engine` connection).
///
/// DuckDB keeps `CREATE TEMP SECRET __arc_conn_<name>` alive after `ATTACH ... READ_ONLY`
/// so `snowflake_query(<sql>, '__arc_conn_<name>')` can run read-only passthrough queries,
/// and `snowflake_query` executes against that secret directly rather than the `READ_ONLY`
/// catalogue. Only a two-argument call whose query argument is a single literal read-only
/// `SELECT` accepted by [`extract_single_select`] passes on a read-only Snowflake
/// connection; any write statement, multi-statement string, or non-literal query or secret
/// argument is refused.
pub(crate) fn snowflake_write_refusal(
    connections: &indexmap::IndexMap<String, Connection>,
    engine: &str,
    sql: &str,
) -> Option<String> {
    let mut read_only: Vec<&str> = connections
        .iter()
        .filter(|(_, c)| c.r#type == ConnectionType::Snowflake && c.read_only != Some(false))
        .map(|(name, _)| name.as_str())
        .collect();
    if ConnectionType::from_engine_name(engine) == Some(ConnectionType::Snowflake)
        && !connections
            .keys()
            .any(|name| name.eq_ignore_ascii_case("snowflake"))
    {
        read_only.push(super::IMPLICIT_ENGINE_ALIAS);
    }
    let first = *read_only.first()?;
    let writable: Vec<&str> = connections
        .iter()
        .filter(|(_, c)| c.r#type == ConnectionType::Snowflake && c.read_only == Some(false))
        .map(|(name, _)| name.as_str())
        .collect();
    let refusal = |name: &str| {
        if name == super::IMPLICIT_ENGINE_ALIAS {
            "connection '_engine' is read-only, and snowflake_query would still run a \
             statement that writes there. Give it one read-only SELECT query written out \
             as a string, or put the query in a sql: step of its own with no connection:"
                .to_string()
        } else {
            format!(
                "connection '{name}' is read-only, and snowflake_query would still run a \
                 statement that writes there. Give it one read-only SELECT query written out \
                 as a string, or put the query in a step of its own with connection: {name}"
            )
        }
    };
    if !sql.to_ascii_lowercase().contains("snowflake_query") {
        return None;
    }
    let dialect = dialect_for_engine("duckdb");
    let Ok(tokens) = Tokenizer::new(dialect.as_ref(), sql).tokenize() else {
        return Some(refusal(first));
    };
    let code: Vec<&Token> = tokens
        .iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    let text = |token: Option<&&Token>| match token {
        Some(Token::SingleQuotedString(value)) => Some(value.clone()),
        Some(Token::DollarQuotedString(value)) => Some(value.value.clone()),
        _ => None,
    };
    fn strip_conn_secret(secret: &str) -> Option<&str> {
        let prefix = "__arc_conn_";
        secret
            .get(..prefix.len())
            .filter(|p| p.eq_ignore_ascii_case(prefix))
            .map(|_| &secret[prefix.len()..])
    }
    for (at, token) in code.iter().enumerate() {
        let Token::Word(word) = token else { continue };
        if !word.value.eq_ignore_ascii_case("snowflake_query")
            || code.get(at + 1) != Some(&&Token::LParen)
        {
            continue;
        }
        // Parse the balanced argument list `(arg0, arg1, ...)` so we can inspect arg1
        // even when arg0 is a non-literal expression (e.g. `snowflake_query(col, '__arc_conn_open')`).
        let mut depth = 0usize;
        let mut arg_starts = vec![at + 2];
        let mut arg_ends = Vec::new();
        let mut close_idx = None;
        for (i, tok) in code.iter().enumerate().skip(at + 1) {
            match tok {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        arg_ends.push(i);
                        close_idx = Some(i);
                        break;
                    }
                }
                Token::Comma if depth == 1 => {
                    arg_ends.push(i);
                    arg_starts.push(i + 1);
                }
                _ => {}
            }
        }
        let Some(_close) = close_idx else {
            return Some(refusal(first));
        };
        if arg_starts.len() != 2 || arg_ends.len() != 2 {
            return Some(refusal(first));
        }
        let arg0 = &code[arg_starts[0]..arg_ends[0]];
        let arg1 = &code[arg_starts[1]..arg_ends[1]];
        let secret_literal = (arg1.len() == 1).then(|| text(arg1.first())).flatten();
        let target = match secret_literal.as_deref() {
            Some(secret) => match strip_conn_secret(secret) {
                Some(alias) => {
                    if let Some(&name) = read_only.iter().find(|n| n.eq_ignore_ascii_case(alias)) {
                        name
                    } else if writable.iter().any(|n| n.eq_ignore_ascii_case(alias)) {
                        continue;
                    } else {
                        first
                    }
                }
                None => continue,
            },
            None => first,
        };
        let query_literal = (arg0.len() == 1).then(|| text(arg0.first())).flatten();
        let reads = query_literal
            .as_deref()
            .is_some_and(|query| extract_single_select(query, ConnectionType::Snowflake).is_ok());
        if secret_literal.is_none() || !reads {
            return Some(refusal(target));
        }
    }
    None
}

/// The table function that runs a query on a connection of `conn_type` and returns its
/// rows, called on `remote_sql`; `None` for the types DuckDB reads itself.
fn passthrough_call(
    conn_alias: &str,
    conn_type: ConnectionType,
    remote_sql: &str,
) -> Option<String> {
    let alias = sql_string(conn_alias);
    let sql = sql_string(remote_sql);
    Some(match conn_type {
        ConnectionType::Postgres => format!("postgres_query({alias}, {sql})"),
        ConnectionType::Mysql => format!("mysql_query({alias}, {sql})"),
        ConnectionType::Mssql => format!("mssql_scan({alias}, {sql})"),
        ConnectionType::Bigquery => format!("bigquery_query({alias}, {sql})"),
        ConnectionType::Databricks => format!(
            "databricks_query({alias}, {})",
            sql_string(&databricks_read(remote_sql))
        ),
        // The snowflake extension takes the query first and names the secret, not the
        // attached database; the prelude names each connection's secret `__arc_conn_<name>`.
        ConnectionType::Snowflake => format!(
            "snowflake_query({sql}, {})",
            sql_string(&format!("__arc_conn_{conn_alias}"))
        ),
        ConnectionType::Athena => format!("athena_query({alias}, {sql})"),
        ConnectionType::Redshift => format!("redshift_query({alias}, {sql})"),
        ConnectionType::Sqlite
        | ConnectionType::Duckdb
        | ConnectionType::Ducklake
        | ConnectionType::Motherduck
        | ConnectionType::Mongodb => return None,
    })
}

/// The DuckDB catalogue `local_catalog` names, quoted, which a connection of a type DuckDB
/// runs itself needs so its result lands in the Protocol's own database.
fn local_catalog_for(
    conn_alias: &str,
    conn_type: ConnectionType,
    local_catalog: Option<&str>,
) -> Result<String> {
    local_catalog.map(sql_ident).ok_or_else(|| {
        Error::SqlReader(format!(
            "connection '{conn_alias}': a {} query runs in DuckDB itself, and arc was not \
             given the Protocol's own database to land its result in; this is a fault in \
             arc, so report it",
            conn_type.canonical_name()
        ))
    })
}

/// The DuckDB SQL that runs `query` on the connection `conn_alias` (attached by the
/// session prelude under that name) and lands its rows as `query.target_table` in the
/// Protocol's own database.
///
/// A type with a passthrough function wraps the query in it:
/// `CREATE OR REPLACE TABLE "<target>" AS SELECT * FROM postgres_query('<conn>', '<sql>');`,
/// run with the Protocol's database as the session's default. The types DuckDB runs itself
/// (`sqlite`, `duckdb`, `ducklake`, `motherduck`) run the query with the connection as the
/// default database, so its bare names resolve there, and land it in `local_catalog`,
/// which they need (an error without it): `USE "<conn>"; CREATE OR REPLACE TABLE
/// "<local>".main."<target>" AS <sql>; USE "<local>";`. The closing `USE` gives the
/// session back its default, for what runs after it.
pub(crate) fn render_passthrough_sql(
    conn_alias: &str,
    conn_type: ConnectionType,
    query: &PassthroughQuery,
    local_catalog: Option<&str>,
) -> Result<String> {
    render_passthrough_sql_in_schema(conn_alias, conn_type, query, local_catalog, "main")
}

/// Like [`render_passthrough_sql`], landing the result table in `target_schema` of the
/// Protocol's own database (`"main"` outside a list, `"_arcform_item"` inside a list).
pub(crate) fn render_passthrough_sql_in_schema(
    conn_alias: &str,
    conn_type: ConnectionType,
    query: &PassthroughQuery,
    local_catalog: Option<&str>,
    target_schema: &str,
) -> Result<String> {
    let target = sql_ident(&query.target_table);
    let schema = if target_schema == "main" {
        "main".to_string()
    } else {
        sql_ident(target_schema)
    };
    Ok(
        match passthrough_call(conn_alias, conn_type, &query.remote_sql) {
            Some(call) if target_schema == "main" => {
                format!("CREATE OR REPLACE TABLE {target} AS SELECT * FROM {call};")
            }
            Some(call) => {
                format!("CREATE OR REPLACE TABLE {schema}.{target} AS SELECT * FROM {call};")
            }
            None => {
                let local = local_catalog_for(conn_alias, conn_type, local_catalog)?;
                format!(
                    "USE {}; CREATE OR REPLACE TABLE {local}.{schema}.{target} AS {}; USE {local};",
                    sql_ident(conn_alias),
                    query.remote_sql
                )
            }
        },
    )
}

/// What a check or measure on a connection runs: `before`, then a statement that selects
/// from `expr`, then `after`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckPassthrough {
    /// SQL to run first: empty, or `USE "<conn>";` for a type DuckDB runs itself.
    pub before: String,
    /// The table expression to select from: `postgres_query('<conn>', '<sql>')` and its
    /// kin, or the query in parentheses, the `)` on its own line, for a type DuckDB runs
    /// itself.
    pub expr: String,
    /// SQL to run last: empty, or `USE "<local_catalog>";` to give the session back its
    /// default database.
    pub after: String,
}

/// The SQL a check or measure on the connection `conn_alias` selects its rows through.
/// For the types DuckDB runs itself the query runs with the connection as the session's
/// default database, between the `USE` statements in `before` and `after`, as
/// [`render_passthrough_sql`] does; `local_catalog` is then required.
pub(crate) fn render_check_passthrough_expr(
    conn_alias: &str,
    conn_type: ConnectionType,
    remote_sql: &str,
    local_catalog: Option<&str>,
) -> Result<CheckPassthrough> {
    Ok(match passthrough_call(conn_alias, conn_type, remote_sql) {
        Some(expr) => CheckPassthrough {
            before: String::new(),
            expr,
            after: String::new(),
        },
        None => CheckPassthrough {
            before: format!("USE {};", sql_ident(conn_alias)),
            // The `)` on a line of its own: a query ending in a `--` comment would
            // otherwise swallow it.
            expr: format!("({remote_sql}\n)"),
            after: format!(
                "USE {};",
                local_catalog_for(conn_alias, conn_type, local_catalog)?
            ),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, TableFactor, Value};
    use sqlparser::dialect::DuckDbDialect;

    fn extract(sql: &str, kind: ConnectionType) -> PassthroughQuery {
        extract_passthrough_query(sql, "recent_orders", kind)
            .unwrap_or_else(|e| panic!("{sql:?} should be accepted: {e}"))
    }

    fn refusal(sql: &str, kind: ConnectionType) -> String {
        extract_passthrough_query(sql, "recent_orders", kind)
            .expect_err("passthrough SQL should be refused")
            .to_string()
    }

    /// The string arguments of the table function the one `SELECT * FROM f(...)` in
    /// `sql` calls, read back by a SQL parser in DuckDB's dialect: what DuckDB hands the
    /// remote engine.
    fn call_strings(sql: &str) -> Vec<String> {
        let statements = parse_sql_guarded(&DuckDbDialect {}, sql)
            .unwrap_or_else(|e| panic!("{sql:?} should parse as DuckDB SQL: {e}"));
        let query = statements
            .iter()
            .find_map(|statement| match statement {
                Statement::CreateTable(ct) => ct.query.clone(),
                Statement::Query(q) => Some(q.clone()),
                _ => None,
            })
            .expect("a query");
        let SetExpr::Select(select) = *query.body else {
            panic!("a SELECT")
        };
        let TableFactor::Table {
            args: Some(call), ..
        } = &select.from[0].relation
        else {
            panic!("a table function call, got {:?}", select.from[0].relation)
        };
        call.args
            .iter()
            .map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) => match &v.value {
                    Value::SingleQuotedString(s) => s.clone(),
                    other => panic!("a string argument, got {other:?}"),
                },
                other => panic!("a string argument, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn passthrough_bare_select_targets_step_name() {
        let query = extract("SELECT id FROM orders;", ConnectionType::Postgres);
        assert_eq!(
            query,
            PassthroughQuery {
                target_table: "recent_orders".into(),
                remote_sql: "SELECT id FROM orders".into(),
            }
        );
        // A CTE query lands under the step's name too, and leading comments and blank
        // lines are not sent.
        let query = extract(
            "-- recent orders\n\n  WITH o AS (SELECT id FROM orders) SELECT * FROM o ;;\n",
            ConnectionType::Mysql,
        );
        assert_eq!(query.target_table, "recent_orders");
        assert_eq!(
            query.remote_sql,
            "WITH o AS (SELECT id FROM orders) SELECT * FROM o"
        );
    }

    #[test]
    fn passthrough_escapes_quotes_dollars_and_trailing_semicolons() {
        let sql = "SELECT $tag$O'Brien$tag$, name FROM orders WHERE status = 'paid' AND note LIKE '%O''Brien%';\n";
        let query = extract(sql, ConnectionType::Postgres);
        assert_eq!(
            query.remote_sql,
            "SELECT $tag$O'Brien$tag$, name FROM orders WHERE status = 'paid' AND note LIKE '%O''Brien%'"
        );
        let rendered =
            render_passthrough_sql("app_db", ConnectionType::Postgres, &query, None).unwrap();
        assert_eq!(
            rendered,
            "CREATE OR REPLACE TABLE \"recent_orders\" AS SELECT * FROM postgres_query('app_db', \
             'SELECT $tag$O''Brien$tag$, name FROM orders WHERE status = ''paid'' AND note LIKE \
             ''%O''''Brien%''');"
        );
        // Read back as DuckDB reads it, the string argument is the query exactly.
        assert_eq!(
            call_strings(&rendered),
            vec!["app_db".to_string(), query.remote_sql.clone()]
        );

        // Semicolons, backslashes, dollar signs and comments inside the query are sent as
        // they are; only the trailing `;` goes.
        let sql =
            "SELECT 'a;b' AS s, 'c\\d' AS t, $$x'y$$ AS u /* it's */ FROM t -- it's\nWHERE 1 = 1;";
        let query = extract(sql, ConnectionType::Postgres);
        assert_eq!(query.remote_sql, &sql[..sql.len() - 1]);
        let rendered =
            render_passthrough_sql("app_db", ConnectionType::Postgres, &query, None).unwrap();
        assert_eq!(call_strings(&rendered)[1], query.remote_sql);
    }

    #[test]
    fn passthrough_ctas_preserves_comments_cte_and_vendor_sql() {
        let sql = "-- pull\nCREATE OR REPLACE TABLE analytics.recent_orders AS WITH base AS (SELECT SAFE_DIVIDE(a, b) AS r FROM raw.t) SELECT * FROM base;";
        let query = extract_passthrough_query(sql, "pull_step", ConnectionType::Bigquery).unwrap();
        assert_eq!(query.target_table, "recent_orders");
        assert_eq!(
            query.remote_sql,
            "WITH base AS (SELECT SAFE_DIVIDE(a, b) AS r FROM raw.t) SELECT * FROM base"
        );

        // The target keeps its last identifier's case as written, quoted or not, and a plain
        // CREATE TABLE ... AS is taken as a replace.
        let query = extract(
            "CREATE TABLE Analytics.RecentOrders AS SELECT 1 AS n",
            ConnectionType::Snowflake,
        );
        assert_eq!(query.target_table, "RecentOrders");
        assert_eq!(query.remote_sql, "SELECT 1 AS n");
        let query = extract(
            "CREATE TABLE \"we\"\"ird\" AS SELECT 1 AS n",
            ConnectionType::Postgres,
        );
        assert_eq!(query.target_table, "we\"ird");
        assert!(
            render_passthrough_sql("app_db", ConnectionType::Postgres, &query, None)
                .unwrap()
                .starts_with(
                    "CREATE OR REPLACE TABLE \"we\"\"ird\" AS SELECT * FROM postgres_query("
                )
        );

        // A parenthesised query, and storage options before AS, which mean nothing to a
        // table landing in DuckDB.
        let query = extract(
            "CREATE TABLE t AS (SELECT 1 AS n);",
            ConnectionType::Postgres,
        );
        assert_eq!(query.remote_sql, "(SELECT 1 AS n)");
        let query = extract(
            "CREATE TABLE ds.t OPTIONS(description=\"as of today\") AS SELECT x FROM ds.src",
            ConnectionType::Bigquery,
        );
        assert_eq!(query.target_table, "t");
        assert_eq!(query.remote_sql, "SELECT x FROM ds.src");
    }

    #[test]
    fn a_location_is_placed_by_its_line_and_character() {
        let sql = "é☕ a\r\nñ b";
        let offsets = ByteOffsets::new(sql);
        for (line, column, byte) in [
            (1, 1, 0),
            (1, 3, 5),
            (1, 4, 6),
            (2, 1, 9),
            (2, 3, 12),
            // The end of the text, and places past it.
            (2, 4, sql.len()),
            (2, 9, sql.len()),
            (3, 1, sql.len()),
        ] {
            assert_eq!(
                offsets.of(Location::new(line, column)),
                byte,
                "{line}:{column}"
            );
        }
    }

    #[test]
    fn passthrough_slices_are_byte_exact_for_multibyte_text_and_crlf_lines() {
        let sql = "-- café ☕ pull\r\nCREATE TABLE analytics.\"Ünïcode\" AS\r\nSELECT 'ñ☕' AS x,\r\n  名前\r\nFROM t; -- done ☕\r\n";
        let query = extract(sql, ConnectionType::Postgres);
        assert_eq!(query.target_table, "Ünïcode");
        assert_eq!(query.remote_sql, "SELECT 'ñ☕' AS x,\r\n  名前\r\nFROM t");

        // Multi-byte text earlier on the line the query starts and ends on.
        let sql = "/* ☕ */ CREATE TABLE \"Ünï\" AS SELECT 'ñ☕' AS x FROM t ; -- ☕\r\n";
        let query = extract(sql, ConnectionType::Postgres);
        assert_eq!(query.target_table, "Ünï");
        assert_eq!(query.remote_sql, "SELECT 'ñ☕' AS x FROM t");
        let query = extract("/* ☕ */ SELECT 'ñ' AS x ;", ConnectionType::Postgres);
        assert_eq!(query.remote_sql, "SELECT 'ñ' AS x");

        let sql = "SELECT 'é' AS a,\r\n       'ü' AS b\r\nFROM t\r\n;\r\n";
        let query = extract(sql, ConnectionType::Mysql);
        assert_eq!(
            query.remote_sql,
            "SELECT 'é' AS a,\r\n       'ü' AS b\r\nFROM t"
        );
    }

    #[test]
    fn passthrough_trailing_line_comment_does_not_swallow_the_wrapper() {
        for sql in [
            "SELECT id FROM orders -- the last line",
            "SELECT id FROM orders -- the last line\n",
            "SELECT id FROM orders /* note */;\n-- trailing\n",
            "SELECT id FROM orders\n;\n-- trailing",
        ] {
            let query = extract(sql, ConnectionType::Postgres);
            assert_eq!(query.remote_sql, "SELECT id FROM orders", "{sql:?}");
            let rendered =
                render_passthrough_sql("app_db", ConnectionType::Postgres, &query, None).unwrap();
            assert!(rendered.ends_with("FROM orders');"), "{rendered}");
            let direct =
                render_passthrough_sql("crm", ConnectionType::Sqlite, &query, Some("shop"))
                    .unwrap();
            assert!(direct.contains("FROM orders;"), "{direct}");
        }
        // A comment inside the query keeps its line break, so what follows it still runs.
        let sql = "SELECT id -- the key\nFROM orders";
        let query = extract(sql, ConnectionType::Postgres);
        assert_eq!(query.remote_sql, sql);
    }

    #[test]
    fn passthrough_refuses_mutating_dml_ddl_and_multi_statement() {
        for (sql, kind) in [
            ("INSERT INTO orders VALUES (1);", ConnectionType::Postgres),
            ("UPDATE orders SET id = 2;", ConnectionType::Postgres),
            ("DELETE FROM orders;", ConnectionType::Postgres),
            ("DROP TABLE orders;", ConnectionType::Postgres),
            (
                "ALTER TABLE orders ADD COLUMN x int;",
                ConnectionType::Postgres,
            ),
            (
                "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE;",
                ConnectionType::Snowflake,
            ),
            ("CREATE VIEW v AS SELECT 1;", ConnectionType::Postgres),
            ("COPY orders TO '/tmp/x.csv';", ConnectionType::Postgres),
            ("CALL refresh_orders();", ConnectionType::Postgres),
            ("SET search_path = analytics;", ConnectionType::Postgres),
            ("CREATE TABLE t (a int);", ConnectionType::Postgres),
            (
                "SELECT id INTO new_orders FROM orders;",
                ConnectionType::Postgres,
            ),
            ("", ConnectionType::Postgres),
            ("  -- nothing but a comment\n", ConnectionType::Postgres),
            ("SELECT 1; SELECT 2;", ConnectionType::Postgres),
            ("SELECT 1; INSERT INTO t VALUES (1);", ConnectionType::Mysql),
            // Writes that parse as a query: a CTE before a write, and a write inside a CTE,
            // a set operation or a subquery, and a CREATE TABLE ... AS wrapping one.
            (
                "WITH x AS (SELECT 1) DELETE FROM orders",
                ConnectionType::Postgres,
            ),
            (
                "WITH x AS (SELECT 1) INSERT INTO orders SELECT * FROM x",
                ConnectionType::Postgres,
            ),
            (
                "WITH x AS (SELECT 1) UPDATE orders SET id = 2",
                ConnectionType::Postgres,
            ),
            (
                "WITH x AS (SELECT 1) MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE",
                ConnectionType::Postgres,
            ),
            (
                "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
                ConnectionType::Postgres,
            ),
            (
                "SELECT * FROM (WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d) AS s",
                ConnectionType::Postgres,
            ),
            (
                "SELECT 1 UNION ALL (WITH d AS (DELETE FROM orders RETURNING id) SELECT id FROM d)",
                ConnectionType::Postgres,
            ),
            (
                "CREATE TABLE t AS WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
                ConnectionType::Postgres,
            ),
        ] {
            let message = refusal(sql, kind);
            assert!(
                message.contains("step 'recent_orders'")
                    && message.contains("one SELECT or CREATE TABLE ... AS SELECT"),
                "{sql:?}: {message}"
            );
        }
        // A write inside a query is refused as a write, not as SQL the parser could not read.
        for sql in [
            "WITH x AS (SELECT 1) DELETE FROM orders",
            "WITH x AS (SELECT 1) INSERT INTO orders SELECT * FROM x",
            "WITH x AS (SELECT 1) UPDATE orders SET id = 2",
            "WITH x AS (SELECT 1) MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE",
            "SELECT * FROM (WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d) AS s",
            "SELECT 1 UNION ALL (WITH d AS (DELETE FROM orders RETURNING id) SELECT id FROM d)",
            "CREATE TABLE t AS WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
        ] {
            let message = refusal(sql, ConnectionType::Postgres);
            assert!(
                message.contains("a query that writes"),
                "{sql:?}: {message}"
            );
        }
        // Each refusal says what it found.
        assert!(refusal("SELECT 1; SELECT 2;", ConnectionType::Postgres).contains("2 statements"));
        assert!(refusal("", ConnectionType::Postgres).contains("no statement"));
        assert!(
            refusal("INSERT INTO t VALUES (1)", ConnectionType::Postgres)
                .contains("is an INSERT statement")
        );
        assert!(
            refusal("CREATE VIEW v AS SELECT 1", ConnectionType::Postgres)
                .contains("is a CREATE VIEW statement")
        );
        assert!(refusal("CREATE TABLE t (a int)", ConnectionType::Postgres).contains("no query"));
        assert!(
            refusal(
                "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
                ConnectionType::Postgres
            )
            .contains("writes, with a DELETE")
        );
        // SQL that does not parse is refused with the parser's reason.
        assert!(refusal("SELEC 1", ConnectionType::Postgres).contains("could not be read"));
    }

    #[test]
    fn passthrough_drops_leading_semicolons() {
        let query = extract(";SELECT 1", ConnectionType::Postgres);
        assert_eq!(query.remote_sql, "SELECT 1");
        let query = extract(" ; ;\n-- x\nSELECT 1 ;", ConnectionType::Mysql);
        assert_eq!(query.remote_sql, "SELECT 1");
    }

    #[test]
    fn passthrough_on_a_type_duckdb_runs_itself_is_read_as_duckdb() {
        for kind in [
            ConnectionType::Sqlite,
            ConnectionType::Duckdb,
            ConnectionType::Ducklake,
            ConnectionType::Motherduck,
        ] {
            assert_eq!(kind.passthrough_dialect(), "duckdb");
            // DuckDB's own syntax, which DuckDB runs over the attached database.
            let query = extract("SELECT * EXCLUDE (secret) FROM customers;", kind);
            assert_eq!(query.remote_sql, "SELECT * EXCLUDE (secret) FROM customers");
            // A `;` inside DuckDB's list brackets is no part of one query.
            assert!(
                extract_passthrough_query("SELECT [a;DROP TABLE x] FROM t", "s", kind).is_err()
            );
        }
        assert_eq!(ConnectionType::Postgres.passthrough_dialect(), "postgres");
        assert_eq!(ConnectionType::Athena.passthrough_dialect(), "generic");
    }

    #[test]
    fn passthrough_refuses_create_table_forms_a_replace_would_change() {
        for (sql, needle) in [
            ("CREATE TEMP TABLE t AS SELECT 1", "TEMP"),
            ("CREATE TEMPORARY TABLE t AS SELECT 1", "TEMP"),
            ("CREATE TABLE IF NOT EXISTS t AS SELECT 1", "IF NOT EXISTS"),
            ("CREATE TABLE t (a int) AS SELECT 1", "column list"),
        ] {
            let message = refusal(sql, ConnectionType::Postgres);
            assert!(message.contains(needle), "{sql:?}: {message}");
        }
    }

    #[test]
    fn passthrough_renders_snowflake_and_sqlite_signatures() {
        let query = PassthroughQuery {
            target_table: "recent_orders".into(),
            remote_sql: "SELECT id FROM orders WHERE s = 'x'".into(),
        };
        let escaped = "SELECT id FROM orders WHERE s = ''x''";
        let table = "CREATE OR REPLACE TABLE \"recent_orders\" AS SELECT * FROM";
        for (kind, alias, call) in [
            (
                ConnectionType::Postgres,
                "app_db",
                format!("postgres_query('app_db', '{escaped}')"),
            ),
            (
                ConnectionType::Mysql,
                "shop",
                format!("mysql_query('shop', '{escaped}')"),
            ),
            (
                ConnectionType::Bigquery,
                "wh",
                format!("bigquery_query('wh', '{escaped}')"),
            ),
            (
                ConnectionType::Snowflake,
                "sf",
                format!("snowflake_query('{escaped}', '__arc_conn_sf')"),
            ),
            (
                ConnectionType::Athena,
                "lake",
                format!("athena_query('lake', '{escaped}')"),
            ),
            (
                ConnectionType::Redshift,
                "rs",
                format!("redshift_query('rs', '{escaped}')"),
            ),
        ] {
            assert_eq!(
                render_passthrough_sql(alias, kind, &query, Some("shop_db")).unwrap(),
                format!("{table} {call};"),
                "{kind:?}"
            );
            assert_eq!(
                render_check_passthrough_expr(alias, kind, &query.remote_sql, None).unwrap(),
                CheckPassthrough {
                    before: String::new(),
                    expr: call,
                    after: String::new(),
                },
                "{kind:?}"
            );
        }

        // DuckDB reads these itself: the query runs with the connection as the default
        // database, the table lands in the local one, and the local one is the default
        // again afterwards.
        for kind in [
            ConnectionType::Sqlite,
            ConnectionType::Duckdb,
            ConnectionType::Ducklake,
            ConnectionType::Motherduck,
        ] {
            assert_eq!(
                render_passthrough_sql("local_crm", kind, &query, Some("shop_db")).unwrap(),
                "USE \"local_crm\"; CREATE OR REPLACE TABLE \"shop_db\".main.\"recent_orders\" AS \
                 SELECT id FROM orders WHERE s = 'x'; USE \"shop_db\";",
                "{kind:?}"
            );
            assert_eq!(
                render_check_passthrough_expr(
                    "local_crm",
                    kind,
                    &query.remote_sql,
                    Some("shop_db")
                )
                .unwrap(),
                CheckPassthrough {
                    before: "USE \"local_crm\";".into(),
                    expr: "(SELECT id FROM orders WHERE s = 'x'\n)".into(),
                    after: "USE \"shop_db\";".into(),
                },
                "{kind:?}"
            );
            // Without the local catalogue there is nowhere to land the rows: an error,
            // never SQL that writes somewhere else.
            for message in [
                render_passthrough_sql("local_crm", kind, &query, None)
                    .unwrap_err()
                    .to_string(),
                render_check_passthrough_expr("local_crm", kind, &query.remote_sql, None)
                    .unwrap_err()
                    .to_string(),
            ] {
                assert!(
                    message.contains("connection 'local_crm'")
                        && message.contains("the Protocol's own database"),
                    "{message}"
                );
            }
        }
    }

    // A step's query ending in a `--` comment keeps the `;` and `USE` after it: the
    // comment is not part of the query sent on, so it swallows nothing.
    #[test]
    fn a_step_query_ending_in_a_comment_leaves_the_closing_use_whole() {
        let query = extract_passthrough_query(
            "SELECT id FROM orders\nWHERE id > 0  -- recent only",
            "recent_orders",
            ConnectionType::Sqlite,
        )
        .unwrap();
        assert_eq!(query.remote_sql, "SELECT id FROM orders\nWHERE id > 0");
        let sql = render_passthrough_sql("crm", ConnectionType::Sqlite, &query, Some("t")).unwrap();
        assert!(sql.ends_with("WHERE id > 0; USE \"t\";"), "{sql}");
    }

    #[test]
    fn extract_single_select_accepts_one_read_query_and_refuses_writes() {
        for kind in [ConnectionType::Postgres, ConnectionType::Mysql] {
            // Plain SELECT, CTE, comments and trailing semicolons are cut verbatim.
            assert_eq!(
                extract_single_select("  -- lead\nSELECT id, amount FROM orders;  -- tail\n", kind)
                    .unwrap(),
                "SELECT id, amount FROM orders",
                "{kind:?}"
            );
            assert_eq!(
                extract_single_select(
                    "WITH recent AS (SELECT id FROM orders) SELECT * FROM recent;;",
                    kind
                )
                .unwrap(),
                "WITH recent AS (SELECT id FROM orders) SELECT * FROM recent",
                "{kind:?}"
            );

            // Every non-SELECT, write, multi-statement, empty or broken query is refused.
            for bad in [
                "",
                "   -- comment only",
                "DELETE FROM orders",
                "INSERT INTO orders VALUES (1)",
                "UPDATE orders SET amount = 0",
                "CREATE TABLE copy_orders AS SELECT * FROM orders",
                "SELECT * INTO new_orders FROM orders",
                "SELECT * FROM orders FOR UPDATE",
                "SELECT * FROM orders FOR SHARE",
                "WITH locked AS (SELECT * FROM orders FOR UPDATE) SELECT * FROM locked",
                "SELECT 1; SELECT 2",
                "SELECT FROM",
            ] {
                let err = extract_single_select(bad, kind)
                    .expect_err(&format!("{kind:?} must refuse {bad:?}"));
                assert!(!err.is_empty(), "{kind:?}: {bad:?}");
            }
        }

        // PostgreSQL data-modifying CTEs and COPY are refused too.
        for bad in [
            "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
            "WITH u AS (UPDATE orders SET amount = 0 RETURNING *) SELECT * FROM u",
            "COPY orders TO '/tmp/out.csv'",
        ] {
            let err = extract_single_select(bad, ConnectionType::Postgres)
                .expect_err(&format!("postgres must refuse {bad:?}"));
            assert!(!err.is_empty(), "{bad:?}");
        }
    }

    #[test]
    fn passthrough_keeps_mysql_version_hints_whole() {
        for (sql, expected) in [
            (
                "SELECT id FROM orders /*! LIMIT 10 */",
                "SELECT id FROM orders /*! LIMIT 10 */",
            ),
            (
                "SELECT id FROM orders /*!50000 LIMIT 10 */; -- note\n",
                "SELECT id FROM orders /*!50000 LIMIT 10 */",
            ),
            (
                "SELECT id FROM orders /*! LIMIT 10 */ /* note */",
                "SELECT id FROM orders /*! LIMIT 10 */",
            ),
            (
                "/*! SELECT */ id FROM orders",
                "/*! SELECT */ id FROM orders",
            ),
            (
                "/*!50000 SELECT */ id FROM orders",
                "/*!50000 SELECT */ id FROM orders",
            ),
            (
                "/*!50000 SELECT id FROM orders */",
                "/*!50000 SELECT id FROM orders */",
            ),
            (
                "-- note\n/*!50000 SELECT */ id FROM orders /*!50000 LIMIT 10 */;",
                "/*!50000 SELECT */ id FROM orders /*!50000 LIMIT 10 */",
            ),
            (
                "-- café ☕\r\n/*!50000 SELECT */ '/*!' AS s, 'ñ☕' FROM orders /*! LIMIT 10 */;\r\n",
                "/*!50000 SELECT */ '/*!' AS s, 'ñ☕' FROM orders /*! LIMIT 10 */",
            ),
            (
                "/*!40101 */ SELECT id FROM orders /*!40101 */",
                "SELECT id FROM orders",
            ),
            ("SELECT id FROM orders /*! ; */", "SELECT id FROM orders"),
            ("/*! ; */ SELECT id FROM orders", "SELECT id FROM orders"),
        ] {
            let query = extract(sql, ConnectionType::Mysql);
            assert_eq!(query.target_table, "recent_orders", "{sql:?}");
            assert_eq!(query.remote_sql, expected, "{sql:?}");
        }

        // CTAS with version hints at the start, end, or around AS.
        for (sql, expected) in [
            (
                "CREATE TABLE t AS SELECT id FROM orders /*! LIMIT 10 */",
                "SELECT id FROM orders /*! LIMIT 10 */",
            ),
            (
                "CREATE TABLE t AS /*!50000 SELECT id FROM orders */",
                "/*!50000 SELECT id FROM orders */",
            ),
            (
                "CREATE TABLE t AS/*!50000 SELECT id FROM orders */",
                "/*!50000 SELECT id FROM orders */",
            ),
            (
                "CREATE TABLE t /*!50000 AS */ SELECT id FROM orders",
                "SELECT id FROM orders",
            ),
        ] {
            let query = extract(sql, ConnectionType::Mysql);
            assert_eq!(query.target_table, "t", "{sql:?}");
            assert_eq!(query.remote_sql, expected, "{sql:?}");
        }

        // Athena uses the generic dialect, which also expands `/*! ... */` hints but does
        // not recursively expand a nested `/*! ... */` inside one.
        let athena = extract(
            "SELECT id FROM orders /*! LIMIT 10 */",
            ConnectionType::Athena,
        );
        assert_eq!(athena.remote_sql, "SELECT id FROM orders /*! LIMIT 10 */");
        let athena_nested = extract(
            "SELECT id FROM orders /*! /*! LIMIT 10 */ */",
            ConnectionType::Athena,
        );
        assert_eq!(athena_nested.remote_sql, "SELECT id FROM orders");

        // Tokenisation errors in either path (plain, masked outer, or inner hint body)
        // return None from placed_tokens rather than an empty token list.
        let pg_dialect = dialect_for_engine("postgres");
        let mysql_dialect = dialect_for_engine("mysql");
        assert!(placed_tokens("SELECT 'a", pg_dialect.as_ref()).is_none());
        assert!(
            placed_tokens(
                "SELECT 1 /*! LIMIT 10 */; SELECT 'a",
                mysql_dialect.as_ref()
            )
            .is_none()
        );
        assert!(placed_tokens("SELECT 1 /*! 'unclosed */", mysql_dialect.as_ref()).is_none());

        // On PostgreSQL, `/*! ... */` is an ordinary block comment, not a hint.
        let pg = extract(
            "SELECT id FROM orders /*! LIMIT 10 */",
            ConnectionType::Postgres,
        );
        assert_eq!(pg.remote_sql, "SELECT id FROM orders");

        // Hints whose cut would split a comment or leave a boundary semicolon inside it are
        // refused with a clear message instead of sending mangled SQL.
        for sql in [
            "CREATE TABLE t /*! AS SELECT id FROM orders */",
            "SELECT id FROM orders /*! LIMIT 10; */",
            "/*! ; SELECT id FROM orders */",
            "CREATE TABLE t AS SELECT id FROM orders /*! LIMIT 10; */",
        ] {
            let message = refusal(sql, ConnectionType::Mysql);
            assert!(
                message.contains("step 'recent_orders'")
                    && (message.contains("could not place") || message.contains("could not find")),
                "{sql:?}: {message}"
            );
        }
    }

    #[test]
    fn passthrough_strips_one_leading_utf8_bom() {
        for kind in [ConnectionType::Mysql, ConnectionType::Postgres] {
            let query = extract("\u{feff}SELECT id FROM orders;", kind);
            assert_eq!(query.target_table, "recent_orders", "{kind:?}");
            assert_eq!(query.remote_sql, "SELECT id FROM orders", "{kind:?}");
        }

        let ctas = extract(
            "\u{feff}-- pull\nCREATE TABLE t AS SELECT id FROM orders;",
            ConnectionType::Mysql,
        );
        assert_eq!(ctas.target_table, "t");
        assert_eq!(ctas.remote_sql, "SELECT id FROM orders");

        let hint = extract(
            "\u{feff}SELECT id FROM orders /*! LIMIT 10 */",
            ConnectionType::Mysql,
        );
        assert_eq!(hint.remote_sql, "SELECT id FROM orders /*! LIMIT 10 */");

        assert!(refusal("\u{feff}", ConnectionType::Mysql).contains("holds no statement"));
        assert!(
            refusal(
                "\u{feff}\u{feff}SELECT id FROM orders",
                ConnectionType::Mysql
            )
            .contains("could not be read")
        );
    }

    #[test]
    fn passthrough_select_refusals_cite_select_only_rule() {
        for sql in [
            "CREATE TABLE t AS SELECT 1",
            "DELETE FROM orders",
            "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
        ] {
            let err = extract_passthrough_select(sql, "recent_orders", ConnectionType::Postgres)
                .expect_err("must be refused")
                .to_string();
            assert!(
                err.contains(HOLDS_SELECT),
                "expected SELECT-only rule for {sql:?}, got: {err}"
            );
            assert!(
                !err.contains("CREATE TABLE ... AS SELECT"),
                "must not advertise CREATE TABLE ... AS SELECT for {sql:?}, got: {err}"
            );
        }
    }

    #[test]
    fn deep_explain_chain_is_refused_without_stack_overflow() {
        let deep = format!("{}SELECT 1;", "EXPLAIN ANALYZE ".repeat(500));
        for kind in [
            ConnectionType::Postgres,
            ConnectionType::Mysql,
            ConnectionType::Duckdb,
        ] {
            let passthrough_err = extract_passthrough_query(&deep, "step_a", kind)
                .expect_err("deep EXPLAIN chain must be refused in passthrough")
                .to_string();
            assert!(
                passthrough_err.contains("could not be read"),
                "{kind:?}: {passthrough_err}"
            );
            let single_err = extract_single_select(&deep, kind)
                .expect_err("deep EXPLAIN chain must be refused in single select");
            assert!(
                single_err.contains("could not be read"),
                "{kind:?}: {single_err}"
            );
        }
    }

    #[test]
    fn mssql_passthrough_uses_mssql_scan_and_reads_tsql_syntax() {
        let query = extract(
            "SELECT TOP 10 [id], [amount] FROM [dbo].[Order Items] WHERE [amount] > 5;",
            ConnectionType::Mssql,
        );
        assert_eq!(
            query.remote_sql,
            "SELECT TOP 10 [id], [amount] FROM [dbo].[Order Items] WHERE [amount] > 5"
        );
        let rendered =
            render_passthrough_sql("sqlsrv", ConnectionType::Mssql, &query, None).unwrap();
        assert_eq!(
            rendered,
            "CREATE OR REPLACE TABLE \"recent_orders\" AS SELECT * FROM mssql_scan('sqlsrv', \
             'SELECT TOP 10 [id], [amount] FROM [dbo].[Order Items] WHERE [amount] > 5');"
        );
        assert!(
            refusal(
                "SELECT * INTO [dbo].[copy] FROM [dbo].[Order Items];",
                ConnectionType::Mssql
            )
            .contains("SELECT ... INTO")
        );
        assert!(
            extract_single_select("DELETE FROM [dbo].[Order Items]", ConnectionType::Mssql)
                .is_err()
        );

        // Trailing T-SQL statement after top-level `END` must be refused, while `CASE ... END` passes.
        let end_bypass = "SELECT id FROM dbo.a END CONVERSATION \
             '00000000-0000-0000-0000-000000000000' DELETE FROM dbo.orders";
        assert!(
            extract_single_select(end_bypass, ConnectionType::Mssql).is_err(),
            "END CONVERSATION + DELETE must be refused in extract_single_select"
        );
        assert!(
            extract_passthrough_query(end_bypass, "recent_orders", ConnectionType::Mssql).is_err(),
            "END CONVERSATION + DELETE must be refused in extract_passthrough_query"
        );

        // Unquoted T-SQL reserved statement keyword parsed as implicit alias must be refused,
        // including inside set operations (`UNION ALL`) and `CREATE TABLE ... AS`.
        for bad in [
            "SELECT 1 SHUTDOWN",
            "SELECT id FROM dbo.orders SHUTDOWN",
            "SELECT 1 AS a UNION ALL SELECT 2 SHUTDOWN",
            "SELECT id FROM dbo.a UNION ALL SELECT id FROM dbo.b SHUTDOWN",
            "CREATE TABLE out AS SELECT 1 SHUTDOWN",
        ] {
            assert!(
                extract_single_select(bad, ConnectionType::Mssql).is_err(),
                "{bad} must be refused in extract_single_select"
            );
            assert!(
                extract_passthrough_query(bad, "recent_orders", ConnectionType::Mssql).is_err(),
                "{bad} must be refused in extract_passthrough_query"
            );
        }

        // Quoted `[SHUTDOWN]` alias, `CASE ... END`, and ordinary `UNION ALL` remain valid.
        assert_eq!(
            extract_single_select(
                "SELECT CASE WHEN a = 1 THEN 2 END AS [SHUTDOWN] FROM dbo.t; -- trailing",
                ConnectionType::Mssql
            )
            .expect("CASE ... END and bracketed alias must pass"),
            "SELECT CASE WHEN a = 1 THEN 2 END AS [SHUTDOWN] FROM dbo.t"
        );
        assert_eq!(
            extract_single_select(
                "SELECT 1 AS a UNION ALL SELECT 2 AS [SHUTDOWN]",
                ConnectionType::Mssql
            )
            .expect("UNION ALL with normal and bracketed aliases must pass"),
            "SELECT 1 AS a UNION ALL SELECT 2 AS [SHUTDOWN]"
        );

        // Non-T-SQL literal tokens, bare `\r` in single-line comments, and `#/*` / `#--`
        // lexer-desync patterns must be refused.
        for bad in [
            r"SELECT x'\' FROM (SELECT 1 AS x) q; DELETE FROM dbo.orders; --'",
            "SELECT $1a$; DELETE FROM dbo.orders; SELECT $1a$",
            r"CREATE TABLE out AS SELECT x'\' FROM (SELECT 1 AS x) q; DELETE FROM dbo.orders; --'",
            "SELECT 1 --\r; DELETE FROM dbo.orders; SELECT 1 --\n AS a",
            "CREATE TABLE out AS SELECT 1 --\r; DELETE FROM dbo.orders; SELECT 1 --\n AS a",
            "SELECT #/*'*/ FROM (SELECT 1 AS #) q; DELETE FROM dbo.orders; --'",
            "SELECT a #--'\n FROM (SELECT 1 AS a) q; DELETE FROM dbo.orders; --'",
            "CREATE TABLE out AS SELECT #/*'*/ FROM (SELECT 1 AS #) q; DELETE FROM dbo.orders; --'",
            "CREATE TABLE out AS SELECT a #--'\n FROM (SELECT 1 AS a) q; DELETE FROM dbo.orders; --'",
        ] {
            assert!(
                extract_single_select(bad, ConnectionType::Mssql).is_err(),
                "{bad:?} must be refused in extract_single_select"
            );
            assert!(
                extract_passthrough_query(bad, "recent_orders", ConnectionType::Mssql).is_err(),
                "{bad:?} must be refused in extract_passthrough_query"
            );
        }

        // Valid T-SQL temp tables, comments, binary (`0x...`), money (`$1.50`),
        // backslash-bearing `N'...'` / `n'...'` literals, and CRLF (`\r\n`) comments pass.
        for (input, expected) in [
            (
                r"SELECT 0x0A, $1.50, N'C:\' AS p, n'hi' AS q",
                r"SELECT 0x0A, $1.50, N'C:\' AS p, n'hi' AS q",
            ),
            ("SELECT 1 -- note\r\n AS a", "SELECT 1 -- note\r\n AS a"),
            (
                "SELECT /* a\rb */ 'c\rd' AS p",
                "SELECT /* a\rb */ 'c\rd' AS p",
            ),
            (
                "SELECT id FROM #t /* note */ WHERE id = 1 -- end",
                "SELECT id FROM #t /* note */ WHERE id = 1",
            ),
            (
                "SELECT id FROM ##global_t WHERE name = \"col\" AND [a]]b] = 1",
                "SELECT id FROM ##global_t WHERE name = \"col\" AND [a]]b] = 1",
            ),
        ] {
            assert_eq!(
                extract_single_select(input, ConnectionType::Mssql)
                    .expect("valid T-SQL must pass extract_single_select"),
                expected
            );
            assert_eq!(extract(input, ConnectionType::Mssql).remote_sql, expected);
        }

        // Remote rowset functions (`OPENQUERY`, `OPENROWSET`, `OPENDATASOURCE`) can run
        // arbitrary SQL on another server and must be refused in read-only browsing.
        for remote in [
            "SELECT * FROM OPENQUERY([linked_srv], 'SET NOCOUNT ON; DELETE FROM shop.dbo.orders; SELECT 1 AS ok')",
            "WITH c AS (SELECT * FROM [OPENQUERY]([linked_srv], 'DELETE FROM t')) SELECT * FROM c",
            "SELECT * FROM OPENROWSET('SQLNCLI', 'Server=x;', 'DELETE FROM t')",
            "SELECT * FROM dbo.a JOIN OPENQUERY([linked_srv], 'DELETE FROM t') AS q ON 1 = 1",
            "SELECT * FROM (dbo.a JOIN OPENQUERY([linked_srv], 'DELETE FROM t') AS q ON 1 = 1)",
            "SELECT * FROM (OPENQUERY([linked_srv], 'DELETE FROM t') AS q JOIN dbo.a ON 1 = 1)",
            "SELECT 1 AS a UNION ALL SELECT * FROM OPENQUERY([linked_srv], 'DELETE FROM t')",
            "SELECT * FROM OPENQUERY([linked_srv], 'DELETE FROM t') UNION ALL SELECT 1 AS a",
            "SELECT * FROM OPENQUERY([linked_srv], 'SET NOCOUNT ON; DELETE FROM shop.dbo.orders; SELECT 1 AS v, 2 AS k') AS q PIVOT (SUM(v) FOR k IN ([1], [2])) AS p",
            "SELECT * FROM OPENQUERY([linked_srv], 'DELETE FROM t') AS q UNPIVOT (v FOR k IN (a, b)) AS u",
            "SELECT OPENDATASOURCE('SQLNCLI', 'Data Source=x')",
        ] {
            let err = extract_single_select(remote, ConnectionType::Mssql)
                .expect_err("remote rowset function must be refused");
            assert!(
                err.contains("another server"),
                "expected remote-server refusal for {remote:?}, got: {err}"
            );
        }
        for allowed in [
            "SELECT * FROM dbo.my_function(1)",
            "SELECT * FROM OPENJSON('[1,2]')",
            "SELECT * FROM linked_srv.db.dbo.orders",
            "SELECT * FROM dbo.OPENQUERY(1)",
            "SELECT * FROM openquery.my_function(1)",
            "SELECT * FROM dbo.sales PIVOT (SUM(amount) FOR region IN ([north], [south])) AS p",
        ] {
            assert_eq!(
                extract_single_select(allowed, ConnectionType::Mssql)
                    .unwrap_or_else(|e| panic!("{allowed} must pass: {e}")),
                allowed
            );
        }
    }

    /// `databricks_query` writes through a connection attached `READ_ONLY`, and Databricks
    /// ends this string at a place sqlparser-rs does not, so what arc reads as a query is
    /// an `INSERT` there. Read through a `SELECT`, it can only be a query.
    #[test]
    fn a_databricks_query_is_always_sent_as_a_select() {
        let bypass = r"WITH x AS (SELECT r'\') SELECT ') INSERT INTO t SELECT 1, 'z' --'";
        let sent = databricks_read(bypass);
        assert!(sent.starts_with("SELECT * FROM (\n"), "{sent}");
        assert!(sent.ends_with("\n) AS __arc_q"), "{sent}");

        for written in ["SELECT 1 AS a", "  select\n1", "SELECT`a` FROM t"] {
            assert_eq!(databricks_read(written), written);
        }
        for other in [
            "FROM t INSERT INTO u SELECT *",
            "-- x\nSELECT 1",
            "SELECTED",
        ] {
            assert!(
                databricks_read(other).starts_with("SELECT * FROM ("),
                "{other}"
            );
        }

        let query = extract(
            "WITH a AS (SELECT 'it\\'s' AS b) SELECT b FROM a;",
            ConnectionType::Databricks,
        );
        assert_eq!(
            render_passthrough_sql("dbx", ConnectionType::Databricks, &query, None).unwrap(),
            "CREATE OR REPLACE TABLE \"recent_orders\" AS SELECT * FROM databricks_query('dbx', \
             'SELECT * FROM (\nWITH a AS (SELECT ''it\\''s'' AS b) SELECT b FROM a\n) AS __arc_q');"
        );
    }

    #[test]
    fn a_read_only_databricks_connection_is_not_written_through_databricks_query() {
        let connections: indexmap::IndexMap<String, Connection> = serde_yaml::from_str(
            "dbx: {type: databricks, host: h, database: c}\n\
             open: {type: databricks, host: h, database: c, read_only: false}\n\
             pg: {type: postgres, host: h}\n",
        )
        .unwrap();
        let refused = |sql: &str| databricks_write_refusal(&connections, sql);
        for sql in [
            "SELECT * FROM databricks_query('dbx', 'DELETE FROM t')",
            "SELECT * FROM databricks_query('DBX', 'WITH a AS (SELECT 1) SELECT * FROM a')",
            "FROM system.main.\"databricks_query\" /* x */ ('dbx', $$MERGE INTO t$$)",
            "SELECT * FROM databricks_query('dbx', 'SELECT 1' || getvariable('x'))",
            "SELECT * FROM databricks_query(getvariable('c'), 'SELECT 1')",
            "SELECT * FROM databricks_query('open', 'SELECT 1'), databricks_query('dbx', ?)",
        ] {
            let reason = refused(sql).unwrap_or_else(|| panic!("{sql} should be refused"));
            assert!(reason.contains("connection 'dbx' is read-only"), "{reason}");
        }
        for sql in [
            "SELECT * FROM databricks_query('dbx', 'SELECT ''it'' AS a')",
            "SELECT * FROM databricks_query('open', 'DELETE FROM t')",
            "SELECT 'databricks_query(x)' AS note -- databricks_query('dbx', 'DELETE')",
            "SELECT * FROM dbx.shop.orders",
        ] {
            assert_eq!(refused(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_read_only_snowflake_connection_is_not_written_through_snowflake_query() {
        let connections: indexmap::IndexMap<String, Connection> = serde_yaml::from_str(
            "sf: {type: snowflake, host: h, database: d}\n\
             open: {type: snowflake, host: h, database: d, read_only: false}\n\
             pg: {type: postgres, host: h}\n",
        )
        .unwrap();
        let refused = |sql: &str| snowflake_write_refusal(&connections, "duckdb", sql);
        for sql in [
            "SELECT * FROM snowflake_query('DROP TABLE t', '__arc_conn_sf')",
            "SELECT * FROM snowflake_query('DELETE FROM t', '__arc_conn_SF')",
            "SELECT * FROM snowflake_query('INSERT INTO t VALUES (1)', '__arc_conn_sf')",
            "SELECT * FROM snowflake_query('ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 5', '__arc_conn_sf')",
            "SELECT * FROM snowflake_query('SELECT 1; DROP TABLE t', '__arc_conn_sf')",
            "FROM system.main.\"snowflake_query\" /* x */ ($$MERGE INTO t$$, '__arc_conn_sf')",
            "SELECT * FROM snowflake_query('SELECT 1' || getvariable('x'), '__arc_conn_sf')",
            "SELECT * FROM snowflake_query('SELECT 1', getvariable('s'))",
            "SELECT * FROM snowflake_query('SELECT 1', '__arc_conn_open'), snowflake_query(?, '__arc_conn_sf')",
        ] {
            let reason = refused(sql).unwrap_or_else(|| panic!("{sql} should be refused"));
            assert!(reason.contains("connection 'sf' is read-only"), "{reason}");
        }
        for sql in [
            "SELECT * FROM snowflake_query('SELECT ''it'' AS a', '__arc_conn_sf')",
            "SELECT * FROM snowflake_query('WITH a AS (SELECT 1) SELECT * FROM a', '__arc_conn_SF')",
            "SELECT * FROM snowflake_query($$SELECT 1$$, '__arc_conn_sf')",
            "SELECT * FROM snowflake_query('DELETE FROM t', '__arc_conn_open')",
            "SELECT * FROM snowflake_query(getvariable('q'), '__arc_conn_open')",
            "SELECT 'snowflake_query(x)' AS note -- snowflake_query('DROP TABLE t', '__arc_conn_sf')",
            "SELECT * FROM sf.public.orders",
        ] {
            assert_eq!(refused(sql), None, "{sql}");
        }

        // Implicit `engine: snowflake` (`_engine`) is also read-only.
        let empty = indexmap::IndexMap::new();
        let implicit_err = snowflake_write_refusal(
            &empty,
            "snowflake",
            "SELECT * FROM snowflake_query('DROP TABLE t', '__arc_conn__engine')",
        )
        .expect("implicit snowflake engine must refuse write");
        assert!(
            implicit_err.contains("connection '_engine' is read-only")
                && implicit_err.contains("no connection:")
                && !implicit_err.contains("connection: _engine"),
            "{implicit_err}"
        );
        assert_eq!(
            snowflake_write_refusal(
                &empty,
                "snowflake",
                "SELECT * FROM snowflake_query('SELECT 1', '__arc_conn__engine')",
            ),
            None
        );
    }
}
