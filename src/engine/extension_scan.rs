//! What a Protocol's SQL says about the DuckDB extensions it installs: its files read as
//! DuckDB's command line reads them, and each `INSTALL`, `LOAD`, repository statement and
//! setting in them admitted or refused before the step runs.

use super::*;
use crate::duckdb_tokens::{BatchTokens, Token, TokenCache, to_tok};
use crate::manifest::{Manifest, Step};

/// The tokens of each string a `query(…)` call is given, by its text: [`FileTokens::literals`].
type Literals = BTreeMap<String, Vec<Token>>;

/// The page every refusal and warning about an extension points to.
pub(crate) const VETTED_EXTENSIONS_DOC: &str =
    "https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md";

/// Settings that move where DuckDB fetches an extension from without an `INSTALL` naming
/// the address. After `SET custom_extension_repository = '/tmp/ext'` a bare
/// `INSTALL mlpack;` resolves under `/tmp/ext`, and `autoinstall_extension_repository` does
/// the same for an extension DuckDB installs on its own when a function needs one.
const EXTENSION_REPOSITORY_SETTINGS: [&str; 2] = [
    "custom_extension_repository",
    "autoinstall_extension_repository",
];

/// The settings that move where DuckDB keeps and finds the extensions it installs and the
/// trusted extension repository metadata it verifies them against: `extension_directory`, the
/// list `extension_directories`, `extension_repository_directory`, and `home_directory`, under
/// which DuckDB keeps both when none of the others is set. A step that sets one installs to a
/// directory the check of each pinned extension does not read, or redirects a custom repository
/// away from its pinned public keys. DuckDB v2.0.0's `duckdb_settings()` lists
/// `extension_directories`, `extension_repository_directory` and `home_directory` and no other
/// that moves them; it no longer lists the deprecated `extension_directory`, which it still sets.
/// A test holds the list to what the DuckDB CLI it runs lists.
const EXTENSION_DIRECTORY_SETTINGS: [&str; 4] = [
    "extension_directory",
    "extension_directories",
    "extension_repository_directory",
    "home_directory",
];

/// The setting that says which extension repositories DuckDB lets a statement add, and which it
/// trusts. DuckDB 2.0.1 defaults it to `'hosts'`, under which `CREATE EXTENSION REPOSITORY
/// <host>` fetches that host's definition and adds it to the trust store with no opt-in. A
/// statement naming it is refused unless it sets one of [`ADMITTED_REPOSITORY_POLICIES`].
const REPOSITORY_POLICY_SETTING: &str = "allow_extension_repositories";

/// `'allowed'`, which registering `query_farm` by its prefix needs, and the two values that
/// narrow what DuckDB adds and trusts. A running database accepts no change back to `'hosts'`.
const ADMITTED_REPOSITORY_POLICIES: [&str; 3] = ["allowed", "hosts_only", "forbidden"];

/// An extension repository arc admits: registered under its alias with its URL prefix and
/// every one of its public keys pinned, never by host name, which DuckDB 2.0.1 answers by
/// fetching and trusting whatever keys that host serves.
#[derive(Debug)]
pub(crate) struct PinnedRepository {
    /// The name SQL installs from: `INSTALL <name> FROM <alias>`.
    pub alias: &'static str,
    /// The URL prefix `WITH PREFIX` takes.
    pub prefix: &'static str,
    /// The repository's full public keys (SPKI base64), as `USING PUBLIC KEY` takes them.
    pub public_keys: &'static [&'static str],
    /// The oldest DuckDB release that installs from it.
    pub min_duckdb: &'static str,
}

/// The extension repositories arc admits beyond DuckDB's own and the community registry.
/// The AWS repository, which serves `athena` and `redshift`, joins once its keys are pinned;
/// until then a connection needing either is refused before any step runs.
pub(crate) const PINNED_REPOSITORIES: &[PinnedRepository] = &[PinnedRepository {
    alias: QUERY_FARM_ALIAS,
    prefix: QUERY_FARM_PREFIX,
    public_keys: &QUERY_FARM_PUBLIC_KEYS,
    min_duckdb: "2.0.0",
}];

/// The pinned repository registered under `alias`, in any case.
pub(super) fn pinned_repository(alias: &str) -> Option<&'static PinnedRepository> {
    PINNED_REPOSITORIES
        .iter()
        .find(|repo| repo.alias.eq_ignore_ascii_case(alias))
}

/// A repository as prose names it.
pub(super) fn repository_label(alias: &str) -> String {
    match alias {
        QUERY_FARM_ALIAS => "Query.Farm".to_string(),
        "aws" => "AWS".to_string(),
        other => format!("'{other}'"),
    }
}

/// SQL that enables custom extension repositories and registers `repo` with every pinned
/// public key, replacing any prior registration.
fn repository_setup_sql(repo: &PinnedRepository) -> String {
    let keys: Vec<String> = repo.public_keys.iter().map(|k| format!("'{k}'")).collect();
    format!(
        "SET allow_extension_repositories = 'allowed'; \
         CREATE OR REPLACE EXTENSION REPOSITORY {} WITH PREFIX '{}' \
         USING PUBLIC KEY {};",
        repo.alias,
        repo.prefix,
        keys.join(", ")
    )
}
/// SQL that enables custom extension repositories and registers `query_farm` with both pinned
/// public keys, replacing any prior registration.
pub(crate) fn query_farm_setup_sql() -> String {
    repository_setup_sql(
        pinned_repository(QUERY_FARM_ALIAS).expect("Query.Farm is a pinned repository"),
    )
}

/// Normalise a public key string as DuckDB's `USING PUBLIC KEY` accepts it: strip optional PEM
/// header/footer markers and ASCII whitespace, leaving the base64 body.
pub(super) fn normalize_public_key(key: &str) -> String {
    let trimmed = key.trim();
    let body = trimmed
        .strip_prefix("-----BEGIN PUBLIC KEY-----")
        .and_then(|rest| rest.strip_suffix("-----END PUBLIC KEY-----"))
        .unwrap_or(trimmed);
    body.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

/// The settings that hand a step's SQL to a parser other than DuckDB's own, whose comments and
/// strings arc does not read. In DuckDB v2.0.0, `allow_parser_override_extension` set to
/// `'fallback'` or `'strict'` lets an extension that registers a `parser_override` claim each
/// batch the CLI hands over (`src/main/parse_iterator.cpp:39-74`), and `current_dialect` hands
/// the batches after it to a dialect an extension registers, with a tokenizer of the dialect's
/// own (`src/main/parser_context.cpp:27-34`,
/// `src/include/duckdb/parser/peg/dialect_extension.hpp:73`), which can escape with a
/// backslash or quote with another character
/// (`src/include/duckdb/parser/peg/tokenizer/tokenizer.hpp:62-66`). No extension in v2.0.0's
/// tree registers either. A statement naming one is refused, whatever value it sets.
/// Everything before the switch is read by DuckDB's own rules, the only ones in force until
/// it runs: v2.0.0 resolves the override once per batch, before its first statement, and
/// tokenises each batch once, before any of it runs (`src/main/parse_iterator.cpp:42-43`,
/// `137-147`).
///
/// A string naming one is refused too, as SQL a step can write to a file DuckDB runs later,
/// such as `~/.duckdbrc`. DuckDB 2.0 removed `enable_peg_parser()`, which switched 1.5 to its
/// second parser: its PEG parser is the only one, and the name is a catalog error.
const PARSER_SWITCHES: [&str; 2] = ["allow_parser_override_extension", "current_dialect"];

/// The functions that run SQL held in their argument: `query()` a `SELECT` in a string, and
/// `json_execute_serialized_sql()` one serialized as JSON. A step can assemble that argument
/// while it runs, as `'FROM ' || 'secret_table'`, and arc reads only its text. In v2.0.0 each
/// takes a single `SELECT` alone (`src/function/table/query_function.cpp:90-93`,
/// `extension/json/json_functions/json_serialize_sql.cpp:170-203`), and no function a
/// `SELECT` calls sets a setting, so what they run cannot be an `INSTALL` or a parser switch.
pub(crate) const RUNS_SQL: [&str; 2] = ["query", "json_execute_serialized_sql"];

/// The words after which a name is one a statement declares or writes to, and a column list
/// can follow it: `CREATE TABLE query (a INT)` makes a table called `query`. DuckDB takes no
/// call there: `CREATE TABLE query(getvariable('q'))` does not parse.
const NAMED_BEFORE_A_COLUMN_LIST: [&str; 6] =
    ["table", "view", "into", "exists", "with", "recursive"];

/// A token of DuckDB SQL, as much of one as the extension check reads:
/// [`crate::duckdb_tokens::to_tok`] makes them from DuckDB's own tokens.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    /// A keyword or an identifier; `quoted` for a `"double-quoted"` or `` `backticked` ``
    /// one, kept as written.
    Word { text: String, quoted: bool },
    /// A string constant: `'…'`, `E'…'`, `X'…'`, `$$…$$` or `$tag$…$tag$`. `raw` is the text
    /// between the quotes as DuckDB's parser strips it, which is what an `INSTALL` takes as
    /// its name; `text` is what the string evaluates to, which differs from `raw` only for
    /// an `E'…'` string holding a backslash.
    Str { text: String, raw: String },
    /// Any other character outside a comment: `;`, an operator, a digit, a parenthesis.
    Other(char),
}

/// Where one `INSTALL` or `LOAD … FROM` asks DuckDB to fetch or load an extension from.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum InstallFrom {
    /// DuckDB's own repository: no `FROM`, or `FROM core`.
    Core,
    /// `FROM community`.
    Community,
    /// `FROM query_farm`.
    QueryFarm,
    /// A repository alias other than `core`, `community` and `query_farm`, such as `core_nightly`.
    Alias(String),
    /// `FROM '<directory or address>'`.
    Address(String),
}

/// The check's verdict on a `CREATE [OR REPLACE] EXTENSION REPOSITORY …` statement.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum RepoStatement {
    /// A repository in [`PINNED_REPOSITORIES`] (today `query_farm`), with its `WITH PREFIX`
    /// and every one of its pinned public keys in `USING PUBLIC KEY`.
    Admitted,
    /// Any other repository statement, with the reason arc refuses it.
    Refused(String),
}

/// One place where a step's SQL can run SQL that is not in its file, which the check does not
/// read for an extension that SQL installs. Ordered as the warning names two on one line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RunTimeSql {
    /// A function in [`RUNS_SQL`], by the name arc prints, called on anything but one string
    /// literal, or on a literal whose text makes such a call.
    Call(&'static str),
    /// `IMPORT DATABASE`, or `import_database`: runs the SQL files of a directory, which a
    /// step can write with `COPY`.
    ImportDatabase,
    /// A string or a quoted name holding `.duckdbrc`, the file the DuckDB CLI runs before
    /// each step's file.
    Duckdbrc,
}

impl std::fmt::Display for RunTimeSql {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunTimeSql::Call(name) => write!(f, "{name}()"),
            RunTimeSql::ImportDatabase => f.write_str("IMPORT DATABASE"),
            RunTimeSql::Duckdbrc => f.write_str(".duckdbrc"),
        }
    }
}

/// One thing a Protocol's SQL says about where DuckDB installs or loads an extension from, or a
/// place where it runs SQL the check does not read.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum ExtensionSql {
    /// `[FORCE] INSTALL <name> [FROM <repository>]`, the name lower-cased as DuckDB does.
    Install { name: String, from: InstallFrom },
    /// `INSTALL '<path>'`: a name DuckDB reads as a file or an address, because it holds
    /// a `.`, a `/` or a `\`.
    InstallPath(String),
    /// `LOAD <name> FROM <repository>`, the name lower-cased as DuckDB does. Bare `LOAD <name>`
    /// with no `FROM` is not emitted here.
    Load { name: String, from: InstallFrom },
    /// `LOAD '<path>' [FROM <repository>]`: a name holding a `.`, a `/` or a `\`, which
    /// DuckDB loads as the file it names.
    LoadPath(String),
    /// `CREATE [OR REPLACE] EXTENSION REPOSITORY …`: admitted only for `query_farm` with the
    /// exact prefix and both pinned public keys.
    ExtensionRepository(RepoStatement),
    /// A setting in [`EXTENSION_REPOSITORY_SETTINGS`] or [`EXTENSION_DIRECTORY_SETTINGS`],
    /// named outside a comment or a string, or [`REPOSITORY_POLICY_SETTING`] named other than
    /// to set an admitted value.
    Setting(String),
    /// A name in [`PARSER_SWITCHES`], named outside a comment.
    ParserSwitch(String),
    /// SQL the step builds or writes while it runs, which draws a warning and not a refusal.
    RunTime(RunTimeSql),
}

