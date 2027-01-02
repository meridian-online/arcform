//! What each statement of a DuckDB SQL step reads and produces, taken from DuckDB's own
//! parse of the step.
//!
//! DuckDB 2.0 answers two questions about SQL without running it. `sql_tokenize` splits
//! the text into tokens, each with the byte it starts at, and `json_serialize_sql` gives
//! the tree of a `SELECT`. For a statement that is not a `SELECT` it answers `not
//! implemented`, which also says the statement parsed; for text it cannot parse it
//! answers `parser`, with its own message. DuckDB 1.x has no `sql_tokenize`, so the
//! reader reads the tokens of a 2.x build and refuses any other (a later major too, when
//! `ARC_ALLOW_UNTESTED_ENGINE` is set).
//!
//! The reader asks twice, through the DuckDB command line, as `arc run` runs a step.
//! First for the step's tokens, which come from [`crate::duckdb_tokens`]: the file cut into
//! the batches the command line hands its parser, the tokens of each, and the version, in
//! the one answer the refusals read too. Each batch is split into statements at each `;`
//! token: a `;` inside a string or a comment is part of that token, not one of its own.
//! Then for the tree of each statement, and of each query a statement holds: the query of
//! a `CREATE TABLE … AS`, of an `INSERT`, of a `COPY (…) TO`. Both questions reach DuckDB
//! written in hex digits, so a `\r` before a `\n` is not dropped on the way and a token's
//! start, or a node's place in a tree, is a byte of the text arc holds.
//!
//! Reads come from a tree: each table it names, less the names a `WITH` in scope
//! declares, and each table function it calls, with the arguments as written. What a
//! statement that is not a query creates, inserts into or copies is taken from its
//! words. A keyword is matched by its text and never by the part the tokenizer says the
//! token plays, because on DuckDB 2.0 that part changes with what came before it in
//! the same input: `INSERT` has come back as a column name, and a table after `FROM` as
//! a plain identifier. A token's text and start do not change, and they are all the
//! reader takes from a token.
//!
//! A table function is returned as a call, its name and its arguments, and a `COPY … TO`
//! with its options. Which function reads a file, which reads no table, and which options
//! write a directory, are decided by whoever reads the statement: `crate::introspect`,
//! which applies the same rules to what arc's other reader returns.

use std::cmp::Ordering;
use std::fmt;
use std::ops::Range;

use crate::duckdb_tokens::{BatchTokens, FileTokens, Process, Token, hex_text, shared_tokens};
use crate::engine::DuckDbProgram;

use serde_json::Value;

/// A table as a statement names it, with its schema and catalog when it gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableName {
    pub(crate) catalog: Option<String>,
    pub(crate) schema: Option<String>,
    pub(crate) name: String,
}

impl fmt::Display for TableName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = [&self.catalog, &self.schema].into_iter().flatten();
        let parts: Vec<&str> = parts.chain([&self.name]).map(String::as_str).collect();
        f.write_str(&parts.join("."))
    }
}

/// What a statement reads or produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Relation {
    /// A table or a view.
    Table(TableName),
    /// A file named by a string: `COPY t TO 'out.csv'`, `FROM 'data.csv'`.
    File(String),
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Relation::Table(table) => write!(f, "{table}"),
            Relation::File(path) => write!(f, "file '{path}'"),
        }
    }
}

/// A call to a table function, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableCall {
    pub(crate) function: String,
    pub(crate) args: Vec<Arg>,
}

/// One argument of a table function call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Arg {
    /// The parameter it is passed to, when it is passed by name: `header = true` and
    /// `header := true` both name `header`.
    pub(crate) name: Option<String>,
    pub(crate) value: ArgValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArgValue {
    /// A number, as written.
    Number(String),
    /// A string, without its quotes.
    String(String),
    /// A double-quoted name, without its quotes.
    QuotedIdentifier(String),
    /// A bare name.
    Identifier(String),
    /// A list, `['a.json', 'b.json']`, or a `COPY` option's parenthesised values.
    List(Vec<ArgValue>),
    /// A parenthesised query, `(SELECT src, dst FROM edges)`: what it reads is among the
    /// statement's reads, and its strings are its own.
    Query,
    /// Any other expression, as written. `quotes` is whether it holds a string or a
    /// double-quoted name at any depth: `lower('X')` and `"Q" + 1` do, `1 + 2` does not.
    Expression { text: String, quotes: bool },
}

/// An option of a `COPY … TO`, `FORMAT parquet` or `HEADER`, with its value as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CopyOption {
    pub(crate) name: String,
    /// `None` for an option given without one: `HEADER`.
    pub(crate) value: Option<ArgValue>,
}

/// What kind of statement it is, as far as what it reads and produces goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Form {
    /// A statement DuckDB gives a tree for: a `SELECT`, `FROM`-first, `VALUES`,
    /// `SUMMARIZE`, `DESCRIBE`.
    Query,
    CreateTable,
    CreateView,
    /// `CREATE [UNIQUE] INDEX ... ON table (...)`: creates no table asset and does
    /// not read row data, but tracks earlier creators of the indexed table so
    /// rebuilding the table re-runs the index step while in-place mutations do not.
    CreateIndex,
    Drop,
    /// `ALTER TABLE`: it changes the table it names and reads none.
    Alter,
    Insert,
    Update,
    Delete,
    Merge,
    Copy,
    /// `EXPORT DATABASE 'dir' [(...)]` or `EXPORT DATABASE <db> TO 'dir' [(...)]`.
    ExportDatabase,
    Pivot,
    /// `SET VARIABLE`: it reads what its value's expression reads.
    SetVariable,
    /// A statement that reads and produces no table: `INSTALL`, `LOAD`, `SET`, `RESET`,
    /// `PRAGMA`, `USE`, `CHECKPOINT` and the transaction statements.
    NoData,
    /// A statement whose reads the reader could not take, named by its first word: a form
    /// it does not know, or one holding a query DuckDB gives no tree for. What it lists
    /// is what its words made certain, and what else it reads is unknown.
    Unread(String),
    /// A statement DuckDB cannot parse, with DuckDB's message. It fails when the step runs;
    /// what its words made certain is kept, as for [`Form::Unread`].
    NotParsed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Statement {
    /// The statement as written, without its `;` or the comments before it.
    pub(crate) text: String,
    /// The line of the file it starts on, counting from 1.
    pub(crate) line: usize,
    /// The statement's `[start, end)` bytes in the file, `;` included when it has one, as
    /// the command line's batches and DuckDB's tokens place them. `None` when they cannot be
    /// placed in the file.
    pub(crate) byte_range: Option<(usize, usize)>,
    pub(crate) form: Form,
    pub(crate) reads: Vec<Relation>,
    pub(crate) produces: Vec<Relation>,
    pub(crate) destroys: Vec<Relation>,
    pub(crate) calls: Vec<TableCall>,
    /// The names its `WITH` clauses declare, lowercased, in the order the tree gives them.
    pub(crate) with: Vec<String>,
    /// The options of a `COPY … TO`, in order. Empty for any other statement.
    pub(crate) options: Vec<CopyOption>,
    /// Whether this statement was wrapped in `EXPLAIN [ANALYZE]`.
    pub(crate) explained: bool,
    /// Whether this statement was wrapped in `PREPARE <name> [(types)] AS`.
    pub(crate) prepared: bool,
    /// Whether this statement is a `CREATE` (other than `CREATE INDEX`).
    pub(crate) is_create: bool,
    /// Whether this `CREATE` statement carried `OR REPLACE`.
    pub(crate) or_replace: bool,
    /// Whether this statement only affects the current session or returns query rows
    /// without mutating persistent database objects.
    pub(crate) session_only: bool,
    /// Whether this statement writes files outside the database (`COPY … TO` with a
    /// literal or expression target, or `EXPORT DATABASE`), excluding `STDOUT`.
    pub(crate) writes_file: bool,
    /// Case-preserved literal destination when `writes_file` is true and the target is
    /// a string literal; `None` for dynamic destinations or non-file-writing statements.
    pub(crate) file_destination: Option<String>,
    /// Named source database in `EXPORT DATABASE <db> TO ...`, when given.
    pub(crate) export_database: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepReading {
    /// The version the DuckDB asked reported, as `version()` gives it.
    pub(crate) duckdb_version: String,
    pub(crate) statements: Vec<Statement>,
}

/// Why a step was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The DuckDB named could not be started: it is not there, or not a program.
    NotStarted { program: String, reason: String },
    /// The DuckDB named was started and exited with an error.
    NotRun { program: String, reason: String },
    /// The DuckDB asked answered with tokens from a version whose tokens arc does not read:
    /// one that is not 2.x, or, with `ARC_ALLOW_UNTESTED_ENGINE` set, one before 2.
    NotDuckDb2 { version: String },
    /// DuckDB answered something the reader cannot read, such as an answer with no version.
    Unreadable(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotStarted { program, reason } | Refusal::NotRun { program, reason } => {
                write!(
                    f,
                    "could not ask DuckDB `{program}` for its parse: {reason}"
                )
            }
            Refusal::NotDuckDb2 { version } => write!(
                f,
                "the tokens came from DuckDB {version}, and arc reads the tokens of a DuckDB 2.x, \
                 or of a later one when {} is set",
                crate::engine::ALLOW_UNTESTED_ENGINE_ENV
            ),
            Refusal::Unreadable(reason) => write!(f, "DuckDB's parse could not be read: {reason}"),
        }
    }
}

impl std::error::Error for Refusal {}

/// Reads a step with `duckdb`, the program the steps run on.
///
/// A reading is kept by the program's name and the SHA-256 of `sql`, beside the tokens
/// [`shared_tokens`] keeps, so a step read again unchanged in the process, as `arc run` reads
/// each step for the asset graph before its first step and again for the run contract after
/// its last, asks DuckDB for no trees the second time. A refused reading is not kept.
pub(crate) fn read_step(duckdb: &DuckDbProgram, sql: &str) -> Result<StepReading, Refusal> {
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::{Mutex, PoisonError};
    type Key = (String, [u8; 32]);
    static READINGS: Mutex<Option<HashMap<Key, StepReading>>> = Mutex::new(None);
    let key: Key = (duckdb.display_name(), Sha256::digest(sql.as_bytes()).into());
    let lock = || READINGS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = lock().get_or_insert_with(HashMap::new).get(&key) {
        return Ok(known.clone());
    }
    let reading = read_step_with(
        &mut Process {
            program: duckdb.clone(),
        },
        sql,
    )?;
    lock()
        .get_or_insert_with(HashMap::new)
        .insert(key, reading.clone());
    Ok(reading)
}

/// The text whose tree ends every question for a step's trees: a DuckDB that gives none for
/// it gives the reader nothing to read, and the step is refused as unreadable rather than
/// read statement by statement with arc's own parser. It costs no process of its own.
const GIVES_A_TREE: &str = "SELECT 1";

/// The two questions the reader asks. A DuckDB process answers them, and the tests
/// answer them from what DuckDB v2.0.1 answered.
trait Ask {
    /// The tokens of the step's file, batch by batch, as [`crate::duckdb_tokens`] reads them.
    fn tokens(&mut self, file: &[u8]) -> Result<FileTokens, Refusal>;
    /// DuckDB's answer from `json_serialize_sql` for each text, in order.
    fn trees(&mut self, texts: &[String]) -> Result<Vec<Value>, Refusal>;
}

impl Ask for Process {
    fn tokens(&mut self, file: &[u8]) -> Result<FileTokens, Refusal> {
        shared_tokens(&self.program, file)
    }

    fn trees(&mut self, texts: &[String]) -> Result<Vec<Value>, Refusal> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<String> = texts
            .iter()
            .enumerate()
            .map(|(i, text)| format!("({i}, {})", hex_text(text)))
            .collect();
        let script = format!(
            "SELECT json_serialize_sql(q) AS tree FROM (VALUES {}) AS v(i, q) ORDER BY i;\n",
            rows.join(", ")
        );
        let (answers, stderr) = self.run(&script)?;
        let rows = answers
            .first()
            .and_then(Value::as_array)
            .ok_or_else(|| Refusal::Unreadable(format!("no trees: {}", stderr.trim())))?;
        Ok(rows.iter().map(|row| row["tree"].clone()).collect())
    }
}

fn read_step_with(ask: &mut dyn Ask, sql: &str) -> Result<StepReading, Refusal> {
    crate::sql_tree::on_deep_stack(|| read_step_on_deep_stack(ask, sql))
}

fn read_step_on_deep_stack(ask: &mut dyn Ask, sql: &str) -> Result<StepReading, Refusal> {
    // The tokens are refused there unless they came from a DuckDB 2.x: the one rule on the
    // version, for the refusals and the reader both.
    let file = ask.tokens(sql.as_bytes())?;
    let mut pieces = Vec::new();
    for batch in &file.batches {
        pieces.extend(split(batch)?);
    }
    let frames: Vec<Frame> = pieces.iter().map(frame).collect();

    let mut texts: Vec<String> = pieces.iter().map(|p| p.text.clone()).collect();
    for frame in &frames {
        texts.extend(frame.queries.iter().cloned());
    }
    // A step with no statement asks nothing. One with any also asks for the tree of
    // `GIVES_A_TREE`, so a DuckDB that answered the step's tokens and gives no trees is
    // refused here, before any step runs, in the same process.
    if texts.is_empty() {
        return Ok(StepReading {
            duckdb_version: file.version,
            statements: Vec::new(),
        });
    }
    texts.push(GIVES_A_TREE.to_string());
    // The tokens came from this DuckDB, so a trees question it could not start or run is an
    // answer for the step that could not be read, not a DuckDB that is not there.
    let trees = ask.trees(&texts).map_err(|refusal| match refusal {
        Refusal::NotStarted { .. } | Refusal::NotRun { .. } => {
            Refusal::Unreadable(format!("no trees: {refusal}"))
        }
        other => other,
    })?;
    if trees.len() != texts.len() {
        return Err(Refusal::Unreadable(format!(
            "{} answers for {} texts",
            trees.len(),
            texts.len()
        )));
    }
    if let Some(last) = trees.last() {
        match answer(last) {
            Answer::Tree(_) => {}
            Answer::Parser(reason) | Answer::Other(reason) => {
                return Err(Refusal::Unreadable(format!(
                    "no tree for `{GIVES_A_TREE}`: {reason}"
                )));
            }
            Answer::NotImplemented => {
                return Err(Refusal::Unreadable(format!("no tree for `{GIVES_A_TREE}`")));
            }
        }
    }
    let (own, held) = trees.split_at(pieces.len());
    let mut held_offset = 0usize;

    let mut statements = Vec::new();
    for ((piece, frame), tree) in pieces.iter().zip(frames).zip(own) {
        let count = frame.queries.len();
        let held_trees = &held[held_offset..held_offset + count];
        held_offset += count;
        statements.push(read_statement(piece, frame, tree, held_trees)?);
    }
    // Defensive: a range ends on the `;` or on trimmed text, so it ends on a character
    // boundary. If a mapping ever ends one inside a character, the range keeps it whole.
    for statement in &mut statements {
        statement.byte_range = statement.byte_range.and_then(|(start, mut end)| {
            while end <= sql.len() && !sql.is_char_boundary(end) {
                end += 1;
            }
            (sql.is_char_boundary(start) && end <= sql.len()).then_some((start, end))
        });
    }
    Ok(StepReading {
        duckdb_version: file.version,
        statements,
    })
}

/// The major version in `v2.0.0-alpha43569`.
pub(crate) fn major(version: &str) -> Option<u64> {
    let version = version.strip_prefix('v').unwrap_or(version);
    version
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
}

/// One statement's text, the file line it starts on, and its tokens other than comments,
/// their starts made relative to the text.
struct Piece {
    text: String,
    line: usize,
    /// Its `[start, end)` bytes in the file; see [`Statement::byte_range`].
    byte_range: Option<(usize, usize)>,
    tokens: Vec<Token>,
}

/// The statements of a batch, whose text is `sql`, whose tokens are `tokens` and whose lines
/// start on the file lines `lines`.
fn split(batch: &BatchTokens) -> Result<Vec<Piece>, Refusal> {
    let mut pieces = Vec::new();
    let mut words: Vec<&Token> = Vec::new();
    for token in &batch.tokens {
        if token.word == ";" {
            pieces.extend(piece(batch, &words, token.start, true)?);
            words.clear();
        } else if !token.is_comment() {
            words.push(token);
        }
    }
    pieces.extend(piece(batch, &words, batch.text.len(), false)?);
    Ok(pieces)
}

/// The statement of `words`, which ends where `end` says in the batch: at its `;` when
/// `terminated`, else at the batch's end.
fn piece(
    batch: &BatchTokens,
    words: &[&Token],
    end: usize,
    terminated: bool,
) -> Result<Option<Piece>, Refusal> {
    let (sql, lines) = (batch.text.as_str(), &batch.lines);
    let Some(first) = words.first() else {
        return Ok(None);
    };
    let text = sql.get(first.start..end).ok_or_else(|| {
        Refusal::Unreadable(format!(
            "a token starts at byte {}, off the text",
            first.start
        ))
    })?;
    // A batch holds one `\n` between each two of its lines.
    let batch_line = sql[..first.start].matches('\n').count();
    let line = lines.get(batch_line).copied().ok_or_else(|| {
        Refusal::Unreadable(format!(
            "a statement starts on line {} of a batch of {} lines",
            batch_line + 1,
            lines.len()
        ))
    })?;
    // The range in the file: from the first word to the `;` that ends the statement, which
    // the range includes, or to the end of what the statement holds.
    let batch_end = if terminated {
        end + 1
    } else {
        first.start + text.trim_end().len()
    };
    let byte_range = batch
        .origin
        .at(first.start)
        .zip(batch.origin.at(batch_end - 1).map(|last| last + 1))
        .filter(|(start, end)| start < end);
    let tokens = words
        .iter()
        .map(|t| Token {
            start: t.start - first.start,
            ..(*t).clone()
        })
        .collect();
    Ok(Some(Piece {
        text: text.trim_end().to_string(),
        line,
        byte_range,
        tokens,
    }))
}

/// What a statement's words say, used when DuckDB gives no tree for the statement.
struct Frame {
    form: Form,
    reads: Vec<Relation>,
    produces: Vec<Relation>,
    destroys: Vec<Relation>,
    /// Queries the statement holds, to be asked for their trees. When `with` is non-empty,
    /// the first `with.len()` queries are the CTE bodies in declaration order, and any query
    /// after them runs with all `with` names in scope.
    queries: Vec<String>,
    /// CTE names declared by this frame, lowercased, in declaration order.
    with: Vec<String>,
    /// Whether the frame's `WITH` clause carried `RECURSIVE`.
    recursive: bool,
    options: Vec<CopyOption>,
    explained: bool,
    prepared: bool,
    is_create: bool,
    or_replace: bool,
    session_only: bool,
    writes_file: bool,
    file_destination: Option<String>,
    export_database: Option<String>,
}

fn frame(piece: &Piece) -> Frame {
    let mut w = Words {
        text: &piece.text,
        tokens: &piece.tokens,
        at: 0,
    };
    frame_from(&mut w)
        .or_else(|| {
            // A query DuckDB gives no tree for because a `PIVOT` sits inside it.
            w.at = 0;
            w.rest_without_nested_pivots().map(|query| Frame {
                queries: vec![query],
                session_only: true,
                ..Frame::empty(Form::Query)
            })
        })
        .unwrap_or_else(|| Frame::empty(Form::Unread(piece.tokens[0].word.to_uppercase())))
}

fn frame_from(w: &mut Words) -> Option<Frame> {
    if w.eat("create") {
        create(w)
    } else if w.eat("drop") {
        drop_stmt(w)
    } else if w.eat("alter") {
        alter(w)
    } else if w.eat_all(&["comment", "on"]) {
        // `COMMENT ON TABLE|COLUMN|VIEW … IS …` changes a description, not a table's rows.
        Some(Frame::no_data())
    } else if w.eat("insert") {
        insert(w)
    } else if w.eat("update") {
        update(w)
    } else if w.eat("delete") {
        delete(w)
    } else if w.eat("truncate") {
        truncate(w)
    } else if w.eat("merge") {
        merge(w)
    } else if w.eat("copy") {
        copy(w)
    } else if w.eat("export") {
        export(w)
    } else if w.eat("explain") {
        explain(w)
    } else if w.eat("prepare") {
        prepare(w)
    } else if w.is(0, "with") {
        with_pivot(w)
    } else if eat_pivot(w) {
        pivot(w)
    } else if w.eat("set") {
        set(w)
    } else if w.eat("call") {
        Some(call(w))
    } else if w.eat("attach") {
        Some(attach(w))
    } else if w.eat("force") {
        // `FORCE INSTALL` is session-only; `FORCE CHECKPOINT` flushes storage.
        if w.is(0, "install") {
            Some(Frame::session())
        } else {
            Some(Frame::no_data())
        }
    } else if w.eat_all(&["start", "transaction"]) || SESSION_NO_DATA.iter().any(|kw| w.is(0, kw)) {
        Some(Frame::session())
    } else {
        MUTATING_NO_DATA
            .iter()
            .any(|kw| w.is(0, kw))
            .then(Frame::no_data)
    }
}

/// First words of a statement that reads and produces no table and leaves nothing in
/// the database for a later step. `SET` is framed on its own, because `SET VARIABLE` can
/// read a table, and so are `CALL` and `ATTACH`, which can read a file.
const SESSION_NO_DATA: [&str; 10] = [
    "install", "load", "pragma", "reset", "use", "begin", "commit", "rollback", "abort", "detach",
];

/// First words of a statement that reads and produces no table asset but may touch
/// persistent database storage.
const MUTATING_NO_DATA: [&str; 1] = ["checkpoint"];

impl Frame {
    fn empty(form: Form) -> Frame {
        Frame {
            form,
            reads: Vec::new(),
            produces: Vec::new(),
            destroys: Vec::new(),
            queries: Vec::new(),
            with: Vec::new(),
            recursive: false,
            options: Vec::new(),
            explained: false,
            prepared: false,
            is_create: false,
            or_replace: false,
            session_only: false,
            writes_file: false,
            file_destination: None,
            export_database: None,
        }
    }

    fn no_data() -> Frame {
        Frame::empty(Form::NoData)
    }

    fn session() -> Frame {
        Frame {
            session_only: true,
            ..Frame::empty(Form::NoData)
        }
    }
}

fn eat_pivot(w: &mut Words) -> bool {
    ["pivot", "unpivot", "pivot_wider", "pivot_longer"]
        .iter()
        .any(|kw| w.eat(kw))
}

/// `CREATE [OR REPLACE] [TEMP|TEMPORARY|PERSISTENT] TABLE|VIEW|FUNCTION|MACRO …`,
/// or a `CREATE` of an object that is no table or view (`SCHEMA`, `SECRET`, `SEQUENCE`,
/// `TYPE`, `[UNIQUE] INDEX`), which makes no asset: an index changes how its table is read,
/// not what it holds.
fn create(w: &mut Words) -> Option<Frame> {
    let or_replace = w.eat_all(&["or", "replace"]);
    let _ = w.eat("temp") || w.eat("temporary") || w.eat("persistent");
    if w.eat("function") || w.eat("macro") {
        return Some(Frame {
            is_create: true,
            or_replace,
            ..Frame::no_data()
        });
    }
    if w.eat("type") {
        return Some(Frame {
            is_create: true,
            or_replace,
            ..create_type(w)
        });
    }
    if w.eat("index") || w.eat_all(&["unique", "index"]) {
        return Some(create_index(w));
    }
    const NON_TABLE_CREATES: [&str; 3] = ["schema", "secret", "sequence"];
    if NON_TABLE_CREATES.iter().any(|kw| w.eat(kw)) || w.eat_all(&["extension", "repository"]) {
        return Some(Frame {
            is_create: true,
            or_replace,
            ..Frame::no_data()
        });
    }
    let form = if w.eat("table") {
        Form::CreateTable
    } else if w.eat("view") {
        Form::CreateView
    } else {
        return None;
    };
    w.eat_all(&["if", "not", "exists"]);
    let name = w.name()?;
    if w.is(0, "(") {
        w.group();
    }
    if !w.eat("as") {
        return Some(Frame {
            produces: vec![Relation::Table(name)],
            is_create: true,
            or_replace,
            ..Frame::empty(form)
        });
    }
    let body_at = w.at;
    let body = if w.is(0, "with") {
        with_pivot(w)
    } else if eat_pivot(w) {
        pivot(w)
    } else {
        None
    };
    if let Some(body) = body {
        return Some(Frame {
            form,
            produces: vec![Relation::Table(name)],
            is_create: true,
            or_replace,
            session_only: false,
            ..body
        });
    }
    w.at = body_at;
    let query = w
        .rest_without_nested_pivots()
        .unwrap_or_else(|| w.rest().to_string());
    Some(Frame {
        produces: vec![Relation::Table(name)],
        queries: vec![query],
        is_create: true,
        or_replace,
        ..Frame::empty(form)
    })
}

