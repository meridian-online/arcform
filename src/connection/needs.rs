//! Which connections a SQL step, check, measure, or hook actually uses, and the filtered
//! session prelude that attaches only those.
//!
//! When arc can read a SQL file, it attaches only the connections whose name appears in the
//! SQL (as a word, inside a string or out) or is reached through a view or macro in the
//! Protocol's database or an earlier step's SQL. When arc cannot read the SQL fully
//! (unreadable answer, unread statements, or an unread table function such as `query(...)`
//! over an assembled string), it falls back to attaching every declared connection.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;

use super::{
    ConnectionPrelude, ConnectionType, IMPLICIT_ENGINE_ALIAS, PreludeOptions, connection_prelude,
    resolved_step_connection,
};
use crate::error::Result;
use crate::introspect::{ReadBy, StepSql, next_piece, statement_byte_ranges};
use crate::manifest::{Manifest, Step};

/// Sentinel recorded in [`Definitions`] when a view's or macro's own SQL runs dynamic SQL
/// (`query(...)` or `json_execute_serialized_sql(...)`), so anything naming that view or
/// macro attaches every declared connection. Cannot collide with a connection name.
const DYNAMIC_SENTINEL: &str = "*";

/// Which connections a step, check, measure, hook, or run needs attached.
/// Every connection name is lowercased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Needs {
    /// Arc could not read the SQL fully, so every connection must be attached.
    All,
    /// Only these named connections (lowercased; may include [`IMPLICIT_ENGINE_ALIAS`]).
    Only(BTreeSet<String>),
}

impl Needs {
    /// No connections needed.
    pub(crate) fn none() -> Self {
        Self::Only(BTreeSet::new())
    }

    /// Whether no connection is needed at all.
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Only(set) if set.is_empty())
    }

    /// Whether `name` (matched case-insensitively) is included in these needs.
    pub(crate) fn includes(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(set) => set.contains(&name.to_ascii_lowercase()),
        }
    }

    /// Merge `other` into `self`: `All` absorbs anything; `Only` takes the union.
    pub(crate) fn merge(&mut self, other: Self) {
        match (&mut *self, other) {
            (Self::All, _) => {}
            (_, Self::All) => *self = Self::All,
            (Self::Only(a), Self::Only(b)) => a.extend(b),
        }
    }

    /// Add one connection name (lowercased) when not already `All`.
    pub(crate) fn insert(&mut self, name: &str) {
        if let Self::Only(set) = self {
            set.insert(name.to_ascii_lowercase());
        }
    }
}

/// Each persistent view or macro known in the Protocol's database or created by an earlier
/// step's SQL, mapped from its lowercased name to the lowercased connection names (and any
/// other view/macro names, or [`DYNAMIC_SENTINEL`]) its body names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Definitions(pub BTreeMap<String, BTreeSet<String>>);