// ---- A SQL file as DuckDB's CLI reads it ----
//
// `arc run` hands a SQL step to `duckdb <db> -f <file>`. What reaches DuckDB's tokenizer is not
// the file: the CLI reads it a line at a time, skips some lines, and hands the parser one
// batch of lines at a time (`ShellState::ProcessInput`, `tools/shell/shell.cpp:3135-3266`);
// the parser then replaces some unicode spaces before its tokenizer runs over the whole batch
// (`ShellState::ExecuteSQL`, `shell.cpp:1082-1132`, and `src/main/parse_iterator.cpp:18-20`,
// `137-147`). Each function below copies one of those steps from DuckDB v2.0.0's source, cited
// by file and line, and says where it differs from v1.5.5's. A step is copied as far as it
// changes which text DuckDB reads as SQL, and no further. What DuckDB's tokenizer reads in
// each batch is asked of DuckDB itself, in `crate::duckdb_tokens`.
//
// Two things v2.0.0 adds change no rule here. A batch that is not valid UTF-8 is refused
// before any of it runs (`src/parser/parser.cpp:78-89`, `240-247`), and the CLI stops at it;
// arc reads the batch and those after it all the same, which refuses more and never less.
// And the CLI runs a bare name as `SELECT * FROM name` (`SET active_grammar_extensions`,
// `shell.cpp:1313`), which changes what a batch's statements are and not its tokens.

/// The lines DuckDB's CLI reads from a file, each with the file line it starts on, as
/// `local_getline` reads them with `fgets` (`tools/shell/shell.cpp:531-562`, as in v1.5.5): a
/// line ends at `\n`, and a NUL byte ends what the line keeps of the `fgets` chunk it is in. The rest of that chunk is dropped, and the next
/// chunk joins the line, which for a short line is the next line of the file. A chunk holds
/// the room left in a buffer that starts at 100 bytes and grows to twice its size and 100
/// more whenever 100 bytes are not left, less one byte for the NUL `fgets` writes.
///
/// The `\r` DuckDB drops before each `\n` is kept: every rule after this one reads a `\r` as
/// it reads a space. So is a last line the CLI would not return because a NUL left it empty:
/// an empty line is no SQL.
fn cli_lines(bytes: &[u8]) -> Vec<CliLine> {
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut origin = Origin::default();
    let mut size = 100;
    let mut starts_on = 1;
    let mut base = 0;
    for (index, physical) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        let mut at = 0;
        // Each pass reads one chunk of at least one byte, so a pass per byte is enough.
        for _ in 0..physical.len() {
            while line.len() + 100 > size {
                size = size * 2 + 100;
            }
            let take = (size - line.len() - 1).min(physical.len() - at);
            let kept = physical[at..at + take]
                .iter()
                .take_while(|&&b| b != 0)
                .count();
            line.extend_from_slice(&physical[at..at + kept]);
            origin.push_bytes(base + at, kept);
            at += take;
            if line.last() == Some(&b'\n') {
                line.pop();
                origin.pop();
                lines.push(CliLine {
                    bytes: std::mem::take(&mut line),
                    starts_on,
                    origin: std::mem::take(&mut origin),
                });
                size = 100;
                starts_on = index + 2;
            }
        }
        base += physical.len();
    }
    lines.push(CliLine {
        bytes: line,
        starts_on,
        origin,
    });
    lines
}

/// One line the CLI reads: its bytes, the file line it starts on, and where each byte came
/// from in the file.
struct CliLine {
    bytes: Vec<u8>,
    starts_on: usize,
    origin: Origin,
}

/// Where each byte of a text came from in the file it was made from, as runs of bytes that
/// are consecutive in both. The text is a file's lines after the CLI's cuts and the parser's
/// unicode-space pass, so most of it is a few long runs: a dropped line, a NUL, or a unicode
/// space replaced by a space each start a new one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Origin {
    /// Each run's first byte in the text and in the file, in text order.
    runs: Vec<(usize, usize)>,
    /// The text's length.
    len: usize,
}

impl Origin {
    /// Adds `count` bytes that start at `file` in the file.
    pub(super) fn push_bytes(&mut self, file: usize, count: usize) {
        if count == 0 {
            return;
        }
        let continues = self
            .runs
            .last()
            .is_some_and(|&(text, at)| at + (self.len - text) == file);
        if !continues {
            self.runs.push((self.len, file));
        }
        self.len += count;
    }

    /// Drops the last byte.
    fn pop(&mut self) {
        self.len = self.len.saturating_sub(1);
        if self.runs.last().is_some_and(|&(text, _)| text >= self.len) {
            self.runs.pop();
        }
    }

    /// Adds `other` after this text.
    fn append(&mut self, other: &Origin) {
        for &(text, file) in &other.runs {
            let start = self.len + text;
            // A run that continues this text's last is not added again.
            let continues = self
                .runs
                .last()
                .is_some_and(|&(t, at)| at + (start - t) == file);
            if !continues {
                self.runs.push((start, file));
            }
        }
        self.len += other.len;
    }

    /// The file byte the text's byte `pos` came from, if it came from one.
    pub(crate) fn at(&self, pos: usize) -> Option<usize> {
        if pos >= self.len {
            return None;
        }
        let run = self.runs.partition_point(|&(text, _)| text <= pos);
        let &(text, file) = self.runs.get(run.checked_sub(1)?)?;
        Some(file + (pos - text))
    }

    /// This text after a pass that copied bytes of it into a new text: `copies` gives each
    /// run of the new text as its first byte there and in this text, and `len` is the new
    /// text's length.
    pub(crate) fn through(&self, copies: &[(usize, usize)], len: usize) -> Origin {
        let mut out = Origin::default();
        for (n, &(to, from)) in copies.iter().enumerate() {
            let end = copies.get(n + 1).map_or(len, |next| next.0);
            let mut at = from;
            let mut left = end - to;
            while left > 0 {
                let run = self.runs.partition_point(|&(text, _)| text <= at);
                let Some(&(text, file)) = run.checked_sub(1).and_then(|r| self.runs.get(r)) else {
                    return Origin::default();
                };
                let run_end = self.runs.get(run).map_or(self.len, |next| next.0);
                let take = left.min(run_end.saturating_sub(at));
                if take == 0 {
                    return Origin::default();
                }
                out.push_bytes(file + (at - text), take);
                at += take;
                left -= take;
            }
        }
        out
    }
}

/// A space to the CLI's own tests of a line: DuckDB's `CharacterIsSpace`
/// (`tools/shell/shell.cpp:430-432`, `src/include/duckdb/common/string_util.hpp:55-57`), which
/// counts a vertical tab where `SQLIsComplete` does not.
fn is_cli_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// Whether `z` holds only spaces and comments, as the CLI's `_all_whitespace` reads it
/// (`tools/shell/shell.cpp:2879-2907`, as in v1.5.5): a `/* */` comment does not nest, and one
/// left open is not whitespace; a `--` comment runs to `\n`.
fn all_whitespace(z: &[u8]) -> bool {
    let mut i = 0;
    while let Some(&b) = z.get(i) {
        i = match (b, z.get(i + 1)) {
            _ if is_cli_space(b) => i + 1,
            (b'/', Some(b'*')) => match z[i + 2..].windows(2).position(|w| w == b"*/") {
                Some(k) => i + 2 + k + 2,
                None => return false,
            },
            (b'-', Some(b'-')) => match z[i..].iter().position(|&b| b == b'\n') {
                Some(k) => i + k,
                None => return true,
            },
            _ => return false,
        };
    }
    true
}

/// A byte DuckDB allows in a dollar-quote tag: a letter, `_`, or a byte above ASCII, and a
/// digit anywhere but first. The CLI, the parser's pre-pass and the scanner agree on it.
/// A name takes the same bytes, and a `$` anywhere but first.
pub(crate) fn is_tag_byte(b: u8, first: bool) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 || !first && b.is_ascii_digit()
}

/// Whether the CLI hands the lines it holds to the parser now, as its `SQLIsComplete` reads
/// them (`tools/shell/shell.cpp:2939-3061`): when they end in a `;` outside a string, a quoted
/// name or a comment. This is not the tokenizer's reading: a `/* */` comment does not nest, a
/// backslash escapes nothing, a `--` comment runs to `\n` alone, and a `$tag$` opens
/// anywhere, inside a word too. Each difference moves where a batch ends, and so which lines
/// after it are read as SQL.
///
/// v2.0.0 reads a backtick as it reads a `'` or a `"`, running to the next backtick
/// (`shell.cpp:3036-3050`), where v1.5.5 left the case commented out: on 2.0,
/// ``SELECT 1 AS `x;`` holds the batch open, and a `.` or `#` line after it is SQL.
fn sql_is_complete(z: &[u8]) -> bool {
    let mut semicolon = false;
    let mut i = 0;
    while let Some(&b) = z.get(i) {
        let rest = &z[i + 1..];
        // Where what opens at `i` ends, and whether it is `;`; `None` for a space or a
        // comment, which leaves the state as it was.
        let (end, token) = match b {
            b';' => (i + 1, Some(true)),
            b' ' | b'\r' | b'\t' | b'\n' | b'\x0c' => (i + 1, None),
            b'/' if rest.first() == Some(&b'*') => {
                match rest[1..].windows(2).position(|w| w == b"*/") {
                    Some(k) => (i + 2 + k + 2, None),
                    None => return false,
                }
            }
            b'-' if rest.first() == Some(&b'-') => match rest.iter().position(|&b| b == b'\n') {
                Some(k) => (i + 1 + k, None),
                None => return semicolon,
            },
            b'$' => {
                let tag = rest
                    .iter()
                    .enumerate()
                    .take_while(|&(k, &b)| is_tag_byte(b, k == 0))
                    .count();
                if rest.get(tag) == Some(&b'$') {
                    let delim = [b"$", &rest[..tag], b"$"].concat();
                    let body = i + tag + 2;
                    match (body..z.len()).find(|&k| z[k..].starts_with(&delim)) {
                        Some(k) => (k + delim.len(), None),
                        None => return false,
                    }
                } else {
                    (i + 1, Some(false))
                }
            }
            b'\'' | b'"' | b'`' => match rest.iter().position(|&q| q == b) {
                Some(k) => (i + 1 + k + 1, None),
                None => return false,
            },
            _ => (i + 1, Some(false)),
        };
        if let Some(is_semicolon) = token {
            semicolon = is_semicolon;
        }
        i = end;
    }
    semicolon
}

/// One batch [`cli_batches_mapped`] cuts.
pub(crate) struct CliBatch {
    pub(crate) text: Vec<u8>,
    /// The file line each of its lines starts on.
    pub(crate) lines: Vec<usize>,
    /// Where each byte of `text` came from in the file.
    pub(crate) origin: Origin,
}

/// The batches of SQL DuckDB's CLI hands its parser from a file, each with the file line
/// each of its lines starts on, as the CLI's `ProcessInput` cuts them
/// (`tools/shell/shell.cpp:3135-3266`; for a file, as in v1.5.5). A line whose first byte is
/// `\x03` drops the lines held so far (`shell.cpp:3174-3187`). A line starting with `.` or
/// `#` while no line is held is a dot command or a comment, and is not SQL, whatever quote or
/// comment it opens (`shell.cpp:3206-3221`). Any other line is held, and the lines held go to
/// the parser together once a line holding a `;` completes them by [`sql_is_complete`]
/// (`shell.cpp:3244`), or at the end of the file (`shell.cpp:3260-3262`). Lines that hold only
/// spaces and comments are dropped (`shell.cpp:3200-3205`, `3253-3258`).
///
/// A dot command can itself run SQL or a program, such as `.read` and `.shell`; what it runs
/// is not read here. [`cli_batches_and_commands`] gives the dot commands too.
///
/// Each batch also says where each of its bytes came from in the file. The `\n` the CLI puts
/// between two lines of a batch is given the byte after the line before it.
pub(crate) fn cli_batches_mapped(bytes: &[u8]) -> Vec<CliBatch> {
    cli_batches_and_commands(bytes).0
}

