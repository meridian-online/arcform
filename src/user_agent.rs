//! The name of the program that runs arc, put first in the User-Agent of arc's requests.
//!
//! An app that runs arc as a child process sets [`CALLER_ENV`] to its own product token
//! (`Brightfield/1.4`, say). arc then puts it before its own User-Agent in every request it
//! makes for a run: `http_fetch`, the freshness probes, the lake store, asset-pack downloads,
//! the `notify:` webhook, and the HTTP a SQL step's DuckDB sends when its file names an
//! address or httpfs. A server reading its logs
//! then counts those requests as the app's, and still sees that arc made them. Unset, or set
//! to nothing, arc sends what it always has.

use crate::error::{Error, Result};

/// Names the program running arc, in the form of a User-Agent product token.
pub const CALLER_ENV: &str = "ARC_USER_AGENT";

/// The longest caller name arc accepts, in bytes.
const MAX_LEN: usize = 200;

/// Why `value` cannot go in a User-Agent header, or nothing when it can. A header carries
/// visible ASCII and spaces; a line break would start a header of the caller's own making.
fn refusal(value: &str) -> Option<String> {
    if value.len() > MAX_LEN {
        return Some(format!("it is longer than {MAX_LEN} characters"));
    }
    if let Some(c) = value.chars().find(|c| !(' '..='~').contains(c)) {
        return Some(format!(
            "it holds {c:?}, and a User-Agent holds only visible ASCII characters and spaces"
        ));
    }
    None
}

/// The caller name `raw` gives: spaces trimmed, nothing when it is empty, and refused when
/// it cannot go in a header. Only spaces are trimmed, so a line break at either end is
/// refused like one in the middle.
fn parse(raw: &str) -> Result<Option<String>> {
    let value = raw.trim_matches(' ');
    if value.is_empty() {
        return Ok(None);
    }
    match refusal(value) {
        Some(reason) => Err(Error::UserAgentInvalid {
            var: CALLER_ENV,
            reason,
        }),
        None => Ok(Some(value.to_string())),
    }
}

/// The caller name [`CALLER_ENV`] gives, or nothing when it is unset or empty. A value that
/// cannot go in a header is refused, so a run checks it before it starts.
pub(crate) fn caller() -> Result<Option<String>> {
    match std::env::var_os(CALLER_ENV) {
        None => Ok(None),
        Some(raw) => match raw.into_string() {
            Ok(raw) => parse(&raw),
            Err(_) => Err(Error::UserAgentInvalid {
                var: CALLER_ENV,
                reason: "it is not valid Unicode".to_string(),
            }),
        },
    }
}

/// `own`, arc's User-Agent for a request, with the caller's name before it when
/// [`CALLER_ENV`] gives a usable one. A run has already refused one it cannot use, so here
/// such a value is left out rather than sent.
pub(crate) fn naming_caller(own: &str) -> String {
    with_caller(caller().ok().flatten().as_deref(), own)
}

/// `own` with `caller` and a space before it, or `own` alone.
fn with_caller(caller: Option<&str>, own: &str) -> String {
    match caller {
        Some(caller) => format!("{caller} {own}"),
        None => own.to_string(),
    }
}

/// The SQL that has a DuckDB started for a step send `caller` before DuckDB's own
/// User-Agent. DuckDB fixes `custom_user_agent` when a database opens, which its shell
/// gives no way to set, so this sets the header itself through `extra_http_headers`,
/// built from the User-Agent DuckDB would have sent. `caller` has passed [`refusal`].
pub(crate) fn duckdb_sql(caller: &str) -> String {
    let caller = caller.replace('\'', "''");
    "SET VARIABLE arc_user_agent = (SELECT user_agent FROM pragma_user_agent()); \
     SET extra_http_headers = MAP {'User-Agent': '"
        .to_string()
        + &caller
        + " ' || getvariable('arc_user_agent')}; RESET VARIABLE arc_user_agent;"
}