impl Definitions {
    /// Load every non-internal persistent view and macro currently stored in the Protocol's
    /// DuckDB file at `db_path`. Returns an empty map when the database file does not exist
    /// yet or cannot be opened (for example in unit tests without a real DuckDB file on disk).
    pub(crate) fn from_database(db_path: &Path, conn_names: &BTreeSet<String>) -> Self {
        if !db_path.exists() {
            return Self::default();
        }
        let Ok(config) = duckdb::Config::default().access_mode(duckdb::AccessMode::ReadOnly) else {
            return Self::default();
        };
        let Ok(conn) = crate::scratch_duckdb::open_with_flags(db_path, config) else {
            return Self::default();
        };
        let mut raw: Vec<(String, String)> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT view_name, sql FROM duckdb_views() WHERE NOT internal AND sql IS NOT NULL",
        ) && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                raw.push((row.0.to_ascii_lowercase(), row.1));
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT function_name, macro_definition FROM duckdb_functions() \
             WHERE NOT internal AND macro_definition IS NOT NULL",
        ) && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                raw.push((row.0.to_ascii_lowercase(), row.1));
            }
        }
        drop(conn);
        Self::from_raw_entries(raw, conn_names)
    }

    /// Build [`Definitions`] from `(name, body_sql)` pairs (lowercased names) against
    /// `conn_names`, retaining both direct connection references and references to other
    /// known definitions so [`needed`] can follow chains of views and macros.
    fn from_raw_entries(entries: Vec<(String, String)>, conn_names: &BTreeSet<String>) -> Self {
        let def_names: BTreeSet<String> = entries.iter().map(|(n, _)| n.clone()).collect();
        let mut defs = Definitions::default();
        for (name, sql) in entries {
            let refs = extract_body_refs(&sql, &name, conn_names, &def_names);
            defs.0.entry(name).or_default().extend(refs);
        }
        defs
    }

    /// Record any persistent views, macros, or functions created (or dropped) by `sql`,
    /// updating this map in place so later steps that name them attach the connections their
    /// bodies reach. Session-local `TEMP`/`TEMPORARY` objects are ignored because each SQL
    /// step runs in its own DuckDB process.
    pub(crate) fn record_sql(&mut self, sql: &str, conn_names: &BTreeSet<String>) {
        let stmts: Vec<&str> = statement_byte_ranges(sql)
            .into_iter()
            .filter_map(|(start, end)| sql.get(start..end))
            .collect();
        // Collect every name created in this file first so forward references within one
        // file still link together.
        let mut known_defs: BTreeSet<String> = self.0.keys().cloned().collect();
        let mut parsed = Vec::new();
        for stmt in stmts {
            match parse_definition_stmt(stmt) {
                Some(DefStmt::Create { name, body }) => {
                    known_defs.insert(name.clone());
                    parsed.push(DefStmt::Create { name, body });
                }
                Some(DefStmt::Drop { name }) => {
                    parsed.push(DefStmt::Drop { name });
                }
                None => {}
            }
        }
        for item in parsed {
            match item {
                DefStmt::Create { name, body } => {
                    let refs = extract_body_refs(body, &name, conn_names, &known_defs);
                    self.0.insert(name, refs);
                }
                DefStmt::Drop { name } => {
                    self.0.remove(&name);
                }
            }
        }
    }
}

/// Which connections `sql` needs attached, given its introspection reading (`assets`, if
/// available), the Protocol's declared connection names (`names`, lowercased), and known
/// view/macro definitions (`defs`).
///
/// Answers [`Needs::All`] when arc could not read `sql` fully (`unreadable` is set,
/// `unread` is non-empty, `read_by` contains [`ReadBy::Nothing`], or any statement holds an
/// unread table function such as `query(...)` over a runtime string). Otherwise answers the
/// union of every connection named as a word in `sql` (inside a string literal or outside,
/// ignoring SQL comments) and every connection reached transitively through views and macros
/// in `defs`.
pub(crate) fn needed(
    sql: &str,
    assets: Option<&StepSql>,
    names: &BTreeSet<String>,
    defs: &Definitions,
) -> Needs {
    if let Some(step_sql) = assets {
        let incomplete = step_sql.unreadable.is_some()
            || !step_sql.unread.is_empty()
            || step_sql.read_by.contains(&ReadBy::Nothing)
            || step_sql
                .statements
                .iter()
                .any(|s| !s.unread_table_functions.is_empty());
        if incomplete {
            return Needs::All;
        }
    }
    if names.is_empty() {
        return Needs::none();
    }

    let words = sql_words(sql);
    let mut found = BTreeSet::new();
    let mut queue: VecDeque<String> = words.into_iter().collect();
    let mut visited = BTreeSet::new();

    while let Some(word) = queue.pop_front() {
        if word == DYNAMIC_SENTINEL {
            return Needs::All;
        }
        if !visited.insert(word.clone()) {
            continue;
        }
        if names.contains(&word) {
            found.insert(word.clone());
        }
        if let Some(conn) = word.strip_prefix("__arc_conn_")
            && names.contains(conn)
        {
            found.insert(conn.to_string());
        }
        if let Some(refs) = defs.0.get(&word) {
            for next in refs {
                if !visited.contains(next) {
                    queue.push_back(next.clone());
                }
            }
        }
    }

    Needs::Only(found)
}