/// What [`cli_batches_mapped`] cuts from a file, and the lines the CLI runs as dot commands.
pub(crate) fn cli_batches_and_commands(bytes: &[u8]) -> (Vec<CliBatch>, Vec<Vec<u8>>) {
    let mut commands = Vec::new();
    let mut batches = Vec::new();
    let mut sql = Vec::new();
    let mut lines = Vec::new();
    let mut origin = Origin::default();
    for CliLine {
        bytes: line,
        starts_on,
        origin: line_origin,
    } in cli_lines(bytes)
    {
        if line.first() == Some(&0x03) {
            sql.clear();
            lines.clear();
            origin = Origin::default();
            continue;
        }
        if sql.is_empty() && matches!(line.first(), Some(b'.' | b'#')) {
            if line.first() == Some(&b'.') {
                commands.push(line);
            }
            continue;
        }
        let prior = sql.len();
        if !sql.is_empty() {
            sql.push(b'\n');
            let after = origin.len.checked_sub(1).and_then(|last| origin.at(last));
            origin.push_bytes(after.map_or(0, |at| at + 1), 1);
        }
        sql.extend_from_slice(&line);
        origin.append(&line_origin);
        lines.push(starts_on);
        if sql[prior..].contains(&b';') && sql_is_complete(&sql) {
            batches.push(CliBatch {
                text: std::mem::take(&mut sql),
                lines: std::mem::take(&mut lines),
                origin: std::mem::take(&mut origin),
            });
        } else if all_whitespace(&sql) {
            sql.clear();
            lines.clear();
            origin = Origin::default();
        }
    }
    // The CLI hands over what is left unless it is only spaces and comments, which hold no
    // statement to find.
    batches.push(CliBatch {
        text: sql,
        lines,
        origin,
    });
    (batches, commands)
}

/// The length of the unicode space DuckDB's parser replaces with a space at the start of
/// `q`, if one is there: U+00A0, U+2000 to U+200B, U+202F, U+205F, U+2060, U+3000, and
/// U+FEFF, the byte-order mark some editors write at the start of a file.
fn unicode_space_len(q: &[u8]) -> Option<usize> {
    match q {
        [0xC2, 0xA0, ..] => Some(2),
        [0xE2, 0x80, 0x80..=0x8B | 0xAF, ..]
        | [0xE2, 0x81, 0x9F | 0xA0, ..]
        | [0xE3, 0x80, 0x80, ..]
        | [0xEF, 0xBB, 0xBF, ..] => Some(3),
        _ => None,
    }
}

/// A batch as DuckDB's tokenizer receives it: each unicode space in [`unicode_space_len`]
/// replaced with a space, as the parser's `StripUnicodeSpaces` pre-pass does
/// (`src/parser/parser.cpp:94-200`, with `ReplaceUnicodeSpaces` at `51-64`; both bodies are
/// unchanged from v1.5.5), except inside what the pre-pass
/// reads as a string or a comment. That is not the tokenizer's reading: a
/// `'` or `"` opens a string until the next of the same quote, a `$` and a tag open a
/// dollar-quoted string, a `--` comment ends at `\n` or `\r`, and `/* */` is not a comment.
/// So a `'` inside a block comment opens a string for the pre-pass, and a U+200B after it
/// stays, to be read by the tokenizer as part of a word.
///
/// v2.0.0 makes the pass once (`Parser::NormalizeSQLString`, `src/parser/parser.cpp:240-247`),
/// where v1.5.5 repeated it until it replaced nothing; a second pass would replace nothing,
/// because a space opens nothing and a unicode space after a `$` is read as part of a tag.
pub(crate) fn strip_unicode_spaces(q: &[u8]) -> Vec<u8> {
    strip_unicode_spaces_copies(q).0
}

/// [`strip_unicode_spaces`], with the runs of `q` it copied: each as its first byte in the
/// result and in `q`. A replaced unicode space is a run of its own, from the space's first
/// byte.
pub(crate) fn strip_unicode_spaces_copies(q: &[u8]) -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut out = Vec::new();
    let mut copies: Vec<(usize, usize)> = Vec::new();
    let mut copy = |out: &Vec<u8>, from: usize| {
        if copies
            .last()
            .is_none_or(|&(to, at)| at + (out.len() - to) != from)
        {
            copies.push((out.len(), from));
        }
    };
    let mut pos = 0;
    while pos < q.len() {
        let rest = &q[pos..];
        if let Some(len) = unicode_space_len(rest) {
            copy(&out, pos);
            out.push(b' ');
            pos += len;
            continue;
        }
        let end = match rest {
            [quote @ (b'\'' | b'"'), tail @ ..] => tail
                .iter()
                .position(|b| b == quote)
                .map_or(q.len(), |k| pos + k + 2),
            [b'-', b'-', ..] => rest
                .iter()
                .position(|&b| b == b'\n' || b == b'\r')
                .map_or(q.len(), |k| pos + k),
            [b'$', next, ..] if *next == b'$' || is_tag_byte(*next, true) => {
                let tag = rest[1..]
                    .iter()
                    .take_while(|&&b| is_tag_byte(b, false))
                    .count();
                let close = pos + 1 + tag;
                match q.get(close) {
                    // The search for the closing tag starts at the opening tag's last `$`,
                    // and ends on the closing tag's last `$`, which is read again.
                    Some(b'$') => {
                        let delim = [b"$", &q[pos + 1..close], b"$"].concat();
                        (close..q.len())
                            .find(|&k| q[k..].starts_with(&delim))
                            .map_or(q.len(), |k| k + delim.len() - 1)
                    }
                    // Not a tag: read on from the byte that ended it.
                    Some(_) => close,
                    None => q.len(),
                }
            }
            _ => pos + 1,
        };
        copy(&out, pos);
        out.extend_from_slice(&q[pos..end]);
        pos = end;
    }
    (out, copies)
}

/// Every place in a SQL file that says where DuckDB installs an extension from, and every
/// place where it runs SQL that is not in the file, each with the file line it is on, read
/// from the file's tokens as the DuckDB that runs it gave them: each batch
/// [`cli_batches_mapped`] cuts, after [`strip_unicode_spaces`], read alone.
pub(super) fn scan_extension_sql(tokens: &FileTokens) -> Vec<(ExtensionSql, usize)> {
    let mut found = Vec::new();
    for batch in &tokens.batches {
        let toks = to_tok(batch.text.as_bytes(), &batch.tokens);
        let run_time = scan_run_time_sql(&toks, &tokens.literals)
            .into_iter()
            .map(|(shape, line)| (ExtensionSql::RunTime(shape), line));
        // A batch holds one `\n` between each two of its lines, and nothing else adds one.
        let last = batch.lines.last().copied().unwrap_or(1);
        for (finding, line) in scan_tokens(&toks).into_iter().chain(run_time) {
            found.push((finding, batch.lines.get(line - 1).copied().unwrap_or(last)));
        }
    }
    found
}

/// Every place in one batch's tokens where the SQL that runs is not in the file, each with
/// its line in the batch: a call in [`unread_calls`]; `IMPORT DATABASE` or `import_database`,
/// in any letter case and whatever follows; and a string or a quoted name whose text holds
/// `.duckdbrc` in any letter case, since macOS's default file system does not tell
/// `.DuckDBrc` from `.duckdbrc`. `import_database` is one word to DuckDB's tokenizer, as `_`
/// is a word character, so `PRAGMA import_database('imp')` is looked for by its own name.
/// A string is read both as it evaluates and as it is written.
///
/// These are shapes, not a boundary: a path to `.duckdbrc` assembled from pieces is not among
/// them. A step that writes over a later step's or hook's SQL file is not a shape either: that
/// file is read again just before it runs, by [`ExtensionRecheck::check`].
fn scan_run_time_sql(toks: &[(Tok, usize)], literals: &Literals) -> Vec<(RunTimeSql, usize)> {
    let mut found: Vec<(RunTimeSql, usize)> = unread_calls(toks, literals)
        .into_iter()
        .map(|(name, line)| (RunTimeSql::Call(name), line))
        .collect();
    for (k, (tok, line)) in toks.iter().enumerate() {
        let shape = match (tok, toks.get(k + 1).map(|(next, _)| next)) {
            (Tok::Word { text, .. }, Some(Tok::Word { text: next, .. }))
                if text.eq_ignore_ascii_case("import") && next.eq_ignore_ascii_case("database") =>
            {
                RunTimeSql::ImportDatabase
            }
            (Tok::Word { text, .. }, _) if text.eq_ignore_ascii_case("import_database") => {
                RunTimeSql::ImportDatabase
            }
            (Tok::Word { text, quoted: true }, _) if text.to_lowercase().contains(".duckdbrc") => {
                RunTimeSql::Duckdbrc
            }
            (Tok::Str { text, raw }, _)
                if [text, raw]
                    .iter()
                    .any(|t| t.to_lowercase().contains(".duckdbrc")) =>
            {
                RunTimeSql::Duckdbrc
            }
            _ => continue,
        };
        found.push((shape, *line));
    }
    found
}

/// Each call in `toks` to a function in [`RUNS_SQL`] whose argument arc does not read, by the
/// function's name, with the line of the call. The name is read in any letter case, quoted or
/// not and after a schema, as DuckDB runs `FROM "query"('SELECT 1')` and
/// `FROM system.main.query('SELECT 1')`; a name a column list follows is not a call.
/// `literals` holds the tokens of each string a `query(…)` call is given.
fn unread_calls(toks: &[(Tok, usize)], literals: &Literals) -> Vec<(&'static str, usize)> {
    let mut found = Vec::new();
    for (k, (tok, line)) in toks.iter().enumerate() {
        let Tok::Word { text, .. } = tok else {
            continue;
        };
        let Some(name) = RUNS_SQL
            .into_iter()
            .find(|name| text.eq_ignore_ascii_case(name))
        else {
            continue;
        };
        let [(Tok::Other('('), _), argument @ ..] = &toks[k + 1..] else {
            continue;
        };
        if names_a_table(&toks[..k]) || reads_argument(name, argument, literals) {
            continue;
        }
        found.push((name, *line));
    }
    found
}

/// Whether the name after `before` is one a statement declares or writes to: after a word in
/// [`NAMED_BEFORE_A_COLUMN_LIST`], read past a schema such as `main.`.
fn names_a_table(before: &[(Tok, usize)]) -> bool {
    let mut before = before;
    while let [rest @ .., (Tok::Word { .. }, _), (Tok::Other('.'), _)] = before {
        before = rest;
    }
    matches!(
        before.last(),
        Some((Tok::Word { text, .. }, _))
            if NAMED_BEFORE_A_COLUMN_LIST.iter().any(|word| text.eq_ignore_ascii_case(word))
    )
}

/// Whether arc reads the SQL a call to `name` runs, from the tokens after its `(`: one string
/// literal and the `)`, whose text makes no call arc does not read. `query()` runs the literal
/// as SQL, which DuckDB's parser reads after its unicode-space pass, and whose tokens
/// `literals` holds; a literal it does not hold is read as making such a call. The
/// serialized SQL `json_execute_serialized_sql()` runs is read by [`serialized_calls`].
fn reads_argument(name: &str, argument: &[(Tok, usize)], literals: &Literals) -> bool {
    let [
        (Tok::Str { text: literal, .. }, _),
        (Tok::Other(')'), _),
        ..,
    ] = argument
    else {
        return false;
    };
    if name == "query" {
        let literal =
            String::from_utf8_lossy(&strip_unicode_spaces(literal.as_bytes())).into_owned();
        literals.get(&literal).is_some_and(|tokens| {
            unread_calls(&to_tok(literal.as_bytes(), tokens), literals).is_empty()
        })
    } else {
        !serialized_calls(literal)
    }
}

