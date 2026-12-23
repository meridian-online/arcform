//! A deeply nested statement is read wherever arc reads DuckDB's parse tree of one:
//! recognised, recorded, queried, and read for the asset graph before a run. DuckDB's tree
//! of 50 subtractions is 157 levels of JSON, past the 128 `serde_json` reads by default,
//! and arc once refused such a statement in each of these places.
//!
//! A statement nested past the depth arc reads is refused by name in the same places.
#![cfg(feature = "cli")]

use std::path::Path;
use std::process::{Command, Output};

use arcform::spec::recognise_statement;

/// `1 - 1 - 1 …`, which DuckDB nests once for each `-`.
fn subtractions(count: usize) -> String {
    format!("1{}", " - 1".repeat(count))
}

/// A query inside `count` `WITH`s, which DuckDB nests to any depth and writes as five
/// levels of JSON each.
fn nested_withs(count: usize) -> String {
    format!(
        "{}select 1 as n{}",
        "with a as (".repeat(count),
        ") select * from a".repeat(count)
    )
}

fn arc(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .output()
        .expect("arc runs")
}

fn stdout(out: &Output) -> String {
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn refusal(out: &Output) -> String {
    assert!(!out.status.success(), "arc took it");
    // An exit code, and not a signal: a stack that overflows ends the process.
    assert!(out.status.code().is_some(), "arc crashed: {:?}", out.status);
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A Protocol whose one step makes `orders` with `query`.
fn protocol(query: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    std::fs::create_dir_all(dir.path().join("home")).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: nested\nengine: duckdb\ndb: nested.duckdb\nsteps:\n  - name: orders\n    sql: models/orders.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("models/orders.sql"),
        format!("CREATE OR REPLACE TABLE orders AS {query};\n"),
    )
    .unwrap();
    dir
}

/// Read on a thread of 1 MiB, less than an app may ask from: the reading brings its own
/// stack. The 990 subtractions are near the 1,000 levels DuckDB stops an expression at.
#[test]
fn a_nested_filter_is_recognised_with_its_condition_as_typed() {
    for count in [50, 990] {
        let condition = format!("amount > {}", subtractions(count));
        let sql = format!("select * from orders where {condition}");
        let read = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || recognise_statement(&sql, &|| false))
            .unwrap()
            .join()
            .unwrap()
            .expect("DuckDB parses the statement")
            .expect("a filter");
        assert_eq!(read.long_name, "filter-rows");
        assert_eq!(read.arguments["where"], condition.as_str());
    }
}

#[test]
fn a_nested_statement_is_run_recorded_and_queried() {
    let value = subtractions(990);
    let dir = protocol(&format!("SELECT {value} AS amount FROM range(3)"));
    let dir = dir.path();

    stdout(&arc(dir, &["run"]));

    let sql = format!("select * from orders where amount > {value} - 1");
    stdout(&arc(dir, &["sql", "record", &sql, "--name", "kept"]));
    let model = std::fs::read_to_string(dir.join("models/01_kept.sql")).expect("the model");
    assert!(model.contains("\"operation\":\"filter-rows\""), "{model}");

    // An argument whose check reads DuckDB's tree of it, which a filter's does not.
    let expression = format!("expression=amount - {value}");
    stdout(&arc(
        dir,
        &[
            "operation",
            "record",
            "derive-column",
            "--on",
            "orders",
            "--name",
            "derived",
            "--arg",
            "column=less",
            "--arg",
            &expression,
        ],
    ));

    let query = format!("select {value} as answer");
    let answer = stdout(&arc(dir, &["sql", "query", &query]));
    assert!(answer.contains("-989"), "{answer}");
}

#[test]
fn a_statement_nested_past_the_limit_is_refused_by_name() {
    let deep = nested_withs(1_100);
    let dir = protocol("SELECT 1 AS n");
    let dir = dir.path();
    stdout(&arc(dir, &["run"]));

    for command in ["recognise", "query"] {
        let refusal = refusal(&arc(dir, &["sql", command, &deep]));
        assert!(
            refusal.contains("nested too deeply"),
            "{command}: {refusal}"
        );
        assert!(!refusal.contains("library"), "{command}: {refusal}");
    }

    std::fs::write(
        dir.join("models/orders.sql"),
        format!("CREATE OR REPLACE TABLE orders AS {deep};\n"),
    )
    .unwrap();
    let refusal = refusal(&arc(dir, &["run"]));
    assert!(
        refusal.contains("step 'orders'") && refusal.contains("nested too deeply"),
        "{refusal}"
    );
}