/// `CREATE [UNIQUE] INDEX [IF NOT EXISTS] [name] ON table (…)` makes no table asset,
/// and tracks the table it indexes under [`Form::CreateIndex`] so rebuilding the table
/// re-runs the index step while in-place table mutations leave it skipped.
fn create_index(w: &mut Words) -> Frame {
    w.eat_all(&["if", "not", "exists"]);
    if !w.is(0, "on") {
        let _ = w.name();
    }
    let reads = if w.eat("on")
        && let Some(table) = w.name()
    {
        vec![Relation::Table(table)]
    } else {
        Vec::new()
    };
    Frame {
        reads,
        ..Frame::empty(Form::CreateIndex)
    }
}

/// `CREATE TYPE [IF NOT EXISTS] name AS …` makes no asset. `AS ENUM (query)` takes its labels
/// from a query, which reads what that query reads; a list of labels reads nothing.
fn create_type(w: &mut Words) -> Frame {
    w.eat_all(&["if", "not", "exists"]);
    let named = w.name().is_some();
    if named && w.eat_all(&["as", "enum"]) && w.is(0, "(") {
        let labels_are_written = w
            .word(1)
            .is_none_or(|first| first == ")" || first.starts_with('\''));
        if !labels_are_written && let Some(inner) = w.group() {
            return Frame {
                queries: vec![w.text[inner].to_string()],
                ..Frame::no_data()
            };
        }
    }
    Frame::no_data()
}

/// `CALL f(args)` runs a table function and returns its rows, so it reads what `SELECT *
/// FROM f(args)` reads: `CALL read_csv('https://…')` reads that URL, and `CALL
/// pragma_version()` reads nothing. It makes no asset.
fn call(w: &mut Words) -> Frame {
    Frame {
        queries: vec![format!("SELECT * FROM {}", w.rest())],
        ..Frame::no_data()
    }
}

/// `ATTACH [OR REPLACE] [DATABASE] [IF NOT EXISTS] 'path' …` opens a database. One at a URL,
/// `ATTACH 'https://host/db.duckdb'`, is read from there, so the URL is among the statement's
/// reads. A local database, or one an extension's prefix names (`'ducklake:…'`, `'md:…'`),
/// reads nothing a step tracks.
fn attach(w: &mut Words) -> Frame {
    w.eat_all(&["or", "replace"]);
    w.eat("database");
    w.eat_all(&["if", "not", "exists"]);
    let reads = w
        .string()
        .filter(|path| crate::asset_kind::is_remote(path))
        .map(Relation::File)
        .into_iter()
        .collect();
    Frame {
        reads,
        ..Frame::session()
    }
}

/// `ALTER TABLE [IF EXISTS] name …` changes the table it names, and `RENAME TO new_name`
/// also produces the new table name (inheriting the original table's catalog and schema
/// when `new_name` is unqualified) so downstream steps can reference it. An `ALTER` of
/// anything else is not framed.
fn alter(w: &mut Words) -> Option<Frame> {
    if !w.eat("table") {
        return None;
    }
    w.eat_all(&["if", "exists"]);
    let target = w.name()?;
    let mut produces = vec![Relation::Table(target.clone())];
    if w.eat_all(&["rename", "to"])
        && let Some(mut new_name) = w.name()
    {
        if new_name.schema.is_none() && new_name.catalog.is_none() {
            new_name.catalog = target.catalog;
            new_name.schema = target.schema;
        }
        produces.push(Relation::Table(new_name));
    }
    Some(Frame {
        produces,
        ..Frame::empty(Form::Alter)
    })
}

/// `TRUNCATE [TABLE] [IF EXISTS] name` removes every row of the table it names, changing
/// it without destroying it.
fn truncate(w: &mut Words) -> Option<Frame> {
    w.eat("table");
    w.eat_all(&["if", "exists"]);
    let name = w.name()?;
    if w.word(0).is_some() {
        return None;
    }
    Some(Frame {
        produces: vec![Relation::Table(name)],
        ..Frame::empty(Form::Delete)
    })
}

/// `DROP TABLE|VIEW [IF EXISTS] name [, name …] [CASCADE|RESTRICT]`, or a `DROP` of a
/// non-table object (`MACRO`, `FUNCTION`, `INDEX`, `SCHEMA`, `SEQUENCE`, `TYPE`, `SECRET`,
/// `DATABASE`), which drops no table or view asset.
fn drop_stmt(w: &mut Words) -> Option<Frame> {
    let _ = w.eat("temp") || w.eat("temporary") || w.eat("persistent");
    if w.eat("table") || w.eat("view") {
        w.eat_all(&["if", "exists"]);
        let mut destroys = vec![Relation::Table(w.name()?)];
        while w.eat(",") {
            destroys.push(Relation::Table(w.name()?));
        }
        let _ = w.eat("cascade") || w.eat("restrict");
        if w.word(0).is_some() {
            return None;
        }
        return Some(Frame {
            destroys,
            ..Frame::empty(Form::Drop)
        });
    }
    const NON_TABLE_DROPS: [&str; 8] = [
        "macro", "function", "index", "schema", "sequence", "type", "secret", "database",
    ];
    (NON_TABLE_DROPS.iter().any(|kw| w.eat(kw)) || w.eat_all(&["extension", "repository"]))
        .then(Frame::no_data)
}

/// `WITH [RECURSIVE] name [(cols)] [USING KEY (cols)] AS [[NOT] MATERIALIZED] (query) [, …]
/// PIVOT|UNPIVOT|PIVOT_WIDER|PIVOT_LONGER …`.
///
/// Only frames `WITH` clauses followed by a `PIVOT` form; a `WITH … SELECT` returns `None`
/// so DuckDB's own `json_serialize_sql` tree reads it directly.
fn with_pivot(w: &mut Words) -> Option<Frame> {
    if !w.eat("with") {
        return None;
    }
    let recursive = w.eat("recursive");
    let mut with = Vec::new();
    let mut queries = Vec::new();
    loop {
        let name = w.ident()?;
        if w.is(0, "(") {
            w.group();
        }
        if w.eat_all(&["using", "key"]) && w.is(0, "(") {
            w.group();
        }
        if !w.eat("as") {
            return None;
        }
        if w.eat("not") {
            if !w.eat("materialized") {
                return None;
            }
        } else {
            w.eat("materialized");
        }
        let inner = w.group()?;
        let query = w.text[inner].trim();
        if query.is_empty() {
            return None;
        }
        with.push(name.to_lowercase());
        queries.push(query.to_string());
        if !w.eat(",") {
            break;
        }
    }
    if !eat_pivot(w) {
        return None;
    }
    let mut body = pivot(w)?;
    // Drop unqualified references to a CTE declared above, keeping schema-qualified tables.
    body.reads.retain(|rel| {
        !matches!(
            rel,
            Relation::Table(t)
                if t.catalog.is_none()
                    && t.schema.is_none()
                    && with.contains(&t.name.to_lowercase())
        )
    });
    queries.extend(body.queries);
    Some(Frame {
        reads: body.reads,
        queries,
        with,
        recursive,
        session_only: true,
        ..Frame::empty(Form::Pivot)
    })
}

/// `INSERT [OR REPLACE|IGNORE] INTO name [AS alias] [(cols)] [BY NAME|POSITION] query
/// [ON CONFLICT …] [RETURNING …]`
fn insert(w: &mut Words) -> Option<Frame> {
    if w.eat("or") && !(w.eat("replace") || w.eat("ignore")) {
        return None;
    }
    if !w.eat("into") {
        return None;
    }
    let name = w.name()?;
    if w.eat("as") {
        let _alias = w.ident();
    }
    // A group opening with a query is the query; any other group lists columns.
    let opens_query = ["select", "with", "from", "values", "("]
        .iter()
        .any(|kw| w.is(1, kw));
    if w.is(0, "(") && !opens_query {
        w.group();
    }
    if w.eat("by") && !(w.eat("name") || w.eat("position")) {
        return None;
    }
    let queries = if w.eat_all(&["default", "values"]) {
        Vec::new()
    } else {
        vec![w.rest_until_insert_tail().to_string()]
    };
    Some(Frame {
        produces: vec![Relation::Table(name)],
        queries,
        ..Frame::empty(Form::Insert)
    })
}

/// `UPDATE name [[AS] alias] SET col = expr, … [FROM …] [WHERE …] [RETURNING …]`
fn update(w: &mut Words) -> Option<Frame> {
    let name = w.name()?;
    if !w.eat_optional_alias(&["set"]) || !w.eat("set") {
        return None;
    }
    let body = w.rest_until_clause(&["returning"]);
    if body.is_empty() {
        return None;
    }
    Some(Frame {
        produces: vec![Relation::Table(name)],
        queries: vec![format!("SELECT {body}")],
        ..Frame::empty(Form::Update)
    })
}

/// `DELETE FROM name [[AS] alias] [USING …] [WHERE …] [RETURNING …]`
fn delete(w: &mut Words) -> Option<Frame> {
    if !w.eat("from") {
        return None;
    }
    let name = w.name()?;
    if !w.eat_optional_alias(&["using", "where", "returning"]) {
        return None;
    }
    let query = if w.eat("using") {
        let rest = w.rest_until_clause(&["returning"]);
        if rest.is_empty() {
            return None;
        }
        Some(format!("SELECT 1 FROM {rest}"))
    } else if w.eat("where") {
        let rest = w.rest_until_clause(&["returning"]);
        if rest.is_empty() {
            return None;
        }
        Some(format!("SELECT 1 WHERE {rest}"))
    } else if w.word(0).is_none() || w.is(0, "returning") {
        None
    } else {
        return None;
    };
    Some(Frame {
        produces: vec![Relation::Table(name)],
        queries: query.into_iter().collect(),
        ..Frame::empty(Form::Delete)
    })
}

/// `MERGE INTO name [[AS] alias] USING source (ON cond | USING (cols)) WHEN … [RETURNING …]`
fn merge(w: &mut Words) -> Option<Frame> {
    if !w.eat("into") {
        return None;
    }
    let name = w.name()?;
    if !w.eat_optional_alias(&["using"]) || !w.eat("using") {
        return None;
    }
    let using_start = w.at;
    let mut paren_depth = 0usize;
    let mut case_depth = 0usize;
    let mut last_join_kw: Option<(usize, bool)> = None;
    while let Some(word) = w.word(0) {
        if paren_depth == 0 && case_depth == 0 {
            if w.is(0, "when") {
                break;
            }
            if w.is(0, "on") {
                last_join_kw = Some((w.at, true));
            } else if w.is(0, "using") {
                last_join_kw = Some((w.at, false));
            }
        }
        match word {
            "(" => paren_depth += 1,
            ")" => paren_depth = paren_depth.saturating_sub(1),
            _ if paren_depth == 0 && w.is(0, "case") => case_depth += 1,
            _ if paren_depth == 0 && w.is(0, "end") => case_depth = case_depth.saturating_sub(1),
            _ => {}
        }
        w.at += 1;
    }
    if !w.is(0, "when") {
        return None;
    }
    let first_when = w.at;
    let (join_at, is_on) = last_join_kw?;
    let source = w.slice(using_start, join_at).to_string();
    if source.is_empty() {
        return None;
    }
    let on_cond = if is_on {
        let cond = w.slice(join_at + 1, first_when);
        if cond.is_empty() {
            return None;
        }
        Some(cond.to_string())
    } else {
        None
    };

    let mut exprs = Vec::new();
    while w.eat("when") {
        let _ = w.eat("not");
        if !w.eat("matched") {
            return None;
        }
        if w.eat("by") && !(w.eat("source") || w.eat("target")) {
            return None;
        }
        if w.eat("and") {
            let pred = w.rest_until_clause(&["then"]);
            if pred.is_empty() {
                return None;
            }
            exprs.push(pred.to_string());
        }
        if !w.eat("then") {
            return None;
        }
        if w.eat("update") {
            if w.eat("set") {
                let set = w.rest_until_clause(&["when", "returning"]);
                if set.is_empty() {
                    return None;
                }
                exprs.push(set.to_string());
            } else {
                w.rest_until_clause(&["when", "returning"]);
            }
        } else if w.eat("insert") {
            if w.is(0, "(") {
                w.group();
            }
            if w.eat("values") {
                let vals = w.rest_until_clause(&["when", "returning"]);
                if vals.is_empty() {
                    return None;
                }
                exprs.push(vals.to_string());
            } else {
                w.rest_until_clause(&["when", "returning"]);
            }
        } else if w.eat("delete") || w.eat_all(&["do", "nothing"]) {
            // No expressions to inspect.
        } else if w.eat("error") {
            let msg = w.rest_until_clause(&["when", "returning"]);
            if !msg.is_empty() {
                exprs.push(msg.to_string());
            }
        } else {
            return None;
        }
    }
    if w.word(0).is_some() && !w.is(0, "returning") {
        return None;
    }

    let select_list = if exprs.is_empty() {
        "1".to_string()
    } else {
        exprs.join(", ")
    };
    let query = match on_cond {
        Some(cond) => format!("SELECT {select_list} FROM {source} WHERE {cond}"),
        None => format!("SELECT {select_list} FROM {source}"),
    };
    Some(Frame {
        produces: vec![Relation::Table(name)],
        queries: vec![query],
        ..Frame::empty(Form::Merge)
    })
}

/// `COPY name [(cols)] TO 'file'|<expr>|STDOUT [options]`, `COPY name [(cols)] FROM 'file'`,
/// `COPY (query) TO 'file'|<expr>|STDOUT [options]`. `COPY FROM DATABASE a TO b` copies
/// between databases and is not a file write.
fn copy(w: &mut Words) -> Option<Frame> {
    if w.eat_all(&["from", "database"]) {
        return None;
    }
    let Some(name) = w.name() else {
        let inner = w.group()?;
        if !w.eat("to") {
            return None;
        }
        let query = w.text[inner].to_string();
        if w.eat("stdout") {
            return Some(Frame {
                queries: vec![query],
                session_only: true,
                ..Frame::empty(Form::Copy)
            });
        }
        if let Some(file) = w.string() {
            return Some(Frame {
                produces: vec![Relation::File(file.clone())],
                queries: vec![query],
                options: copy_options(w),
                writes_file: true,
                file_destination: Some(file),
                ..Frame::empty(Form::Copy)
            });
        }
        if has_non_literal_target(w) {
            return Some(Frame {
                queries: vec![query],
                writes_file: true,
                ..Frame::empty(Form::Copy)
            });
        }
        return None;
    };
    let table = Relation::Table(name);
    if w.is(0, "(") {
        w.group();
    }
    if w.eat("to") {
        if w.eat("stdout") {
            return Some(Frame {
                reads: vec![table],
                session_only: true,
                ..Frame::empty(Form::Copy)
            });
        }
        if let Some(file) = w.string() {
            return Some(Frame {
                reads: vec![table],
                produces: vec![Relation::File(file.clone())],
                options: copy_options(w),
                writes_file: true,
                file_destination: Some(file),
                ..Frame::empty(Form::Copy)
            });
        }
        if has_non_literal_target(w) {
            return Some(Frame {
                reads: vec![table],
                writes_file: true,
                ..Frame::empty(Form::Copy)
            });
        }
        return None;
    }
    if w.eat("from") {
        let file = Relation::File(w.string()?);
        return Some(Frame {
            reads: vec![file],
            produces: vec![table],
            ..Frame::empty(Form::Copy)
        });
    }
    None
}

/// Whether the next token can open a non-literal file destination (an expression, bare
/// identifier, etc.), excluding malformed unterminated string tokens that [`Words::string`]
/// already rejected.
fn has_non_literal_target(w: &Words) -> bool {
    w.word(0)
        .is_some_and(|word| !crate::duckdb_tokens::opens_string_literal(word))
}

/// `EXPORT DATABASE 'dir' [(options)]` or `EXPORT DATABASE <db> TO 'dir' [(options)]`.
fn export(w: &mut Words) -> Option<Frame> {
    if !w.eat("database") {
        return None;
    }
    if let Some(dir) = w.string() {
        return Some(Frame {
            produces: vec![Relation::File(dir.clone())],
            writes_file: true,
            file_destination: Some(dir),
            ..Frame::empty(Form::ExportDatabase)
        });
    }
    let saved = w.at;
    if let Some(db) = w.name()
        && w.eat("to")
    {
        let export_database = (db.catalog.is_none() && db.schema.is_none()).then_some(db.name);
        if let Some(dir) = w.string() {
            return Some(Frame {
                produces: vec![Relation::File(dir.clone())],
                writes_file: true,
                file_destination: Some(dir),
                export_database,
                ..Frame::empty(Form::ExportDatabase)
            });
        }
        if has_non_literal_target(w) {
            return Some(Frame {
                writes_file: true,
                export_database,
                ..Frame::empty(Form::ExportDatabase)
            });
        }
        return None;
    }
    w.at = saved;
    if has_non_literal_target(w) {
        return Some(Frame {
            writes_file: true,
            ..Frame::empty(Form::ExportDatabase)
        });
    }
    None
}

/// `EXPLAIN [(options)] [ANALYZE|ANALYSE] <stmt>`. Plain `EXPLAIN` plans without running
/// side effects; `EXPLAIN ANALYZE` executes the inner statement and carries its effects.
/// Consumes any chain of `EXPLAIN` prefixes iteratively so repeated prefixes cannot
/// overflow the stack.
fn explain(w: &mut Words) -> Option<Frame> {
    let mut all_analyze = true;
    loop {
        let mut analyze = false;
        if w.is(0, "(") {
            let from = w.at + 1;
            w.group()?;
            let inside = &w.tokens[from..w.at - 1];
            for item in items(inside) {
                if let Some(first) = item.first()
                    && (first.word.eq_ignore_ascii_case("analyze")
                        || first.word.eq_ignore_ascii_case("analyse"))
                {
                    let off = item.get(1).is_some_and(|v| {
                        matches!(
                            v.word.to_ascii_lowercase().as_str(),
                            "false"
                                | "0"
                                | "f"
                                | "no"
                                | "n"
                                | "off"
                                | "'false'"
                                | "'0'"
                                | "'f'"
                                | "'no'"
                                | "'n'"
                                | "'off'"
                        )
                    });
                    if !off {
                        analyze = true;
                    }
                }
            }
        }
        if w.eat("analyze") || w.eat("analyse") {
            analyze = true;
        }
        all_analyze &= analyze;
        if !all_analyze {
            return Some(Frame {
                explained: true,
                ..Frame::session()
            });
        }
        if !w.eat("explain") {
            break;
        }
    }
    w.word(0)?;
    let inner_at = w.at;
    if let Some(mut inner) = frame_from(w) {
        inner.explained = true;
        return Some(inner);
    }
    w.at = inner_at;
    let query = w
        .rest_without_nested_pivots()
        .unwrap_or_else(|| w.rest().to_string());
    Some(Frame {
        queries: vec![query],
        explained: true,
        session_only: true,
        ..Frame::empty(Form::Query)
    })
}

/// `PREPARE <name> [(type, ...)] AS <stmt>`. Frames the inner statement so writes,
/// qualified targets, and non-literal `COPY`/`EXPORT` destinations are visible to
/// lineage and list-SQL containment checks. Consumes repeated `PREPARE` prefixes
/// iteratively so nested prefixes cannot overflow the stack.
fn prepare(w: &mut Words) -> Option<Frame> {
    loop {
        w.ident()?;
        if w.is(0, "(") {
            w.group()?;
        }
        if !w.eat("as") {
            return None;
        }
        if !w.eat("prepare") {
            break;
        }
    }
    w.word(0)?;
    let inner_at = w.at;
    if let Some(mut inner) = frame_from(w) {
        inner.prepared = true;
        return Some(inner);
    }
    w.at = inner_at;
    let query = w
        .rest_without_nested_pivots()
        .unwrap_or_else(|| w.rest().to_string());
    Some(Frame {
        queries: vec![query],
        prepared: true,
        ..Frame::empty(Form::Query)
    })
}

/// `[WITH] (name [value], …)` after a `COPY … TO`'s file. A value is one word, a
/// parenthesised list, or an expression running to the next `,` or `)`.
fn copy_options(w: &mut Words) -> Vec<CopyOption> {
    let mut options = Vec::new();
    w.eat("with");
    if !w.eat("(") {
        return options;
    }
    while let Some(name) = w.ident() {
        let value = if w.is(0, ",") || w.is(0, ")") {
            None
        } else if w.is(0, "(") {
            let from = w.at + 1;
            if w.group().is_none() {
                break;
            }
            let inside = &w.tokens[from..w.at - 1];
            Some(ArgValue::List(
                items(inside)
                    .into_iter()
                    .map(|item| w.value(item))
                    .collect(),
            ))
        } else {
            let from = w.at;
            let mut depth = 0usize;
            while let Some(word) = w.word(0) {
                match word {
                    "(" => depth += 1,
                    ")" if depth == 0 => break,
                    ")" => depth -= 1,
                    "," if depth == 0 => break,
                    _ => {}
                }
                w.at += 1;
            }
            Some(w.value(&w.tokens[from..w.at]))
        };
        options.push(CopyOption { name, value });
        if !w.eat(",") {
            break;
        }
    }
    options
}