/// Whether SQL serialized as JSON, as `json_execute_serialized_sql()` takes it, calls a
/// function in [`RUNS_SQL`]: an object whose `function_name` is one, at any depth. DuckDB
/// runs `query('SELECT ' || '42')` from its serialized form. Text arc cannot read as JSON is
/// read as making such a call, and so is JSON in which an object repeats a key: DuckDB v2.0.0
/// reads the first of two `function_name` keys, where serde_json keeps the last.
pub(super) fn serialized_calls(json: &str) -> bool {
    /// Any JSON value, refused when an object at any depth names one key twice.
    struct NoRepeatedKeys;

    impl<'de> serde::Deserialize<'de> for NoRepeatedKeys {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            struct Visit;
            impl<'de> serde::de::Visitor<'de> for Visit {
                type Value = NoRepeatedKeys;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("JSON whose objects name each key once")
                }
                fn visit_bool<E>(self, _: bool) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_i64<E>(self, _: i64) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_u64<E>(self, _: u64) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_f64<E>(self, _: f64) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_str<E>(self, _: &str) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_unit<E>(self) -> std::result::Result<NoRepeatedKeys, E> {
                    Ok(NoRepeatedKeys)
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> std::result::Result<NoRepeatedKeys, A::Error> {
                    while seq.next_element::<NoRepeatedKeys>()?.is_some() {}
                    Ok(NoRepeatedKeys)
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<NoRepeatedKeys, A::Error> {
                    let mut keys = std::collections::HashSet::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if !keys.insert(key) {
                            return Err(serde::de::Error::custom("an object repeats a key"));
                        }
                        map.next_value::<NoRepeatedKeys>()?;
                    }
                    Ok(NoRepeatedKeys)
                }
            }
            deserializer.deserialize_any(Visit)
        }
    }

    fn calls(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(map) => map.iter().any(|(key, value)| {
                key == "function_name"
                    && value
                        .as_str()
                        .is_some_and(|name| RUNS_SQL.iter().any(|f| name.eq_ignore_ascii_case(f)))
                    || calls(value)
            }),
            serde_json::Value::Array(items) => items.iter().any(calls),
            _ => false,
        }
    }
    // The first parse refuses text that is not JSON, so the second always reads a value.
    serde_json::from_str::<NoRepeatedKeys>(json).is_err()
        || serde_json::from_str(json).is_ok_and(|value| calls(&value))
}

/// The warning for one step or hook whose SQL holds places in [`scan_run_time_sql`], naming
/// each by its line, in line order, and each shape a line holds once. The scan gives a batch's
/// calls before its other shapes, and one line can hold a shape twice with another between.
fn run_time_warning(source: &ProtocolSql, mut shapes: Vec<(RunTimeSql, usize)>) -> String {
    shapes.sort_by_key(|(shape, line)| (*line, shape.clone()));
    shapes.dedup();
    let places: Vec<String> = shapes
        .iter()
        .map(|(shape, line)| format!("{shape} on line {line}"))
        .collect();
    format!(
        "{} ({}) can run or write SQL that is not in its file: {}. arc does not read the SQL a step builds or writes while it runs, for an extension that SQL installs; running it anyway ({VETTED_EXTENSIONS_DOC})",
        source.place,
        source.file,
        places.join(", ")
    )
}

/// Whether token `k` begins a top-level statement, or immediately follows
/// `EXPLAIN [ANALYZE] [(…)]` at the start of one. Used for `LOAD` and
/// `CREATE EXTENSION REPOSITORY` so expressions such as `SELECT load x FROM t` are not mistaken
/// for them.
fn is_statement_start(toks: &[(Tok, usize)], k: usize) -> bool {
    let stmt_start = toks[..k]
        .iter()
        .rposition(|(tok, _)| *tok == Tok::Other(';'))
        .map_or(0, |semi| semi + 1);
    if stmt_start == k {
        return true;
    }
    let mut i = stmt_start;
    if !matches!(
        toks.get(i),
        Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case("explain")
    ) {
        return false;
    }
    i += 1;
    if matches!(
        toks.get(i),
        Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case("analyze")
    ) {
        i += 1;
    }
    if matches!(toks.get(i), Some((Tok::Other('('), _))) {
        let mut depth = 0usize;
        while i < k {
            match toks[i].0 {
                Tok::Other('(') => depth += 1,
                Tok::Other(')') => {
                    depth -= 1;
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    }
    if matches!(
        toks.get(i),
        Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case("analyze")
    ) {
        i += 1;
    }
    i == k
}

/// Whether `tok` is an unquoted keyword equal to `kw` (ASCII case-insensitive).
fn is_kw(tok: Option<&(Tok, usize)>, kw: &str) -> bool {
    matches!(tok, Some((Tok::Word { text, quoted: false }, _)) if text.eq_ignore_ascii_case(kw))
}

/// Parse a `CREATE [OR REPLACE] EXTENSION REPOSITORY …` statement starting at `stmt[0]`
/// (`CREATE`) through the token before `;` (or end of batch). Returns `None` when `stmt` is some
/// other `CREATE` statement (`CREATE TABLE`, `CREATE SECRET`, etc.).
fn parse_create_extension_repository(stmt: &[(Tok, usize)]) -> Option<RepoStatement> {
    let mut i = 1;
    if is_kw(stmt.get(i), "or") && is_kw(stmt.get(i + 1), "replace") {
        i += 2;
    }
    if is_kw(stmt.get(i), "temp")
        || is_kw(stmt.get(i), "temporary")
        || is_kw(stmt.get(i), "persistent")
    {
        i += 1;
    }
    if !(is_kw(stmt.get(i), "extension") && is_kw(stmt.get(i + 1), "repository")) {
        return None;
    }
    i += 2;
    if is_kw(stmt.get(i), "if") && is_kw(stmt.get(i + 1), "not") && is_kw(stmt.get(i + 2), "exists")
    {
        i += 3;
    }
    let repo = match repository_name(&stmt[i..]) {
        Some((name, read)) => {
            i += read;
            name
        }
        None => {
            return Some(RepoStatement::Refused(
                "creates an extension repository with an unreadable name".to_string(),
            ));
        }
    };
    let Some(pinned) = pinned_repository(&repo) else {
        let aliases: Vec<&str> = PINNED_REPOSITORIES.iter().map(|r| r.alias).collect();
        let verb = if aliases.len() == 1 { "is" } else { "are" };
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo}; only {} {verb} vetted",
            aliases.join(", ")
        )));
    };
    let (alias, expected) = (pinned.alias, pinned.prefix);
    let label = repository_label(alias);
    let all_keys = if pinned.public_keys.len() == 2 {
        "both"
    } else {
        "all"
    };
    if !(is_kw(stmt.get(i), "with") && is_kw(stmt.get(i + 1), "prefix")) {
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} without WITH PREFIX '{expected}'"
        )));
    }
    i += 2;
    let prefix = match stmt.get(i) {
        Some((Tok::Str { text, .. }, _)) => {
            i += 1;
            text
        }
        _ => {
            return Some(RepoStatement::Refused(format!(
                "creates the extension repository {repo} without WITH PREFIX '{expected}'"
            )));
        }
    };
    if prefix != expected {
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} with prefix '{prefix}'; {alias} must use '{expected}'"
        )));
    }
    if !(is_kw(stmt.get(i), "using")
        && is_kw(stmt.get(i + 1), "public")
        && (is_kw(stmt.get(i + 2), "key") || is_kw(stmt.get(i + 2), "keys")))
    {
        return Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} without pinning {all_keys} {label} public keys with USING PUBLIC KEY"
        )));
    }
    i += 3;
    let mut keys = Vec::new();
    loop {
        match stmt.get(i) {
            Some((Tok::Str { text, .. }, _)) => {
                keys.push(normalize_public_key(text));
                i += 1;
            }
            _ => {
                return Some(RepoStatement::Refused(format!(
                    "creates the extension repository {repo} with invalid USING PUBLIC KEY arguments"
                )));
            }
        }
        if i == stmt.len() {
            break;
        }
        if matches!(stmt.get(i), Some((Tok::Other(','), _))) {
            i += 1;
        } else {
            return Some(RepoStatement::Refused(format!(
                "creates the extension repository {repo} with unexpected tokens after USING PUBLIC KEY"
            )));
        }
    }
    let all_pinned = keys
        .iter()
        .all(|k| pinned.public_keys.contains(&k.as_str()));
    let has_all = pinned
        .public_keys
        .iter()
        .all(|pinned| keys.iter().any(|k| k == pinned));
    if all_pinned && has_all {
        Some(RepoStatement::Admitted)
    } else {
        Some(RepoStatement::Refused(format!(
            "creates the extension repository {repo} without pinning {all_keys} {label} public keys"
        )))
    }
}

/// The repository name `toks` opens with, and how many tokens it takes: a word, or a host
/// name such as `my-host.example.com` or `3m.com`, which DuckDB 2.0 reads whole as the name
/// of the repository registered for that host. A label that opens with digits reaches this as
/// one [`Tok::Other`] for each digit, then any word after them. A `.` or `-` after a label
/// joins the next, so such a name is never read as the label it starts with. `None` when
/// `toks` opens with neither a word nor a digit.
fn repository_name(toks: &[(Tok, usize)]) -> Option<(String, usize)> {
    let (mut name, mut read) = (String::new(), 0);
    loop {
        while let Some((Tok::Other(digit @ '0'..='9'), _)) = toks.get(read) {
            name.push(*digit);
            read += 1;
        }
        if let Some((Tok::Word { text, .. }, _)) = toks.get(read) {
            name.push_str(text);
            read += 1;
        }
        match toks.get(read) {
            Some((Tok::Other(joiner @ ('.' | '-')), _)) if read > 0 => {
                name.push(*joiner);
                read += 1;
            }
            _ => break,
        }
    }
    (read > 0).then_some((name, read))
}

/// Map the repository after `FROM` in `INSTALL` or `LOAD … FROM`, the tokens `after`, to
/// [`InstallFrom`].
fn parse_install_from(after: &[(Tok, usize)]) -> Option<InstallFrom> {
    // Anything but a single word is a host name.
    if let Some((name, read)) = repository_name(after)
        && (read > 1 || !matches!(after.first(), Some((Tok::Word { .. }, _))))
    {
        return Some(InstallFrom::Alias(name));
    }
    match &after.first()?.0 {
        Tok::Word { text, .. } if text == "core" => Some(InstallFrom::Core),
        Tok::Word { text, .. } if text == "community" => Some(InstallFrom::Community),
        Tok::Word { text, .. } if text == QUERY_FARM_ALIAS => Some(InstallFrom::QueryFarm),
        Tok::Word { text, .. } => Some(InstallFrom::Alias(text.clone())),
        Tok::Str { text: address, .. } => Some(InstallFrom::Address(address.clone())),
        // `INSTALL x FROM;` does not parse, and DuckDB runs nothing of it.
        Tok::Other(_) => None,
    }
}

/// Whether the tokens after [`REPOSITORY_POLICY_SETTING`] set it to one of
/// [`ADMITTED_REPOSITORY_POLICIES`] and end the statement there.
fn sets_an_admitted_policy(after: &[(Tok, usize)]) -> bool {
    let assigns = matches!(after.first(), Some((Tok::Other('='), _))) || is_kw(after.first(), "to");
    let value = match after.get(1) {
        Some((Tok::Word { text, .. } | Tok::Str { text, .. }, _)) => text,
        _ => return false,
    };
    assigns
        && ADMITTED_REPOSITORY_POLICIES
            .iter()
            .any(|policy| value.eq_ignore_ascii_case(policy))
        && matches!(after.get(2), None | Some((Tok::Other(';'), _)))
}