/// Which connections `step` (a SQL step, check, measure, or hook) needs attached when running
/// `sql`.
///
/// - A passthrough step on a remote server (`postgres`, `mysql`, `bigquery`, `snowflake`,
///   `athena`, `redshift`) runs its query inside that server, so DuckDB needs only that one
///   connection attached (even if sqlparser-rs could not read vendor-specific syntax).
/// - A passthrough step on a DuckDB-executed connection (`sqlite`, `duckdb`, `ducklake`,
///   `motherduck`) needs that connection plus any connections its DuckDB SQL names.
/// - Any other SQL step, check, measure, or hook uses [`needed`].
pub(crate) fn step_needs(
    manifest: &Manifest,
    step: &Step,
    sql: &str,
    assets: Option<&StepSql>,
    names: &BTreeSet<String>,
    defs: &Definitions,
) -> Needs {
    if let Some((alias, kind)) = resolved_step_connection(manifest, step) {
        let mut out = match kind {
            ConnectionType::Sqlite
            | ConnectionType::Duckdb
            | ConnectionType::Ducklake
            | ConnectionType::Motherduck => {
                // `read_sql_on_connection` omits `unread_table_functions`, so scan the
                // DuckDB-executed query text directly for `query(...)` /
                // `json_execute_serialized_sql(...)` calls too.
                if body_calls_dynamic_sql(sql) {
                    return Needs::All;
                }
                needed(sql, assets, names, defs)
            }
            ConnectionType::Postgres
            | ConnectionType::Mysql
            | ConnectionType::Bigquery
            | ConnectionType::Snowflake
            | ConnectionType::Athena
            | ConnectionType::Redshift => Needs::none(),
        };
        out.insert(alias);
        return out;
    }
    needed(sql, assets, names, defs)
}

/// Every connection name a Protocol can attach (declared `connections:` plus
/// [`IMPLICIT_ENGINE_ALIAS`] when any `sql:` step resolves to it), lowercased.
pub(crate) fn all_connection_names(manifest: &Manifest) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = manifest
        .connections
        .keys()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    if implies_engine_connection(manifest) {
        names.insert(IMPLICIT_ENGINE_ALIAS.to_string());
    }
    names
}

/// Whether any top-level step of `manifest` resolves to the implicit [`IMPLICIT_ENGINE_ALIAS`]
/// connection.
fn implies_engine_connection(manifest: &Manifest) -> bool {
    manifest.top_level_steps().iter().any(|step| {
        matches!(
            resolved_step_connection(manifest, step),
            Some((IMPLICIT_ENGINE_ALIAS, _))
        )
    })
}

/// Build the connection prelude attaching only the connections named by `needs`, cloning
/// `manifest` with only those connections and delegating to [`connection_prelude`] so the
/// public API stays unchanged.
pub(crate) fn prelude_for(
    manifest: &Manifest,
    needs: &Needs,
    protocol_dir: &Path,
    env: &HashMap<String, String>,
    options: &PreludeOptions,
) -> Result<ConnectionPrelude> {
    match needs {
        Needs::All => connection_prelude(manifest, protocol_dir, env, options),
        Needs::Only(set) if set.is_empty() => Ok(ConnectionPrelude {
            install_statements: Vec::new(),
            attach_statements: Vec::new(),
            env_vars: BTreeMap::new(),
            temp_files: Vec::new(),
            required_extensions: Vec::new(),
            secret_values: Vec::new(),
            descriptors: Vec::new(),
            skipped: Vec::new(),
        }),
        Needs::Only(set) => {
            let mut filtered = manifest.clone();
            filtered
                .connections
                .retain(|name, _| set.contains(&name.to_ascii_lowercase()));
            // Keep top-level steps only when `_engine` is both requested and actually implied
            // by the original manifest; clearing them prevents `connection_prelude` from
            // synthesising `_engine` after filtering out a declared `connections.<engine>`.
            let want_implicit =
                set.contains(IMPLICIT_ENGINE_ALIAS) && implies_engine_connection(manifest);
            if !want_implicit {
                filtered.top_level_steps_mut().clear();
            }
            connection_prelude(&filtered, protocol_dir, env, options)
        }
    }
}

