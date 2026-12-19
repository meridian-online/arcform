//! `arc sql rewrite` and the `arc mcp` tool `sql_rewrite`: an existing SQL step's
//! model rewritten in place, asked of the real `arc` binary.
//!
//!   1. **still an operation** — a filter rewritten as another filter keeps its
//!      generated header and operation record, and the step runs as the new
//!      filter;
//!   2. **past the operation** — an edit past what `filter-rows` covers drops the
//!      header and record, the step keeps its name and place, and `arc run`
//!      makes its table from the new SQL;
//!   3. **a script** — several statements are written as typed and run;
//!   4. **refuse** — SQL DuckDB cannot parse leaves the Protocol untouched;
//!   5. **mcp** — `sql_rewrite` writes the bytes the command writes;
//!   6. **check and measure** — a check or measure step's query is rewritten in
//!      place as typed, and the Protocol runs it.

use std::path::PathBuf;
use std::process::{Command, Output};

const MANIFEST: &str = "\
name: shop
engine: duckdb
db: shop.duckdb

steps:
  - name: load_orders
    sql: models/01_orders.sql
  - name: big_orders
    sql: models/02_big_orders.sql
";

const ORDERS_SQL: &str = "\
CREATE OR REPLACE TABLE orders AS
SELECT * FROM (VALUES (1, 50), (2, 150), (3, 300)) AS t(id, amount);
";