/// Every place in one batch's tokens that says where DuckDB installs or loads an extension from,
/// each with its line in the batch.
///
/// `INSTALL` is looked for anywhere in a statement and not only at its start, because
/// DuckDB runs one that follows `EXPLAIN ANALYZE`. `LOAD … FROM` and
/// `CREATE EXTENSION REPOSITORY` are checked at statement start (including after
/// `EXPLAIN [ANALYZE]`). A repository alias is compared as written, because DuckDB refuses
/// `FROM Community` and `LOAD … FROM Query_Farm` as unknown repositories.
pub(super) fn scan_tokens(toks: &[(Tok, usize)]) -> Vec<(ExtensionSql, usize)> {
    let mut found = Vec::new();
    let mut skip_until = 0usize;
    for (k, (tok, line)) in toks.iter().enumerate() {
        if k < skip_until {
            continue;
        }
        let switch = match tok {
            Tok::Word { text, .. } => PARSER_SWITCHES
                .iter()
                .find(|name| text.eq_ignore_ascii_case(name)),
            Tok::Str { text, raw } => {
                let (text, raw) = (text.to_ascii_lowercase(), raw.to_ascii_lowercase());
                PARSER_SWITCHES
                    .iter()
                    .find(|name| text.contains(*name) || raw.contains(*name))
            }
            Tok::Other(_) => None,
        };
        if let Some(name) = switch {
            found.push((ExtensionSql::ParserSwitch(name.to_string()), *line));
        }
        let Tok::Word { text, quoted } = tok else {
            continue;
        };
        if let Some(setting) = EXTENSION_REPOSITORY_SETTINGS
            .iter()
            .chain(&EXTENSION_DIRECTORY_SETTINGS)
            .find(|s| text.eq_ignore_ascii_case(s))
        {
            found.push((ExtensionSql::Setting(setting.to_string()), *line));
            continue;
        }
        if text.eq_ignore_ascii_case(REPOSITORY_POLICY_SETTING) {
            if !sets_an_admitted_policy(&toks[k + 1..]) {
                let setting = REPOSITORY_POLICY_SETTING.to_string();
                found.push((ExtensionSql::Setting(setting), *line));
            }
            continue;
        }
        if !*quoted && text.eq_ignore_ascii_case("create") && is_statement_start(toks, k) {
            let stmt_end = toks[k..]
                .iter()
                .position(|(t, _)| *t == Tok::Other(';'))
                .map_or(toks.len(), |offset| k + offset);
            if let Some(verdict) = parse_create_extension_repository(&toks[k..stmt_end]) {
                found.push((ExtensionSql::ExtensionRepository(verdict), *line));
            }
            continue;
        }
        if !*quoted && text.eq_ignore_ascii_case("load") && is_statement_start(toks, k) {
            let name = match toks.get(k + 1) {
                Some((Tok::Word { text, quoted }, _))
                    if *quoted || !text.eq_ignore_ascii_case("from") =>
                {
                    text
                }
                Some((Tok::Str { raw, .. }, _)) => raw,
                _ => continue,
            };
            // DuckDB loads a name holding a `.`, a `/` or a `\` as the file it names, with or
            // without a `FROM`: a build no pin covers, so it is refused either way.
            if name.contains(['.', '/', '\\']) {
                found.push((ExtensionSql::LoadPath(name.clone()), *line));
            } else if is_kw(toks.get(k + 2), "from")
                && toks.len() > k + 3
                && let Some(from) = parse_install_from(&toks[k + 3..])
            {
                found.push((
                    ExtensionSql::Load {
                        name: name.to_lowercase(),
                        from,
                    },
                    *line,
                ));
            }
            continue;
        }
        // `t.install` is a column, not a statement.
        if *quoted
            || !text.eq_ignore_ascii_case("install")
            || k > 0 && toks[k - 1].0 == Tok::Other('.')
        {
            continue;
        }
        // DuckDB v2.0+ supports `[FORCE] INSTALL AND LOAD <ext> [FROM <repo>]`.
        // Skip the consumed `AND LOAD` tokens so `LOAD` is not double-processed, while
        // still visiting the extension name and following tokens in later iterations.
        let is_and_load = is_kw(toks.get(k + 1), "and") && is_kw(toks.get(k + 2), "load");
        let name_idx = if is_and_load {
            skip_until = k + 3;
            k + 3
        } else {
            k + 1
        };
        let name = match toks.get(name_idx) {
            Some((Tok::Word { text, quoted }, _))
                if *quoted || !text.eq_ignore_ascii_case("from") =>
            {
                text
            }
            // DuckDB installs the string as it is written: `INSTALL E'a\x5fb'` installs a
            // file `a\x5fb`, so a backslash in it makes it a path.
            Some((Tok::Str { raw, .. }, _)) => raw,
            _ => continue,
        };
        if name.contains(['.', '/', '\\']) {
            found.push((ExtensionSql::InstallPath(name.clone()), *line));
            continue;
        }
        let from = if is_kw(toks.get(name_idx + 1), "from") && toks.len() > name_idx + 2 {
            let Some(from) = parse_install_from(&toks[name_idx + 2..]) else {
                continue;
            };
            from
        } else {
            InstallFrom::Core
        };
        let name = name.to_lowercase();
        found.push((ExtensionSql::Install { name, from }, *line));
    }
    found
}

/// One SQL file or inline query a Protocol runs, and the step, block or hook that runs it.
pub(crate) struct ProtocolSql {
    /// `step 'load'`, `block 'if_prices'`, or `hook on_init 'setup'`.
    pub(crate) place: String,
    /// The step's or block's name, or `None` for a hook: what `ARC_FAILED_STEP` names when
    /// the check just before it runs refuses it.
    pub(crate) step: Option<String>,
    /// The file as the manifest names it, or `"only_if"` / `"wait.for.query"` for inline SQL.
    pub(crate) file: String,
    pub(crate) path: PathBuf,
    /// Inline SQL text for a block's `only_if` or a wait's `query`; `None` for a file on disk.
    pub(crate) inline: Option<String>,
}

impl ProtocolSql {
    /// The SQL file `step` runs, or `None` when it runs a command or an operator.
    pub(crate) fn step(step: &Step, dir: &Path) -> Option<Self> {
        Self::new(
            format!("step '{}'", step.name),
            Some(step.name.clone()),
            step,
            dir,
        )
    }

    /// The inline `only_if` query of `block`, or `None` when the block has no condition.
    pub(crate) fn condition(block: &Step) -> Option<Self> {
        block.only_if.as_ref().map(|sql| ProtocolSql {
            place: format!("block '{}'", block.name),
            step: Some(block.name.clone()),
            file: "only_if".to_string(),
            path: PathBuf::from("only_if"),
            inline: Some(sql.clone()),
        })
    }

