//! Unit tests for recording steps, one module per operation family or concern, with the
//! helpers more than one of them uses.

use super::acquire_ddl_ops::*;
use super::arguments::*;
use super::column_ops::*;
use super::join_ops::*;
use super::row_ops::*;
use super::*;

mod arguments;
mod basic_operations;
mod catalogue;
mod column_operations;
mod extensions;
mod operator_steps;
mod recording;
mod recording_operations;
mod rewriting;
mod row_operations;
mod sinks;
mod step_details;
mod table_operations;

// ------------------------------------------------------- the catalogue

/// `text` is one sentence: it opens with a capital, ends at its one full
/// stop, and holds no line break. The panel prints it on its own line.
fn is_one_sentence(text: &str) -> bool {
    let Some(body) = text.strip_suffix('.') else {
        return false;
    };
    text.chars().next().is_some_and(char::is_uppercase)
        && !text.contains('\n')
        && !body.contains(['.', '?', '!'])
}

// ------------------------------------------------- recording an operation

/// An operation with the given `parameters`, whose SQL is its `where`.
fn operation_taking(parameters: fn() -> serde_json::Value) -> Operation {
    Operation {
        long_name: "test-op",
        stage: Stage::Shape,
        summary: "A test operation.",
        reads: &[],
        writes: &[],
        parameters,
        sql: |recording| recording.text("where").to_string(),
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
        extensions: None,
        extension_hint: None,
        preview_sql: None,
        outputs: None,
    }
}

fn arguments(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    value.as_object().expect("an object").clone()
}

/// A protocol at `dir` whose two steps make the tables `orders` and
/// `customers`.
fn shop_of_two_tables(dir: &Path) {
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(
        dir.join("arcform.yaml"),
        "name: shop\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n  \
             - name: customers\n    sql: models/02_customers.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/01_orders.sql"),
        "CREATE TABLE orders AS SELECT 1 AS id;\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/02_customers.sql"),
        "CREATE TABLE customers AS SELECT 1 AS id;\n",
    )
    .unwrap();
}

/// The two clauses arc parse-checks, named as [`Clause::of`] names them, for
/// the [`one_statement`] tests that call it directly.
const WHERE: Clause = Clause {
    keyword: "WHERE",
    noun: "condition",
};