/// Extract connection names, known definition names, and [`DYNAMIC_SENTINEL`] referenced by
/// a view or macro body `body`.
fn extract_body_refs(
    body: &str,
    self_name: &str,
    conn_names: &BTreeSet<String>,
    known_defs: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    if body_calls_dynamic_sql(body) {
        refs.insert(DYNAMIC_SENTINEL.to_string());
        return refs;
    }
    let stripped = strip_sql_comments(body);
    for word in words_of(&stripped) {
        if word == self_name {
            continue;
        }
        if conn_names.contains(&word) {
            refs.insert(word.clone());
        }
        if let Some(conn) = word.strip_prefix("__arc_conn_")
            && conn_names.contains(conn)
        {
            refs.insert(conn.to_string());
        }
        if known_defs.contains(&word) {
            refs.insert(word);
        }
    }
    refs
}

/// Unquote a quoted identifier piece (`"..."` or `` `...` ``) returned by [`next_piece`],
/// handling unclosed quotes at EOF without panicking or slicing mid-UTF-8.
fn unquote_ident(piece: &str, quote: u8) -> String {
    let inner = piece.get(1..).unwrap_or("");
    let body = if inner.as_bytes().last() == Some(&quote) {
        &inner[..inner.len() - 1]
    } else {
        inner
    };
    let q = quote as char;
    let doubled = format!("{q}{q}");
    body.replace(&doubled, &q.to_string())
}

/// Whether SQL text calls `query(` or `json_execute_serialized_sql(`, ignoring SQL
/// comments and string literals.
fn body_calls_dynamic_sql(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let (end, is_comment) = next_piece(bytes, i);
        if is_comment {
            i = end;
            continue;
        }
        match bytes[i] {
            quote @ (b'"' | b'`') => {
                let ident = unquote_ident(&sql[i..end], quote);
                if is_dynamic_fn(&ident) && next_non_trivia_is(bytes, end, b'(') {
                    return true;
                }
            }
            b if is_word_byte(b) => {
                // `next_piece` returns a full `E'...'` escape string as one piece; skip
                // string literals so `'query(1)'` is never treated as a call.
                let is_escape_str =
                    end - i >= 2 && bytes[i].eq_ignore_ascii_case(&b'e') && bytes[i + 1] == b'\'';
                if !is_escape_str {
                    let ident = &sql[i..end];
                    if is_dynamic_fn(ident) && next_non_trivia_is(bytes, end, b'(') {
                        return true;
                    }
                }
            }
            _ => {}
        }
        i = end;
    }
    false
}

fn is_dynamic_fn(ident: &str) -> bool {
    ident.eq_ignore_ascii_case("query") || ident.eq_ignore_ascii_case("json_execute_serialized_sql")
}

fn next_non_trivia_is(bytes: &[u8], mut i: usize, target: u8) -> bool {
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return false;
        }
        let (end, is_comment) = next_piece(bytes, i);
        if is_comment {
            i = end;
            continue;
        }
        return bytes[i] == target;
    }
}

/// Every identifier-like word in `sql`, lowercased, across both code and string literals,
/// with SQL comments (`-- ...` and `/* ... */`) removed.
fn sql_words(sql: &str) -> BTreeSet<String> {
    words_of(&strip_sql_comments(sql))
}

fn words_of(text: &str) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_word_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_word_byte(bytes[i]) {
                i += 1;
            }
            words.insert(text[start..i].to_ascii_lowercase());
        } else {
            i += 1;
        }
    }
    words
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Replace SQL line (`--`) and block (`/* ... */`, nested) comments with spaces while
/// keeping string literals (`'...'`, `E'...'`, `"..."`, `` `...` ``, `$tag$...$tag$`) intact,
/// using the crate's shared SQL lexical scanner [`next_piece`].
fn strip_sql_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < bytes.len() {
        let (end, is_comment) = next_piece(bytes, i);
        if is_comment {
            out.push(' ');
        } else {
            out.push_str(&sql[i..end]);
        }
        i = end;
    }
    out
}

enum DefStmt<'a> {
    Create { name: String, body: &'a str },
    Drop { name: String },
}