    /// The inline `wait.for.query` of `step`, or `None` when the step has none.
    pub(crate) fn wait_query(step: &Step) -> Option<Self> {
        step.wait
            .as_ref()
            .and_then(|w| w.r#for.query.as_ref())
            .map(|sql| ProtocolSql {
                place: format!("step '{}'", step.name),
                step: Some(step.name.clone()),
                file: "wait.for.query".to_string(),
                path: PathBuf::from("wait.for.query"),
                inline: Some(sql.clone()),
            })
    }

    /// The SQL file the hook in `slot` runs, or `None` when it runs a command.
    pub(crate) fn hook(slot: &str, hook: &Step, dir: &Path) -> Option<Self> {
        Self::new(format!("hook {slot} '{}'", hook.name), None, hook, dir)
    }

    fn new(place: String, name: Option<String>, step: &Step, dir: &Path) -> Option<Self> {
        step.sql_file().map(|file| ProtocolSql {
            place,
            step: name,
            file: file.to_string(),
            path: dir.join(file),
            inline: None,
        })
    }

    /// The SQL bytes of this source: its inline text when present, otherwise the file on disk.
    fn read_bytes(&self) -> Option<Vec<u8>> {
        match &self.inline {
            Some(sql) => Some(sql.as_bytes().to_vec()),
            None => std::fs::read(&self.path).ok(),
        }
    }
}

/// Every SQL file or inline query a Protocol's blocks, steps and hooks run: in run order,
/// then the hooks.
pub(crate) fn protocol_sql(manifest: &Manifest, dir: &Path) -> Vec<ProtocolSql> {
    let hooks = [
        ("on_init", &manifest.hooks.on_init),
        ("on_success", &manifest.hooks.on_success),
        ("on_failure", &manifest.hooks.on_failure),
        ("on_exit", &manifest.hooks.on_exit),
    ];
    let steps = manifest.in_run_order().into_iter().filter_map(|step| {
        if step.is_block() {
            ProtocolSql::condition(step)
        } else if step.wait.is_some() {
            ProtocolSql::wait_query(step)
        } else {
            ProtocolSql::step(step, dir)
        }
    });
    let hooks = hooks
        .into_iter()
        .filter_map(|(slot, hook)| ProtocolSql::hook(slot, hook.as_ref()?, dir));
    steps.chain(hooks).collect()
}

/// What [`check_extension_installs`] found in a Protocol it did not refuse.
#[derive(Debug, PartialEq)]
pub(crate) struct ExtensionInstalls {
    /// One warning for each vetted extension whose entry does not name the engine's
    /// version, then one for each step or hook whose SQL can run or write SQL that is not
    /// in its file.
    pub(crate) warnings: Vec<String>,
    /// Each vetted community extension the SQL installs `FROM community`, once, in the order
    /// the Protocol first installs it.
    pub(crate) installed: Vec<String>,
    /// Each extension the SQL installs by name, from DuckDB's own repository or `FROM
    /// community`, once, in the order the Protocol first installs it: what the run log
    /// names first, before each other extension a step's process reports it loaded.
    pub(crate) recorded: Vec<String>,
    /// The tokens of each file the check read, which the check of each file just before it
    /// runs reads again when the file has not changed.
    pub(crate) tokens: TokenCache,
}

/// What the check reads in one SQL file: a line for each statement it refuses, each vetted
/// community extension the file installs `FROM community`, once, in the order the file first
/// installs it, each extension it installs by name from DuckDB's own repository or `FROM
/// community`, likewise, and each place the file runs SQL that is not in it.
pub(super) struct FileCheck {
    pub(super) refusals: Vec<String>,
    pub(super) installed: Vec<&'static VettedExtensionInfo>,
    pub(super) recorded: Vec<String>,
    shapes: Vec<(RunTimeSql, usize)>,
}

/// Add each name in `names` that `list` does not hold to its end, in order.
fn add_new(list: &mut Vec<String>, names: impl IntoIterator<Item = String>) {
    for name in names {
        if !list.contains(&name) {
            list.push(name);
        }
    }
}

/// Check the SQL file `source` runs, whose tokens are `tokens`, as
/// [`check_extension_installs`] checks each file.
pub(super) fn check_file(source: &ProtocolSql, tokens: &FileTokens) -> FileCheck {
    let vetted = vetted_extensions();
    let mut found = FileCheck {
        refusals: Vec::new(),
        installed: Vec::new(),
        recorded: Vec::new(),
        shapes: Vec::new(),
    };
    fn record_vetted(found: &mut FileCheck, entry: &'static VettedExtensionInfo, name: String) {
        if !found.installed.iter().any(|seen| seen.name == entry.name) {
            found.installed.push(entry);
        }
        add_new(&mut found.recorded, [name]);
    }
    for (finding, line) in scan_extension_sql(tokens) {
        let why = match finding {
            ExtensionSql::RunTime(shape) => {
                found.shapes.push((shape, line));
                continue;
            }
            ExtensionSql::ExtensionRepository(RepoStatement::Admitted) => continue,
            ExtensionSql::ExtensionRepository(RepoStatement::Refused(reason)) => reason,
            ExtensionSql::Install {
                name,
                from: InstallFrom::Core,
            } => {
                add_new(&mut found.recorded, [name]);
                continue;
            }
            ExtensionSql::Install {
                name,
                from: InstallFrom::Community,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::Community => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "installs {name} from the community registry, and {name} is vetted from {}, not community",
                    entry.source.alias()
                ),
                None => format!(
                    "installs {name} from the community registry, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Install {
                name,
                from: InstallFrom::QueryFarm,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::QueryFarm => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "installs {name} from Query.Farm's repository, and {name} is vetted from {}, not {QUERY_FARM_ALIAS}",
                    entry.source.alias()
                ),
                None => format!(
                    "installs {name} from Query.Farm's repository, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Install {
                name,
                from: InstallFrom::Alias(repository),
            } => format!(
                "installs {name} from the repository {repository}; a vetted extension is installed FROM community or FROM {QUERY_FARM_ALIAS}"
            ),
            ExtensionSql::Install {
                name,
                from: InstallFrom::Address(address),
            } => format!("installs {name} from the address '{address}'"),
            ExtensionSql::InstallPath(path) => {
                format!("installs the extension at '{path}'")
            }
            ExtensionSql::Load {
                from: InstallFrom::Core,
                ..
            } => continue,
            ExtensionSql::Load {
                name,
                from: InstallFrom::Community,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::Community => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "loads {name} from the community registry, and {name} is vetted from {}, not community",
                    entry.source.alias()
                ),
                None => format!(
                    "loads {name} from the community registry, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Load {
                name,
                from: InstallFrom::QueryFarm,
            } => match vetted.iter().find(|entry| entry.name == name) {
                Some(entry) if entry.source == ExtensionSource::QueryFarm => {
                    record_vetted(&mut found, entry, name);
                    continue;
                }
                Some(entry) => format!(
                    "loads {name} from Query.Farm's repository, and {name} is vetted from {}, not {QUERY_FARM_ALIAS}",
                    entry.source.alias()
                ),
                None => format!(
                    "loads {name} from Query.Farm's repository, and {name} is not on the vetted list"
                ),
            },
            ExtensionSql::Load {
                name,
                from: InstallFrom::Alias(repository),
            } => format!(
                "loads {name} from the repository {repository}; a vetted extension is loaded FROM community or FROM {QUERY_FARM_ALIAS}"
            ),
            ExtensionSql::Load {
                name,
                from: InstallFrom::Address(address),
            } => format!("loads {name} from the address '{address}'"),
            ExtensionSql::LoadPath(path) => {
                format!("loads the extension at '{path}'")
            }
            ExtensionSql::Setting(setting) if setting == REPOSITORY_POLICY_SETTING => format!(
                "names the setting {setting}, which decides which extension repositories DuckDB adds and trusts; a step may only set it to 'allowed', 'hosts_only' or 'forbidden'"
            ),
            ExtensionSql::Setting(setting)
                if EXTENSION_DIRECTORY_SETTINGS.contains(&setting.as_str()) =>
            {
                format!(
                    "names the setting {setting}, which moves where DuckDB keeps the extensions it installs"
                )
            }
            ExtensionSql::Setting(setting) => format!(
                "names the setting {setting}, which moves where DuckDB installs an extension from"
            ),
            ExtensionSql::ParserSwitch(name) if name == "current_dialect" => format!(
                "names {name}, which hands the SQL after it to a dialect an extension registers, whose tokenizer and grammar arc does not read"
            ),
            ExtensionSql::ParserSwitch(name) => format!(
                "names {name}, which switches DuckDB to a second parser whose comments and strings arc does not read"
            ),
        };
        found.refusals.push(format!(
            "{} ({}, line {line}) {why}",
            source.place, source.file
        ));
    }
    found
}

/// Refuse a Protocol whose SQL installs a DuckDB extension off the vetted list, before a
/// step runs; otherwise return the vetted community extensions it installs, one warning
/// for each whose entry does not name the engine's version, and one for each step or hook
/// whose SQL can run or write SQL that is not in its file, as [`scan_run_time_sql`] finds it.
///
/// Refused: `INSTALL <name> FROM community` for a name not on the list; an `INSTALL` from
/// an address or from a repository other than `core` and `community`; an `INSTALL` whose
/// name is a path or an address; a statement naming a setting in
/// [`EXTENSION_REPOSITORY_SETTINGS`] or [`EXTENSION_DIRECTORY_SETTINGS`], or
/// [`REPOSITORY_POLICY_SETTING`] other than to set an admitted value; and a statement
/// naming a name in [`PARSER_SWITCHES`]. An `INSTALL` from `core` is not checked, and neither
/// is `LOAD`, because SQL does not say where a loaded extension was installed from. No
/// variable lifts the refusal.
///
/// It reads each file as it is before the run, and [`ExtensionRecheck::check`] reads each
/// step's and hook's file again, and checks it again, just before it runs. Neither is a
/// boundary: a `command:` step can start a DuckDB
/// of its own and install what it likes, and a process an earlier step leaves running can
/// write a file after the check just before it runs has read it.
///
/// Each file is read from the tokens `engine`'s DuckDB gives for it. A file it gives no
/// tokens for, or tokens arc cannot read, is refused: arc does not fall back to a reading of
/// its own.
pub(crate) fn check_extension_installs(
    sql: &[ProtocolSql],
    engine_version: Option<&semver::Version>,
    engine: &dyn Engine,
) -> Result<ExtensionInstalls> {
    check_extension_installs_with_secrets(sql, &[], engine_version, engine)
}

/// [`check_extension_installs`], also checking the DuckDB extensions required by top-level
/// `manifest.secrets:` declarations so an unvetted or mis-sourced community secret extension
/// is refused before step 1, and any vetted community secret extension flows into
/// [`check_extension_pins`].
pub(crate) fn check_extension_installs_with_secrets(
    sql: &[ProtocolSql],
    secret_extensions: &[crate::secrets::RequiredSecretExtension],
    engine_version: Option<&semver::Version>,
    engine: &dyn Engine,
) -> Result<ExtensionInstalls> {
    let mut tokens = TokenCache::default();
    let mut refusals = Vec::new();
    let mut installed: Vec<&VettedExtensionInfo> = Vec::new();
    let mut recorded = Vec::new();
    let mut unread = Vec::new();
    for source in sql {
        // A file that is not there before the run is checked just before the step or hook
        // that runs it.
        let Some(bytes) = source.read_bytes() else {
            continue;
        };
        let found = match tokens.get(&bytes, |file| engine.tokenize(file)) {
            Ok(file_tokens) => check_file(source, file_tokens),
            Err(refusal) => return Err(not_read(source, refusal)),
        };
        refusals.extend(found.refusals);
        for entry in found.installed {
            if !installed.iter().any(|seen| seen.name == entry.name) {
                installed.push(entry);
            }
        }
        add_new(&mut recorded, found.recorded);
        if !found.shapes.is_empty() {
            unread.push((source, found.shapes));
        }
    }
    let vetted = vetted_extensions();
    for ext in secret_extensions {
        match ext.repository.as_str() {
            "core" => {
                // Core secret extensions (`httpfs`, `azure`) are permitted without a vetted-list
                // entry. Do not pre-record them in `recorded`: the run log records extensions
                // that steps actually install or report loaded.
            }
            "community" => match vetted.iter().find(|entry| entry.name == ext.name) {
                Some(entry) if entry.source == ExtensionSource::Community => {
                    if !installed.iter().any(|seen| seen.name == entry.name) {
                        installed.push(entry);
                    }
                    add_new(&mut recorded, [ext.name.clone()]);
                }
                Some(entry) => {
                    for secret in &ext.secrets {
                        refusals.push(format!(
                            "secrets.{secret} requires extension {} from the community registry, \
                             and {} is vetted from {}, not community",
                            ext.name,
                            ext.name,
                            entry.source.alias()
                        ));
                    }
                }
                None => {
                    for secret in &ext.secrets {
                        refusals.push(format!(
                            "secrets.{secret} requires extension {} from the community registry, \
                             and {} is not on the vetted list",
                            ext.name, ext.name
                        ));
                    }
                }
            },
            other => {
                for secret in &ext.secrets {
                    refusals.push(format!(
                        "secrets.{secret} requires extension {} from repository '{other}', \
                         which is not permitted",
                        ext.name
                    ));
                }
            }
        }
    }
    if !refusals.is_empty() {
        return Err(Error::ExtensionRefused { refusals });
    }
    let names = installed
        .iter()
        .map(|entry| entry.name.to_string())
        .collect();
    let warnings = installed
        .into_iter()
        .filter_map(|entry| unvetted_version_warning(entry, engine_version))
        .chain(
            unread
                .into_iter()
                .map(|(source, shapes)| run_time_warning(source, shapes)),
        )
        .collect();
    Ok(ExtensionInstalls {
        warnings,
        installed: names,
        recorded,
        tokens,
    })
}

/// Prefix of the temporary DuckDB secrets `connection_prelude` creates for attached
/// connections. Step SQL may only name one as the second argument of `snowflake_query(...)`.
const CONN_SECRET_PREFIX: &str = "__arc_conn_";

/// Every token in `tokens` that names an internal `__arc_conn_` connection secret outside
/// `snowflake_query(<expr>, '__arc_conn_<name>')`, each with its 1-based line number.
pub(crate) fn scan_connection_secret_refs(tokens: &FileTokens) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for batch in &tokens.batches {
        let last_line = batch.lines.last().copied().unwrap_or(1);
        let toks = to_tok(batch.text.as_bytes(), &batch.tokens);
        for (k, (tok, line)) in toks.iter().enumerate() {
            let file_line = batch
                .lines
                .get(line.saturating_sub(1))
                .copied()
                .unwrap_or(last_line);
            match tok {
                Tok::Word { text, .. }
                    if text.to_ascii_lowercase().contains(CONN_SECRET_PREFIX) =>
                {
                    found.push((text.clone(), file_line));
                }
                Tok::Str { text, raw }
                    if text.to_ascii_lowercase().contains(CONN_SECRET_PREFIX)
                        || raw.to_ascii_lowercase().contains(CONN_SECRET_PREFIX) =>
                {
                    if !is_snowflake_query_secret_arg(&toks, k, text, raw) {
                        found.push((text.clone(), file_line));
                    }
                }
                _ => {}
            }
        }
    }
    found
}

/// Whether `toks[k]` is a plain `'__arc_conn_<name>'` string literal appearing as the exact
/// second argument of `snowflake_query(<expr>, '__arc_conn_<name>')`.
fn is_snowflake_query_secret_arg(toks: &[(Tok, usize)], k: usize, text: &str, raw: &str) -> bool {
    if text != raw {
        return false;
    }
    let Some(suffix) = text
        .get(..CONN_SECRET_PREFIX.len())
        .filter(|head| head.eq_ignore_ascii_case(CONN_SECRET_PREFIX))
        .map(|_| &text[CONN_SECRET_PREFIX.len()..])
    else {
        return false;
    };
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return false;
    }
    if !matches!(toks.get(k + 1), Some((Tok::Other(')'), _))) {
        return false;
    }
    if k < 4 || !matches!(toks.get(k - 1), Some((Tok::Other(','), _))) {
        return false;
    }
    let mut depth = 0usize;
    let mut open = None;
    for j in (0..k - 1).rev() {
        match toks[j].0 {
            Tok::Other(')') => depth += 1,
            Tok::Other('(') => {
                if depth == 0 {
                    open = Some(j);
                    break;
                }
                depth -= 1;
            }
            Tok::Other(',') if depth == 0 => return false,
            _ => {}
        }
    }
    let Some(open) = open else {
        return false;
    };
    // Require a non-empty first argument and `snowflake_query` immediately before `(`.
    open + 1 < k - 1
        && open >= 1
        && matches!(
            &toks[open - 1].0,
            Tok::Word { text, .. } if text.eq_ignore_ascii_case("snowflake_query")
        )
}

fn connection_secret_refusals(source: &ProtocolSql, tokens: &FileTokens) -> Vec<String> {
    scan_connection_secret_refs(tokens)
        .into_iter()
        .map(|(_, line)| {
            format!(
                "{} ({}, line {line}) names an internal connection secret (`__arc_conn_*`); \
                 a step's SQL cannot use a connection's credential directly",
                source.place, source.file
            )
        })
        .collect()
}

/// The refusal of the SQL file `source` runs when DuckDB gave no tokens for it, or tokens arc
/// cannot read.
fn not_read(source: &ProtocolSql, refusal: Refusal) -> Error {
    let reason = match refusal {
        Refusal::NotStarted { program, reason } | Refusal::NotRun { program, reason } => {
            format!("DuckDB `{program}` did not answer: {reason}")
        }
        Refusal::Unreadable(reason) => reason,
        not_2 @ Refusal::NotDuckDb2 { .. } => not_2.to_string(),
    };
    Error::SqlNotRead {
        place: source.place.clone(),
        step: source.step.clone(),
        file: source.file.clone(),
        reason,
    }
}