/// `tokens` split at each `,` outside a group, with an empty list for no tokens.
fn items(tokens: &[Token]) -> Vec<&[Token]> {
    let mut items = Vec::new();
    let (mut from, mut depth) = (0, 0usize);
    for (i, token) in tokens.iter().enumerate() {
        match token.word.as_str() {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            "," if depth == 0 => {
                items.push(&tokens[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    if from < tokens.len() {
        items.push(&tokens[from..]);
    }
    items
}

/// `PIVOT name|'file'|(query) [[AS] alias] ON …`. DuckDB gives no tree for a `PIVOT`
/// whose columns it would have to read the data to know. A source that calls a function
/// is not framed, and neither is one that `ON` does not follow: `PIVOT t JOIN u USING (k)
/// ON …` pivots the rows of both tables, and a frame reading the first alone would
/// under-read it.
fn pivot(w: &mut Words) -> Option<Frame> {
    let (reads, queries) = if let Some(name) = w.name() {
        if w.is(0, "(") {
            return None;
        }
        (vec![Relation::Table(name)], Vec::new())
    } else if let Some(file) = w.string() {
        (vec![Relation::File(file)], Vec::new())
    } else {
        let inner = w.group()?;
        (Vec::new(), vec![w.text[inner].to_string()])
    };
    if !w.eat("on") {
        w.eat("as");
        w.ident()?;
        if !w.eat("on") {
            return None;
        }
    }
    Some(Frame {
        reads,
        queries,
        session_only: true,
        ..Frame::empty(Form::Pivot)
    })
}

/// `SET VARIABLE name = expr` reads what `SELECT expr` reads. Any other `SET` changes a
/// setting. Both leave nothing persistent in the database.
fn set(w: &mut Words) -> Option<Frame> {
    if !w.eat("variable") {
        return Some(Frame::session());
    }
    let _name = w.ident();
    if !(w.eat("=") || w.eat("to")) {
        return None;
    }
    Some(Frame {
        queries: vec![format!("SELECT {}", w.rest())],
        session_only: true,
        ..Frame::empty(Form::SetVariable)
    })
}

/// A cursor over a statement's tokens.
struct Words<'a> {
    text: &'a str,
    tokens: &'a [Token],
    at: usize,
}

impl Words<'_> {
    fn word(&self, ahead: usize) -> Option<&str> {
        self.tokens.get(self.at + ahead).map(|t| t.word.as_str())
    }

    /// Whether the token `ahead` of the cursor is `kw`, in any case. A quoted name or a
    /// string never is, since its quotes are part of its text.
    fn is(&self, ahead: usize, kw: &str) -> bool {
        self.word(ahead).is_some_and(|w| w.eq_ignore_ascii_case(kw))
    }

    fn eat(&mut self, kw: &str) -> bool {
        self.eat_all(&[kw])
    }

    fn eat_all(&mut self, kws: &[&str]) -> bool {
        let found = kws.iter().enumerate().all(|(i, kw)| self.is(i, kw));
        if found {
            self.at += kws.len();
        }
        found
    }

    /// Where the cursor's token starts, or the end of the text.
    fn offset(&self) -> usize {
        self.tokens
            .get(self.at)
            .map_or(self.text.len(), |t| t.start)
    }

    /// The text from the cursor to the end.
    fn rest(&self) -> &str {
        &self.text[self.offset()..]
    }

    /// [`Words::rest`] with each `(PIVOT source ON …)` inside it written as `(SELECT * FROM
    /// source)`, which reads what the `PIVOT` reads and which DuckDB gives a tree for.
    /// `None` when the text holds no such group. A `PIVOT` [`pivot`] would not frame, as
    /// one whose source calls a function, is left as written, so DuckDB gives no tree for
    /// the query and the statement stays unread.
    fn rest_without_nested_pivots(&self) -> Option<String> {
        let mut out = String::new();
        let mut copied = self.offset();
        let mut at = self.at;
        while at < self.tokens.len() {
            let opens_pivot = self.tokens[at].word == "("
                && self.tokens.get(at + 1).is_some_and(|next| {
                    ["pivot", "unpivot", "pivot_wider", "pivot_longer"]
                        .iter()
                        .any(|kw| next.word.eq_ignore_ascii_case(kw))
                });
            if !opens_pivot {
                at += 1;
                continue;
            }
            let mut group = Words {
                text: self.text,
                tokens: self.tokens,
                at,
            };
            let Some(inner) = group.group() else {
                at += 1;
                continue;
            };
            let mut source = Words {
                text: self.text,
                tokens: self.tokens,
                at: at + 2,
            };
            let source_start = source.offset();
            let source_end = if source.name().is_some() {
                (!source.is(0, "(")).then(|| source.offset())
            } else if source.string().is_some() {
                Some(source.offset())
            } else if source.is(0, "(") {
                source.group();
                Some(source.offset())
            } else {
                None
            };
            let framed = source_end.filter(|_| {
                source.eat("on") || {
                    source.eat("as");
                    source.ident().is_some() && source.eat("on")
                }
            });
            match framed {
                // The source ends before the pivot's own `)`, which closes the `SELECT`.
                Some(end) if end <= inner.end => {
                    out.push_str(&self.text[copied..self.tokens[at].start]);
                    out.push_str("(SELECT * FROM ");
                    out.push_str(self.text[source_start..end].trim_end());
                    copied = inner.end;
                    at = group.at.saturating_sub(1);
                }
                _ => at += 1,
            }
        }
        if out.is_empty() {
            return None;
        }
        out.push_str(&self.text[copied..]);
        Some(out)
    }

    /// The text from the cursor to an `ON CONFLICT` or `RETURNING` outside any group.
    fn rest_until_insert_tail(&mut self) -> &str {
        let start = self.offset();
        let mut depth = 0usize;
        while let Some(word) = self.word(0) {
            match word {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0
                && (self.is(0, "returning") || (self.is(0, "on") && self.is(1, "conflict")))
            {
                break;
            }
            self.at += 1;
        }
        self.text[start..self.offset()].trim_end()
    }

    /// The text from the cursor up to the next token matching any keyword in `stops`
    /// outside parentheses and `CASE … END`.
    fn rest_until_clause(&mut self, stops: &[&str]) -> &str {
        let start = self.offset();
        let mut paren_depth = 0usize;
        let mut case_depth = 0usize;
        while let Some(word) = self.word(0) {
            if paren_depth == 0 && case_depth == 0 && stops.iter().any(|kw| self.is(0, kw)) {
                break;
            }
            match word {
                "(" => paren_depth += 1,
                ")" => paren_depth = paren_depth.saturating_sub(1),
                _ if paren_depth == 0 && self.is(0, "case") => case_depth += 1,
                _ if paren_depth == 0 && self.is(0, "end") => {
                    case_depth = case_depth.saturating_sub(1);
                }
                _ => {}
            }
            self.at += 1;
        }
        self.text[start..self.offset()].trim_end()
    }

    /// The text spanning tokens `[from..to)`, trimmed at the end.
    fn slice(&self, from: usize, to: usize) -> &str {
        if from >= to {
            return "";
        }
        let start = self.tokens.get(from).map_or(self.text.len(), |t| t.start);
        let end = self.tokens.get(to).map_or(self.text.len(), |t| t.start);
        self.text.get(start..end).unwrap_or_default().trim_end()
    }

    /// Eats an optional `[AS] alias` when the cursor has not reached a keyword in `stops`.
    /// Returns `false` if `AS` is written with no identifier after it, or if an unexpected
    /// non-identifier token appears before `stops`.
    fn eat_optional_alias(&mut self, stops: &[&str]) -> bool {
        if self.eat("as") {
            return self.ident().is_some();
        }
        if !stops.iter().any(|kw| self.is(0, kw)) && self.word(0).is_some() {
            return self.ident().is_some();
        }
        true
    }

    /// A name, bare or double-quoted.
    fn ident(&mut self) -> Option<String> {
        let name = match self.word(0) {
            Some(word) if word.starts_with('"') => word
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))?
                .replace("\"\"", "\""),
            Some(word) if word.starts_with(|c: char| c.is_alphabetic() || c == '_') => {
                word.to_string()
            }
            _ => return None,
        };
        self.at += 1;
        Some(name)
    }

    /// `name`, `schema.name` or `catalog.schema.name`.
    fn name(&mut self) -> Option<TableName> {
        let mut parts = vec![self.ident()?];
        while self.eat(".") {
            parts.extend(self.ident());
        }
        let part = |p: &String| Some(p.clone());
        let (catalog, schema, name) = match parts.as_slice() {
            [name] => (None, None, name),
            [schema, name] => (None, part(schema), name),
            [catalog, schema, name] => (part(catalog), part(schema), name),
            _ => return None,
        };
        Some(TableName {
            catalog,
            schema,
            name: name.clone(),
        })
    }

    /// What `tokens`, a run of this statement's tokens, write as a value: a string, a
    /// double-quoted name, a number or a bare word when they are one token, and an
    /// expression otherwise.
    fn value(&self, tokens: &[Token]) -> ArgValue {
        let unquote = |word: &str, quote: &str| {
            word.strip_prefix(quote)
                .and_then(|s| s.strip_suffix(quote))
                .map(|s| s.replace(&quote.repeat(2), quote))
        };
        match tokens {
            [one] if one.word.starts_with('\'') => match unquote(&one.word, "'") {
                Some(s) => ArgValue::String(s),
                None => ArgValue::Expression {
                    text: one.word.clone(),
                    quotes: true,
                },
            },
            [one] if one.word.starts_with('"') => match unquote(&one.word, "\"") {
                Some(q) => ArgValue::QuotedIdentifier(q),
                None => ArgValue::Expression {
                    text: one.word.clone(),
                    quotes: true,
                },
            },
            [one]
                if one
                    .word
                    .starts_with(|c: char| c.is_ascii_digit() || c == '.') =>
            {
                ArgValue::Number(one.word.clone())
            }
            [one] => ArgValue::Identifier(one.word.clone()),
            _ => {
                let start = tokens.first().map_or(0, |t| t.start);
                let end = tokens.last().map_or(0, |t| t.start + t.word.len());
                ArgValue::Expression {
                    text: self.text.get(start..end).unwrap_or_default().to_string(),
                    quotes: tokens.iter().any(|t| t.word.starts_with(['\'', '"'])),
                }
            }
        }
    }

    /// A DuckDB string literal (`'...'`, `E'...'`, `N'...'`, `X'...'`, `B'...'`,
    /// dollar-quoted `$$...$$`, and continued `'a'\n'b'` literals), decoded to its text.
    fn string(&mut self) -> Option<String> {
        let (value, next) = crate::duckdb_tokens::decode_string_literal(
            self.text.as_bytes(),
            self.tokens,
            self.at,
        )?;
        self.at = next;
        Some(value)
    }

    /// Steps past the parenthesised group at the cursor and returns the text inside it.
    /// Returns `None` if the cursor is not on `(` or if the group never closes before EOF.
    fn group(&mut self) -> Option<Range<usize>> {
        if !self.is(0, "(") {
            return None;
        }
        let open = self.offset();
        let mut depth = 0usize;
        while let Some(token) = self.tokens.get(self.at) {
            self.at += 1;
            match token.word.as_str() {
                "(" => depth += 1,
                ")" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(open + 1..token.start);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// How DuckDB answered `json_serialize_sql`.
enum Answer<'a> {
    Tree(&'a Value),
    Parser(String),
    NotImplemented,
    Other(String),
}

fn answer(v: &Value) -> Answer<'_> {
    if v["error"] == Value::Bool(false) {
        return Answer::Tree(&v["statements"]);
    }
    let message = v["error_message"].as_str().unwrap_or_default().to_string();
    match v["error_type"].as_str() {
        Some("parser") => Answer::Parser(message),
        Some("not implemented") => Answer::NotImplemented,
        other => Answer::Other(format!("{}: {message}", other.unwrap_or("no error_type"))),
    }
}

fn read_statement(
    piece: &Piece,
    frame: Frame,
    tree: &Value,
    held_trees: &[Value],
) -> Result<Statement, Refusal> {
    let mut statement = Statement {
        text: piece.text.clone(),
        line: piece.line,
        byte_range: piece.byte_range,
        form: frame.form,
        reads: frame.reads,
        produces: frame.produces,
        destroys: frame.destroys,
        calls: Vec::new(),
        with: Vec::new(),
        options: frame.options,
        explained: frame.explained,
        prepared: frame.prepared,
        is_create: frame.is_create,
        or_replace: frame.or_replace,
        session_only: frame.session_only,
        writes_file: frame.writes_file,
        file_destination: frame.file_destination,
        export_database: frame.export_database,
    };
    match answer(tree) {
        Answer::Tree(tree) => {
            statement.form = Form::Query;
            statement.session_only = true;
            statement.is_create = false;
            statement.or_replace = false;
            statement.writes_file = false;
            statement.file_destination = None;
            statement.export_database = None;
            statement.reads.clear();
            statement.produces.clear();
            statement.destroys.clear();
            statement.options.clear();
            let found = walk(tree, piece.text.as_str());
            statement.reads = found.reads;
            statement.calls = found.calls;
            statement.with = found.with;
            return Ok(statement);
        }
        Answer::Parser(message) => {
            statement.form = Form::NotParsed(message);
            statement.session_only = false;
            statement.is_create = false;
            statement.or_replace = false;
            statement.writes_file = false;
            statement.file_destination = None;
            statement.export_database = None;
            return Ok(statement);
        }
        Answer::Other(reason) => return Err(Refusal::Unreadable(reason)),
        Answer::NotImplemented => {}
    }

    let mut parsed_trees = Vec::with_capacity(frame.queries.len());
    for (text, held) in frame.queries.iter().zip(held_trees) {
        match answer(held) {
            Answer::Tree(tree) => parsed_trees.push((tree, text.as_str())),
            _ => {
                statement.form = Form::Unread(piece.tokens[0].word.to_uppercase());
                statement.session_only = false;
                statement.is_create = false;
                statement.or_replace = false;
                return Ok(statement);
            }
        }
    }

    for name in &frame.with {
        if !statement.with.contains(name) {
            statement.with.push(name.clone());
        }
    }

    let frame_reads = std::mem::take(&mut statement.reads);
    for (i, (tree, text)) in parsed_trees.into_iter().enumerate() {
        let scope: &[String] = if i < frame.with.len() {
            if frame.recursive {
                &frame.with[..=i]
            } else {
                &frame.with[..i]
            }
        } else {
            &frame.with[..]
        };
        let found = walk_in_scope(tree, text, scope);
        for read in found.reads {
            if !statement.reads.contains(&read) {
                statement.reads.push(read);
            }
        }
        statement.calls.extend(found.calls);
        for name in found.with {
            if !statement.with.contains(&name) {
                statement.with.push(name);
            }
        }
    }
    for read in frame_reads {
        if !statement.reads.contains(&read) {
            statement.reads.push(read);
        }
    }
    Ok(statement)
}

/// What a tree reads, each in the order its text names it.
struct Found {
    reads: Vec<Relation>,
    calls: Vec<TableCall>,
    with: Vec<String>,
}

fn walk(tree: &Value, text: &str) -> Found {
    walk_in_scope(tree, text, &[])
}

fn walk_in_scope(tree: &Value, text: &str, scope: &[String]) -> Found {
    let mut reads = Vec::new();
    let mut calls = Vec::new();
    let mut with = Vec::new();
    visit(tree, text, scope, &mut reads, &mut calls, &mut with);
    reads.sort_by(by_location);
    calls.sort_by(by_location);
    let mut found = Found {
        reads: Vec::new(),
        calls: calls.into_iter().map(|(_, call)| call).collect(),
        with,
    };
    for (_, read) in reads {
        if !found.reads.contains(&read) {
            found.reads.push(read);
        }
    }
    found
}

fn by_location<T>(a: &(u64, T), b: &(u64, T)) -> Ordering {
    a.0.cmp(&b.0)
}

/// Visits every node, keeping the names of the `WITH` queries in scope. A `WITH`
/// query's body sees the ones declared before it, and itself only when it is recursive:
/// a body naming itself, or one declared after it, reads the table of that name.
fn visit(
    v: &Value,
    text: &str,
    scope: &[String],
    reads: &mut Vec<(u64, Relation)>,
    calls: &mut Vec<(u64, TableCall)>,
    declared: &mut Vec<String>,
) {
    let node = match v {
        Value::Array(items) => {
            for item in items {
                visit(item, text, scope, reads, calls, declared);
            }
            return;
        }
        Value::Object(node) => node,
        _ => return,
    };
    let mut inner = scope.to_vec();
    let with = v["cte_map"]["map"].as_array().into_iter().flatten();
    for cte in with {
        let name = cte["key"].as_str().unwrap_or_default().to_lowercase();
        let recursive = cte["value"]["query_node"]["type"] == "RECURSIVE_CTE_NODE";
        let mut body_scope = inner.clone();
        if recursive {
            body_scope.push(name.clone());
        }
        visit(&cte["value"], text, &body_scope, reads, calls, declared);
        if !declared.contains(&name) {
            declared.push(name.clone());
        }
        inner.push(name);
    }
    let location = v["query_location"].as_u64().unwrap_or(u64::MAX);
    match v["type"].as_str() {
        Some("BASE_TABLE") => reads.extend(base_table(v, text, &inner).map(|r| (location, r))),
        Some("TABLE_FUNCTION") => {
            calls.extend(table_call(&v["function"], text).map(|c| (location, c)))
        }
        _ => {}
    }
    for (key, child) in node {
        if key != "cte_map" {
            visit(child, text, &inner, reads, calls, declared);
        }
    }
}

/// The text a node was parsed from, from the first place DuckDB gives it or its parts to
/// the last. An operator's own place is the operator alone: `+` in `1 + 2`.
fn written<'t>(v: &Value, text: &'t str) -> &'t str {
    fn span(v: &Value) -> Option<(usize, usize)> {
        let start = v["query_location"]
            .as_u64()
            .filter(|&start| start != u64::MAX);
        let own = start
            .zip(v["query_location_length"].as_u64())
            .map(|(start, len)| (start as usize, start.saturating_add(len) as usize));
        let parts: Vec<&Value> = match v {
            Value::Object(node) => node.values().collect(),
            Value::Array(items) => items.iter().collect(),
            _ => Vec::new(),
        };
        let spans = own.into_iter().chain(parts.into_iter().filter_map(span));
        spans.reduce(|(s1, e1), (s2, e2)| (s1.min(s2), e1.max(e2)))
    }
    span(v)
        .and_then(|(start, end)| text.get(start..end))
        .unwrap_or_default()
}

fn base_table(node: &Value, text: &str, with: &[String]) -> Option<Relation> {
    let part = |key: &str| {
        node[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let name = part("table_name")?;
    let schema = part("schema_name");
    let catalog = part("catalog_name");
    // DuckDB's `WITH RECURSIVE ... USING KEY` references the accumulated CTE
    // state as `recurring.<cte_name>`.
    let is_recurring_cte = schema
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("recurring"));
    if (schema.is_none() || is_recurring_cte)
        && catalog.is_none()
        && with.contains(&name.to_lowercase())
    {
        return None;
    }
    // `FROM 'data.csv'` names a file DuckDB scans; `FROM "data.csv"` names a table.
    if written(node, text).starts_with('\'') {
        return Some(Relation::File(name));
    }
    Some(Relation::Table(TableName {
        catalog,
        schema,
        name,
    }))
}

fn table_call(function: &Value, text: &str) -> Option<TableCall> {
    let name = function["function_name"].as_str()?;
    let args = function["arguments"].as_array().into_iter().flatten();
    Some(TableCall {
        function: name.to_string(),
        args: args.map(|a| arg(a, text)).collect(),
    })
}

fn arg(entry: &Value, text: &str) -> Arg {
    let expression = &entry["expression"];
    if let Some(name) = entry["name"].as_str().filter(|s| !s.is_empty()) {
        return Arg {
            name: Some(name.to_string()),
            value: arg_value(expression, text),
        };
    }
    // DuckDB binds `name = value` in a table function's arguments as a named parameter.
    let left = expression["left"]["column_names"].as_array();
    if expression["type"] == "COMPARE_EQUAL"
        && let Some([Value::String(name)]) = left.map(Vec::as_slice)
    {
        return Arg {
            name: Some(name.clone()),
            value: arg_value(&expression["right"], text),
        };
    }
    Arg {
        name: None,
        value: arg_value(expression, text),
    }
}

fn arg_value(expression: &Value, text: &str) -> ArgValue {
    let written = written(expression, text);
    let literal = &expression["literal"];
    let literal_text = literal["text"].as_str().unwrap_or_default().to_string();
    let other = || ArgValue::Expression {
        text: written.to_string(),
        quotes: quotes(expression, text),
    };
    match (expression["class"].as_str(), literal["kind"].as_str()) {
        (Some("CONSTANT"), Some("INTEGER" | "NUMERIC")) => ArgValue::Number(literal_text),
        (Some("CONSTANT"), Some("STRING")) => ArgValue::String(literal_text),
        (Some("COLUMN_REF"), _) => match expression["column_names"].as_array().map(Vec::as_slice) {
            Some([Value::String(name)]) if written.starts_with('"') => {
                ArgValue::QuotedIdentifier(name.clone())
            }
            Some([Value::String(name)]) => ArgValue::Identifier(name.clone()),
            _ => other(),
        },
        // `(SELECT src, dst FROM edges)`. Only a subquery holds a `subquery_type`, and
        // `IN (SELECT …)` and `EXISTS (SELECT …)` hold another: they are expressions.
        _ if expression["subquery_type"] == "SCALAR" => ArgValue::Query,
        // `['a.json', 'b.json']` is DuckDB's `list_value` of its elements.
        (Some("FUNCTION"), _)
            if expression["function_name"] == "list_value"
                && expression["is_operator"] == Value::Bool(false) =>
        {
            let items = expression["arguments"].as_array().into_iter().flatten();
            ArgValue::List(items.map(|a| arg_value(&a["expression"], text)).collect())
        }
        _ => other(),
    }
}

/// Whether an expression holds a string, or a double-quoted name, at any depth.
fn quotes(v: &Value, text: &str) -> bool {
    match v {
        Value::Array(items) => items.iter().any(|item| quotes(item, text)),
        Value::Object(node) => {
            (v["class"] == "CONSTANT" && v["literal"]["kind"] == "STRING")
                || (v["class"] == "COLUMN_REF" && written(v, text).contains('"'))
                || node.values().any(|child| quotes(child, text))
        }
        _ => false,
    }
}

/// Steps `crate::introspect`'s tests read through the reader, and the reading of each
/// from the answers DuckDB v2.0.1 gave. Each is read by a check below, so it is recorded.
#[cfg(test)]
pub(crate) mod recorded_steps {
    pub(crate) const ASOF: &str =
        "CREATE TABLE r AS SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k);";
    pub(crate) const READ_XLSX: &str =
        "CREATE TABLE b AS SELECT * FROM read_xlsx('build/budget.xlsx');";
    pub(crate) const RANGE: &str = "CREATE TABLE g AS SELECT * FROM range(10);";
    pub(crate) const MLPACK: &str = "CREATE TABLE m AS SELECT * FROM \
         mlpack_random_forest_train(\"X\", \"Y\", \"params\", \"model\");";
    pub(crate) const SUBQUERY_CALL: &str =
        "CREATE TABLE paths AS SELECT * FROM onager_pth_dijkstra((SELECT src, dst, w FROM edges));";
    pub(crate) const SUBQUERY_WITH_STRING: &str = "CREATE TABLE r AS SELECT * FROM \
         summary((SELECT src, dst FROM edges WHERE kind = 'road'));";
    pub(crate) const SUBQUERY_BESIDE_STRING: &str =
        "CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), 'model');";
    pub(crate) const COPY_QUERY: &str = "COPY (SELECT * FROM a WHERE x > 1) TO 'out.csv' (HEADER);";
    pub(crate) const COPY_PARTITIONED: &str =
        "COPY (SELECT * FROM a) TO 'parts' (FORMAT parquet, PARTITION_BY (region));";
    pub(crate) const COPY_ONE_FILE_PER_THREAD_OFF: &str =
        "COPY a TO 'one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false);";
    pub(crate) const PIVOT_JOIN: &str = "PIVOT t JOIN u USING (k) ON c USING sum(v);";

    // The reader-mapping cases: how each shape of a table function's arguments, a
    // table's case and a statement of a bare name come through to the asset graph.
    pub(crate) const READ_JSON_LIST: &str =
        "CREATE TABLE j AS SELECT * FROM read_json(['a.json', 'b.json']);";
    pub(crate) const READ_CSV_NAMED: &str =
        "CREATE TABLE c AS SELECT * FROM read_csv('x.csv', sep := ',');";
    pub(crate) const STRING_ARGUMENT: &str =
        "CREATE TABLE p AS SELECT * FROM read_parquet('data/in.parquet');";
    pub(crate) const EXPRESSION_ARGUMENT: &str = "CREATE TABLE w AS SELECT * FROM recent(7 * 2);";
    pub(crate) const EXPRESSION_WITH_STRING: &str =
        "CREATE TABLE e AS SELECT * FROM my_ext_fit(lower('Model'));";
    pub(crate) const LIST_ARGUMENT: &str =
        "CREATE TABLE l AS SELECT * FROM my_ext_fit(['x', 'y']);";
    pub(crate) const MIXED_CASE: &str =
        "CREATE TABLE Out AS SELECT * FROM \"MyTable\" JOIN Other USING (k);";
    pub(crate) const GLOB: &str = "CREATE TABLE d AS SELECT * FROM read_csv('data/*.csv');";
    // A URL read or written, whether quoted bare, through a reader or as a `COPY` target.
    pub(crate) const URL_BARE: &str = "CREATE TABLE t AS SELECT * FROM 'https://x.org/a.csv';";
    pub(crate) const URL_READER_GLOB: &str =
        "CREATE TABLE t AS SELECT * FROM read_csv('s3://b/*.csv');";
    pub(crate) const URL_COPY: &str = "COPY t TO 's3://b/out.parquet';";
    /// DuckDB 2.0 reads a statement of a bare name as `FROM tbl`.
    pub(crate) const BARE_NAME: &str = "tbl;";
    pub(crate) const WITH_PIVOT_CTAS: &str = "CREATE OR REPLACE TABLE installs AS \
         WITH install_counts AS (SELECT category, name, days, installs FROM categories) \
         PIVOT install_counts ON days USING SUM(installs);";
    pub(crate) const WITH_MULTI_CTE_PIVOT: &str =
        "WITH a AS (SELECT * FROM raw), b AS (SELECT * FROM a) PIVOT b ON k USING sum(v);";
    pub(crate) const DROP_TABLES_CASCADE: &str =
        "DROP TABLE IF EXISTS open.naics, open.icd10cm CASCADE;";
    pub(crate) const DROP_VIEW: &str = "DROP VIEW IF EXISTS v;";
    pub(crate) const DROP_MACRO: &str = "DROP MACRO IF EXISTS m;";
    pub(crate) const CALL_REMOTE: &str = "CALL read_csv('https://example.com/a.csv');";
    pub(crate) const CALL_AND_ATTACH: &str = "CALL read_csv('https://example.com/a.csv');\n\
         CALL pragma_version();\n\
         CALL dbgen(sf = 1);\n\
         ATTACH IF NOT EXISTS 'https://host/db.duckdb' AS r (READ_ONLY);\n\
         ATTACH 'local.duckdb' AS l;\n\
         ATTACH OR REPLACE DATABASE 's3://b/k.duckdb' AS s;";
    pub(crate) const UTILITY_DDL: &str = "CREATE OR REPLACE FUNCTION f(v) AS v + 1;\n\
         CREATE MACRO m(x) AS x * 2;\n\
         CALL ducklake_add_data_files('open', 'naics', 'dist/naics.parquet');\n\
         ATTACH 'ducklake:dist/open.ducklake' AS open (DATA_PATH 'dist/', READ_ONLY);\n\
         DETACH open;";

    /// The steps above, each with the form, reads and produces of its one statement.
    /// The form is the statement's first word, or `QUERY` for one DuckDB gives a tree.
    pub(crate) const ALL: [(&str, &str, &[&str], &[&str]); 23] = [
        (ASOF, "CREATE", &["t", "u"], &["r"]),
        (READ_XLSX, "CREATE", &[], &["b"]),
        (RANGE, "CREATE", &[], &["g"]),
        (MLPACK, "CREATE", &[], &["m"]),
        (SUBQUERY_CALL, "CREATE", &["edges"], &["paths"]),
        (SUBQUERY_WITH_STRING, "CREATE", &["edges"], &["r"]),
        (SUBQUERY_BESIDE_STRING, "CREATE", &["train"], &["m"]),
        (COPY_QUERY, "COPY", &["a"], &["file 'out.csv'"]),
        (COPY_PARTITIONED, "COPY", &["a"], &["file 'parts'"]),
        (
            COPY_ONE_FILE_PER_THREAD_OFF,
            "COPY",
            &["a"],
            &["file 'one.parquet'"],
        ),
        (PIVOT_JOIN, "PIVOT", &[], &[]),
        (READ_JSON_LIST, "CREATE", &[], &["j"]),
        (READ_CSV_NAMED, "CREATE", &[], &["c"]),
        (STRING_ARGUMENT, "CREATE", &[], &["p"]),
        (EXPRESSION_ARGUMENT, "CREATE", &[], &["w"]),
        (EXPRESSION_WITH_STRING, "CREATE", &[], &["e"]),
        (LIST_ARGUMENT, "CREATE", &[], &["l"]),
        (MIXED_CASE, "CREATE", &["MyTable", "Other"], &["Out"]),
        (GLOB, "CREATE", &[], &["d"]),
        (BARE_NAME, "QUERY", &["tbl"], &[]),
        (URL_BARE, "CREATE", &["file 'https://x.org/a.csv'"], &["t"]),
        (URL_READER_GLOB, "CREATE", &[], &["t"]),
        (URL_COPY, "COPY", &["t"], &["file 's3://b/out.parquet'"]),
    ];

    /// The `COPY`, `PIVOT` and `UNPIVOT` steps the tests of the other modules read from the
    /// recorded answers: forms only DuckDB parses, each one statement. A test
    /// that reads a step this does not list fails, naming the text to add here and record.
    pub(crate) const READ_ELSEWHERE: [&str; 60] = [
        "COPY a TO 'out' (HEADER);",
        "COPY (SELECT * FROM a) TO 'out' (HEADER);",
        "COPY a TO 'out' (FORMAT parquet);",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT parquet);",
        "COPY a TO 'out' (FORMAT parquet, PARTITION_BY (region));",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT parquet, PARTITION_BY (region));",
        "COPY a TO 'out' (PER_THREAD_OUTPUT);",
        "COPY (SELECT * FROM a) TO 'out' (PER_THREAD_OUTPUT);",
        "COPY a TO 'out' (PER_THREAD_OUTPUT false);",
        "COPY (SELECT * FROM a) TO 'out' (PER_THREAD_OUTPUT false);",
        "COPY a TO 'out' (FORMAT csv, FILE_SIZE_BYTES '1GB');",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT csv, FILE_SIZE_BYTES '1GB');",
        "COPY a TO 'out' (FORMAT parquet, ROW_GROUPS_PER_FILE 2);",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT parquet, ROW_GROUPS_PER_FILE 2);",
        "COPY a TO 'out' (FORMAT avro);",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT avro);",
        "COPY a TO 'out' (FORMAT delta);",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT delta);",
        "COPY a TO 'out' (FORMAT ICEBERG);",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT ICEBERG);",
        "COPY a TO 'out' (FORMAT 'iceberg');",
        "COPY (SELECT * FROM a) TO 'out' (FORMAT 'iceberg');",
        "PIVOT monthly_sales ON month USING SUM(amount) GROUP BY country;",
        "CREATE OR REPLACE TABLE installs AS PIVOT wide_sales ON days USING SUM(installs);",
        "UNPIVOT quarterly_report ON q1, q2, q3, q4 INTO NAME quarter VALUE amount;",
        "UNPIVOT sensor_readings ON temp, humidity, pressure;",
        "COPY ranking TO 'data/ranking.parquet' (FORMAT parquet, COMPRESSION zstd);",
        "COPY orders TO 'out/orders' (FORMAT parquet, PARTITION_BY (year, month), OVERWRITE_OR_IGNORE);",
        "COPY orders TO 'out/orders.parquet' (FORMAT parquet);",
        "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT true);",
        "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT);",
        "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false);",
        "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 0);",
        "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'false');",
        "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'FALSE');",
        "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'no');",
        "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'f');",
        "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 1);",
        "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 'true');",
        "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 'yes');",
        "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 't');",
        "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 'Y');",
        "COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES 0);",
        "COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES '1MB');",
        "COPY orders TO 'out/rgpf' (FORMAT parquet, ROW_GROUPS_PER_FILE 1);",
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, FILENAME_PATTERN 'part_{i}');",
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, FILE_EXTENSION 'pq');",
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, OVERWRITE_OR_IGNORE);",
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, ROW_GROUP_SIZE 100000);",
        "COPY orders TO 'build/orders' (FORMAT parquet, PARTITION_BY (year));",
        "COPY orders TO 'build/out' (FORMAT parquet, PARTITION_BY (year));",
        "COPY orders TO 'build/out' (FORMAT parquet, PER_THREAD_OUTPUT true);",
        "COPY orders TO 'build/out' (FORMAT parquet, FILE_SIZE_BYTES '1MB');",
        "COPY orders TO 'build/out' (FORMAT parquet, ROW_GROUPS_PER_FILE 1);",
        "COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false);",
        "COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 0);",
        "COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'false');",
        "COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'no');",
        "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year));",
        "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year, month));",
    ];

    /// The reading of `sql`, one of the steps above, from the recorded answers.
    pub(crate) fn read(sql: &str) -> Vec<super::Statement> {
        reading(sql).statements
    }

    /// [`read`], with the version that answered.
    pub(crate) fn reading(sql: &str) -> super::StepReading {
        super::read_step_with(&mut super::tests::Recorded::load(), sql)
            .unwrap_or_else(|e| panic!("reading {sql:?} was refused: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::duckdb_tokens::tokenize_with;

    /// Names the DuckDB 2.0 build the ignored tests ask. `ci.yml` points it at the v2.0.1 release CLI
    /// and sets it.
    const RECORD_ENV: &str = "ARC_DUCKDB_RECORD_BIN";

    /// What DuckDB v2.0.1 answered for the tree of each text the reader asked about, keyed
    /// by that text. The tokens of each step are the ones `crate::duckdb_tokens::recorded`
    /// holds, as the refusals' tests read them. The ignored test
    /// `the_recorded_answers_are_what_duckdb_answers` compares these with what the
    /// DuckDB `ARC_DUCKDB_RECORD_BIN` names answers now, and prints a fresh copy when they
    /// differ.
    const RECORDED: &str = r##"{"version":"v2.0.1",
"trees":{
"(SELECT * FROM c)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["c"]},"query_location":15,"query_location_length":1,"sample":null,"schema_name":"","table_name":"c","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":8,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"ALTER TABLE IF EXISTS s.t RENAME TO u":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"ALTER TABLE t ADD COLUMN w DOUBLE DEFAULT 0":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"ALTER VIEW u RENAME TO c":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"ALTER VIEW v RENAME TO w":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"ATTACH 'ducklake:dist/open.ducklake' AS open (DATA_PATH 'dist/', READ_ONLY)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"ATTACH 'local.duckdb' AS l":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"ATTACH IF NOT EXISTS 'https://host/db.duckdb' AS r (READ_ONLY)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"ATTACH OR REPLACE DATABASE 's3://b/k.duckdb' AS s":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CALL dbgen(sf = 1)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CALL ducklake_add_data_files('open', 'naics', 'dist/naics.parquet')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CALL pragma_version()":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CALL read_csv('https://example.com/a.csv')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COMMENT ON COLUMN keyed.amount IS 'role: measure'":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a WHERE x > 1) TO 'out.csv' (HEADER)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'e' WITH (PARTITION_BY (), PER_THREAD_OUTPUT 0)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT 'iceberg')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT ICEBERG)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT avro)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT csv, FILE_SIZE_BYTES '1GB')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT delta)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT parquet)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT parquet, PARTITION_BY (region))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (FORMAT parquet, ROW_GROUPS_PER_FILE 2)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (HEADER)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (PER_THREAD_OUTPUT false)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'out' (PER_THREAD_OUTPUT)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO 'parts' (FORMAT parquet, PARTITION_BY (region))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT * FROM a) TO out_csv":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY (SELECT 1) TO 'out.parquet'":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY FROM DATABASE a TO b":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT 'iceberg')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT ICEBERG)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT avro)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT csv, FILE_SIZE_BYTES '1GB')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT delta)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT parquet)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT parquet, PARTITION_BY (region))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (FORMAT parquet, ROW_GROUPS_PER_FILE 2)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (HEADER)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (PER_THREAD_OUTPUT false)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out' (PER_THREAD_OUTPUT)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY a TO 'out.csv' (HEADER)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'false')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'no')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 0)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/orders' (FORMAT parquet, PARTITION_BY (year))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/out' (FORMAT parquet, FILE_SIZE_BYTES '1MB')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/out' (FORMAT parquet, PARTITION_BY (year))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/out' (FORMAT parquet, PER_THREAD_OUTPUT true)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/out' (FORMAT parquet, ROW_GROUPS_PER_FILE 1)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year, month))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/o.parquet' (FORMAT parquet, FILENAME_PATTERN 'part_{i}')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/o.parquet' (FORMAT parquet, FILE_EXTENSION 'pq')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/o.parquet' (FORMAT parquet, OVERWRITE_OR_IGNORE)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/o.parquet' (FORMAT parquet, ROW_GROUP_SIZE 100000)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'FALSE')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'f')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'false')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 'no')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT 0)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/orders' (FORMAT parquet, PARTITION_BY (year, month), OVERWRITE_OR_IGNORE)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/orders.parquet' (FORMAT parquet)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 'Y')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 't')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 'true')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 'yes')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT 1)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT true)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/rgpf' (FORMAT parquet, ROW_GROUPS_PER_FILE 1)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES '1MB')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES 0)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY ranking TO 'data/ranking.parquet' (FORMAT parquet, COMPRESSION zstd)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY s.t (a) FROM 'in.csv' (HEADER)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY t FROM 'in.csv'":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY t FROM 'in.csv' (HEADER)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY t TO 'd' (FORMAT parquet, PARTITION_BY (a, b), PER_THREAD_OUTPUT false, FILE_SIZE_BYTES '1MB', HEADER)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY t TO 'it''s.csv'":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY t TO 's3://b/out.parquet'":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"COPY t TO out_csv":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE INDEX emp_dept ON emp (dept_id)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE INDEX idx ON a (x)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE MACRO m() AS 1":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE MACRO m(x) AS x * 2":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE OR REPLACE FUNCTION f(v) AS v + 1":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE OR REPLACE TABLE installs AS PIVOT wide_sales ON days USING SUM(installs)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE OR REPLACE TABLE installs AS WITH install_counts AS (SELECT category, name, days, installs FROM categories) PIVOT install_counts ON days USING SUM(installs)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE OR REPLACE TABLE t AS SELECT 1":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE OR REPLACE TEMP TABLE \"R \"\"x\"\"\" AS SELECT * FROM a":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE SCHEMA staging":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE SECRET probe (TYPE s3, KEY_ID 'x', SECRET 'y')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE SEQUENCE badge_numbers":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABL r AS SELECT 1":{"error":true,"error_message":"syntax error at or near \"TABL\"","error_subtype":"SYNTAX_ERROR","error_type":"parser","location":"[7,4]","position":"7"},
"CREATE TABLE IF NOT EXISTS db.s.r2 (a INT)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE Out AS SELECT * FROM \"MyTable\" JOIN Other USING (k)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE b AS SELECT * FROM read_xlsx('build/budget.xlsx')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE c AS SELECT * FROM read_csv('x.csv', sep := ',')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE c AS WITH a AS (SELECT * FROM raw) SELECT * FROM a":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE d AS SELECT * FROM read_csv('data/*.csv')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE e AS SELECT * FROM my_ext_fit(lower('Model'))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE f AS SELECT * FROM (PIVOT range(3) ON range USING count(*))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE g AS SELECT * FROM range(10)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE j AS SELECT * FROM read_json(['a.json', 'b.json'])":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE l AS SELECT * FROM my_ext_fit(['x', 'y'])":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE m AS SELECT * FROM mlpack_random_forest_train(\"X\", \"Y\", \"params\", \"model\")":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), 'model')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE p AS SELECT * FROM read_parquet('data/in.parquet')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE paths AS SELECT * FROM onager_pth_dijkstra((SELECT src, dst, w FROM edges))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE r AS PIVOT t JOIN u USING (k) ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE r AS PIVOT t ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE r AS SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE r AS SELECT * FROM a":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE r AS SELECT * FROM a JOIN b USING (k) WHERE x IN (SELECT x FROM c)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE r AS SELECT * FROM summary((SELECT src, dst FROM edges WHERE kind = 'road'))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE t AS\n  SELECT 2":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE t AS\r\nSELECT 2":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE t AS SELECT * FROM 'https://x.org/a.csv'":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE t AS SELECT * FROM a":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE t AS SELECT * FROM read_csv('s3://b/*.csv')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE t AS SELECT 1":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE t AS SELECT 1 AS x":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TABLE w AS SELECT * FROM recent(7 * 2)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TEMP TABLE wide AS SELECT * FROM (PIVOT crosstab ON region USING sum(n) GROUP BY product) ORDER BY product":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TEMPORARY VIEW w AS FROM c":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TYPE IF NOT EXISTS empty AS ENUM ()":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TYPE birds AS ENUM (SELECT v FROM inputs)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE TYPE mood AS ENUM ('ok', 'sad')":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE UNIQUE INDEX emp_id ON emp (id)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE VIEW v (x) AS SELECT * FROM b":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE VIEW v AS SELECT * FROM a":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"CREATE VIEW v AS WITH a AS (SELECT * FROM raw) PIVOT a ON k IN ('x', 'y') USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DELETE FROM t":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DELETE FROM t AS tgt USING (SELECT * FROM u) sub WHERE tgt.id = sub.id RETURNING *":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DELETE FROM t USING u WHERE t.k = u.k":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DELETE FROM t WHERE id IN (SELECT id FROM gone)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DETACH open":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP FUNCTION IF EXISTS f":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP INDEX IF EXISTS idx":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP MACRO IF EXISTS m":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP MACRO TABLE IF EXISTS tm":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP SCHEMA IF EXISTS s":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP SEQUENCE IF EXISTS seq":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP TABLE IF EXISTS open.naics, open.icd10cm CASCADE":{"error":true,"error_message":"Can only drop one object at a time","error_type":"not implemented"},
"DROP TEMPORARY SECRET IF EXISTS sec":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP TYPE IF EXISTS my_type":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"DROP VIEW IF EXISTS v":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"FORCE INSTALL spatial":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"FROM c":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["c"]},"query_location":5,"query_location_length":1,"sample":null,"schema_name":"","table_name":"c","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"INSERT INTO s.t AS x (a, b) SELECT * FROM a ON CONFLICT DO NOTHING RETURNING *":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT INTO t (SELECT * FROM c)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT INTO t (id, x) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET x = excluded.x":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT INTO t DEFAULT VALUES":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT INTO t SELECT * FROM a":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT INTO t SELECT * FROM a ON CONFLICT DO UPDATE SET x = excluded.x":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT INTO t VALUES (2)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT OR IGNORE INTO t BY NAME SELECT * FROM b RETURNING (SELECT 1 FROM z)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT OR REPLACE INTO t BY POSITION VALUES (1)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSERT OR REPLACE INTO t SELECT * FROM a":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"INSTALL mlpack FROM community":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"LOAD mlpack":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"MERGE INTO t AS tgt USING (SELECT * FROM s) src ON tgt.id = src.id WHEN MATCHED AND EXISTS (SELECT 1 FROM f) THEN UPDATE SET x = (SELECT max(y) FROM u) WHEN NOT MATCHED THEN INSERT (id, x) VALUES (src.id, (SELECT max(y) FROM v))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"MERGE INTO t USING s JOIN u ON s.id = u.id ON t.id = s.id WHEN MATCHED THEN DELETE":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET x = s.x WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.x)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"MERGE INTO t USING s USING (id) WHEN MATCHED THEN DELETE":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT 'p.csv' JOIN u USING (k) ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT 'p.csv' ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT (FROM t) JOIN u USING (k) ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT (SELECT * FROM a) ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT monthly_sales ON month USING SUM(amount) GROUP BY country":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT read_csv('p.csv') ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT t AS x JOIN u USING (k) ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT t AS x ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT t JOIN u USING (k) ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT t ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PIVOT_WIDER s.t ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"PRAGMA threads = 4":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"SELECT $$a;b$$":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"a;b"},"query_location":7,"query_location_length":7,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT 'a;b' AS s":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"s","class":"CONSTANT","literal":{"kind":"STRING","text":"a;b"},"query_location":7,"query_location_length":5,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT (SELECT max(d) FROM events)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":7,"query_location_length":27,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["events"]},"query_location":27,"query_location_length":6,"sample":null,"schema_name":"","table_name":"events","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["d"],"query_location":19,"query_location_length":1,"type":"COLUMN_REF"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"max","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["max"]},"query_location":15,"query_location_length":6,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":false,"join_type":"LEFT","left":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["t"]},"query_location":26,"query_location_length":1,"sample":null,"schema_name":"","table_name":"t","type":"BASE_TABLE"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":28,"query_location_length":26,"ranking_expression":null,"ref_type":"ASOF","right":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["u"]},"query_location":43,"query_location_length":1,"sample":null,"schema_name":"","table_name":"u","type":"BASE_TABLE"},"sample":null,"type":"JOIN","using_columns":["k"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":["a"],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":13,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM \"MyTable\" JOIN Other USING (k)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":false,"join_type":"INNER","left":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["MyTable"]},"query_location":14,"query_location_length":9,"sample":null,"schema_name":"","table_name":"MyTable","type":"BASE_TABLE"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":24,"query_location_length":20,"ranking_expression":null,"ref_type":"REGULAR","right":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["Other"]},"query_location":29,"query_location_length":5,"sample":null,"schema_name":"","table_name":"Other","type":"BASE_TABLE"},"sample":null,"type":"JOIN","using_columns":["k"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM 'https://x.org/a.csv'":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["https://x.org/a.csv"]},"query_location":14,"query_location_length":21,"sample":null,"schema_name":"","table_name":"https://x.org/a.csv","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM (PIVOT (SELECT * FROM a JOIN b USING (k)) ON c USING sum(v)) p JOIN (UNPIVOT m ON x, y INTO NAME n VALUE v) u USING (k)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"SELECT * FROM (PIVOT range(3) ON range USING count(*))":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"SELECT * FROM (SELECT * FROM (SELECT * FROM a JOIN b USING (k))) p JOIN (SELECT * FROM m) u USING (k)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":false,"join_type":"INNER","left":{"alias":"p","column_name_alias":[],"query_location":14,"query_location_length":50,"sample":null,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"query_location":29,"query_location_length":34,"sample":null,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":false,"join_type":"INNER","left":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":44,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":46,"query_location_length":16,"ranking_expression":null,"ref_type":"REGULAR","right":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["b"]},"query_location":51,"query_location_length":1,"sample":null,"schema_name":"","table_name":"b","type":"BASE_TABLE"},"sample":null,"type":"JOIN","using_columns":["k"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":37,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}},"type":"SUBQUERY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":22,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}},"type":"SUBQUERY"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":67,"query_location_length":34,"ranking_expression":null,"ref_type":"REGULAR","right":{"alias":"u","column_name_alias":[],"query_location":72,"query_location_length":17,"sample":null,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["m"]},"query_location":87,"query_location_length":1,"sample":null,"schema_name":"","table_name":"m","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":80,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}},"type":"SUBQUERY"},"sample":null,"type":"JOIN","using_columns":["k"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM (SELECT * FROM crosstab) ORDER BY product":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"query_location":14,"query_location_length":24,"sample":null,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["crosstab"]},"query_location":29,"query_location_length":8,"sample":null,"schema_name":"","table_name":"crosstab","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":22,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}},"type":"SUBQUERY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[{"orders":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["product"],"query_location":48,"query_location_length":7,"type":"COLUMN_REF"},"null_order":"ORDER_DEFAULT","type":"ORDER_DEFAULT"}],"type":"ORDER_MODIFIER"}],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM a":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM a JOIN b USING (k) WHERE x IN (SELECT x FROM c)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":false,"join_type":"INNER","left":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":16,"query_location_length":16,"ranking_expression":null,"ref_type":"REGULAR","right":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["b"]},"query_location":21,"query_location_length":1,"sample":null,"schema_name":"","table_name":"b","type":"BASE_TABLE"},"sample":null,"type":"JOIN","using_columns":["k"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":{"alias":"","child":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":39,"query_location_length":1,"type":"COLUMN_REF"},"class":"SUBQUERY","comparison_type":"COMPARE_EQUAL","query_location":44,"query_location_length":17,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["c"]},"query_location":59,"query_location_length":1,"sample":null,"schema_name":"","table_name":"c","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":52,"query_location_length":1,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"ANY","type":"SUBQUERY"}}}]},
"SELECT * FROM a JOIN other USING (k)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":false,"join_type":"INNER","left":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":16,"query_location_length":20,"ranking_expression":null,"ref_type":"REGULAR","right":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["other"]},"query_location":21,"query_location_length":5,"sample":null,"schema_name":"","table_name":"other","type":"BASE_TABLE"},"sample":null,"type":"JOIN","using_columns":["k"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM a WHERE x > 1":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":22,"query_location_length":1,"type":"COLUMN_REF"},"query_location":22,"query_location_length":5,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":26,"query_location_length":1,"type":"VALUE_CONSTANT"},"type":"COMPARE_GREATERTHAN"}}}]},
"SELECT * FROM b":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["b"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"b","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM dbgen(sf = 1)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["sf"],"query_location":20,"query_location_length":2,"type":"COLUMN_REF"},"query_location":20,"query_location_length":6,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":25,"query_location_length":1,"type":"VALUE_CONSTANT"},"type":"COMPARE_EQUAL"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"dbgen","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["dbgen"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":13,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM ducklake_add_data_files('open', 'naics', 'dist/naics.parquet')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"open"},"query_location":38,"query_location_length":6,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"naics"},"query_location":46,"query_location_length":7,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"dist/naics.parquet"},"query_location":55,"query_location_length":20,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"ducklake_add_data_files","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["ducklake_add_data_files"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":62,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM mlpack_random_forest_train(\"X\", \"Y\", \"params\", \"model\")":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["X"],"query_location":41,"query_location_length":3,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["Y"],"query_location":46,"query_location_length":3,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["params"],"query_location":51,"query_location_length":8,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["model"],"query_location":61,"query_location_length":7,"type":"COLUMN_REF"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"mlpack_random_forest_train","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["mlpack_random_forest_train"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":55,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM my_ext_fit((SELECT x, y FROM train), 'model')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":25,"query_location_length":24,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["train"]},"query_location":43,"query_location_length":5,"sample":null,"schema_name":"","table_name":"train","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":33,"query_location_length":1,"type":"COLUMN_REF"},{"alias":"","class":"COLUMN_REF","column_names":["y"],"query_location":36,"query_location_length":1,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"model"},"query_location":51,"query_location_length":7,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"my_ext_fit","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["my_ext_fit"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":45,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM my_ext_fit(['x', 'y'])":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"x"},"query_location":26,"query_location_length":3,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"y"},"query_location":31,"query_location_length":3,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"list_value","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["list_value"]},"query_location":25,"query_location_length":10,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"my_ext_fit","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["my_ext_fit"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":22,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM my_ext_fit(lower('Model'))":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"Model"},"query_location":31,"query_location_length":7,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"lower","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["lower"]},"query_location":25,"query_location_length":14,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"my_ext_fit","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["my_ext_fit"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":26,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM onager_pth_dijkstra((SELECT src FROM edges), directed := false), f(name := (SELECT 1)), g(1 IN (SELECT x FROM t)), h((SELECT 1) + 1)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":34,"query_location_length":23,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["edges"]},"query_location":51,"query_location_length":5,"sample":null,"schema_name":"","table_name":"edges","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["src"],"query_location":42,"query_location_length":3,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"name":""},{"expression":{"alias":"directed","class":"CONSTANT","literal":{"kind":"BOOLEAN","text":"false"},"query_location":71,"query_location_length":5,"type":"VALUE_CONSTANT"},"name":"directed"}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"onager_pth_dijkstra","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["onager_pth_dijkstra"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":63,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":18446744073709551615,"query_location_length":0,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"name","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":89,"query_location_length":10,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":97,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"name":"name"}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"f","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["f"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":79,"query_location_length":21,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":18446744073709551615,"query_location_length":0,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","child":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":104,"query_location_length":1,"type":"VALUE_CONSTANT"},"class":"SUBQUERY","comparison_type":"COMPARE_EQUAL","query_location":109,"query_location_length":17,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["t"]},"query_location":124,"query_location_length":1,"sample":null,"schema_name":"","table_name":"t","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":117,"query_location_length":1,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"ANY","type":"SUBQUERY"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"g","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["g"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":102,"query_location_length":25,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":9,"query_location_length":137,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":131,"query_location_length":10,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":139,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":144,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"+","is_legacy_function_call":false,"is_operator":true,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["+"]},"query_location":142,"query_location_length":0,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"h","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["h"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":129,"query_location_length":17,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM onager_pth_dijkstra((SELECT src, dst, w FROM edges))":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":34,"query_location_length":31,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["edges"]},"query_location":59,"query_location_length":5,"sample":null,"schema_name":"","table_name":"edges","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["src"],"query_location":42,"query_location_length":3,"type":"COLUMN_REF"},{"alias":"","class":"COLUMN_REF","column_names":["dst"],"query_location":47,"query_location_length":3,"type":"COLUMN_REF"},{"alias":"","class":"COLUMN_REF","column_names":["w"],"query_location":52,"query_location_length":1,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"onager_pth_dijkstra","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["onager_pth_dijkstra"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":52,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM pragma_version()":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"pragma_version","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["pragma_version"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":16,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM r":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["r"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"r","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM range(10)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"10"},"query_location":20,"query_location_length":2,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"range","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["range"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":9,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM range(3), read_csv('x.csv'), mlpack_random_forest_train(\"X\", \"Y\", \"params\", \"model\")":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"3"},"query_location":20,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"range","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["range"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":8,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":18446744073709551615,"query_location_length":0,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"x.csv"},"query_location":33,"query_location_length":7,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_csv","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_csv"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":24,"query_location_length":17,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":9,"query_location_length":89,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["X"],"query_location":70,"query_location_length":3,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["Y"],"query_location":75,"query_location_length":3,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["params"],"query_location":80,"query_location_length":8,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["model"],"query_location":90,"query_location_length":7,"type":"COLUMN_REF"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"mlpack_random_forest_train","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["mlpack_random_forest_train"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":43,"query_location_length":55,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM raw":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["raw"]},"query_location":14,"query_location_length":3,"sample":null,"schema_name":"","table_name":"raw","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_csv('data/*.csv')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"data/*.csv"},"query_location":23,"query_location_length":12,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_csv","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_csv"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":22,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_csv('https://example.com/a.csv')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"https://example.com/a.csv"},"query_location":23,"query_location_length":27,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_csv","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_csv"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":37,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_csv('s3://b/*.csv')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"s3://b/*.csv"},"query_location":23,"query_location_length":14,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_csv","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_csv"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":24,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_csv('x.csv', header = true, sep := ',', \"quote\" = 'q'), f(bare, 1 + 2, t.col, 1.5, NULL)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"x.csv"},"query_location":23,"query_location_length":7,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["header"],"query_location":32,"query_location_length":6,"type":"COLUMN_REF"},"query_location":32,"query_location_length":13,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"BOOLEAN","text":"true"},"query_location":41,"query_location_length":4,"type":"VALUE_CONSTANT"},"type":"COMPARE_EQUAL"},"name":""},{"expression":{"alias":"sep","class":"CONSTANT","literal":{"kind":"STRING","text":","},"query_location":54,"query_location_length":3,"type":"VALUE_CONSTANT"},"name":"sep"},{"expression":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["quote"],"query_location":59,"query_location_length":7,"type":"COLUMN_REF"},"query_location":59,"query_location_length":13,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"q"},"query_location":69,"query_location_length":3,"type":"VALUE_CONSTANT"},"type":"COMPARE_EQUAL"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_csv","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_csv"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":59,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":9,"query_location_length":98,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["bare"],"query_location":77,"query_location_length":4,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":83,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"2"},"query_location":87,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"+","is_legacy_function_call":false,"is_operator":true,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["+"]},"query_location":85,"query_location_length":0,"schema":"","type":"FUNCTION"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["t","col"],"query_location":90,"query_location_length":5,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"NUMERIC","text":"1.5"},"query_location":97,"query_location_length":3,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"NULL_LITERAL","text":""},"query_location":102,"query_location_length":4,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"f","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["f"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":75,"query_location_length":32,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_csv('x.csv', sep := ',')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"x.csv"},"query_location":23,"query_location_length":7,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"sep","class":"CONSTANT","literal":{"kind":"STRING","text":","},"query_location":39,"query_location_length":3,"type":"VALUE_CONSTANT"},"name":"sep"}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_csv","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_csv"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":29,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_json(['a.json', 'b.json'])":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"a.json"},"query_location":25,"query_location_length":8,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"b.json"},"query_location":35,"query_location_length":8,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"list_value","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["list_value"]},"query_location":24,"query_location_length":20,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_json","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_json"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":31,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_json(['a.json', 'b.json']), f(lower('X')), g(\"Q\" + 1)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"a.json"},"query_location":25,"query_location_length":8,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"b.json"},"query_location":35,"query_location_length":8,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"list_value","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["list_value"]},"query_location":24,"query_location_length":20,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_json","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_json"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":31,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":18446744073709551615,"query_location_length":0,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"X"},"query_location":55,"query_location_length":3,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"lower","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["lower"]},"query_location":49,"query_location_length":10,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"f","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["f"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":47,"query_location_length":13,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":9,"query_location_length":63,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["Q"],"query_location":64,"query_location_length":3,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":70,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"+","is_legacy_function_call":false,"is_operator":true,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["+"]},"query_location":68,"query_location_length":0,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"g","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["g"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":62,"query_location_length":10,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"sample":null,"type":"JOIN","using_columns":[]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_parquet('data/in.parquet')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"data/in.parquet"},"query_location":27,"query_location_length":17,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_parquet","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_parquet"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":31,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM read_xlsx('build/budget.xlsx')":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"build/budget.xlsx"},"query_location":24,"query_location_length":19,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"read_xlsx","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["read_xlsx"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":30,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM recent(7 * 2)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","arguments":[{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"7"},"query_location":21,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"2"},"query_location":25,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"*","is_legacy_function_call":false,"is_operator":true,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["*"]},"query_location":21,"query_location_length":5,"schema":"","type":"FUNCTION"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"recent","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["recent"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":13,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT * FROM summary((SELECT src, dst FROM edges WHERE kind = 'road'))":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","column_name_alias":[],"function":{"alias":"","arguments":[{"expression":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":22,"query_location_length":48,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["edges"]},"query_location":44,"query_location_length":5,"sample":null,"schema_name":"","table_name":"edges","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["src"],"query_location":30,"query_location_length":3,"type":"COLUMN_REF"},{"alias":"","class":"COLUMN_REF","column_names":["dst"],"query_location":35,"query_location_length":3,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["kind"],"query_location":56,"query_location_length":4,"type":"COLUMN_REF"},"query_location":56,"query_location_length":13,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"road"},"query_location":63,"query_location_length":6,"type":"VALUE_CONSTANT"},"type":"COMPARE_EQUAL"}}},"subquery_type":"SCALAR","type":"SUBQUERY"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"summary","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["summary"]},"query_location":18446744073709551615,"query_location_length":0,"schema":"","type":"FUNCTION"},"query_location":14,"query_location_length":57,"sample":null,"type":"TABLE_FUNCTION","with_ordinality":"WITHOUT_ORDINALITY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":7,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT 1":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3":{"error":false,"statements":[{"named_param_map":[],"node":{"children":[{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"n","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null},{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["r"]},"query_location":42,"query_location_length":1,"sample":null,"schema_name":"","table_name":"r","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["n"],"query_location":31,"query_location_length":1,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":35,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"+","is_legacy_function_call":false,"is_operator":true,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["+"]},"query_location":33,"query_location_length":0,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["n"],"query_location":50,"query_location_length":1,"type":"COLUMN_REF"},"query_location":50,"query_location_length":5,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"3"},"query_location":54,"query_location_length":1,"type":"VALUE_CONSTANT"},"type":"COMPARE_LESSTHAN"}}],"cte_map":{"map":[]},"left":null,"modifiers":[],"right":null,"setop_all":true,"setop_type":"UNION","type":"SET_OPERATION_NODE"}}]},
"SELECT 1 AS x":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"x","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT 1 FROM (SELECT * FROM u) sub WHERE tgt.id = sub.id":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"sub","column_name_alias":[],"query_location":14,"query_location_length":17,"sample":null,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["u"]},"query_location":29,"query_location_length":1,"sample":null,"schema_name":"","table_name":"u","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":22,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}},"type":"SUBQUERY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["tgt","id"],"query_location":42,"query_location_length":6,"type":"COLUMN_REF"},"query_location":42,"query_location_length":15,"right":{"alias":"","class":"COLUMN_REF","column_names":["sub","id"],"query_location":51,"query_location_length":6,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}}}]},
"SELECT 1 FROM s":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["s"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"s","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT 1 FROM s JOIN u ON s.id = u.id WHERE t.id = s.id":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","condition":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["s","id"],"query_location":26,"query_location_length":4,"type":"COLUMN_REF"},"query_location":26,"query_location_length":11,"right":{"alias":"","class":"COLUMN_REF","column_names":["u","id"],"query_location":33,"query_location_length":4,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"},"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":false,"join_type":"INNER","left":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["s"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"s","type":"BASE_TABLE"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":16,"query_location_length":21,"ranking_expression":null,"ref_type":"REGULAR","right":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["u"]},"query_location":21,"query_location_length":1,"sample":null,"schema_name":"","table_name":"u","type":"BASE_TABLE"},"sample":null,"type":"JOIN","using_columns":[]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["t","id"],"query_location":44,"query_location_length":4,"type":"COLUMN_REF"},"query_location":44,"query_location_length":11,"right":{"alias":"","class":"COLUMN_REF","column_names":["s","id"],"query_location":51,"query_location_length":4,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}}}]},
"SELECT 1 FROM u WHERE t.k = u.k":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["u"]},"query_location":14,"query_location_length":1,"sample":null,"schema_name":"","table_name":"u","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["t","k"],"query_location":22,"query_location_length":3,"type":"COLUMN_REF"},"query_location":22,"query_location_length":9,"right":{"alias":"","class":"COLUMN_REF","column_names":["u","k"],"query_location":28,"query_location_length":3,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}}}]},
"SELECT 1 WHERE id IN (SELECT id FROM gone)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":{"alias":"","child":{"alias":"","class":"COLUMN_REF","column_names":["id"],"query_location":15,"query_location_length":2,"type":"COLUMN_REF"},"class":"SUBQUERY","comparison_type":"COMPARE_EQUAL","query_location":21,"query_location_length":21,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["gone"]},"query_location":37,"query_location_length":4,"sample":null,"schema_name":"","table_name":"gone","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["id"],"query_location":29,"query_location_length":2,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"ANY","type":"SUBQUERY"}}}]},
"SELECT 2":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"2"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT 2 /* ; */":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"2"},"query_location":7,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT DATE '2026-01-01'":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","child":{"alias":"","class":"CONSTANT","literal":{"kind":"STRING","text":"2026-01-01"},"query_location":18446744073709551615,"query_location_length":0,"type":"VALUE_CONSTANT"},"class":"CAST","query_location":7,"query_location_length":17,"try_cast":false,"type":"OPERATOR_CAST","type_expr":{"alias":"","catalog":"","children":[],"class":"TYPE","qualified_name":{"path":["DATE"]},"query_location":7,"query_location_length":4,"schema":"","type":"TYPE","type_name":"DATE"}}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT EXISTS (SELECT 1 FROM f), x = (SELECT max(y) FROM u), (src.id, (SELECT max(y) FROM v)) FROM (SELECT * FROM s) src WHERE tgt.id = src.id":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"src","column_name_alias":[],"query_location":99,"query_location_length":17,"sample":null,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["s"]},"query_location":114,"query_location_length":1,"sample":null,"schema_name":"","table_name":"s","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":107,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}},"type":"SUBQUERY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":7,"query_location_length":24,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["f"]},"query_location":29,"query_location_length":1,"sample":null,"schema_name":"","table_name":"f","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":22,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"EXISTS","type":"SUBQUERY"},{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":33,"query_location_length":1,"type":"COLUMN_REF"},"query_location":33,"query_location_length":26,"right":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":37,"query_location_length":22,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["u"]},"query_location":57,"query_location_length":1,"sample":null,"schema_name":"","table_name":"u","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["y"],"query_location":49,"query_location_length":1,"type":"COLUMN_REF"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"max","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["max"]},"query_location":45,"query_location_length":6,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"type":"COMPARE_EQUAL"},{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["src","id"],"query_location":62,"query_location_length":6,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":70,"query_location_length":22,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["v"]},"query_location":90,"query_location_length":1,"sample":null,"schema_name":"","table_name":"v","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["y"],"query_location":82,"query_location_length":1,"type":"COLUMN_REF"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"max","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["max"]},"query_location":78,"query_location_length":6,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"row","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["row"]},"query_location":61,"query_location_length":32,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["tgt","id"],"query_location":127,"query_location_length":6,"type":"COLUMN_REF"},"query_location":127,"query_location_length":15,"right":{"alias":"","class":"COLUMN_REF","column_names":["src","id"],"query_location":136,"query_location_length":6,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}}}]},
"SELECT category, name, days, installs FROM categories":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["categories"]},"query_location":43,"query_location_length":10,"sample":null,"schema_name":"","table_name":"categories","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["category"],"query_location":7,"query_location_length":8,"type":"COLUMN_REF"},{"alias":"","class":"COLUMN_REF","column_names":["name"],"query_location":17,"query_location_length":4,"type":"COLUMN_REF"},{"alias":"","class":"COLUMN_REF","column_names":["days"],"query_location":23,"query_location_length":4,"type":"COLUMN_REF"},{"alias":"","class":"COLUMN_REF","column_names":["installs"],"query_location":29,"query_location_length":8,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT v FROM inputs":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["inputs"]},"query_location":14,"query_location_length":6,"sample":null,"schema_name":"","table_name":"inputs","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["v"],"query_location":7,"query_location_length":1,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT x = (SELECT max(y) FROM u) FROM s WHERE tgt.id = s.id":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["s"]},"query_location":39,"query_location_length":1,"sample":null,"schema_name":"","table_name":"s","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":7,"query_location_length":1,"type":"COLUMN_REF"},"query_location":7,"query_location_length":26,"right":{"alias":"","child":null,"class":"SUBQUERY","comparison_type":"INVALID","query_location":11,"query_location_length":22,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["u"]},"query_location":31,"query_location_length":1,"sample":null,"schema_name":"","table_name":"u","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["y"],"query_location":23,"query_location_length":1,"type":"COLUMN_REF"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"max","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["max"]},"query_location":19,"query_location_length":6,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"SCALAR","type":"SUBQUERY"},"type":"COMPARE_EQUAL"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["tgt","id"],"query_location":47,"query_location_length":6,"type":"COLUMN_REF"},"query_location":47,"query_location_length":13,"right":{"alias":"","class":"COLUMN_REF","column_names":["s","id"],"query_location":56,"query_location_length":4,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}}}]},
"SELECT x = 1 WHERE id IN (SELECT id FROM gone)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":7,"query_location_length":1,"type":"COLUMN_REF"},"query_location":7,"query_location_length":5,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":11,"query_location_length":1,"type":"VALUE_CONSTANT"},"type":"COMPARE_EQUAL"}],"type":"SELECT_NODE","where_clause":{"alias":"","child":{"alias":"","class":"COLUMN_REF","column_names":["id"],"query_location":19,"query_location_length":2,"type":"COLUMN_REF"},"class":"SUBQUERY","comparison_type":"COMPARE_EQUAL","query_location":25,"query_location_length":21,"subquery":{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["gone"]},"query_location":41,"query_location_length":4,"sample":null,"schema_name":"","table_name":"gone","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COLUMN_REF","column_names":["id"],"query_location":33,"query_location_length":2,"type":"COLUMN_REF"}],"type":"SELECT_NODE","where_clause":null}},"subquery_type":"ANY","type":"SUBQUERY"}}}]},
"SELECT x = 3":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":7,"query_location_length":1,"type":"COLUMN_REF"},"query_location":7,"query_location_length":5,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"3"},"query_location":11,"query_location_length":1,"type":"VALUE_CONSTANT"},"type":"COMPARE_EQUAL"}],"type":"SELECT_NODE","where_clause":null}}]},
"SELECT x = s.x FROM s WHERE t.id = s.id":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["s"]},"query_location":20,"query_location_length":1,"sample":null,"schema_name":"","table_name":"s","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":7,"query_location_length":1,"type":"COLUMN_REF"},"query_location":7,"query_location_length":7,"right":{"alias":"","class":"COLUMN_REF","column_names":["s","x"],"query_location":11,"query_location_length":3,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["t","id"],"query_location":28,"query_location_length":4,"type":"COLUMN_REF"},"query_location":28,"query_location_length":11,"right":{"alias":"","class":"COLUMN_REF","column_names":["s","id"],"query_location":35,"query_location_length":4,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}}}]},
"SELECT x = s.x, (s.id, s.x) FROM s WHERE t.id = s.id":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["s"]},"query_location":33,"query_location_length":1,"sample":null,"schema_name":"","table_name":"s","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["x"],"query_location":7,"query_location_length":1,"type":"COLUMN_REF"},"query_location":7,"query_location_length":7,"right":{"alias":"","class":"COLUMN_REF","column_names":["s","x"],"query_location":11,"query_location_length":3,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"},{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["s","id"],"query_location":17,"query_location_length":4,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"COLUMN_REF","column_names":["s","x"],"query_location":23,"query_location_length":3,"type":"COLUMN_REF"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"row","is_legacy_function_call":false,"is_operator":false,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["row"]},"query_location":16,"query_location_length":11,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["t","id"],"query_location":41,"query_location_length":4,"type":"COLUMN_REF"},"query_location":41,"query_location_length":11,"right":{"alias":"","class":"COLUMN_REF","column_names":["s","id"],"query_location":48,"query_location_length":4,"type":"COLUMN_REF"},"type":"COMPARE_EQUAL"}}}]},
"SET VARIABLE cutoff = DATE '2026-01-01'":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"SET VARIABLE m = (SELECT max(d) FROM events)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"SET threads TO 4":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"SUMMARIZE t":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","catalog_name":"","qualified_name":{"path":[]},"query":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["t"]},"query_location":18446744073709551615,"query_location_length":0,"sample":null,"schema_name":"","table_name":"t","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null},"query_location":18446744073709551615,"query_location_length":0,"sample":null,"schema_name":"","show_type":"SUMMARY","table_name":"","type":"SHOW_REF"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"UNPIVOT quarterly_report ON q1, q2, q3, q4 INTO NAME quarter VALUE amount":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"aggregates":[],"alias":"","column_name_alias":[],"groups":[],"include_nulls":false,"pivots":[{"entries":[{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["q1"],"query_location":28,"query_location_length":2,"type":"COLUMN_REF"},"values":[]},{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["q2"],"query_location":32,"query_location_length":2,"type":"COLUMN_REF"},"values":[]},{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["q3"],"query_location":36,"query_location_length":2,"type":"COLUMN_REF"},"values":[]},{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["q4"],"query_location":40,"query_location_length":2,"type":"COLUMN_REF"},"values":[]}],"pivot_enum":"","pivot_expressions":[],"unpivot_names":["quarter"]}],"query_location":18446744073709551615,"query_location_length":0,"sample":null,"source":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["quarterly_report"]},"query_location":8,"query_location_length":16,"sample":null,"schema_name":"","table_name":"quarterly_report","type":"BASE_TABLE"},"type":"PIVOT","unpivot_names":["amount"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"UNPIVOT sensor_readings ON temp, humidity, pressure":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"aggregates":[],"alias":"","column_name_alias":[],"groups":[],"include_nulls":false,"pivots":[{"entries":[{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["temp"],"query_location":27,"query_location_length":4,"type":"COLUMN_REF"},"values":[]},{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["humidity"],"query_location":33,"query_location_length":8,"type":"COLUMN_REF"},"values":[]},{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["pressure"],"query_location":43,"query_location_length":8,"type":"COLUMN_REF"},"values":[]}],"pivot_enum":"","pivot_expressions":[],"unpivot_names":["name"]}],"query_location":18446744073709551615,"query_location_length":0,"sample":null,"source":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["sensor_readings"]},"query_location":8,"query_location_length":15,"sample":null,"schema_name":"","table_name":"sensor_readings","type":"BASE_TABLE"},"type":"PIVOT","unpivot_names":["value"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"UNPIVOT u ON a, b INTO NAME n VALUE v":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"aggregates":[],"alias":"","column_name_alias":[],"groups":[],"include_nulls":false,"pivots":[{"entries":[{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["a"],"query_location":13,"query_location_length":1,"type":"COLUMN_REF"},"values":[]},{"alias":"","star_expr":{"alias":"","class":"COLUMN_REF","column_names":["b"],"query_location":16,"query_location_length":1,"type":"COLUMN_REF"},"values":[]}],"pivot_enum":"","pivot_expressions":[],"unpivot_names":["n"]}],"query_location":18446744073709551615,"query_location_length":0,"sample":null,"source":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["u"]},"query_location":8,"query_location_length":1,"sample":null,"schema_name":"","table_name":"u","type":"BASE_TABLE"},"type":"PIVOT","unpivot_names":["v"]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"UPDATE t AS tgt SET x = (SELECT max(y) FROM u) FROM s WHERE tgt.id = s.id":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"UPDATE t SET x = 1 WHERE id IN (SELECT id FROM gone) RETURNING *":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"UPDATE t SET x = 3":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"UPDATE t SET x = s.x FROM s WHERE t.id = s.id":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"VALUES (1)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"valueslist","expected_names":[],"expected_types":[],"query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EXPRESSION_LIST","values":[[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":8,"query_location_length":1,"type":"VALUE_CONSTANT"}]]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"VALUES (1, 2)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"valueslist","expected_names":[],"expected_types":[],"query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EXPRESSION_LIST","values":[[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":8,"query_location_length":1,"type":"VALUE_CONSTANT"},{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"2"},"query_location":11,"query_location_length":1,"type":"VALUE_CONSTANT"}]]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"VALUES (2)":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"valueslist","expected_names":[],"expected_types":[],"query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EXPRESSION_LIST","values":[[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"2"},"query_location":8,"query_location_length":1,"type":"VALUE_CONSTANT"}]]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"WITH C AS (SELECT 1) SELECT * FROM main.c, c":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[{"key":"C","value":{"aliases":[],"key_targets":[],"materialized":"CTE_MATERIALIZE_DEFAULT","payload_aggregates":[],"query_node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":18,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null}}}]},"from_table":{"alias":"","condition":null,"delim_flipped":false,"duplicate_eliminated_columns":[],"is_implicit":true,"join_type":"INNER","left":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["main","c"]},"query_location":35,"query_location_length":6,"sample":null,"schema_name":"main","table_name":"c","type":"BASE_TABLE"},"nearest_approx":false,"nearest_count":1,"nearest_order_type":"ASCENDING","query_location":30,"query_location_length":14,"ranking_expression":null,"ref_type":"CROSS","right":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["c"]},"query_location":43,"query_location_length":1,"sample":null,"schema_name":"","table_name":"c","type":"BASE_TABLE"},"sample":null,"type":"JOIN","using_columns":[]},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":28,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT * FROM r":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[{"key":"r","value":{"aliases":[],"key_targets":[],"materialized":"CTE_MATERIALIZE_DEFAULT","payload_aggregates":[],"query_node":{"aliases":[],"cte_map":{"map":[]},"cte_name":"r","key_targets":[],"left":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","query_location":18446744073709551615,"query_location_length":0,"sample":null,"type":"EMPTY"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"n","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":28,"query_location_length":1,"type":"VALUE_CONSTANT"}],"type":"SELECT_NODE","where_clause":null},"modifiers":[],"right":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["r"]},"query_location":63,"query_location_length":1,"sample":null,"schema_name":"","table_name":"r","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","arguments":[{"expression":{"alias":"","class":"COLUMN_REF","column_names":["n"],"query_location":52,"query_location_length":1,"type":"COLUMN_REF"},"name":""},{"expression":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"1"},"query_location":56,"query_location_length":1,"type":"VALUE_CONSTANT"},"name":""}],"catalog":"","class":"FUNCTION","distinct":false,"export_state":false,"filter":null,"function_name":"+","is_legacy_function_call":false,"is_operator":true,"order_bys":{"orders":[],"type":"ORDER_MODIFIER"},"qualified_name":{"path":["+"]},"query_location":54,"query_location_length":0,"schema":"","type":"FUNCTION"}],"type":"SELECT_NODE","where_clause":{"alias":"","class":"COMPARISON","left":{"alias":"","class":"COLUMN_REF","column_names":["n"],"query_location":71,"query_location_length":1,"type":"COLUMN_REF"},"query_location":71,"query_location_length":5,"right":{"alias":"","class":"CONSTANT","literal":{"kind":"INTEGER","text":"3"},"query_location":75,"query_location_length":1,"type":"VALUE_CONSTANT"},"type":"COMPARE_LESSTHAN"}},"type":"RECURSIVE_CTE_NODE","union_all":true}}}]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["r"]},"query_location":92,"query_location_length":1,"sample":null,"schema_name":"","table_name":"r","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":85,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3), b AS (SELECT * FROM r) PIVOT b ON n USING count(*)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"WITH a (x) AS NOT MATERIALIZED (SELECT * FROM raw) PIVOT a ON x USING count(*)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"WITH a AS (SELECT * FROM a) SELECT * FROM a":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[{"key":"a","value":{"aliases":[],"key_targets":[],"materialized":"CTE_MATERIALIZE_DEFAULT","payload_aggregates":[],"query_node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":25,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}}]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":42,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":35,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"WITH a AS (SELECT * FROM raw) PIVOT (SELECT * FROM a JOIN other USING (k)) ON c USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"WITH a AS (SELECT * FROM raw) PIVOT main.a ON k USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"WITH a AS (SELECT * FROM raw) SELECT * FROM a":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[{"key":"a","value":{"aliases":[],"key_targets":[],"materialized":"CTE_MATERIALIZE_DEFAULT","payload_aggregates":[],"query_node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["raw"]},"query_location":25,"query_location_length":3,"sample":null,"schema_name":"","table_name":"raw","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}}]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":44,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":37,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"WITH a AS (SELECT * FROM raw), b AS (SELECT * FROM a) PIVOT b ON k USING sum(v)":{"error":true,"error_message":"Only SELECT statements can be serialized to json!","error_type":"not implemented"},
"WITH c AS (SELECT * FROM a) SELECT * FROM c":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[{"key":"c","value":{"aliases":[],"key_targets":[],"materialized":"CTE_MATERIALIZE_DEFAULT","payload_aggregates":[],"query_node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["a"]},"query_location":25,"query_location_length":1,"sample":null,"schema_name":"","table_name":"a","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}}]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["c"]},"query_location":42,"query_location_length":1,"sample":null,"schema_name":"","table_name":"c","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":35,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"WITH x AS (SELECT * FROM y), y AS (SELECT * FROM x) SELECT * FROM y":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[{"key":"x","value":{"aliases":[],"key_targets":[],"materialized":"CTE_MATERIALIZE_DEFAULT","payload_aggregates":[],"query_node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["y"]},"query_location":25,"query_location_length":1,"sample":null,"schema_name":"","table_name":"y","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}},{"key":"y","value":{"aliases":[],"key_targets":[],"materialized":"CTE_MATERIALIZE_DEFAULT","payload_aggregates":[],"query_node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["x"]},"query_location":49,"query_location_length":1,"sample":null,"schema_name":"","table_name":"x","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":42,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}}]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["y"]},"query_location":66,"query_location_length":1,"sample":null,"schema_name":"","table_name":"y","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":59,"query_location_length":1,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]},
"tbl":{"error":false,"statements":[{"named_param_map":[],"node":{"aggregate_handling":"STANDARD_HANDLING","cte_map":{"map":[]},"from_table":{"alias":"","at_clause":null,"catalog_name":"","column_name_alias":[],"qualified_name":{"path":["tbl"]},"query_location":18446744073709551615,"query_location_length":0,"sample":null,"schema_name":"","table_name":"tbl","type":"BASE_TABLE"},"group_expressions":[],"group_sets":[],"having":null,"modifiers":[],"qualify":null,"sample":null,"select_list":[{"alias":"","class":"STAR","columns":false,"exclude_list":[],"expr":null,"qualified_exclude_list":[],"query_location":18446744073709551615,"query_location_length":0,"relation_name":"","rename_list":[],"replace_list":[],"type":"STAR"}],"type":"SELECT_NODE","where_clause":null}}]}}}"##;

    pub(super) struct Recorded {
        version: String,
        trees: BTreeMap<String, Value>,
    }

    impl Recorded {
        pub(super) fn load() -> Recorded {
            let all: Value = serde_json::from_str(RECORDED).expect("RECORDED is JSON");
            Recorded {
                version: all["version"].as_str().unwrap_or_default().to_string(),
                trees: serde_json::from_value(all["trees"].clone()).unwrap_or_default(),
            }
        }
    }

    impl Ask for Recorded {
        /// The recorded tokens, answered as from the version this holds.
        fn tokens(&mut self, file: &[u8]) -> Result<FileTokens, Refusal> {
            let version = self.version.clone();
            tokenize_with(file, &mut |texts| {
                let (_, tokens) = crate::duckdb_tokens::recorded::ask(texts)?;
                Ok((version.clone(), tokens))
            })
        }

        fn trees(&mut self, texts: &[String]) -> Result<Vec<Value>, Refusal> {
            let tree = |text: &String| {
                self.trees.get(text).cloned().unwrap_or_else(|| {
                    panic!(
                        "no recorded tree for {text:?}; record it with ARC_DUCKDB_RECORD_BIN set"
                    )
                })
            };
            Ok(texts.iter().map(tree).collect())
        }
    }

    /// The DuckDB `ARC_DUCKDB_RECORD_BIN` names. It prints the version it answered
    /// with, so a log says which build a test ran on.
    struct Live(Process);

    fn live() -> Live {
        let bin = std::env::var_os(RECORD_ENV).unwrap_or_else(|| {
            panic!(
                "{RECORD_ENV} must name a DuckDB 2.0 build: this test is #[ignore]d so an \
                 ordinary run skips it, and running it with --include-ignored says one is \
                 staged"
            )
        });
        Live(Process {
            program: DuckDbProgram::Told(bin.into()),
        })
    }

    impl Ask for Live {
        fn tokens(&mut self, file: &[u8]) -> Result<FileTokens, Refusal> {
            let tokens = self.0.tokens(file)?;
            eprintln!(
                "asked DuckDB {} at {}",
                tokens.version,
                self.0.program.display_name()
            );
            Ok(tokens)
        }

        fn trees(&mut self, texts: &[String]) -> Result<Vec<Value>, Refusal> {
            self.0.trees(texts)
        }
    }

    /// Keeps what another `Ask` answered, to be written into `RECORDED`.
    struct Recording<A> {
        inner: A,
        version: String,
        trees: BTreeMap<String, Value>,
    }

    impl<A: Ask> Ask for Recording<A> {
        fn tokens(&mut self, file: &[u8]) -> Result<FileTokens, Refusal> {
            let tokens = self.inner.tokens(file)?;
            self.version = tokens.version.clone();
            Ok(tokens)
        }

        fn trees(&mut self, texts: &[String]) -> Result<Vec<Value>, Refusal> {
            let trees = self.inner.trees(texts)?;
            for (text, tree) in texts.iter().zip(&trees) {
                self.trees.insert(text.clone(), tree.clone());
            }
            Ok(trees)
        }
    }

    impl<A> Recording<A> {
        /// `RECORDED`'s text: one line per tree, so a new capture diffs by the entry.
        fn fixture(&self) -> String {
            let trees: Vec<String> = self
                .trees
                .iter()
                .map(|(key, value)| format!("{}:{value}", Value::from(key.as_str())))
                .collect();
            format!(
                "{{\"version\":{},\n\"trees\":{{\n{}}}}}",
                Value::from(self.version.as_str()),
                trees.join(",\n"),
            )
        }
    }

    fn read(ask: &mut dyn Ask, sql: &str) -> Vec<Statement> {
        read_step_with(ask, sql)
            .unwrap_or_else(|e| panic!("reading {sql:?} was refused: {e}"))
            .statements
    }

    fn names(relations: &[Relation]) -> Vec<String> {
        relations.iter().map(ToString::to_string).collect()
    }

    /// A statement's form, reads and produces, for one assertion to compare.
    fn shape(statement: &Statement) -> (Form, Vec<String>, Vec<String>) {
        (
            statement.form.clone(),
            names(&statement.reads),
            names(&statement.produces),
        )
    }

    fn expect(form: Form, reads: &[&str], produces: &[&str]) -> (Form, Vec<String>, Vec<String>) {
        let owned = |list: &[&str]| list.iter().map(ToString::to_string).collect();
        (form, owned(reads), owned(produces))
    }

    fn arg(name: Option<&str>, value: ArgValue) -> Arg {
        Arg {
            name: name.map(str::to_string),
            value,
        }
    }

    fn create_table_as_reads_its_query_and_produces_its_table(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "CREATE TABLE r AS SELECT * FROM a JOIN b USING (k) WHERE x IN (SELECT x FROM c);",
        );
        assert_eq!(s.len(), 1, "one statement: {s:#?}");
        assert_eq!(
            shape(&s[0]),
            expect(Form::CreateTable, &["a", "b", "c"], &["r"]),
            "CREATE TABLE … AS reads each table of its query, the subquery's too, and \
             produces its table"
        );
    }

    fn a_with_name_is_not_read(ask: &mut dyn Ask) {
        let s = read(ask, "WITH c AS (SELECT * FROM a) SELECT * FROM c;");
        assert_eq!(
            shape(&s[0]),
            expect(Form::Query, &["a"], &[]),
            "the query reads the table its WITH reads, and not the WITH's own name"
        );
        assert_eq!(s[0].with, ["c"], "the WITH's name is the statement's own");
    }

    fn a_with_name_is_in_scope_where_duckdb_binds_it(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "WITH x AS (SELECT * FROM y), y AS (SELECT * FROM x) SELECT * FROM y;\n\
             WITH a AS (SELECT * FROM a) SELECT * FROM a;\n\
             WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) \
             SELECT * FROM r;\n\
             WITH C AS (SELECT 1) SELECT * FROM main.c, c;",
        );
        let reads: Vec<Vec<String>> = s.iter().map(|s| names(&s.reads)).collect();
        assert_eq!(
            reads,
            [vec!["y"], vec!["a"], vec![], vec!["main.c"]],
            "a WITH body names the table, not the WITH query, when the name is its own or \
             declared after it; a recursive one names itself; a name with a schema is a \
             table and a name is matched in any case"
        );
    }

    fn asof_summarize_and_pivot_are_read(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k);\n\
             SUMMARIZE t;\n\
             PIVOT t ON c USING sum(v);",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Query, &["t", "u"], &[]),
                expect(Form::Query, &["t"], &[]),
                expect(Form::Pivot, &["t"], &[]),
            ],
            "an ASOF join reads both sides; SUMMARIZE and PIVOT read their table"
        );
    }

    fn insert_view_and_copy_produce_what_they_write(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "INSERT INTO t SELECT * FROM a;\n\
             CREATE VIEW v AS SELECT * FROM a;\n\
             COPY (SELECT * FROM a WHERE x > 1) TO 'out.csv' (HEADER);\n\
             COPY a TO 'out.csv' (HEADER);\n\
             COPY t FROM 'in.csv';",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Insert, &["a"], &["t"]),
                expect(Form::CreateView, &["a"], &["v"]),
                expect(Form::Copy, &["a"], &["file 'out.csv'"]),
                expect(Form::Copy, &["a"], &["file 'out.csv'"]),
                expect(Form::Copy, &["file 'in.csv'"], &["t"]),
            ],
            "INSERT and CREATE VIEW produce their table; COPY … TO produces its file and \
             COPY … FROM reads it"
        );
    }

    fn setup_statements_read_and_produce_nothing(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "INSTALL mlpack FROM community; LOAD mlpack; \
             SET VARIABLE cutoff = DATE '2026-01-01'; PRAGMA threads = 4; \
             CREATE TABLE r AS SELECT * FROM a;",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::SetVariable, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::CreateTable, &["a"], &["r"]),
            ],
            "INSTALL, LOAD, SET VARIABLE to a constant and PRAGMA read and produce nothing"
        );
    }

    fn table_functions_are_calls_with_their_arguments(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "SELECT * FROM range(3), read_csv('x.csv'), \
             mlpack_random_forest_train(\"X\", \"Y\", \"params\", \"model\");",
        );
        assert_eq!(s[0].reads, [], "a table function is not a table read");
        let quoted = |name: &str| arg(None, ArgValue::QuotedIdentifier(name.to_string()));
        assert_eq!(
            s[0].calls,
            [
                TableCall {
                    function: "range".to_string(),
                    args: vec![arg(None, ArgValue::Number("3".to_string()))],
                },
                TableCall {
                    function: "read_csv".to_string(),
                    args: vec![arg(None, ArgValue::String("x.csv".to_string()))],
                },
                TableCall {
                    function: "mlpack_random_forest_train".to_string(),
                    args: vec![quoted("X"), quoted("Y"), quoted("params"), quoted("model")],
                },
            ],
            "each call holds its function's name and its arguments as written"
        );
    }

    fn named_and_other_arguments_are_told_apart(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "SELECT * FROM read_csv('x.csv', header = true, sep := ',', \"quote\" = 'q'), \
             f(bare, 1 + 2, t.col, 1.5, NULL);",
        );
        let expression = |text: &str| ArgValue::Expression {
            text: text.to_string(),
            quotes: false,
        };
        assert_eq!(
            s[0].calls[0].args,
            [
                arg(None, ArgValue::String("x.csv".to_string())),
                arg(Some("header"), expression("true")),
                arg(Some("sep"), ArgValue::String(",".to_string())),
                arg(Some("quote"), ArgValue::String("q".to_string())),
            ],
            "`name = value` and `name := value` pass a named parameter"
        );
        assert_eq!(
            s[0].calls[1].args,
            [
                arg(None, ArgValue::Identifier("bare".to_string())),
                arg(None, expression("1 + 2")),
                arg(None, expression("t.col")),
                arg(None, ArgValue::Number("1.5".to_string())),
                arg(None, expression("NULL")),
            ],
            "a bare name, an expression, a qualified name, a decimal and NULL"
        );
    }

    fn a_subquery_argument_is_a_query_and_no_other_expression_is(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "SELECT * FROM onager_pth_dijkstra((SELECT src FROM edges), directed := false), \
             f(name := (SELECT 1)), g(1 IN (SELECT x FROM t)), h((SELECT 1) + 1);",
        );
        let expression = |value: &ArgValue| matches!(value, ArgValue::Expression { .. });
        let calls = &s[0].calls;
        assert_eq!(
            calls[0].args[0],
            arg(None, ArgValue::Query),
            "a parenthesised subquery is a query"
        );
        assert!(
            expression(&calls[0].args[1].value),
            "the argument after it is told apart from it"
        );
        assert_eq!(
            calls[1].args,
            [arg(Some("name"), ArgValue::Query)],
            "a subquery passed by name is a query"
        );
        assert!(
            expression(&calls[2].args[0].value),
            "`IN (SELECT …)` is a subquery of another type, and an expression"
        );
        assert!(
            expression(&calls[3].args[0].value),
            "a subquery inside a sum is an expression that holds one"
        );
    }

    fn a_semicolon_in_a_string_or_comment_does_not_split(ask: &mut dyn Ask) {
        let s = read(ask, "SELECT 'a;b' AS s; -- c; d\nSELECT 2 /* ; */;");
        let texts: Vec<&str> = s.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            ["SELECT 'a;b' AS s", "SELECT 2 /* ; */"],
            "two statements, split at the `;` outside the string and the comments"
        );
    }

    fn comments_alone_are_no_statement_and_a_last_semicolon_is_optional(ask: &mut dyn Ask) {
        let s = read(ask, "-- nothing but a comment\n");
        assert_eq!(s, [], "a step of comments holds no statement");
        let s = read(ask, "SELECT * FROM a; /* trailing */\nSELECT * FROM b");
        let reads: Vec<Vec<String>> = s.iter().map(|s| names(&s.reads)).collect();
        assert_eq!(
            reads,
            [vec!["a"], vec!["b"]],
            "a comment after the last `;` is no statement, and text after it with no `;` is one"
        );
    }

    fn a_statement_duckdb_cannot_parse_keeps_duckdbs_message(ask: &mut dyn Ask) {
        let s = read(ask, "SELECT 1;\nCREATE TABL r AS SELECT 1;");
        assert_eq!(s.len(), 2, "two statements: {s:#?}");
        assert_eq!(
            (s[1].text.as_str(), s[1].line),
            ("CREATE TABL r AS SELECT 1", 2),
            "the statement, and the line it starts on"
        );
        assert_eq!(
            s[1].form,
            Form::NotParsed("syntax error at or near \"TABL\"".to_string()),
            "a statement DuckDB cannot parse holds DuckDB's own message, and the one before \
             it is read"
        );
        assert_eq!(s[0].form, Form::Query);
    }

    fn a_dot_command_is_no_statement_and_each_statement_knows_its_line(ask: &mut dyn Ask) {
        let s = read(
            ask,
            ".mode list\nSELECT * FROM a;\n\n# a note\nSELECT * FROM b;\n",
        );
        let read: Vec<(Vec<String>, usize)> = s.iter().map(|s| (names(&s.reads), s.line)).collect();
        assert_eq!(
            read,
            [(vec!["a".to_string()], 2), (vec!["b".to_string()], 5)],
            "the command line runs a `.` line and a `#` line as no SQL, and each statement \
             starts on the file line it is on"
        );
    }

    /// The file's text at each statement's byte range.
    fn slices<'a>(ask: &mut dyn Ask, file: &'a str) -> Vec<&'a str> {
        read(ask, file)
            .iter()
            .map(|s| {
                let (start, end) = s
                    .byte_range
                    .unwrap_or_else(|| panic!("no byte range for {s:?} in {file:?}"));
                &file[start..end]
            })
            .collect()
    }

    fn a_dollar_quoted_semicolon_does_not_split_the_ranges(ask: &mut dyn Ask) {
        assert_eq!(
            slices(ask, "SELECT $$a;b$$; CREATE TABLE t AS SELECT 1;"),
            ["SELECT $$a;b$$;", "CREATE TABLE t AS SELECT 1;"],
            "a range is the statement's text from its first word to its `;`, whole"
        );
    }

    fn ranges_skip_the_lines_the_command_line_drops(ask: &mut dyn Ask) {
        assert_eq!(
            slices(
                ask,
                ".mode list\n# a note\nSELECT 1;\n-- c\nCREATE TABLE t AS\n  SELECT 2\n"
            ),
            ["SELECT 1;", "CREATE TABLE t AS\n  SELECT 2"],
            "a dot command and a `#` line are no SQL, so no range starts in them; a comment \
             before a statement is not in its range; the last statement needs no `;`"
        );
    }

    fn ranges_in_a_crlf_file_keep_their_carriage_returns(ask: &mut dyn Ask) {
        assert_eq!(
            slices(ask, "SELECT 1;\r\nCREATE TABLE t AS\r\nSELECT 2;\r\n"),
            ["SELECT 1;", "CREATE TABLE t AS\r\nSELECT 2;"],
            "the ranges are bytes of the file, and a `\\r` inside a statement is in it"
        );
    }

    fn ranges_follow_a_byte_order_mark_and_unicode_spaces(ask: &mut dyn Ask) {
        assert_eq!(
            slices(ask, "\u{feff}SELECT 1;\nSELECT\u{a0}2\u{a0};\n"),
            ["SELECT 1;", "SELECT\u{a0}2\u{a0};"],
            "the parser reads a byte-order mark and a no-break space as one space each, and \
             the ranges are still the file's bytes, which are longer"
        );
    }

    fn inserts_are_framed_around_their_query(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "INSERT INTO s.t AS x (a, b) SELECT * FROM a ON CONFLICT DO NOTHING RETURNING *;\n\
             INSERT OR IGNORE INTO t BY NAME SELECT * FROM b RETURNING (SELECT 1 FROM z);\n\
             INSERT INTO t (SELECT * FROM c);\n\
             INSERT INTO t DEFAULT VALUES;\n\
             INSERT OR REPLACE INTO t BY POSITION VALUES (1);",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Insert, &["a"], &["s.t"]),
                expect(Form::Insert, &["b"], &["t"]),
                expect(Form::Insert, &["c"], &["t"]),
                expect(Form::Insert, &[], &["t"]),
                expect(Form::Insert, &[], &["t"]),
            ],
            "an INSERT reads its query, not its alias, columns, ON CONFLICT or RETURNING"
        );
    }

    fn creates_are_framed_around_their_query(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "CREATE OR REPLACE TEMP TABLE \"R \"\"x\"\"\" AS SELECT * FROM a;\n\
             CREATE TABLE IF NOT EXISTS db.s.r2 (a INT);\n\
             CREATE VIEW v (x) AS SELECT * FROM b;\n\
             CREATE TEMPORARY VIEW w AS FROM c;\n\
             CREATE MACRO m() AS 1;\n\
             CREATE INDEX idx ON a (x);",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::CreateTable, &["a"], &["R \"x\""]),
                expect(Form::CreateTable, &[], &["db.s.r2"]),
                expect(Form::CreateView, &["b"], &["v"]),
                expect(Form::CreateView, &["c"], &["w"]),
                expect(Form::NoData, &[], &[]),
                expect(Form::CreateIndex, &["a"], &[]),
            ],
            "CREATE TABLE and CREATE VIEW produce their name and read their query; \
             CREATE MACRO frames as no-data and CREATE INDEX tracks the indexed table"
        );
    }

    fn copies_are_framed_from_their_words(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "COPY s.t (a) FROM 'in.csv' (HEADER);\n\
             COPY t TO 'it''s.csv';\n\
             COPY FROM DATABASE a TO b;\n\
             COPY (SELECT * FROM a) TO out_csv;\n\
             COPY t TO out_csv;",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Copy, &["file 'in.csv'"], &["s.t"]),
                expect(Form::Copy, &["t"], &["file 'it's.csv'"]),
                expect(Form::Unread("COPY".to_string()), &[], &[]),
                expect(Form::Copy, &["a"], &[]),
                expect(Form::Copy, &["t"], &[]),
            ],
            "COPY reads or writes the file its string names; non-literal COPY TO still reads \
             its source and flags a file write; COPY FROM DATABASE stays unread"
        );
        assert!(!s[0].writes_file && s[0].file_destination.is_none());
        assert!(s[1].writes_file && s[1].file_destination.as_deref() == Some("it's.csv"));
        assert!(!s[2].writes_file && s[2].file_destination.is_none());
        assert!(s[3].writes_file && s[3].file_destination.is_none());
        assert!(s[4].writes_file && s[4].file_destination.is_none());
    }

    fn pivots_read_their_source(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "PIVOT (SELECT * FROM a) ON c USING sum(v);\n\
             PIVOT 'p.csv' ON c USING sum(v);\n\
             PIVOT_WIDER s.t ON c USING sum(v);\n\
             UNPIVOT u ON a, b INTO NAME n VALUE v;\n\
             PIVOT read_csv('p.csv') ON c USING sum(v);",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Pivot, &["a"], &[]),
                expect(Form::Pivot, &["file 'p.csv'"], &[]),
                expect(Form::Pivot, &["s.t"], &[]),
                expect(Form::Query, &["u"], &[]),
                expect(Form::Unread("PIVOT".to_string()), &[], &[]),
            ],
            "a PIVOT reads its query, file or table; DuckDB gives UNPIVOT a tree; a PIVOT of \
             a function call is unread"
        );
    }

    fn what_the_reader_cannot_frame_is_unread(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "SET VARIABLE m = (SELECT max(d) FROM events);\n\
             SET threads TO 4;\n\
             FORCE INSTALL spatial;\n\
             ALTER VIEW u RENAME TO c;\n\
             CREATE TABLE r AS PIVOT t ON c USING sum(v);\n\
             CREATE TABLE r AS PIVOT t JOIN u USING (k) ON c USING sum(v);",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::SetVariable, &["events"], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::Unread("ALTER".to_string()), &[], &[]),
                expect(Form::CreateTable, &["t"], &["r"]),
                expect(Form::Unread("CREATE".to_string()), &[], &["r"]),
            ],
            "SET VARIABLE reads what its value reads; a form the reader does not frame, or \
             a query DuckDB gives no tree for, is unread and keeps what its words made certain"
        );
    }

    fn a_pivot_whose_source_is_joined_is_unread(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "PIVOT t JOIN u USING (k) ON c USING sum(v);\n\
             PIVOT (FROM t) JOIN u USING (k) ON c USING sum(v);\n\
             PIVOT t AS x JOIN u USING (k) ON c USING sum(v);\n\
             PIVOT 'p.csv' JOIN u USING (k) ON c USING sum(v);\n\
             PIVOT t ON c USING sum(v);\n\
             PIVOT t AS x ON c USING sum(v);",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        let unread = || expect(Form::Unread("PIVOT".to_string()), &[], &[]);
        assert_eq!(
            shapes,
            [
                unread(),
                unread(),
                unread(),
                unread(),
                expect(Form::Pivot, &["t"], &[]),
                expect(Form::Pivot, &["t"], &[]),
            ],
            "a PIVOT whose source is joined to another relation is unread, not read as the \
             first relation alone; a PIVOT of one table, aliased or not, reads it"
        );
    }

    fn copy_to_options_are_read(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "COPY t TO 'd' (FORMAT parquet, PARTITION_BY (a, b), PER_THREAD_OUTPUT false, \
             FILE_SIZE_BYTES '1MB', HEADER);\n\
             COPY (SELECT * FROM a) TO 'e' WITH (PARTITION_BY (), PER_THREAD_OUTPUT 0);\n\
             COPY t FROM 'in.csv' (HEADER);",
        );
        let option = |name: &str, value: Option<ArgValue>| CopyOption {
            name: name.to_string(),
            value,
        };
        let word = |w: &str| Some(ArgValue::Identifier(w.to_string()));
        assert_eq!(
            s[0].options,
            [
                option("FORMAT", word("parquet")),
                option(
                    "PARTITION_BY",
                    Some(ArgValue::List(vec![
                        ArgValue::Identifier("a".to_string()),
                        ArgValue::Identifier("b".to_string()),
                    ])),
                ),
                option("PER_THREAD_OUTPUT", word("false")),
                option("FILE_SIZE_BYTES", Some(ArgValue::String("1MB".to_string()))),
                option("HEADER", None),
            ],
            "each option of a COPY … TO, with its value as written"
        );
        assert_eq!(
            s[1].options,
            [
                option("PARTITION_BY", Some(ArgValue::List(Vec::new()))),
                option("PER_THREAD_OUTPUT", Some(ArgValue::Number("0".to_string()))),
            ],
            "WITH before the options, and an empty list"
        );
        assert_eq!(s[2].options, [], "a COPY … FROM keeps no options");
    }

    fn lists_and_quoted_expressions_are_told_apart(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "SELECT * FROM read_json(['a.json', 'b.json']), f(lower('X')), g(\"Q\" + 1);",
        );
        let args: Vec<_> = s[0].calls.iter().map(|c| c.args.clone()).collect();
        let expression = |text: &str, quotes: bool| ArgValue::Expression {
            text: text.to_string(),
            quotes,
        };
        assert_eq!(
            args,
            [
                vec![arg(
                    None,
                    ArgValue::List(vec![
                        ArgValue::String("a.json".to_string()),
                        ArgValue::String("b.json".to_string()),
                    ]),
                )],
                vec![arg(None, expression("lower('X')", true))],
                vec![arg(None, expression("\"Q\" + 1", true))],
            ],
            "a list holds its values; an expression says whether it holds a string or a \
             quoted name"
        );
    }

    fn with_pivot_inside_create_table_reads_base_table_and_hides_cte(ask: &mut dyn Ask) {
        let s = read(ask, recorded_steps::WITH_PIVOT_CTAS);
        assert_eq!(s.len(), 1);
        assert_eq!(
            shape(&s[0]),
            expect(Form::CreateTable, &["categories"], &["installs"]),
            "CREATE TABLE ... AS WITH ... PIVOT reads the CTE's base table and hides the CTE"
        );
        assert_eq!(s[0].with, ["install_counts"]);

        let more = read(
            ask,
            "CREATE VIEW v AS WITH a AS (SELECT * FROM raw) PIVOT a ON k IN ('x', 'y') USING sum(v);\n\
             CREATE TABLE c AS WITH a AS (SELECT * FROM raw) SELECT * FROM a;",
        );
        assert_eq!(
            more.iter().map(shape).collect::<Vec<_>>(),
            [
                expect(Form::CreateView, &["raw"], &["v"]),
                expect(Form::CreateTable, &["raw"], &["c"]),
            ],
            "CREATE VIEW ... AS WITH ... PIVOT frames the pivot while WITH ... SELECT keeps \
             its single query"
        );
        assert_eq!(more[0].with, ["a"]);
        assert_eq!(more[1].with, ["a"]);
    }

    fn with_recursive_multi_cte_pivot_reads_only_base_tables(ask: &mut dyn Ask) {
        let s = read(ask, recorded_steps::WITH_MULTI_CTE_PIVOT);
        assert_eq!(s.len(), 1);
        assert_eq!(
            shape(&s[0]),
            expect(Form::Pivot, &["raw"], &[]),
            "multi-CTE WITH ... PIVOT hides both CTEs and reads only the base table"
        );
        assert_eq!(s[0].with, ["a", "b"]);

        let more = read(
            ask,
            "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3), \
             b AS (SELECT * FROM r) PIVOT b ON n USING count(*);\n\
             WITH a AS (SELECT * FROM raw) PIVOT (SELECT * FROM a JOIN other USING (k)) ON c USING sum(v);\n\
             WITH a (x) AS NOT MATERIALIZED (SELECT * FROM raw) PIVOT a ON x USING count(*);\n\
             WITH a AS (SELECT * FROM raw) PIVOT main.a ON k USING sum(v);",
        );
        assert_eq!(
            more.iter().map(shape).collect::<Vec<_>>(),
            [
                expect(Form::Pivot, &[], &[]),
                expect(Form::Pivot, &["raw", "other"], &[]),
                expect(Form::Pivot, &["raw"], &[]),
                expect(Form::Pivot, &["raw", "main.a"], &[]),
            ],
            "WITH RECURSIVE, parenthesised PIVOT subquery, column list + NOT MATERIALIZED, \
             and schema-qualified PIVOT target are all scoped as DuckDB binds them"
        );
        assert_eq!(more[0].with, ["r", "b"]);
        assert_eq!(more[1].with, ["a"]);
        assert_eq!(more[2].with, ["a"]);
        assert_eq!(more[3].with, ["a"]);
    }

    fn utility_and_ddl_forms_frame_without_fallback(ask: &mut dyn Ask) {
        let s = read(ask, recorded_steps::UTILITY_DDL);
        assert_eq!(s.len(), 5);
        for stmt in &s {
            assert_eq!(shape(stmt), expect(Form::NoData, &[], &[]), "{}", stmt.text);
            assert!(stmt.destroys.is_empty(), "{}", stmt.text);
        }
    }

    fn call_reads_what_its_function_reads_and_attach_reads_a_url(ask: &mut dyn Ask) {
        let s = read(ask, recorded_steps::CALL_AND_ATTACH);
        assert_eq!(
            s.iter().map(shape).collect::<Vec<_>>(),
            [
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &["file 'https://host/db.duckdb'"], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &["file 's3://b/k.duckdb'"], &[]),
            ]
        );
        assert_eq!(
            s[0].calls,
            [TableCall {
                function: "read_csv".to_string(),
                args: vec![Arg {
                    name: None,
                    value: ArgValue::String("https://example.com/a.csv".to_string()),
                }],
            }]
        );
        assert_eq!(
            s[1].calls,
            [TableCall {
                function: "pragma_version".to_string(),
                args: Vec::new(),
            }]
        );
        assert_eq!(s[2].calls.len(), 1);
        for stmt in &s[3..] {
            assert!(stmt.calls.is_empty(), "{}", stmt.text);
        }
    }

    fn drop_table_and_view_record_destroys_while_drop_macro_is_no_data(ask: &mut dyn Ask) {
        let drop_tables = read(ask, recorded_steps::DROP_TABLES_CASCADE);
        assert_eq!(drop_tables.len(), 1);
        assert_eq!(shape(&drop_tables[0]), expect(Form::Drop, &[], &[]));
        assert_eq!(
            names(&drop_tables[0].destroys),
            ["open.naics", "open.icd10cm"]
        );

        let drop_view = read(ask, recorded_steps::DROP_VIEW);
        assert_eq!(drop_view.len(), 1);
        assert_eq!(shape(&drop_view[0]), expect(Form::Drop, &[], &[]));
        assert_eq!(names(&drop_view[0].destroys), ["v"]);

        let drop_macro = read(ask, recorded_steps::DROP_MACRO);
        assert_eq!(drop_macro.len(), 1);
        assert_eq!(shape(&drop_macro[0]), expect(Form::NoData, &[], &[]));
        assert!(drop_macro[0].destroys.is_empty());

        let other_drops = read(
            ask,
            "DROP FUNCTION IF EXISTS f;\n\
             DROP INDEX IF EXISTS idx;\n\
             DROP SCHEMA IF EXISTS s;\n\
             DROP SEQUENCE IF EXISTS seq;\n\
             DROP TYPE IF EXISTS my_type;\n\
             DROP TEMPORARY SECRET IF EXISTS sec;\n\
             DROP MACRO TABLE IF EXISTS tm;",
        );
        assert_eq!(other_drops.len(), 7);
        for stmt in &other_drops {
            assert_eq!(shape(stmt), expect(Form::NoData, &[], &[]), "{}", stmt.text);
            assert!(stmt.destroys.is_empty(), "{}", stmt.text);
        }
    }

    /// The forms the proved operations use that the reader once left unread: objects that are no table or view, `ALTER TABLE`, `COMMENT ON`, and a query
    /// with a `PIVOT` inside it.
    fn the_forms_the_proved_operations_use_are_framed(ask: &mut dyn Ask) {
        let no_data = read(
            ask,
            "CREATE SCHEMA staging;\n\
             CREATE SECRET probe (TYPE s3, KEY_ID 'x', SECRET 'y');\n\
             CREATE SEQUENCE badge_numbers;\n\
             CREATE TYPE mood AS ENUM ('ok', 'sad');\n\
             CREATE INDEX emp_dept ON emp (dept_id);\n\
             CREATE UNIQUE INDEX emp_id ON emp (id);\n\
             COMMENT ON COLUMN keyed.amount IS 'role: measure';",
        );
        assert_eq!(no_data.len(), 7);
        assert_eq!(
            no_data.iter().map(shape).collect::<Vec<_>>(),
            [
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::NoData, &[], &[]),
                expect(Form::CreateIndex, &["emp"], &[]),
                expect(Form::CreateIndex, &["emp"], &[]),
                expect(Form::NoData, &[], &[]),
            ]
        );

        let labels_from_a_query = read(
            ask,
            "CREATE TYPE birds AS ENUM (SELECT v FROM inputs);\n\
             CREATE TYPE IF NOT EXISTS empty AS ENUM ();",
        );
        assert_eq!(
            labels_from_a_query.iter().map(shape).collect::<Vec<_>>(),
            [
                expect(Form::NoData, &["inputs"], &[]),
                expect(Form::NoData, &[], &[]),
            ],
            "an ENUM whose labels come from a query reads what the query reads"
        );

        let alter = read(
            ask,
            "ALTER TABLE t ADD COLUMN w DOUBLE DEFAULT 0;\n\
             ALTER TABLE IF EXISTS s.t RENAME TO u;\n\
             ALTER VIEW v RENAME TO w;",
        );
        assert_eq!(
            alter.iter().map(shape).collect::<Vec<_>>(),
            [
                expect(Form::Alter, &[], &["t"]),
                expect(Form::Alter, &[], &["s.t", "s.u"]),
                expect(Form::Unread("ALTER".to_string()), &[], &[]),
            ]
        );

        let nested = read(
            ask,
            "CREATE TEMP TABLE wide AS SELECT * FROM (PIVOT crosstab ON region USING sum(n) \
             GROUP BY product) ORDER BY product;\n\
             SELECT * FROM (PIVOT (SELECT * FROM a JOIN b USING (k)) ON c USING sum(v)) p \
             JOIN (UNPIVOT m ON x, y INTO NAME n VALUE v) u USING (k);\n\
             CREATE TABLE f AS SELECT * FROM (PIVOT range(3) ON range USING count(*));",
        );
        assert_eq!(
            nested.iter().map(shape).collect::<Vec<_>>(),
            [
                expect(Form::CreateTable, &["crosstab"], &["wide"]),
                expect(Form::Query, &["a", "b", "m"], &[]),
                expect(Form::Unread("CREATE".to_string()), &[], &["f"]),
            ],
            "a PIVOT inside a query reads its source; one over a function call stays unread"
        );
    }

    fn the_steps_introspect_reads_are_read(ask: &mut dyn Ask) {
        for (sql, first_word, reads, produces) in recorded_steps::ALL {
            let s = read(ask, sql);
            assert_eq!(s.len(), 1, "one statement in {sql:?}");
            let form = match first_word {
                "CREATE" => Form::CreateTable,
                "COPY" => Form::Copy,
                "QUERY" => Form::Query,
                _ => Form::Unread(first_word.to_string()),
            };
            assert_eq!(shape(&s[0]), expect(form, reads, produces), "{sql}");
        }
    }

    fn updates_are_framed_around_their_reads(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "UPDATE t SET x = s.x FROM s WHERE t.id = s.id;\n\
             UPDATE t AS tgt SET x = (SELECT max(y) FROM u) FROM s WHERE tgt.id = s.id;\n\
             UPDATE t SET x = 3;\n\
             UPDATE t SET x = 1 WHERE id IN (SELECT id FROM gone) RETURNING *;",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Update, &["s"], &["t"]),
                expect(Form::Update, &["u", "s"], &["t"]),
                expect(Form::Update, &[], &["t"]),
                expect(Form::Update, &["gone"], &["t"]),
            ],
            "UPDATE produces its target and reads its SET, FROM and WHERE"
        );
    }

    fn deletes_are_framed_around_their_reads(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "DELETE FROM t WHERE id IN (SELECT id FROM gone);\n\
             DELETE FROM t USING u WHERE t.k = u.k;\n\
             DELETE FROM t AS tgt USING (SELECT * FROM u) sub WHERE tgt.id = sub.id RETURNING *;\n\
             DELETE FROM t;",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Delete, &["gone"], &["t"]),
                expect(Form::Delete, &["u"], &["t"]),
                expect(Form::Delete, &["u"], &["t"]),
                expect(Form::Delete, &[], &["t"]),
            ],
            "DELETE produces its target and reads its USING and WHERE"
        );
    }

    fn merges_are_framed_around_their_reads(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "MERGE INTO t USING s ON t.id = s.id \
             WHEN MATCHED THEN UPDATE SET x = s.x \
             WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.x);\n\
             MERGE INTO t AS tgt USING (SELECT * FROM s) src ON tgt.id = src.id \
             WHEN MATCHED AND EXISTS (SELECT 1 FROM f) THEN UPDATE SET x = (SELECT max(y) FROM u) \
             WHEN NOT MATCHED THEN INSERT (id, x) VALUES (src.id, (SELECT max(y) FROM v));\n\
             MERGE INTO t USING s JOIN u ON s.id = u.id ON t.id = s.id WHEN MATCHED THEN DELETE;\n\
             MERGE INTO t USING s USING (id) WHEN MATCHED THEN DELETE;",
        );
        let shapes: Vec<_> = s.iter().map(shape).collect();
        assert_eq!(
            shapes,
            [
                expect(Form::Merge, &["s"], &["t"]),
                expect(Form::Merge, &["f", "u", "v", "s"], &["t"]),
                expect(Form::Merge, &["s", "u"], &["t"]),
                expect(Form::Merge, &["s"], &["t"]),
            ],
            "MERGE produces its target and reads its USING, ON and WHEN clauses"
        );
    }

    fn statements_introspect_splits_creates_and_changes_on(ask: &mut dyn Ask) {
        let s = read(
            ask,
            "CREATE TABLE t AS SELECT * FROM a;\n\
             CREATE OR REPLACE TABLE t AS SELECT 1;\n\
             COPY (SELECT 1) TO 'out.parquet';\n\
             INSERT INTO t SELECT * FROM a;\n\
             INSERT OR REPLACE INTO t SELECT * FROM a;\n\
             INSERT INTO t SELECT * FROM a ON CONFLICT DO UPDATE SET x = excluded.x;\n\
             INSERT INTO t (id, x) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET x = excluded.x;\n\
             CREATE VIEW v AS SELECT * FROM a;\n\
             COPY t FROM 'in.csv';\n\
             CREATE TABLE t AS SELECT 1 AS x; INSERT INTO t VALUES (2); UPDATE t SET x = 3;",
        );
        assert_eq!(s.len(), 12);
        assert_eq!(shape(&s[0]), expect(Form::CreateTable, &["a"], &["t"]));
        assert_eq!(shape(&s[1]), expect(Form::CreateTable, &[], &["t"]));
        assert_eq!(
            shape(&s[2]),
            expect(Form::Copy, &[], &["file 'out.parquet'"])
        );
        assert_eq!(shape(&s[3]), expect(Form::Insert, &["a"], &["t"]));
        assert_eq!(shape(&s[4]), expect(Form::Insert, &["a"], &["t"]));
        assert_eq!(shape(&s[5]), expect(Form::Insert, &["a"], &["t"]));
        assert_eq!(shape(&s[6]), expect(Form::Insert, &[], &["t"]));
        assert_eq!(shape(&s[7]), expect(Form::CreateView, &["a"], &["v"]));
        assert_eq!(shape(&s[8]), expect(Form::Copy, &["file 'in.csv'"], &["t"]));
        assert_eq!(shape(&s[9]), expect(Form::CreateTable, &[], &["t"]));
        assert_eq!(shape(&s[10]), expect(Form::Insert, &[], &["t"]));
        assert_eq!(shape(&s[11]), expect(Form::Update, &[], &["t"]));
    }

    fn the_steps_other_modules_tests_read_are_framed(ask: &mut dyn Ask) {
        for sql in recorded_steps::READ_ELSEWHERE {
            let s = read(ask, sql);
            assert_eq!(s.len(), 1, "one statement in {sql:?}");
            assert!(
                !matches!(s[0].form, Form::Unread(_) | Form::NoData),
                "{sql}: {:?}",
                s[0].form
            );
        }
    }

    /// Each check runs twice: from the recorded answers in every `cargo test`, and
    /// against the DuckDB `ARC_DUCKDB_RECORD_BIN` names when it is set.
    macro_rules! checks {
        ($($check:ident),* $(,)?) => {
            const CHECKS: &[(&str, fn(&mut dyn Ask))] = &[$((stringify!($check), $check)),*];

            mod recorded {
                $(
                    #[test]
                    fn $check() {
                        super::$check(&mut super::Recorded::load());
                    }
                )*
            }

            mod on_duckdb {
                $(
                    #[test]
                    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; \
                                ci.yml's test-duckdb-lineage job runs it on the v2.0.1 release CLI and passes \
                                --run-ignored all"]
                    fn $check() {
                        super::$check(&mut super::live());
                    }
                )*
            }
        };
    }

    checks!(
        create_table_as_reads_its_query_and_produces_its_table,
        a_with_name_is_not_read,
        a_with_name_is_in_scope_where_duckdb_binds_it,
        asof_summarize_and_pivot_are_read,
        insert_view_and_copy_produce_what_they_write,
        setup_statements_read_and_produce_nothing,
        table_functions_are_calls_with_their_arguments,
        named_and_other_arguments_are_told_apart,
        a_subquery_argument_is_a_query_and_no_other_expression_is,
        a_semicolon_in_a_string_or_comment_does_not_split,
        comments_alone_are_no_statement_and_a_last_semicolon_is_optional,
        a_statement_duckdb_cannot_parse_keeps_duckdbs_message,
        a_dot_command_is_no_statement_and_each_statement_knows_its_line,
        a_dollar_quoted_semicolon_does_not_split_the_ranges,
        ranges_skip_the_lines_the_command_line_drops,
        ranges_in_a_crlf_file_keep_their_carriage_returns,
        ranges_follow_a_byte_order_mark_and_unicode_spaces,
        inserts_are_framed_around_their_query,
        creates_are_framed_around_their_query,
        copies_are_framed_from_their_words,
        pivots_read_their_source,
        what_the_reader_cannot_frame_is_unread,
        a_pivot_whose_source_is_joined_is_unread,
        copy_to_options_are_read,
        lists_and_quoted_expressions_are_told_apart,
        with_pivot_inside_create_table_reads_base_table_and_hides_cte,
        with_recursive_multi_cte_pivot_reads_only_base_tables,
        utility_and_ddl_forms_frame_without_fallback,
        call_reads_what_its_function_reads_and_attach_reads_a_url,
        drop_table_and_view_record_destroys_while_drop_macro_is_no_data,
        the_steps_introspect_reads_are_read,
        updates_are_framed_around_their_reads,
        deletes_are_framed_around_their_reads,
        merges_are_framed_around_their_reads,
        statements_introspect_splits_creates_and_changes_on,
        the_steps_other_modules_tests_read_are_framed,
        the_forms_the_proved_operations_use_are_framed,
    );

    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's \
                test-duckdb-lineage job runs it on the v2.0.1 release CLI with --run-ignored all"]
    fn the_recorded_answers_are_what_duckdb_answers() {
        let mut recording = Recording {
            inner: live(),
            version: String::new(),
            trees: BTreeMap::new(),
        };
        for (name, check) in CHECKS {
            eprintln!("recording {name}");
            check(&mut recording);
        }
        let recorded = Recorded::load();
        if recorded.trees != recording.trees {
            eprintln!("--- RECORDED ---\n{}\n--- END ---", recording.fixture());
            panic!(
                "DuckDB {} answers differently from RECORDED ({}); the fresh answers \
                 are printed above",
                recording.version, recorded.version
            );
        }
    }

    /// A DuckDB before 2.0 has no `sql_tokenize`. The answer is the recorded one with a 1.x
    /// version, since the recorded answers are v2.0.1's. The rule is the one the
    /// refusals' tokens are held to, in `crate::duckdb_tokens`.
    #[test]
    fn a_duckdb_older_than_2_is_refused_naming_its_version() {
        let mut ask = Recorded::load();
        ask.version = "v1.5.6".to_string();
        let refusal = read_step_with(&mut ask, "WITH c AS (SELECT * FROM a) SELECT * FROM c;")
            .expect_err("a 1.x DuckDB is refused");
        let message = refusal.to_string();
        assert!(
            matches!(&refusal, Refusal::NotDuckDb2 { version } if version == "v1.5.6")
                && message.contains("v1.5.6")
                && message.contains("DuckDB 2.x"),
            "the refusal names the version found and says arc reads a 2.x: {message}"
        );
    }

    #[test]
    fn only_a_2_x_version_is_accepted() {
        for (version, accepted) in [
            ("v1.5.5", false),
            ("v2.0.0-alpha43569", true),
            ("2.1.0", true),
            ("v3.0.0", false),
            ("unknown", false),
        ] {
            let mut ask = Recorded::load();
            ask.version = version.to_string();
            let result = read_step_with(&mut ask, "WITH c AS (SELECT * FROM a) SELECT * FROM c;");
            assert_eq!(
                result.is_ok(),
                accepted,
                "version {version:?} accepted: {result:?}"
            );
        }
    }

    /// The reader hands DuckDB each text written in hex digits. The DuckDB
    /// `ARC_DUCKDB_RECORD_BIN` names reads it back: a quote, a `;`, a backslash, a comment, a `\r` before a `\n` and a
    /// line that would be a command to the DuckDB shell come back as the text sent.
    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's test-duckdb-lineage job \
                runs it on the v2.0.1 release CLI with --run-ignored all"]
    fn duckdb_reads_the_step_back_as_the_text_sent() {
        let text = "it's; a \\ b\r\n-- not a comment\r\n.quit\n''";
        let duckdb = live().0;
        let (answers, stderr) = duckdb
            .run(&format!("SELECT {} AS s;\n", hex_text(text)))
            .expect("the DuckDB named runs");
        assert_eq!(
            answers.first().map(|rows| &rows[0]["s"]),
            Some(&Value::from(text)),
            "DuckDB reads the literal back as the text sent; stderr: {stderr}"
        );
    }

    /// DuckDB 2.0's preview builds printed a warning they logged into the JSON on stdout,
    /// which then could not be read. This checks that the reader asks the DuckDB
    /// `ARC_DUCKDB_RECORD_BIN` names with logging off; the checks against a real DuckDB show what that buys.
    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's test-duckdb-lineage job \
                runs it on the v2.0.1 release CLI with --run-ignored all"]
    fn duckdb_is_asked_with_logging_off() {
        let duckdb = live().0;
        let (answers, stderr) = duckdb
            .run("SELECT current_setting('enable_logging')::BOOLEAN AS logging;\n")
            .expect("the DuckDB named runs");
        assert_eq!(
            answers.first().map(|rows| &rows[0]["logging"]),
            Some(&Value::from(false)),
            "the reader's script runs with logging off; stderr: {stderr}"
        );
    }

    /// A file with CRLF line ends, read by the DuckDB `ARC_DUCKDB_RECORD_BIN` names. Its tokens and its trees
    /// reach DuckDB with each `\r`, so each start and place DuckDB gives is a byte of the
    /// text arc holds: the string after the `\r\n` inside the first statement's literal
    /// is still read as a file, and the second statement starts on line 3.
    #[test]
    #[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's test-duckdb-lineage job \
                runs it on the v2.0.1 release CLI with --run-ignored all"]
    fn a_crlf_step_is_read_at_the_places_duckdb_gives() {
        let sql = "SELECT 'a\r\nb' AS s FROM 'data.csv';\r\nCREATE TABLE r AS SELECT * FROM t;\r\n";
        let reading = read_step(&live().0.program, sql).expect("the DuckDB named reads it");
        let s = reading.statements;
        assert_eq!(
            s.iter()
                .map(|s| (s.text.as_str(), s.line))
                .collect::<Vec<_>>(),
            [
                ("SELECT 'a\r\nb' AS s FROM 'data.csv'", 1),
                ("CREATE TABLE r AS SELECT * FROM t", 3),
            ],
            "each statement keeps its `\\r`, and starts on its own line"
        );
        assert_eq!(
            shape(&s[0]),
            expect(Form::Query, &["file 'data.csv'"], &[]),
            "the string DuckDB places after the `\\r\\n` is the one read as a file"
        );
        assert_eq!(shape(&s[1]), expect(Form::CreateTable, &["t"], &["r"]));
    }

    /// A DuckDB that answered the step's tokens and gives no tree for `SELECT 1` gives the
    /// reader nothing to read: the step is refused as unreadable, from the step's own question.
    #[test]
    fn a_duckdb_that_gives_no_tree_for_select_1_refuses_the_step() {
        let parser =
            serde_json::json!({"error": true, "error_type": "parser", "error_message": "p"});
        let not_implemented = serde_json::json!({"error": true, "error_type": "not implemented"});
        for (sentinel, reason) in [
            (parser, "no tree for `SELECT 1`: p"),
            (not_implemented, "no tree for `SELECT 1`"),
        ] {
            let refusal = read_step_with(
                &mut Scripted {
                    tokens: Ok(vec![token(0, "x")]),
                    trees: Ok(vec![
                        serde_json::json!({"error": true, "error_type": "not implemented"}),
                    ]),
                    sentinel: Some(sentinel),
                },
                "x",
            )
            .expect_err("no tree for SELECT 1 refuses");
            assert!(
                matches!(&refusal, Refusal::Unreadable(r) if r == reason),
                "expected {reason:?}, got {refusal:?}"
            );
        }
        // A step of no statement asks for no tree, so asks nothing of a DuckDB with none.
        let reading = read_step_with(
            &mut Scripted {
                tokens: Ok(vec![]),
                trees: Err(Refusal::Unreadable("asked".to_string())),
                sentinel: None,
            },
            "",
        )
        .expect("nothing to ask");
        assert!(reading.statements.is_empty());
    }

    /// A trees question that could not start or run the DuckDB that just gave the tokens
    /// is an unreadable answer for the step, which `arc run` refuses, not a missing DuckDB.
    #[test]
    fn a_trees_question_that_could_not_run_refuses_the_step() {
        for failed in [
            Refusal::NotStarted {
                program: "d".to_string(),
                reason: "gone".to_string(),
            },
            Refusal::NotRun {
                program: "d".to_string(),
                reason: "exit 1".to_string(),
            },
        ] {
            let refusal = read_step_with(
                &mut Scripted {
                    tokens: Ok(vec![token(0, "x")]),
                    trees: Err(failed),
                    sentinel: None,
                },
                "x",
            )
            .expect_err("refused");
            assert!(
                matches!(&refusal, Refusal::Unreadable(r) if r.starts_with("no trees: ")),
                "{refusal:?}"
            );
        }
    }

    #[test]
    fn a_program_that_prints_no_trees_is_refused() {
        let mut ask = Scripted {
            tokens: Ok(vec![token(0, "x")]),
            trees: Ok(vec![]),
            sentinel: None,
        };
        let refusal = read_step_with(&mut ask, "x").expect_err("no trees");
        assert!(
            matches!(&refusal, Refusal::Unreadable(r) if r.contains("0 answers for 2 texts")),
            "{refusal:?}"
        );
    }

    #[test]
    fn a_duckdb_that_cannot_be_run_is_named() {
        let refusal = read_step(
            &DuckDbProgram::Told("/nonexistent/duckdb".into()),
            "SELECT 1;",
        )
        .expect_err("no such program");
        assert!(
            matches!(&refusal, Refusal::NotStarted { program, reason }
                if program == "/nonexistent/duckdb" && reason.contains("No such file")),
            "the refusal names the program and why it did not run: {refusal:?}"
        );
    }

    /// A program that runs and prints no version is not a DuckDB.
    #[test]
    fn a_program_that_gives_no_version_is_refused() {
        let refusal =
            read_step(&DuckDbProgram::Told("true".into()), "SELECT 1;").expect_err("not a DuckDB");
        assert!(
            matches!(&refusal, Refusal::Unreadable(reason) if reason.contains("no version")),
            "the refusal says no version came back: {refusal:?}"
        );
    }

    /// A node DuckDB gives no name is neither a read nor a call.
    #[test]
    fn a_node_without_a_name_is_no_read_and_no_call() {
        let tree = serde_json::json!([
            {"type": "BASE_TABLE", "table_name": ""},
            {"type": "TABLE_FUNCTION", "function": {"arguments": []}},
        ]);
        let found = walk(&tree, "");
        assert!(
            found.reads.is_empty() && found.calls.is_empty(),
            "a nameless table or function is not read: {:?} {:?}",
            found.reads,
            found.calls
        );
    }

    /// Answers made by hand, for what DuckDB does not answer when asked well. The tree of
    /// `SELECT 1` the reader asks last is added to `trees` when they are given: the
    /// `sentinel` given, else the tree DuckDB gives.
    struct Scripted {
        tokens: Result<Vec<Token>, String>,
        trees: Result<Vec<Value>, Refusal>,
        sentinel: Option<Value>,
    }

    impl Ask for Scripted {
        fn tokens(&mut self, file: &[u8]) -> Result<FileTokens, Refusal> {
            let tokens = self.tokens.clone().map_err(Refusal::Unreadable)?;
            tokenize_with(file, &mut |texts| {
                Ok((
                    "v2.0.0".to_string(),
                    texts.iter().map(|_| tokens.clone()).collect(),
                ))
            })
        }

        fn trees(&mut self, texts: &[String]) -> Result<Vec<Value>, Refusal> {
            let mut trees = self.trees.clone()?;
            if texts.last().map(String::as_str) == Some(GIVES_A_TREE) && !trees.is_empty() {
                trees.push(
                    self.sentinel
                        .clone()
                        .unwrap_or_else(|| serde_json::json!({"error": false, "statements": []})),
                );
            }
            Ok(trees)
        }
    }

    fn token(start: usize, word: &str) -> Token {
        Token {
            start,
            token_type: "IDENTIFIER".to_string(),
            word: word.to_string(),
        }
    }

    #[test]
    fn an_answer_the_reader_cannot_read_refuses_the_step() {
        let tree = serde_json::json!({"error": false, "statements": []});
        let other =
            serde_json::json!({"error": true, "error_type": "binder", "error_message": "m"});
        let failed = Refusal::Unreadable("no trees: m".to_string());
        let x = || Ok(vec![token(0, "x")]);
        let cases = [
            (
                Err("Catalog Error".to_string()),
                Ok(vec![]),
                "Catalog Error",
            ),
            (Ok(vec![token(9, "x")]), Ok(vec![]), "byte 9"),
            (
                Ok(vec![token(9, "x"), token(10, ";")]),
                Ok(vec![]),
                "byte 9",
            ),
            (x(), Ok(vec![tree.clone(), tree]), "3 answers for 2 texts"),
            (x(), Ok(vec![other]), "binder: m"),
            (x(), Err(failed), "no trees: m"),
        ];
        for (tokens, trees, reason) in cases {
            let refusal = read_step_with(
                &mut Scripted {
                    tokens,
                    trees,
                    sentinel: None,
                },
                "x",
            )
            .expect_err("an unreadable answer refuses");
            assert!(
                matches!(&refusal, Refusal::Unreadable(r) if r.contains(reason)),
                "expected a refusal holding {reason:?}, got {refusal:?}"
            );
        }
    }

    /// Unclosed or single-character quote tokens in malformed SQL do not panic.
    #[test]
    fn dangling_quotes_do_not_panic() {
        for raw in ["\"", "\"unclosed", "'", "'unclosed"] {
            let tok = [token(0, raw)];
            let mut words = Words {
                tokens: &tok,
                text: raw,
                at: 0,
            };
            assert_eq!(words.ident(), None, "ident({raw:?})");
            words.at = 0;
            assert_eq!(words.string(), None, "string({raw:?})");
            assert_eq!(
                words.value(&tok),
                ArgValue::Expression {
                    text: raw.to_string(),
                    quotes: true,
                }
            );
        }

        let mut ok_ident_tok = [token(0, "\"a\"\"b\"")];
        let mut w_ident = Words {
            tokens: &ok_ident_tok,
            text: "\"a\"\"b\"",
            at: 0,
        };
        assert_eq!(w_ident.ident().as_deref(), Some("a\"b"));
        assert_eq!(
            w_ident.value(&ok_ident_tok),
            ArgValue::QuotedIdentifier("a\"b".to_string())
        );

        ok_ident_tok = [token(0, "'a''b'")];
        let mut w_str = Words {
            tokens: &ok_ident_tok,
            text: "'a''b'",
            at: 0,
        };
        assert_eq!(w_str.string().as_deref(), Some("a'b"));
        assert_eq!(
            w_str.value(&ok_ident_tok),
            ArgValue::String("a'b".to_string())
        );

        // Exercise framing paths directly on malformed SQL with a dangling quote token.
        let parser_err = serde_json::json!({
            "error": true,
            "error_type": "parser",
            "error_message": "unterminated quoted identifier"
        });
        let cases = [
            ("UPDATE \"", vec![token(0, "UPDATE"), token(7, "\"")]),
            (
                "DELETE FROM \"",
                vec![token(0, "DELETE"), token(7, "FROM"), token(12, "\"")],
            ),
            (
                "COPY (SELECT 1) TO '",
                vec![
                    token(0, "COPY"),
                    token(5, "("),
                    token(6, "SELECT"),
                    token(13, "1"),
                    token(14, ")"),
                    token(16, "TO"),
                    token(19, "'"),
                ],
            ),
        ];
        for (sql, tokens) in cases {
            let mut ask = Scripted {
                tokens: Ok(tokens),
                trees: Ok(vec![parser_err.clone()]),
                sentinel: None,
            };
            let reading = read_step_with(&mut ask, sql).expect("malformed quote does not fail");
            assert_eq!(reading.statements.len(), 1);
            assert!(matches!(reading.statements[0].form, Form::NotParsed(_)));
        }
    }

    /// Multi-CTE `WITH ... PIVOT` feeds every CTE query into the single `ask.trees` batch.
    #[test]
    fn with_pivot_asks_for_all_cte_trees_in_one_batch() {
        struct CountingAsk {
            inner: Recorded,
            tree_calls: usize,
        }
        impl Ask for CountingAsk {
            fn tokens(&mut self, file: &[u8]) -> Result<FileTokens, Refusal> {
                self.inner.tokens(file)
            }
            fn trees(&mut self, texts: &[String]) -> Result<Vec<Value>, Refusal> {
                self.tree_calls += 1;
                self.inner.trees(texts)
            }
        }
        let mut ask = CountingAsk {
            inner: Recorded::load(),
            tree_calls: 0,
        };
        let reading = read_step_with(&mut ask, recorded_steps::WITH_MULTI_CTE_PIVOT).expect("read");
        assert_eq!(
            ask.tree_calls, 1,
            "all CTE queries go in one ask.trees call"
        );
        assert_eq!(
            shape(&reading.statements[0]),
            expect(Form::Pivot, &["raw"], &[])
        );
    }

    /// `CREATE [OR REPLACE] EXTENSION REPOSITORY` and `DROP EXTENSION REPOSITORY` read and
    /// produce no tables.
    #[test]
    fn extension_repository_statements_frame_as_no_data() {
        let piece_of = |sql: &str| {
            let mut tokens = Vec::new();
            let mut at = 0;
            for word in sql.split_whitespace() {
                let start = sql[at..].find(word).unwrap() + at;
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: word.to_string(),
                });
                at = start + word.len();
            }
            Piece {
                text: sql.to_string(),
                tokens,
                line: 1,
                byte_range: Some((0, sql.len())),
            }
        };
        let create_stmt = piece_of(
            "CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX 'https://duckdb-extensions.query.farm'",
        );
        assert_eq!(frame(&create_stmt).form, Form::NoData);
        let drop_stmt = piece_of("DROP EXTENSION REPOSITORY query_farm");
        assert_eq!(frame(&drop_stmt).form, Form::NoData);
    }

    #[test]
    fn truncate_statements_frame_as_delete_producing_target() {
        let piece_of = |sql: &str| {
            let mut tokens = Vec::new();
            let mut at = 0;
            for word in sql.split_whitespace() {
                let start = sql[at..].find(word).unwrap() + at;
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: word.to_string(),
                });
                at = start + word.len();
            }
            Piece {
                text: sql.to_string(),
                tokens,
                line: 1,
                byte_range: Some((0, sql.len())),
            }
        };
        let f1 = frame(&piece_of("TRUNCATE TABLE scratch"));
        assert_eq!(f1.form, Form::Delete);
        assert_eq!(
            f1.produces,
            vec![Relation::Table(TableName {
                catalog: None,
                schema: None,
                name: "scratch".to_string(),
            })]
        );
        let f2 = frame(&piece_of("TRUNCATE scratch"));
        assert_eq!(f2.form, Form::Delete);
        assert_eq!(f2.produces, f1.produces);
    }

    #[test]
    fn recurring_cte_reference_is_treated_as_internal() {
        let with = vec!["reach".to_string()];
        let recurring_cte = serde_json::json!({
            "type": "BASE_TABLE",
            "catalog_name": "",
            "schema_name": "recurring",
            "table_name": "reach",
            "query_location": 0,
            "query_location_length": 15
        });
        assert!(base_table(&recurring_cte, "recurring.reach", &with).is_none());

        let other_schema = serde_json::json!({
            "type": "BASE_TABLE",
            "catalog_name": "",
            "schema_name": "main",
            "table_name": "reach",
            "query_location": 0,
            "query_location_length": 10
        });
        assert!(base_table(&other_schema, "main.reach", &with).is_some());

        let unknown_recurring = serde_json::json!({
            "type": "BASE_TABLE",
            "catalog_name": "",
            "schema_name": "recurring",
            "table_name": "other",
            "query_location": 0,
            "query_location_length": 15
        });
        assert!(base_table(&unknown_recurring, "recurring.other", &with).is_some());
    }

    #[test]
    fn load_prefixed_copy_to_frames_load_as_no_data_and_copy_with_target_and_options() {
        let piece_of = |sql: &str, words: &[&str]| {
            let mut tokens = Vec::new();
            let mut at = 0;
            for word in words {
                let start = sql[at..].find(word).unwrap() + at;
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: (*word).to_string(),
                });
                at = start + word.len();
            }
            Piece {
                text: sql.to_string(),
                tokens,
                line: 1,
                byte_range: Some((0, sql.len())),
            }
        };

        let load_parquet = piece_of("LOAD parquet", &["LOAD", "parquet"]);
        assert_eq!(frame(&load_parquet).form, Form::NoData);

        let load_httpfs = piece_of("LOAD httpfs", &["LOAD", "httpfs"]);
        assert_eq!(frame(&load_httpfs).form, Form::NoData);

        let copy_file = piece_of(
            "COPY orders TO 'exports/a.parquet' (FORMAT parquet)",
            &[
                "COPY",
                "orders",
                "TO",
                "'exports/a.parquet'",
                "(",
                "FORMAT",
                "parquet",
                ")",
            ],
        );
        let framed_file = frame(&copy_file);
        assert_eq!(framed_file.form, Form::Copy);
        assert_eq!(
            framed_file.produces,
            vec![Relation::File("exports/a.parquet".to_string())]
        );

        let copy_parts = piece_of(
            "COPY orders TO 'exports/parts' (FORMAT parquet, PARTITION_BY (region))",
            &[
                "COPY",
                "orders",
                "TO",
                "'exports/parts'",
                "(",
                "FORMAT",
                "parquet",
                ",",
                "PARTITION_BY",
                "(",
                "region",
                ")",
                ")",
            ],
        );
        let framed_parts = frame(&copy_parts);
        assert_eq!(framed_parts.form, Form::Copy);
        assert_eq!(
            framed_parts.produces,
            vec![Relation::File("exports/parts".to_string())]
        );
        assert!(
            framed_parts
                .options
                .iter()
                .any(|o| o.name.eq_ignore_ascii_case("PARTITION_BY")),
            "{:?}",
            framed_parts.options
        );

        let copy_url = piece_of(
            "COPY orders TO 's3://b/a.parquet' (FORMAT parquet)",
            &[
                "COPY",
                "orders",
                "TO",
                "'s3://b/a.parquet'",
                "(",
                "FORMAT",
                "parquet",
                ")",
            ],
        );
        let framed_url = frame(&copy_url);
        assert_eq!(framed_url.form, Form::Copy);
        assert_eq!(
            framed_url.produces,
            vec![Relation::File("s3://b/a.parquet".to_string())]
        );
    }

    /// Malformed COPY/PIVOT groups fail closed, and EXPORT DATABASE / EXPLAIN ANALYZE
    /// preserve their targets and analysis flags at the frame layer.
    #[test]
    fn malformed_copy_pivot_and_export_frames_fail_closed() {
        let piece_of = |sql: &str, words: &[&str]| {
            let mut tokens = Vec::new();
            let mut at = 0;
            for word in words {
                let start = sql[at..].find(word).unwrap() + at;
                tokens.push(Token {
                    start,
                    token_type: String::new(),
                    word: (*word).to_string(),
                });
                at = start + word.len();
            }
            Piece {
                text: sql.to_string(),
                tokens,
                line: 1,
                byte_range: Some((0, sql.len())),
            }
        };

        for (sql, words) in [
            ("COPY ) TO", &["COPY", ")", "TO"][..]),
            ("COPY ) TO 'x.csv'", &["COPY", ")", "TO", "'x.csv'"][..]),
            ("COPY (SELECT 1", &["COPY", "(", "SELECT", "1"][..]),
            (
                "COPY a.b.c.d TO 'x.csv'",
                &["COPY", "a", ".", "b", ".", "c", ".", "d", "TO", "'x.csv'"][..],
            ),
            ("PIVOT", &["PIVOT"][..]),
            ("PIVOT )", &["PIVOT", ")"][..]),
            (
                "PIVOT a.b.c.d ON col",
                &["PIVOT", "a", ".", "b", ".", "c", ".", "d", "ON", "col"][..],
            ),
            (
                "EXPLAIN (FORMAT ()",
                &["EXPLAIN", "(", "FORMAT", "(", ")"][..],
            ),
        ] {
            let piece = piece_of(sql, words);
            let framed = frame(&piece);
            assert!(
                matches!(framed.form, Form::Unread(_)),
                "{sql}: expected Unread, got {:?}",
                framed.form
            );
        }

        let unclosed_copy_opt = piece_of(
            "COPY t TO 'x.csv' (PARTITION_BY (a, b",
            &[
                "COPY",
                "t",
                "TO",
                "'x.csv'",
                "(",
                "PARTITION_BY",
                "(",
                "a",
                ",",
                "b",
            ],
        );
        let framed_unclosed_opt = frame(&unclosed_copy_opt);
        assert_eq!(framed_unclosed_opt.form, Form::Copy);
        assert!(
            framed_unclosed_opt.options.is_empty(),
            "unclosed nested COPY option list must not record a truncated option: {:?}",
            framed_unclosed_opt.options
        );

        let explain_off = piece_of(
            "EXPLAIN (ANALYZE off) COPY orders TO 'out.csv'",
            &[
                "EXPLAIN",
                "(",
                "ANALYZE",
                "off",
                ")",
                "COPY",
                "orders",
                "TO",
                "'out.csv'",
            ],
        );
        let framed_off = frame(&explain_off);
        assert_eq!(framed_off.form, Form::NoData);
        assert!(framed_off.session_only);
        assert!(!framed_off.writes_file);

        let export_named = piece_of(
            "EXPORT DATABASE archive TO 'build/out'",
            &["EXPORT", "DATABASE", "archive", "TO", "'build/out'"],
        );
        let framed_named = frame(&export_named);
        assert_eq!(framed_named.form, Form::ExportDatabase);
        assert_eq!(framed_named.export_database.as_deref(), Some("archive"));
        assert_eq!(framed_named.file_destination.as_deref(), Some("build/out"));

        let export_expr = piece_of(
            "EXPORT DATABASE dir_var",
            &["EXPORT", "DATABASE", "dir_var"],
        );
        let framed_expr = frame(&export_expr);
        assert_eq!(framed_expr.form, Form::ExportDatabase);
        assert!(framed_expr.writes_file);
        assert_eq!(framed_expr.export_database, None);
        assert_eq!(framed_expr.file_destination, None);

        let explain_analyze = piece_of(
            "EXPLAIN ANALYZE COPY orders TO 'out.csv'",
            &["EXPLAIN", "ANALYZE", "COPY", "orders", "TO", "'out.csv'"],
        );
        let framed_explain = frame(&explain_analyze);
        assert_eq!(framed_explain.form, Form::Copy);
        assert!(framed_explain.explained);
        assert!(framed_explain.writes_file);
        assert_eq!(framed_explain.file_destination.as_deref(), Some("out.csv"));
    }

    /// The reader takes nothing from the parser arc reads other steps with.
    #[test]
    fn the_reader_uses_nothing_of_the_other_parser() {
        let source = include_str!("duckdb_lineage.rs");
        assert!(
            !source.contains(concat!("sql", "parser")),
            "src/duckdb_lineage.rs names the other parser"
        );
    }
}