/// Recognise persistent `CREATE [OR REPLACE] (VIEW|MACRO|FUNCTION) [IF NOT EXISTS]
/// [schema.]<name> ...` and `DROP (VIEW|MACRO|FUNCTION) [TABLE] [IF EXISTS] [schema.]<name>`.
///
/// Session-local `TEMP`/`TEMPORARY` definitions and `temp.<name>` qualifiers are ignored so
/// temporary objects never overwrite or pollute cross-step [`Definitions`].
fn parse_definition_stmt(stmt: &str) -> Option<DefStmt<'_>> {
    let mut cur = Lexer::new(stmt);
    let first = cur.next_word()?;
    if first.eq_ignore_ascii_case("create") {
        let mut word = cur.next_word()?;
        if word.eq_ignore_ascii_case("or") {
            let replace = cur.next_word()?;
            if !replace.eq_ignore_ascii_case("replace") {
                return None;
            }
            word = cur.next_word()?;
        }
        if word.eq_ignore_ascii_case("temp") || word.eq_ignore_ascii_case("temporary") {
            return None;
        }
        if !matches!(
            word.to_ascii_lowercase().as_str(),
            "view" | "macro" | "function"
        ) {
            return None;
        }
        // Optional `TABLE` (e.g. `CREATE MACRO TABLE`) or `IF NOT EXISTS`.
        let mut next = cur.peek_word()?;
        if next.eq_ignore_ascii_case("table") {
            cur.next_word();
            next = cur.peek_word()?;
        }
        if next.eq_ignore_ascii_case("if") {
            cur.next_word();
            if !cur.next_word()?.eq_ignore_ascii_case("not")
                || !cur.next_word()?.eq_ignore_ascii_case("exists")
            {
                return None;
            }
        }
        let (name, is_temp) = cur.next_object_name()?;
        if is_temp {
            return None;
        }
        let body = cur.rest();
        return Some(DefStmt::Create { name, body });
    }
    if first.eq_ignore_ascii_case("drop") {
        let word = cur.next_word()?;
        if !matches!(
            word.to_ascii_lowercase().as_str(),
            "view" | "macro" | "function"
        ) {
            return None;
        }
        if cur
            .peek_word()
            .is_some_and(|w| w.eq_ignore_ascii_case("table"))
        {
            cur.next_word();
        }
        if cur
            .peek_word()
            .is_some_and(|w| w.eq_ignore_ascii_case("if"))
        {
            cur.next_word();
            if !cur.next_word()?.eq_ignore_ascii_case("exists") {
                return None;
            }
        }
        let (name, is_temp) = cur.next_object_name()?;
        if is_temp {
            return None;
        }
        return Some(DefStmt::Drop { name });
    }
    None
}