/// One standalone `INSTALL [AND LOAD] <name> [FROM core]` statement in a SQL file that may be
/// skipped if the DuckDB running the step reports `<name>` statically linked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CoreInstallCandidate {
    /// Lower-cased extension name as written in the statement.
    extension: String,
    /// 1-based line in the file where the statement starts.
    line: usize,
    /// `[start, end)` byte offsets of the full statement in the file (recorded in `SkippedInstall`).
    byte_range: (usize, usize),
    /// `[start, end)` byte offsets to replace with ASCII spaces in the rewritten SQL.
    /// Equals `byte_range` for `INSTALL <name> [FROM core]`; covers only the `INSTALL ... AND `
    /// prefix before `LOAD` for `INSTALL AND LOAD <name> [FROM core]` so `LOAD` stays intact.
    blank_range: (usize, usize),
}

/// Every standalone `INSTALL [AND LOAD] <name>` or `INSTALL [AND LOAD] <name> FROM core`
/// statement in `file`, read from `tokens` (DuckDB's own tokenization of each CLI batch),
/// with its file byte range.
///
/// Not matched: `FORCE INSTALL`, any `FROM` repository other than `core`, an address or file
/// path (`INSTALL '<path>'`), a statement with `VERSION` or other clauses, or an `INSTALL`
/// inside a comment, string, dot command, `#` line or runtime SQL such as `query(...)`.
pub(super) fn core_install_candidates(
    file: &[u8],
    tokens: &FileTokens,
) -> Vec<CoreInstallCandidate> {
    let mut found = Vec::new();
    for batch in &tokens.batches {
        let mut stmt_start = 0;
        let mut words: Vec<&Token> = Vec::new();
        for (i, token) in batch.tokens.iter().enumerate() {
            if token.word == ";" {
                if let Some(candidate) = match_core_install(
                    batch,
                    &batch.tokens[stmt_start..i],
                    &words,
                    token.start,
                    true,
                    file,
                ) {
                    found.push(candidate);
                }
                words.clear();
                stmt_start = i + 1;
            } else if !token.is_comment() {
                words.push(token);
            }
        }
        if let Some(candidate) = match_core_install(
            batch,
            &batch.tokens[stmt_start..],
            &words,
            batch.text.len(),
            false,
            file,
        ) {
            found.push(candidate);
        }
    }
    found
}

/// Match one statement of `batch` as a standalone `INSTALL [AND LOAD] <name>` or
/// `INSTALL [AND LOAD] <name> FROM core`, returning its lower-cased extension name, 1-based
/// file line, full statement `[start, end)` byte range, and `[start, end)` byte range to blank.
/// `end` is the byte offset of the terminating `;` when `terminated` is true.
fn match_core_install(
    batch: &BatchTokens,
    stmt_tokens: &[Token],
    words: &[&Token],
    end: usize,
    terminated: bool,
    file: &[u8],
) -> Option<CoreInstallCandidate> {
    let (first, last) = (*words.first()?, *words.last()?);
    let toks = to_tok(batch.text.as_bytes(), stmt_tokens);
    let (name_tok, is_and_load) = match toks.as_slice() {
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
        ] if kw.eq_ignore_ascii_case("install") => (name, false),
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
            (
                Tok::Word {
                    text: from_kw,
                    quoted: false,
                },
                _,
            ),
            (Tok::Word { text: repo, .. }, _),
        ] if kw.eq_ignore_ascii_case("install")
            && from_kw.eq_ignore_ascii_case("from")
            && repo == "core" =>
        {
            (name, false)
        }
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: and_kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: load_kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
        ] if kw.eq_ignore_ascii_case("install")
            && and_kw.eq_ignore_ascii_case("and")
            && load_kw.eq_ignore_ascii_case("load") =>
        {
            (name, true)
        }
        [
            (
                Tok::Word {
                    text: kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: and_kw,
                    quoted: false,
                },
                _,
            ),
            (
                Tok::Word {
                    text: load_kw,
                    quoted: false,
                },
                _,
            ),
            (name, _),
            (
                Tok::Word {
                    text: from_kw,
                    quoted: false,
                },
                _,
            ),
            (Tok::Word { text: repo, .. }, _),
        ] if kw.eq_ignore_ascii_case("install")
            && and_kw.eq_ignore_ascii_case("and")
            && load_kw.eq_ignore_ascii_case("load")
            && from_kw.eq_ignore_ascii_case("from")
            && repo == "core" =>
        {
            (name, true)
        }
        _ => return None,
    };
    let raw_name = match name_tok {
        Tok::Word { text, quoted } if *quoted || !text.eq_ignore_ascii_case("from") => text,
        Tok::Str { raw, .. } => raw,
        _ => return None,
    };
    if raw_name.contains(['.', '/', '\\']) {
        return None;
    }
    let batch_start = first.start;
    let batch_end = if terminated {
        end.checked_add(1)?
    } else {
        last.start.checked_add(last.word.len())?
    };
    let file_start = batch.origin.at(batch_start)?;
    let file_end = batch.origin.at(batch_end.checked_sub(1)?)?.checked_add(1)?;
    if file_start >= file_end || file_end > file.len() {
        return None;
    }
    let blank_end = if is_and_load {
        let load_tok = words
            .get(2)
            .filter(|t| t.word.eq_ignore_ascii_case("load"))?;
        let file_load_start = batch.origin.at(load_tok.start)?;
        if file_start >= file_load_start || file_load_start >= file_end {
            return None;
        }
        file_load_start
    } else {
        file_end
    };
    if let Ok(text) = std::str::from_utf8(file)
        && (!text.is_char_boundary(file_start)
            || !text.is_char_boundary(blank_end)
            || !text.is_char_boundary(file_end))
    {
        return None;
    }
    let batch_line = batch.text.get(..batch_start)?.matches('\n').count();
    let line = batch
        .lines
        .get(batch_line)
        .copied()
        .unwrap_or_else(|| batch.lines.last().copied().unwrap_or(1));
    Some(CoreInstallCandidate {
        extension: raw_name.to_lowercase(),
        line,
        byte_range: (file_start, file_end),
        blank_range: (file_start, blank_end),
    })
}

/// Blank out each candidate in `candidates` whose extension is in `statically_linked`, returning
/// the rewritten SQL bytes and the recorded [`SkippedInstall`] entries, or `None` when none match.
///
/// Each skipped span's bytes are replaced with ASCII spaces, keeping `\n`, `\r` and `\0`
/// intact so line numbers, column offsets and CLI line reading of every following statement stay
/// identical to the Protocol's file. For `INSTALL AND LOAD`, only the `INSTALL ... AND ` prefix
/// is blanked so `LOAD <name> [FROM core];` stays intact.
pub(super) fn strip_statically_linked_installs(
    source: &ProtocolSql,
    file: &[u8],
    candidates: Vec<CoreInstallCandidate>,
    statically_linked: &BTreeSet<String>,
) -> Option<(Vec<u8>, Vec<SkippedInstall>)> {
    let matched: Vec<CoreInstallCandidate> = candidates
        .into_iter()
        .filter(|c| statically_linked.contains(&c.extension))
        .collect();
    if matched.is_empty() {
        return None;
    }
    let mut rewritten = file.to_vec();
    let mut skipped = Vec::with_capacity(matched.len());
    for candidate in matched {
        let (start, end) = candidate.byte_range;
        let (blank_start, blank_end) = candidate.blank_range;
        let statement = String::from_utf8_lossy(&file[start..end]).into_owned();
        for b in &mut rewritten[blank_start..blank_end] {
            if !matches!(*b, b'\n' | b'\r' | 0) {
                *b = b' ';
            }
        }
        skipped.push(SkippedInstall {
            place: source.place.clone(),
            step: source.step.clone(),
            file: source.file.clone(),
            extension: candidate.extension,
            statement,
            line: candidate.line,
            byte_range: [start, end],
        });
    }
    Some((rewritten, skipped))
}

/// The SQL file `execute_sql` runs for a step or hook: either the Protocol's own file, or a
/// temporary copy with skipped `INSTALL` statements blanked out (removed when this is dropped).
pub(crate) struct PreparedSql {
    path: PathBuf,
    _temp: Option<AnswerDir>,
}

impl PreparedSql {
    fn original(path: &Path) -> Self {
        PreparedSql {
            path: path.to_path_buf(),
            _temp: None,
        }
    }

