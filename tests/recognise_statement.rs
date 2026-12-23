//! What a SQL statement is read as, asked of the library as an app that links
//! arc asks it, and held to what `arc sql recognise` prints.

use std::cell::Cell;

use arcform::spec::{RecognisedOperation, recognise_statement};

fn read(sql: &str) -> Option<RecognisedOperation> {
    recognise_statement(sql, &|| false).expect("DuckDB parses the statement")
}

#[test]
fn a_filter_is_read_with_its_table_and_its_condition_as_typed() {
    let read = read("select * from orders where (amount > 100) -- large ones").expect("a filter");
    assert_eq!(read.long_name, "filter-rows");
    assert_eq!(read.on, "orders");
    assert!(read.reads.is_empty());
    assert_eq!(read.arguments.len(), 1);
    assert_eq!(read.arguments["where"], "(amount > 100)");
}

#[test]
fn a_statement_that_is_no_operation_is_none() {
    assert_eq!(read("select amount from orders"), None);
    assert_eq!(read("drop table orders"), None);
}

#[test]
fn text_that_is_not_one_statement_is_refused() {
    for (sql, why) in [
        ("select from where", "cannot parse"),
        ("", "cannot parse"),
        ("select 1; select 2", "more than one statement"),
    ] {
        let refusal = recognise_statement(sql, &|| false).unwrap_err().to_string();
        assert!(refusal.contains(why), "{sql:?}: {refusal}");
    }
}

/// The library and the command answer the same, so an app that asks one and
/// records through the other sees one reading.
#[cfg(feature = "cli")]
#[test]
fn the_library_answers_as_the_command_does() {
    for sql in [
        "select * from orders where amount > 100",
        "select * from \"order\" where note = 'a;b'",
        "select * from orders order by amount",
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
            .args(["sql", "recognise", sql])
            .output()
            .expect("arc runs");
        assert!(out.status.success(), "{sql}");
        let printed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
        match read(sql) {
            Some(read) => {
                assert_eq!(printed["operation"], read.long_name, "{sql}");
                assert_eq!(printed["on"], read.on, "{sql}");
                assert_eq!(
                    printed["arguments"],
                    serde_json::Value::Object(read.arguments),
                    "{sql}"
                );
            }
            None => assert_eq!(printed["operation"], serde_json::Value::Null, "{sql}"),
        }
    }
}

/// A stop part way through the parses ends the call as stopped, not as a
/// statement arc reads as no operation, and asks for no further parse.
#[test]
fn a_stopped_reading_is_an_error_and_not_an_answer() {
    // Each `-` is a place the condition could end, so there are many to try,
    // and the one that reads as the statement is the last.
    // They are inside a string, so the statement is long and not deeply nested.
    let sql = format!("select * from orders where note <> '{}'", "-".repeat(50));
    assert!(read(&sql).is_some(), "read to the end, it is a filter");

    let asked = Cell::new(0);
    let refusal = recognise_statement(&sql, &|| {
        asked.set(asked.get() + 1);
        asked.get() > 5
    })
    .unwrap_err()
    .to_string();
    assert!(refusal.contains("stopped"), "{refusal}");
    // The call that answered `true`, and the one that tells a stop from a
    // statement read to its end.
    assert_eq!(asked.get(), 7, "no candidate is tried after the stop");
}

/// A call stopped before it starts parses nothing, so text it would refuse is
/// reported as stopped and not as refused.
#[test]
fn a_call_already_stopped_parses_nothing() {
    for sql in ["", "select from where", "select 1; select 2"] {
        let refusal = recognise_statement(sql, &|| true).unwrap_err().to_string();
        assert!(refusal.contains("stopped"), "{sql:?}: {refusal}");
    }
}