/// Whether a SQL step's file can send a request: it names an address (`https://`,
/// `s3://`, a lake's data path) or httpfs itself. Setting the header loads httpfs, so a file
/// that does neither is left as it was. An address the step builds at run time, from
/// `getenv` or a table, or reaches through a view, macro or lake catalogue made elsewhere, is
/// not seen here, and that step's DuckDB sends its own User-Agent.
pub(crate) fn sql_may_reach_network(sql: &str) -> bool {
    sql.contains("://") || sql.to_ascii_lowercase().contains("httpfs")
}

/// Whether a connection prelude attaches something over HTTP or an object store. The
/// prelude loads httpfs for exactly those (an `s3://` or `http(s)://` path, an S3 secret);
/// a `postgresql://` address or a local file in it reaches no such place, so its `://`
/// says nothing.
pub(crate) fn prelude_may_reach_network(prelude: &str) -> bool {
    prelude.to_ascii_lowercase().contains("httpfs")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_or_blank_value_names_no_caller() {
        assert_eq!(parse("").unwrap(), None);
        assert_eq!(parse("   ").unwrap(), None);
    }

    #[test]
    fn a_product_token_is_trimmed_and_kept() {
        assert_eq!(
            parse("  Brightfield/1.4 (+https://example.org)  ").unwrap(),
            Some("Brightfield/1.4 (+https://example.org)".to_string())
        );
    }

    #[test]
    fn a_line_break_or_control_character_is_refused() {
        for bad in [
            "a\r\nX-Evil: 1",
            "a\nb",
            "tab\there",
            "nul\0",
            "MyApp/1\r\n",
            "\t",
        ] {
            let err = parse(bad).unwrap_err().to_string();
            assert!(err.contains(CALLER_ENV), "{err}");
            assert!(err.contains("visible ASCII"), "{err}");
        }
    }

    #[test]
    fn non_ascii_and_overlong_values_are_refused() {
        assert!(parse("Brïghtfield/1").is_err());
        assert!(parse("\u{00A0}Brightfield/1").is_err());
        assert!(parse(&"a".repeat(MAX_LEN)).is_ok());
        let err = parse(&"a".repeat(MAX_LEN + 1)).unwrap_err().to_string();
        assert!(err.contains("longer than"), "{err}");
    }

    #[test]
    fn the_caller_goes_before_arcs_own_name() {
        assert_eq!(
            with_caller(Some("Brightfield/1.4"), "arcform-http_fetch/1"),
            "Brightfield/1.4 arcform-http_fetch/1"
        );
        assert_eq!(
            with_caller(None, "arcform-http_fetch/1"),
            "arcform-http_fetch/1"
        );
    }

    #[test]
    fn only_sql_naming_an_address_or_httpfs_may_reach_the_network() {
        assert!(sql_may_reach_network(
            "SELECT * FROM 'https://example.org/a.csv'"
        ));
        assert!(sql_may_reach_network("COPY t TO 's3://bucket/t.parquet'"));
        assert!(sql_may_reach_network("LOAD HTTPFS;"));
        assert!(!sql_may_reach_network(
            "CREATE TABLE t AS SELECT * FROM 'data/a.csv'"
        ));
    }

    #[test]
    fn only_a_prelude_loading_httpfs_may_reach_the_network() {
        assert!(prelude_may_reach_network(
            "LOAD httpfs;\nATTACH 'ducklake:x' AS lake (DATA_PATH 's3://bucket/lake/');"
        ));
        assert!(!prelude_may_reach_network(
            "LOAD postgres;\nATTACH 'postgresql://db.example/app' AS app (TYPE postgres);"
        ));
    }

    #[test]
    fn a_quote_in_the_caller_is_doubled_in_duckdbs_sql() {
        let sql = duckdb_sql("O'Brien/1");
        assert!(
            sql.contains("'O''Brien/1 ' || getvariable('arc_user_agent')"),
            "{sql}"
        );
    }
}