    /// Write `bytes` into a fresh temporary directory under the original file's name so the
    /// Protocol's file on disk stays unchanged.
    pub(crate) fn copy(original: &Path, bytes: &[u8]) -> Result<Self> {
        let failed = |source: std::io::Error| Error::StepExecution {
            step: original.display().to_string(),
            source,
        };
        let temp = AnswerDir::new().ok_or_else(|| {
            failed(std::io::Error::other(
                "arc could not make a temporary directory for the step's SQL",
            ))
        })?;
        let file_name = original
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("step.sql"));
        let copy_path = temp.path().join(file_name);
        std::fs::write(&copy_path, bytes).map_err(failed)?;
        Ok(PreparedSql {
            path: copy_path,
            _temp: Some(temp),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn is_copy(&self) -> bool {
        self._temp.is_some()
    }
}

/// The check of each SQL step's and hook's file just before it runs, for a file a step
/// earlier in the run wrote over or wrote where there was none. It holds what the checks
/// before the run found, and what each check since has found, so a file that has not changed
/// since the check before the run read it draws nothing: it holds no statement that check
/// refused, each extension it installs has been compared with its pin, and each warning it
/// draws has been printed. It also caches which extensions the DuckDB CLI reports statically
/// linked and records any `INSTALL` statements skipped for them.
#[derive(Default)]
pub(crate) struct ExtensionRecheck {
    /// Each vetted community extension a check has found.
    installed: Vec<String>,
    /// Each extension a file a check passed installs by name, from DuckDB's own repository
    /// or `FROM community`, once, in the order the run first found it.
    recorded: Vec<String>,
    /// Each pinned extension a check installed and found equal to its pin.
    pinned: Vec<PinnedExtension>,
    /// Each extension DuckDB reported loaded in the process of a SQL step or hook that passed,
    /// which the run log names after `recorded`.
    loaded: LoadedExtensions,
    /// The extensions (names and aliases, lower-cased) the DuckDB CLI reports statically
    /// linked, asked lazily once per run only when a file holds a candidate `INSTALL`.
    statically_linked: Option<BTreeSet<String>>,
    /// Each `INSTALL` statement skipped for a statically linked extension, in execution order.
    skipped_installs: Vec<SkippedInstall>,
    /// Each warning printed so far.
    warned: HashSet<String>,
    /// The tokens of each file a check has read, shared with the check before the run.
    tokens: TokenCache,
    pins: ExtensionPins,
    engine_version: Option<semver::Version>,
}

impl ExtensionRecheck {
    /// From what the checks before the run found: the vetted extensions
    /// [`check_extension_installs`] found, the extensions [`check_extension_pins`] found equal
    /// to their pins, and each warning the two printed.
    pub(crate) fn new(
        installs: ExtensionInstalls,
        pinned: Vec<PinnedExtension>,
        pin_warnings: Vec<String>,
        pins: &ExtensionPins,
        engine_version: Option<&semver::Version>,
    ) -> Self {
        ExtensionRecheck {
            installed: installs.installed,
            recorded: installs.recorded,
            pinned,
            loaded: LoadedExtensions::default(),
            statically_linked: None,
            skipped_installs: Vec::new(),
            warned: installs.warnings.into_iter().chain(pin_warnings).collect(),
            tokens: installs.tokens,
            pins: pins.clone(),
            engine_version: engine_version.cloned(),
        }
    }

    /// Each pinned extension a check found equal to its pin, before the run or just before a
    /// step or hook ran, which [`recheck_extension_pins`] hashes again when the run ends.
    pub(crate) fn pinned(&self) -> &[PinnedExtension] {
        &self.pinned
    }

    /// Each extension a file a check passed installs by name, from DuckDB's own repository or
    /// `FROM community`, once, in the order the run first found it: the extensions the run
    /// record names first, before each other extension a step's process reports it loaded.
    pub(crate) fn recorded(&self) -> &[String] {
        &self.recorded
    }

    /// Each extension DuckDB reported loaded in the process of a SQL step or hook that passed:
    /// the extensions the run log names after [`Self::recorded`].
    pub(crate) fn loaded(&self) -> &LoadedExtensions {
        &self.loaded
    }

    /// What a SQL step or hook adds each extension its process reported loaded to.
    pub(crate) fn loaded_mut(&mut self) -> &mut LoadedExtensions {
        &mut self.loaded
    }

    /// Each `INSTALL` statement skipped for a statically linked extension during this run.
    pub(crate) fn skipped_installs(&self) -> &[SkippedInstall] {
        &self.skipped_installs
    }

    /// The extensions (names and aliases, lower-cased) `engine` reports statically linked,
    /// asked once per run and shared with the check of each file.
    pub(crate) fn statically_linked(&mut self, engine: &dyn Engine) -> &BTreeSet<String> {
        self.statically_linked
            .get_or_insert_with(|| engine.statically_linked_extensions())
    }

    /// Add what [`check_connection_extensions`] found before the run: the extensions equal
    /// to their pins, hashed again when the run ends, and the warnings it gave, which the
    /// check of a file then does not print again.
    pub(crate) fn add_connection_extensions(
        &mut self,
        pinned: Vec<PinnedExtension>,
        warnings: &[String],
    ) {
        for found in pinned {
            if !self.pinned.contains(&found) {
                self.pinned.push(found);
            }
        }
        self.warned.extend(warnings.iter().cloned());
    }

    /// Fold what [`ensure_declared_extensions`] validated and ensured before the run into
    /// this recheck state: canonical extension names join `recorded` (for
    /// `run.engine.extensions`, avoiding duplicate or null-provenance entries when a step
    /// declares an alias such as `sqlite`), third-party names join `installed` (so per-step
    /// SQL rechecks do not duplicate work), pinned extensions join `pinned` (for end-of-run
    /// tamper recheck), and warnings are remembered so they are not printed twice.
    pub(crate) fn add_declared_extensions(
        &mut self,
        outcomes: &[ExtensionEnsureOutcome],
        pinned: Vec<PinnedExtension>,
        warnings: &[String],
    ) {
        add_new(
            &mut self.recorded,
            outcomes.iter().map(|o| o.canonical_name.clone()),
        );
        for outcome in outcomes {
            if outcome.source != ExtensionSource::Core
                && !self.installed.iter().any(|seen| seen == &outcome.name)
            {
                self.installed.push(outcome.name.clone());
            }
        }
        for found in pinned {
            if !self.pinned.contains(&found) {
                self.pinned.push(found);
            }
        }
        self.warned.extend(warnings.iter().cloned());
    }

    /// Just before the step or hook `source` names runs: read its file again, refuse it on
    /// what [`check_extension_installs`] refuses in a file, and check each vetted community
    /// extension it installs that no check has found against its pin, as
    /// [`check_extension_pins`] does. Returns each warning those two give that the run has not
    /// printed. A file arc cannot open is left to the engine, which reports it when it runs
    /// the file next; a file whose tokens DuckDB does not give, or gives in a form arc cannot
    /// read, is refused with [`Error::SqlNotRead`].
    pub(crate) fn check(
        &mut self,
        engine: &dyn Engine,
        source: &ProtocolSql,
    ) -> Result<Vec<String>> {
        let Some(bytes) = source.read_bytes() else {
            return Ok(Vec::new());
        };
        self.check_bytes(engine, source, &bytes)
    }

    /// [`Self::check`], plus preparing the SQL file to hand to DuckDB: if the file contains any
    /// standalone `INSTALL <name>` or `INSTALL <name> FROM core` for an extension `engine`
    /// reports statically linked, writes a temporary copy with those statements blanked out and
    /// records each skip. Otherwise returns the Protocol's original path unchanged.
    pub(crate) fn check_and_prepare(
        &mut self,
        engine: &dyn Engine,
        source: &ProtocolSql,
    ) -> Result<(Vec<String>, PreparedSql)> {
        let Some(bytes) = source.read_bytes() else {
            self.skipped_installs
                .retain(|entry| entry.place != source.place);
            return Ok((Vec::new(), PreparedSql::original(&source.path)));
        };
        let warnings = self.check_bytes(engine, source, &bytes)?;
        let candidates = {
            let file_tokens = self
                .tokens
                .get(&bytes, |file| engine.tokenize(file))
                .map_err(|refusal| not_read(source, refusal))?;
            core_install_candidates(&bytes, file_tokens)
        };
        // Replace any skips recorded by an earlier retry attempt of this same step/hook.
        self.skipped_installs
            .retain(|entry| entry.place != source.place);
        let prepared = if candidates.is_empty() {
            PreparedSql::original(&source.path)
        } else {
            let statically_linked = self
                .statically_linked
                .get_or_insert_with(|| engine.statically_linked_extensions());
            match strip_statically_linked_installs(source, &bytes, candidates, statically_linked) {
                Some((rewritten, skipped)) => {
                    let copy = PreparedSql::copy(&source.path, &rewritten)?;
                    self.skipped_installs.extend(skipped);
                    copy
                }
                None => PreparedSql::original(&source.path),
            }
        };
        Ok((warnings, prepared))
    }

    /// Refuse any SQL file in `sql` that names an internal `__arc_conn_` connection secret
    /// outside `snowflake_query(...)`, reusing the already-cached tokens from preflight.
    pub(crate) fn refuse_connection_secret_refs(
        &mut self,
        sql: &[ProtocolSql],
        engine: &dyn Engine,
    ) -> Result<()> {
        let mut refusals = Vec::new();
        for source in sql {
            let Some(bytes) = source.read_bytes() else {
                continue;
            };
            let file_tokens = self
                .tokens
                .get(&bytes, |file| engine.tokenize(file))
                .map_err(|refusal| not_read(source, refusal))?;
            refusals.extend(connection_secret_refusals(source, file_tokens));
        }
        if !refusals.is_empty() {
            return Err(Error::SqlReader(refusals.join("\n")));
        }
        Ok(())
    }

    fn check_bytes(
        &mut self,
        engine: &dyn Engine,
        source: &ProtocolSql,
        bytes: &[u8],
    ) -> Result<Vec<String>> {
        let (found, secret_refusals) = match self.tokens.get(bytes, |file| engine.tokenize(file)) {
            Ok(file_tokens) => (
                check_file(source, file_tokens),
                connection_secret_refusals(source, file_tokens),
            ),
            Err(refusal) => return Err(not_read(source, refusal)),
        };
        if !secret_refusals.is_empty() {
            return Err(Error::ConnectionSecretRefusedBeforeItRan {
                place: source.place.clone(),
                step: source.step.clone(),
                refusals: secret_refusals,
            });
        }
        if !found.refusals.is_empty() {
            return Err(Error::ExtensionRefusedBeforeItRan {
                place: source.place.clone(),
                step: source.step.clone(),
                refusals: found.refusals,
            });
        }
        let new: Vec<&VettedExtensionInfo> = found
            .installed
            .into_iter()
            .filter(|entry| !self.installed.iter().any(|seen| seen == entry.name))
            .collect();
        let names: Vec<String> = new.iter().map(|entry| entry.name.to_string()).collect();
        let (pinned, pin_warnings) =
            check_extension_pins(engine, &names, &self.pins, self.engine_version.as_ref())
                .map_err(|e| match e {
                    Error::ExtensionPinRefused { refusals } => {
                        Error::ExtensionPinRefusedBeforeItRan {
                            place: source.place.clone(),
                            step: source.step.clone(),
                            refusals,
                        }
                    }
                    e => e,
                })?;
        let unread = (!found.shapes.is_empty()).then(|| run_time_warning(source, found.shapes));
        let warnings = new
            .into_iter()
            .filter_map(|entry| unvetted_version_warning(entry, self.engine_version.as_ref()))
            .chain(unread)
            .chain(pin_warnings)
            .filter(|warning| self.warned.insert(warning.clone()))
            .collect();
        self.installed.extend(names);
        add_new(&mut self.recorded, found.recorded);
        self.pinned.extend(pinned);
        Ok(warnings)
    }
}

#[cfg(test)]
mod connection_secret_tests {
    use super::*;

    fn w(text: &str) -> (Tok, usize) {
        (
            Tok::Word {
                text: text.to_string(),
                quoted: false,
            },
            1,
        )
    }

    fn s(text: &str) -> (Tok, usize) {
        (
            Tok::Str {
                text: text.to_string(),
                raw: text.to_string(),
            },
            1,
        )
    }

    fn o(c: char) -> (Tok, usize) {
        (Tok::Other(c), 1)
    }

    #[test]
    fn snowflake_query_second_arg_is_allowed_and_other_positions_refused() {
        let allowed = [
            w("SELECT"),
            o('*'),
            w("FROM"),
            w("snowflake_query"),
            o('('),
            s("SELECT 1"),
            o(','),
            s("__arc_conn_sf"),
            o(')'),
        ];
        assert!(is_snowflake_query_secret_arg(
            &allowed,
            7,
            "__arc_conn_sf",
            "__arc_conn_sf"
        ));

        // First argument is refused even inside `snowflake_query`.
        let first_arg = [
            w("snowflake_query"),
            o('('),
            s("__arc_conn_sf"),
            o(','),
            s("SELECT 1"),
            o(')'),
        ];
        assert!(!is_snowflake_query_secret_arg(
            &first_arg,
            2,
            "__arc_conn_sf",
            "__arc_conn_sf"
        ));

        // Other functions (`postgres_query`, `ATTACH`) are refused.
        let pg = [
            w("postgres_query"),
            o('('),
            s("SELECT 1"),
            o(','),
            s("__arc_conn_pg"),
            o(')'),
        ];
        assert!(!is_snowflake_query_secret_arg(
            &pg,
            4,
            "__arc_conn_pg",
            "__arc_conn_pg"
        ));

        // A third argument is refused.
        let three_args = [
            w("snowflake_query"),
            o('('),
            s("SELECT 1"),
            o(','),
            s("other"),
            o(','),
            s("__arc_conn_sf"),
            o(')'),
        ];
        assert!(!is_snowflake_query_secret_arg(
            &three_args,
            6,
            "__arc_conn_sf",
            "__arc_conn_sf"
        ));

        // Escaped strings (`text != raw`) or strings holding extra SQL are refused.
        let extra = [
            w("snowflake_query"),
            o('('),
            s("SELECT 1"),
            o(','),
            s("__arc_conn_sf; DROP TABLE x"),
            o(')'),
        ];
        assert!(!is_snowflake_query_secret_arg(
            &extra,
            4,
            "__arc_conn_sf; DROP TABLE x",
            "__arc_conn_sf; DROP TABLE x"
        ));
        assert!(!is_snowflake_query_secret_arg(
            &allowed,
            7,
            "__arc_conn_sf",
            "__arc_conn_\\x73f"
        ));
    }

    #[test]
    fn scan_connection_secret_refs_maps_batch_lines_to_file_lines() {
        use crate::duckdb_tokens::{BatchTokens, Token};
        let tokens = FileTokens {
            version: "v2.0.1".into(),
            batches: vec![
                BatchTokens {
                    text: "SELECT 1;".into(),
                    lines: vec![1],
                    origin: Origin::default(),
                    tokens: vec![
                        Token {
                            start: 0,
                            token_type: "KEYWORD".into(),
                            word: "SELECT".into(),
                        },
                        Token {
                            start: 7,
                            token_type: "NUMERIC_CONSTANT".into(),
                            word: "1".into(),
                        },
                    ],
                },
                BatchTokens {
                    text: "SELECT __arc_conn_down;".into(),
                    lines: vec![5],
                    origin: Origin::default(),
                    tokens: vec![
                        Token {
                            start: 0,
                            token_type: "KEYWORD".into(),
                            word: "SELECT".into(),
                        },
                        Token {
                            start: 7,
                            token_type: "IDENTIFIER".into(),
                            word: "__arc_conn_down".into(),
                        },
                    ],
                },
            ],
            literals: BTreeMap::new(),
        };
        assert_eq!(
            scan_connection_secret_refs(&tokens),
            vec![("__arc_conn_down".to_string(), 5)]
        );
    }
}