/// The model `arc sql record` writes for a filter of `orders` on `amount > 100`.
const BIG_ORDERS_MODEL: &str = "\
-- generated: filter-rows on orders
-- operation: {\"arguments\":{\"where\":\"amount > 100\"},\"on\":\"orders\",\"operation\":\"filter-rows\"}
CREATE OR REPLACE TABLE \"big_orders\" AS
SELECT *
FROM orders
WHERE amount > 100;
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("shop");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("arcform.yaml"), MANIFEST).unwrap();
        std::fs::write(dir.join("models/01_orders.sql"), ORDERS_SQL).unwrap();
        std::fs::write(dir.join("models/02_big_orders.sql"), BIG_ORDERS_MODEL).unwrap();
        Protocol {
            _root: root,
            dir,
            history,
        }
    }

    fn arc(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args)
            .output()
            .expect("spawn arc")
    }

    fn rewrite(&self, sql: &str) -> Output {
        self.arc(&["sql", "rewrite", sql, "--step", "big_orders"])
    }

    fn model(&self) -> String {
        std::fs::read_to_string(self.dir.join("models/02_big_orders.sql")).unwrap()
    }

    fn manifest(&self) -> String {
        std::fs::read_to_string(self.dir.join("arcform.yaml")).unwrap()
    }

    /// `arc run`, then the ids in `big_orders`, in order.
    fn run_ids(&self) -> Vec<i32> {
        ok(&self.arc(&["run"]), "arc run");
        let db = duckdb::Connection::open(self.dir.join("shop.duckdb")).expect("open shop.duckdb");
        let mut statement = db.prepare("SELECT id FROM big_orders").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

/// The shop with a check, `no_free_orders`, and a measure, `order_count`, after
/// `big_orders`.
fn with_a_check_and_a_measure(protocol: &Protocol) {
    let mut manifest = protocol.manifest();
    manifest.push_str(
        "  - name: no_free_orders\n    check: checks/no_free_orders.sql\n    \
         risk: A free order skews the totals.\n  \
         - name: order_count\n    measure: measures/order_count.sql\n",
    );
    std::fs::write(protocol.dir.join("arcform.yaml"), manifest).unwrap();
    std::fs::create_dir_all(protocol.dir.join("checks")).unwrap();
    std::fs::create_dir_all(protocol.dir.join("measures")).unwrap();
    std::fs::write(
        protocol.dir.join("checks/no_free_orders.sql"),
        "SELECT * FROM orders WHERE amount = 0;\n",
    )
    .unwrap();
    std::fs::write(
        protocol.dir.join("measures/order_count.sql"),
        "SELECT count(*) AS orders FROM orders;\n",
    )
    .unwrap();
}

fn ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_filter_rewritten_as_a_filter_keeps_its_header_and_runs_the_new_condition() {
    let protocol = Protocol::new();
    let out = protocol.rewrite("SELECT * FROM orders WHERE amount > 200");
    ok(&out, "arc sql rewrite");
    let line = String::from_utf8_lossy(&out.stdout);
    assert!(line.contains("as filter-rows on orders"), "{line}");

    assert_eq!(
        protocol.model(),
        BIG_ORDERS_MODEL.replace("amount > 100", "amount > 200")
    );
    assert_eq!(protocol.manifest(), MANIFEST);
    assert_eq!(protocol.run_ids(), [3]);
}

#[test]
fn an_edit_past_the_filter_becomes_the_analysts_own_step_in_place() {
    let protocol = Protocol::new();
    let edited = BIG_ORDERS_MODEL.replace("amount > 100;", "amount > 0\nORDER BY amount DESC;");
    ok(&protocol.rewrite(&edited), "arc sql rewrite");

    assert_eq!(
        protocol.model(),
        "CREATE OR REPLACE TABLE \"big_orders\" AS\nSELECT *\nFROM orders\nWHERE amount > 0\n\
         ORDER BY amount DESC;\n"
    );
    assert_eq!(protocol.manifest(), MANIFEST);
    assert_eq!(protocol.run_ids(), [3, 2, 1]);

    let read = protocol.arc(&["operation", "read", "big_orders"]);
    ok(&read, "arc operation read");
    assert!(
        String::from_utf8_lossy(&read.stdout).contains("\"operation\": null"),
        "{}",
        String::from_utf8_lossy(&read.stdout)
    );
}

#[test]
fn a_script_of_several_statements_is_written_as_typed_and_runs() {
    let protocol = Protocol::new();
    let script = "CREATE OR REPLACE MACRO doubled(x) AS x * 2;\n\
                  CREATE OR REPLACE TABLE big_orders AS\n\
                  SELECT id FROM orders WHERE doubled(amount) > 500;";
    ok(&protocol.rewrite(script), "arc sql rewrite");
    assert_eq!(protocol.model(), format!("{script}\n"));
    assert_eq!(protocol.run_ids(), [3]);
}

#[test]
fn sql_duckdb_cannot_parse_is_refused_with_the_protocol_untouched() {
    let protocol = Protocol::new();
    let out = protocol.rewrite("SELEC * FROM orders");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot parse"), "{stderr}");
    assert_eq!(protocol.model(), BIG_ORDERS_MODEL);
    assert_eq!(protocol.manifest(), MANIFEST);
}

#[test]
fn rewrite_preserves_user_extensions_and_user_leading_loads() {
    let manifest_with_ext = "\
name: shop
engine: duckdb
db: shop.duckdb

steps:
  - name: load_orders
    sql: models/01_orders.sql
  - name: big_orders
    sql: models/02_big_orders.sql
    extensions:
      - spatial
";
    // Arbitrary non-operation SQL leaves step.extensions intact.
    let kept_arbitrary = Protocol::new();
    std::fs::write(kept_arbitrary.dir.join("arcform.yaml"), manifest_with_ext).unwrap();
    ok(
        &kept_arbitrary.rewrite("SELECT id, amount + 1 AS adjusted FROM orders"),
        "arc sql rewrite arbitrary sql",
    );
    assert_eq!(kept_arbitrary.manifest(), manifest_with_ext);

    // Recognised operation (filter-rows, which declares no extensions of its own)
    // must NOT delete a user-declared extension that filter-rows did not contribute.
    let kept_filter = Protocol::new();
    std::fs::write(kept_filter.dir.join("arcform.yaml"), manifest_with_ext).unwrap();
    ok(
        &kept_filter.rewrite("SELECT * FROM orders WHERE amount > 200"),
        "arc sql rewrite filter-rows",
    );
    assert_eq!(kept_filter.manifest(), manifest_with_ext);

    // User-written leading `LOAD <ext>;` ahead of a recognisable filter must NOT be
    // stripped or swallowed into filter-rows: written verbatim as non-operation SQL.
    let user_load = Protocol::new();
    std::fs::write(user_load.dir.join("arcform.yaml"), manifest_with_ext).unwrap();
    let script = "LOAD h3;\nCREATE OR REPLACE TABLE \"big_orders\" AS\nSELECT * FROM orders WHERE amount > 200;";
    ok(&user_load.rewrite(script), "arc sql rewrite user load");
    assert_eq!(user_load.model(), format!("{script}\n"));
    assert_eq!(user_load.manifest(), manifest_with_ext);
    let read = user_load.arc(&["operation", "read", "big_orders"]);
    ok(&read, "arc operation read");
    assert!(
        String::from_utf8_lossy(&read.stdout).contains("\"operation\": null"),
        "{}",
        String::from_utf8_lossy(&read.stdout)
    );
}

#[test]
fn a_check_and_a_measure_are_rewritten_in_place_as_typed_and_run() {
    let protocol = Protocol::new();
    with_a_check_and_a_measure(&protocol);
    let manifest = protocol.manifest();

    let check = "SELECT * FROM orders WHERE amount < 10";
    let out = protocol.arc(&["sql", "rewrite", check, "--step", "no_free_orders"]);
    ok(&out, "arc sql rewrite of a check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("as its check query"), "{stdout}");
    let measure = "SELECT count(*) AS orders, sum(amount) AS total FROM orders";
    let out = protocol.arc(&["sql", "rewrite", measure, "--step", "order_count"]);
    ok(&out, "arc sql rewrite of a measure");
    assert!(String::from_utf8_lossy(&out.stdout).contains("as its measure query"));

    let read = |file: &str| std::fs::read_to_string(protocol.dir.join(file)).unwrap();
    assert_eq!(read("checks/no_free_orders.sql"), check);
    assert_eq!(read("measures/order_count.sql"), measure);
    assert_eq!(protocol.manifest(), manifest);
    ok(&protocol.arc(&["run"]), "arc run");

    let out = protocol.arc(&[
        "sql",
        "rewrite",
        "SELECT 1; SELECT 2",
        "--step",
        "order_count",
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is a measure"));
    assert_eq!(read("measures/order_count.sql"), measure);
}

#[cfg(feature = "mcp")]
mod mcp {
    use std::io::Write;
    use std::process::Stdio;

    use serde_json::{Value, json};

    use super::*;

    fn call(protocol: &Protocol, arguments: Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&protocol.dir)
            .env("ARCFORM_HISTORY_DIR", &protocol.history)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn arc mcp");
        {
            let mut stdin = child.stdin.take().expect("stdin is piped");
            let request = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "sql_rewrite", "arguments": arguments },
            });
            writeln!(stdin, "{request}").expect("write the request");
        }
        let out = child.wait_with_output().expect("wait for arc mcp");
        let stdout = String::from_utf8(out.stdout).expect("stdout is UTF-8");
        let response: Value = serde_json::from_str(stdout.lines().next().expect("a response"))
            .expect("the response is JSON");
        response["result"].clone()
    }

    #[test]
    fn the_tool_writes_the_bytes_the_command_writes() {
        for sql in [
            "SELECT * FROM orders WHERE amount > 200",
            "SELECT id, amount FROM orders ORDER BY amount",
        ] {
            let by_command = Protocol::new();
            ok(&by_command.rewrite(sql), "arc sql rewrite");
            let by_tool = Protocol::new();
            let result = call(&by_tool, json!({ "sql": sql, "step": "big_orders" }));
            assert_ne!(result["isError"], true, "{result}");
            let answer = &result["structuredContent"];
            assert_eq!(answer["step"], "big_orders");
            assert_eq!(answer["model"], "models/02_big_orders.sql");
            assert_eq!(answer["changed"], true);
            assert_eq!(by_tool.model(), by_command.model(), "{sql}");
        }

        let unchanged = Protocol::new();
        let result = call(
            &unchanged,
            json!({ "sql": BIG_ORDERS_MODEL, "step": "big_orders" }),
        );
        assert_eq!(result["structuredContent"]["changed"], false, "{result}");
        assert_eq!(result["structuredContent"]["operation"], "filter-rows");
        assert_eq!(unchanged.model(), BIG_ORDERS_MODEL);
    }

    #[test]
    fn the_tool_names_the_kind_of_step_it_rewrote() {
        let protocol = Protocol::new();
        with_a_check_and_a_measure(&protocol);
        for (step, file, kind, sql) in [
            (
                "big_orders",
                "models/02_big_orders.sql",
                "sql",
                "SELECT id FROM orders ORDER BY id",
            ),
            (
                "no_free_orders",
                "checks/no_free_orders.sql",
                "check",
                "SELECT * FROM orders WHERE amount < 10",
            ),
            (
                "order_count",
                "measures/order_count.sql",
                "measure",
                "SELECT count(*) AS orders FROM orders WHERE amount > 0",
            ),
        ] {
            let result = call(&protocol, json!({ "sql": sql, "step": step }));
            assert_ne!(result["isError"], true, "{result}");
            let answer = &result["structuredContent"];
            assert_eq!(answer["kind"], kind, "{result}");
            assert_eq!(answer["model"], file);
            assert_eq!(answer["changed"], true);
            assert_eq!(answer["operation"], Value::Null);
            assert_eq!(answer["on"], Value::Null);
            if kind != "sql" {
                assert_eq!(
                    std::fs::read_to_string(protocol.dir.join(file)).unwrap(),
                    sql
                );
            }
        }
    }

    #[test]
    fn a_refusal_is_an_error_result_with_the_protocol_untouched() {
        let protocol = Protocol::new();
        let result = call(&protocol, json!({ "sql": "SELECT 1", "step": "nope" }));
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(protocol.model(), BIG_ORDERS_MODEL);
    }
}