/// Tiny comment- and whitespace-skipping lexer for the header of `CREATE`/`DROP` statements,
/// delegating comment and quoted-identifier scanning to [`next_piece`].
struct Lexer<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn skip_trivia(&mut self) {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() {
            if bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
                continue;
            }
            let (end, is_comment) = next_piece(bytes, self.pos);
            if is_comment {
                self.pos = end;
            } else {
                break;
            }
        }
    }

    fn peek_word(&self) -> Option<String> {
        let mut copy = Lexer {
            src: self.src,
            pos: self.pos,
        };
        copy.next_word()
    }

    fn next_word(&mut self) -> Option<String> {
        self.skip_trivia();
        let bytes = self.src.as_bytes();
        let start = self.pos;
        if start >= bytes.len() {
            return None;
        }
        match bytes[start] {
            quote @ (b'"' | b'`') => {
                let (end, _) = next_piece(bytes, start);
                self.pos = end;
                Some(unquote_ident(&self.src[start..end], quote))
            }
            b if is_word_byte(b) => {
                while self.pos < bytes.len() && is_word_byte(bytes[self.pos]) {
                    self.pos += 1;
                }
                Some(self.src[start..self.pos].to_string())
            }
            _ => None,
        }
    }

    /// Read `[catalog.][schema.]name` and return `(final_name_lowercased, is_temp_qualified)`,
    /// where `is_temp_qualified` is true when any qualifying prefix is `temp`.
    fn next_object_name(&mut self) -> Option<(String, bool)> {
        let mut parts = vec![self.next_word()?];
        loop {
            self.skip_trivia();
            if self.src.as_bytes().get(self.pos) == Some(&b'.') {
                self.pos += 1;
                parts.push(self.next_word()?);
            } else {
                break;
            }
        }
        let is_temp = parts[..parts.len() - 1]
            .iter()
            .any(|prefix| prefix.eq_ignore_ascii_case("temp"));
        let last = parts.pop()?.to_ascii_lowercase();
        Some((last, is_temp))
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::PreludeMode;
    use crate::introspect::{SqlAssets, UnreadStatement};

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn needed_finds_direct_words_strings_and_ignores_comments() {
        let names = set(&["up", "down", "app_db"]);
        let defs = Definitions::default();

        assert_eq!(
            needed("SELECT 1 AS x;", None, &names, &defs),
            Needs::Only(BTreeSet::new())
        );
        assert_eq!(
            needed(
                "-- do not attach down\n/* or app_db */\nSELECT * FROM UP.t;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("USE app_db; SELECT * FROM orders;", None, &names, &defs),
            Needs::Only(set(&["app_db"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM postgres_query('app_db', 'SELECT 1');",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["app_db"]))
        );
        assert_eq!(
            needed(
                "SELECT * FROM snowflake_query('SELECT 1', '__arc_conn_app_db');",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["app_db"]))
        );
        // Escape strings (`E'...'`) keep `--` inside the string as string text, not a comment.
        assert_eq!(
            needed(
                r"SELECT E'it\'s -- not a comment', * FROM up.t;",
                None,
                &names,
                &defs
            ),
            Needs::Only(set(&["up"]))
        );
        // Word boundaries prevent matching substrings like `setup` or `download`.
        assert_eq!(
            needed(
                "SELECT * FROM setup JOIN download ON setup.id = download.id;",
                None,
                &names,
                &defs
            ),
            Needs::Only(BTreeSet::new())
        );
    }

    #[test]
    fn needed_answers_all_for_incomplete_sql_readings() {
        let names = set(&["up", "down"]);
        let defs = Definitions::default();

        let unread_fn = StepSql {
            statements: vec![SqlAssets {
                unread_table_functions: set(&["query"]),
                ..Default::default()
            }],
            read_by: vec![ReadBy::DuckDb],
            ..Default::default()
        };
        assert_eq!(
            needed("SELECT * FROM query('x')", Some(&unread_fn), &names, &defs),
            Needs::All
        );

        let unreadable = StepSql {
            unreadable: Some("bad json".into()),
            ..Default::default()
        };
        assert_eq!(
            needed("SELECT 1", Some(&unreadable), &names, &defs),
            Needs::All
        );

        let unread_stmt = StepSql {
            unread: vec![UnreadStatement {
                statement: 1,
                line: 1,
            }],
            read_by: vec![ReadBy::Nothing],
            ..Default::default()
        };
        assert_eq!(
            needed("SELECT 1", Some(&unread_stmt), &names, &defs),
            Needs::All
        );
    }

    #[test]
    fn definitions_follow_views_and_macros_transitively_and_handle_cycles() {
        let names = set(&["up", "down"]);
        let mut defs = Definitions::default();
        defs.record_sql(
            "CREATE OR REPLACE VIEW main.v1 AS SELECT * FROM up.t;\n\
             CREATE VIEW v2 AS SELECT * FROM v1;\n\
             CREATE OR REPLACE MACRO m() AS TABLE SELECT * FROM v2;\n",
            &names,
        );
        assert_eq!(
            needed("SELECT * FROM v1;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM v2;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM m();", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );

        // Replacing or dropping a view updates what later steps need.
        defs.record_sql("DROP VIEW v1;", &names);
        assert_eq!(
            needed("SELECT * FROM v2;", None, &names, &defs),
            Needs::Only(BTreeSet::new())
        );

        // Cycles terminate without recursing forever.
        let mut cyclic = Definitions::default();
        cyclic.0.insert("a".into(), set(&["b"]));
        cyclic.0.insert("b".into(), set(&["a", "up"]));
        assert_eq!(
            needed("SELECT * FROM a;", None, &names, &cyclic),
            Needs::Only(set(&["up"]))
        );
    }

    #[test]
    fn temp_views_and_macros_do_not_overwrite_or_pollute_cross_step_definitions() {
        let names = set(&["up", "down"]);
        let mut defs = Definitions::default();
        defs.record_sql("CREATE VIEW v AS SELECT * FROM up.t;", &names);
        // Session-local TEMP view of the same name must not clobber persistent `v`.
        defs.record_sql("CREATE TEMP VIEW v AS SELECT 1;", &names);
        defs.record_sql("CREATE TEMPORARY VIEW temp.v AS SELECT 1;", &names);
        defs.record_sql("DROP VIEW temp.v;", &names);
        assert_eq!(
            needed("SELECT * FROM v;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );

        // A session-local TEMP view referencing `down` must not attach `down` for later steps.
        defs.record_sql("CREATE TEMP VIEW helper AS SELECT * FROM down.t;", &names);
        defs.record_sql("CREATE VIEW temp.helper2 AS SELECT * FROM down.t;", &names);
        assert_eq!(
            needed(
                "SELECT * FROM helper JOIN helper2 USING (id);",
                None,
                &names,
                &defs
            ),
            Needs::Only(BTreeSet::new())
        );
    }

    #[test]
    fn unclosed_double_quotes_at_eof_do_not_panic() {
        let names = set(&["up", "down"]);
        let mut defs = Definitions::default();
        defs.record_sql("CREATE VIEW \"", &names);
        defs.record_sql("CREATE VIEW v AS SELECT \"é", &names);
        defs.record_sql("CREATE VIEW v2 AS SELECT \"", &names);
        assert_eq!(
            needed("SELECT \"é", None, &names, &defs),
            Needs::Only(BTreeSet::new())
        );
    }

    #[test]
    fn definitions_load_views_and_macros_from_real_duckdb_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.duckdb");
        let up_db = dir.path().join("up.duckdb");
        {
            let up = crate::scratch_duckdb::open(&up_db).unwrap();
            up.execute_batch("CREATE TABLE t AS SELECT 1 AS id;")
                .unwrap();
        }
        {
            let conn = crate::scratch_duckdb::open(&db).unwrap();
            conn.execute_batch(&format!(
                "ATTACH '{}' AS up (READ_ONLY);\n\
                 CREATE TABLE local_t AS SELECT 1 AS id;\n\
                 CREATE VIEW v_local AS SELECT * FROM local_t;\n\
                 CREATE VIEW v_remote AS SELECT * FROM up.t;\n\
                 CREATE MACRO m_remote() AS TABLE SELECT * FROM up.t;\n",
                up_db.display()
            ))
            .unwrap();
        }
        let names = set(&["up", "down"]);
        let defs = Definitions::from_database(&db, &names);
        assert_eq!(
            needed("SELECT * FROM v_remote;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM m_remote();", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        assert_eq!(
            needed("SELECT * FROM v_local;", None, &names, &defs),
            Needs::Only(BTreeSet::new())
        );
    }

    #[test]
    fn prelude_for_filters_connections_without_synthesising_implicit_engine() {
        let manifest = Manifest::from_yaml_str(
            "name: shop\nengine: postgres\nconnections:\n  postgres:\n    type: postgres\n    \
             host: pg.internal\n  other:\n    type: sqlite\n    path: data/other.sqlite\n\
             steps:\n  - name: s\n    sql: s.sql\n",
        )
        .unwrap();
        let opts = PreludeOptions {
            mode: PreludeMode::Strict,
            force_read_only: false,
            include_install: false,
            statically_linked: BTreeSet::new(),
            installed_extensions: None,
        };
        let p = prelude_for(
            &manifest,
            &Needs::Only(set(&["other"])),
            Path::new("/work/shop"),
            &HashMap::new(),
            &opts,
        )
        .unwrap();
        let names: Vec<_> = p.descriptors.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["other"]);
        assert!(
            p.attach_statements.iter().all(|s| !s.contains("_engine")),
            "{:?}",
            p.attach_statements
        );
    }

    #[test]
    fn duckdb_executed_connection_step_with_dynamic_query_needs_all_connections() {
        let manifest = Manifest::from_yaml_str(
            "name: shop\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n  \
             other:\n    type: sqlite\n    path: data/other.sqlite\n  \
             pg:\n    type: postgres\n    host: pg.internal\n\
             steps:\n  - name: dyn\n    sql: dyn.sql\n    connection: up\n  \
             - name: plain\n    sql: plain.sql\n    connection: up\n  \
             - name: remote\n    sql: remote.sql\n    connection: pg\n",
        )
        .unwrap();
        let catalog = crate::connection::connection_catalog(&manifest);
        let names = all_connection_names(&manifest);
        let defs = Definitions::default();

        // DuckDB-executed connection step calling `query(...)` (including with comments
        // between the function name and `(`) falls back to `Needs::All`.
        let dyn_step = &manifest.top_level_steps()[0];
        for dyn_sql in [
            "SELECT * FROM query('SELECT * FROM ' || 'oth' || 'er.t')",
            "SELECT * FROM query /* dynamic */ ('SELECT * FROM ' || 'oth' || 'er.t')",
            "SELECT * FROM query -- dynamic\n('SELECT * FROM ' || 'oth' || 'er.t')",
        ] {
            let dyn_parsed =
                crate::asset::read_step_sql(&manifest, dyn_step, dyn_sql, None, &catalog).unwrap();
            assert_eq!(
                step_needs(
                    &manifest,
                    dyn_step,
                    dyn_sql,
                    Some(&dyn_parsed),
                    &names,
                    &defs
                ),
                Needs::All,
                "{dyn_sql}"
            );
        }

        // Plain DuckDB-executed connection step attaches only its own connection, even
        // when a SQL comment mentions `query(...)` or `query` is a column name at EOF.
        let plain_step = &manifest.top_level_steps()[1];
        for plain_sql in [
            "-- query('other.t')\nSELECT * FROM customers",
            "SELECT query",
            "SELECT query FROM customers",
        ] {
            let plain_parsed =
                crate::asset::read_step_sql(&manifest, plain_step, plain_sql, None, &catalog)
                    .unwrap();
            assert_eq!(
                step_needs(
                    &manifest,
                    plain_step,
                    plain_sql,
                    Some(&plain_parsed),
                    &names,
                    &defs,
                ),
                Needs::Only(set(&["up"])),
                "{plain_sql}"
            );
        }

        // Remote server passthrough attaches only its own connection even if its SQL mentions
        // `query(...)` or another connection's name.
        let remote_step = &manifest.top_level_steps()[2];
        let remote_sql = "SELECT * FROM query('up.t')";
        let remote_parsed =
            crate::asset::read_step_sql(&manifest, remote_step, remote_sql, None, &catalog)
                .unwrap();
        assert_eq!(
            step_needs(
                &manifest,
                remote_step,
                remote_sql,
                Some(&remote_parsed),
                &names,
                &defs,
            ),
            Needs::Only(set(&["pg"]))
        );
    }

    #[test]
    fn quoted_view_names_and_dynamic_views_resolve_correctly() {
        let names = set(&["up", "down"]);
        let mut defs = Definitions::default();
        defs.record_sql(
            "CREATE VIEW \"MyView\" AS -- query('down.t')\nSELECT \"col\", \"query\" FROM up.t;\n\
             CREATE VIEW v_dyn AS SELECT * FROM \"query\"('SELECT 1');\n\
             CREATE VIEW v_block AS SELECT * FROM query /* dyn */ ('SELECT 1');\n\
             CREATE VIEW v_line AS SELECT * FROM query -- dyn\n('SELECT 1');\n",
            &names,
        );
        assert_eq!(
            needed("SELECT * FROM myview;", None, &names, &defs),
            Needs::Only(set(&["up"]))
        );
        for view in ["v_dyn", "v_block", "v_line"] {
            assert_eq!(
                needed(&format!("SELECT * FROM {view};"), None, &names, &defs),
                Needs::All,
                "{view}"
            );
        }
    }
}
