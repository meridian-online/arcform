//! End-to-end: `arc database serve` (JSON-lines browsing session) and `arc database query`
//! through the real `arc` binary.
//!
//! All core session tests run over a DuckDB file made in each test so they execute in
//! every `cargo test` run without needing external DuckDB extensions. A SQLite session
//! test at the bottom is `#[ignore]`d and runs in CI's DuckDB step alongside
//! `tests/database.rs`. Live PostgreSQL cancel and reconnect tests live in
//! `tests/live_services.rs`.

use crate::common;

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// Variables cleared so a test does not inherit ambient database settings from the shell.
const CLEARED: [&str; 9] = [
    "PGHOST",
    "PGPORT",
    "MYSQL_TCP_PORT",
    "PGDATABASE",
    "PGUSER",
    "PGPASSWORD",
    "PGSERVICE",
    "ARC_DUCKDB_BIN",
    "ARCFORM_OFFLINE",
];

fn real_duckdb() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("duckdb"))
                .find(|c| c.is_file())
        })
        .expect("these tests run a real DuckDB, and found no `duckdb` on PATH")
}

fn run_duckdb(dir: &Path, sql: &str) -> String {
    let out = Command::new(real_duckdb())
        .current_dir(dir)
        .args(["-no-init", "-csv", "-noheader", "-c", sql])
        .output()
        .expect("run duckdb");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Make a DuckDB database file holding customers (50), orders (200) and a view.
fn make_duckdb_shop(dir: &Path, file: &str) {
    run_duckdb(
        dir,
        &format!(
            "ATTACH '{file}' AS shop; USE shop;
             CREATE TABLE customers(id BIGINT PRIMARY KEY, email VARCHAR UNIQUE);
             INSERT INTO customers SELECT i, 'c' || i || '@example.com' FROM range(1, 51) t(i);
             CREATE TABLE orders(id BIGINT PRIMARY KEY, customer_id BIGINT REFERENCES customers(id), amount DOUBLE);
             INSERT INTO orders SELECT i, 1 + (i % 50), i * 1.5 FROM range(1, 201) t(i);
             CREATE VIEW \"Order Items\" AS SELECT id, amount FROM orders;"
        ),
    );
}

struct ServeChild {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl ServeChild {
    fn spawn(dir: &Path) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(dir)
            .args(["database", "serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in CLEARED {
            cmd.env_remove(var);
        }
        let mut child = cmd.spawn().expect("spawn arc database serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).unwrap();
        self.send_raw(&line);
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{line}").expect("write stdin");
        stdin.flush().expect("flush stdin");
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read stdout");
        assert!(n > 0, "arc database serve closed stdout unexpectedly");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad JSON {e}: {line:?}"))
    }

    fn close_stdin(&mut self) {
        self.stdin.take();
    }

    fn wait_exit(mut self) -> std::process::ExitStatus {
        self.close_stdin();
        self.child.wait().expect("wait child")
    }
}

impl Drop for ServeChild {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_first_line_opens_and_each_request_is_answered_by_its_id() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");
    let out_dir = dir.path().join("samples");

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "shop_db": { "type": "duckdb", "path": "shop.duckdb" }
        }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    // tables
    serve.send(&json!({ "id": 1, "do": "tables" }));
    let tables = serve.recv();
    assert_eq!(tables["id"], 1);
    let names: Vec<&str> = tables["ok"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Order Items", "customers", "orders"]);

    // describe
    serve.send(&json!({ "id": 2, "do": "describe", "table": "orders" }));
    let described = serve.recv();
    assert_eq!(described["id"], 2);
    assert_eq!(described["ok"]["name"], "orders");
    assert_eq!(described["ok"]["primary_key"], json!(["id"]));
    assert_eq!(described["ok"]["foreign_keys"][0]["to"], "main.customers");

    // sample
    serve.send(&json!({
        "id": 3,
        "do": "sample",
        "table": "orders",
        "into": out_dir.to_str().unwrap(),
        "rows": 25,
        "seconds": 10,
        "bytes": 1_000_000_000u64
    }));
    let sampled = serve.recv();
    assert_eq!(sampled["id"], 3);
    assert_eq!(sampled["ok"]["files"].as_array().unwrap().len(), 2);
    assert_eq!(sampled["ok"]["files"][0]["rows"], 25);

    // query (database)
    let q_dir = dir.path().join("query_out");
    serve.send(&json!({
        "id": 4,
        "do": "query",
        "in": "database",
        "sql": "SELECT id, amount FROM orders WHERE id <= 5 ORDER BY id",
        "into": q_dir.to_str().unwrap()
    }));
    let queried = serve.recv();
    assert_eq!(queried["id"], 4);
    assert_eq!(queried["ok"]["files"][0]["rows"], 5);
    let q_path = queried["ok"]["files"][0]["path"].as_str().unwrap();
    assert_eq!(
        run_duckdb(
            dir.path(),
            &format!("SELECT count(*), min(id), max(id) FROM read_parquet('{q_path}')")
        ),
        "5,1,5"
    );

    // estimate
    serve.send(&json!({
        "id": 5,
        "do": "estimate",
        "sql": "SELECT * FROM orders"
    }));
    let estimated = serve.recv();
    assert_eq!(estimated["id"], 5);
    assert_eq!(estimated["ok"]["bytes"], Value::Null);

    assert!(serve.wait_exit().success());
}

#[test]
fn cancel_stops_the_running_request_and_the_next_one_still_works() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");
    let out_dir = dir.path().join("out");

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "shop_db": { "type": "duckdb", "path": "shop.duckdb" }
        }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    // A very expensive DuckDB query over range(100000000000) that will still be running
    // when cancel arrives.
    serve.send(&json!({
        "id": 10,
        "do": "query",
        "in": "duckdb",
        "sql": "SELECT sum(i) FROM range(100000000000) t(i)",
        "into": out_dir.to_str().unwrap(),
        "seconds": 30
    }));
    std::thread::sleep(Duration::from_millis(120));
    let cancelled_at = Instant::now();
    serve.send(&json!({ "do": "cancel", "id": 10 }));

    let reply = serve.recv();
    let elapsed = cancelled_at.elapsed();
    assert_eq!(reply["id"], 10, "{reply:#}");
    assert_eq!(reply["error"]["code"], "cancelled", "{reply:#}");
    assert!(
        elapsed < Duration::from_secs(2),
        "cancel took {elapsed:?}: {reply:#}"
    );

    // The next request on the same session still succeeds cleanly.
    serve.send(&json!({ "id": 11, "do": "tables" }));
    let next = serve.recv();
    assert_eq!(next["id"], 11, "{next:#}");
    assert!(next.get("ok").is_some(), "{next:#}");
    assert_eq!(next["ok"].as_array().unwrap().len(), 3);

    assert!(serve.wait_exit().success());
}

#[test]
fn a_query_that_is_not_one_select_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");
    let out_dir = dir.path().join("out");

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "shop_db": { "type": "duckdb", "path": "shop.duckdb" }
        }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    let cases = [
        ("DELETE FROM orders", "database"),
        ("SELECT 1; SELECT 2", "database"),
        ("COPY orders TO 'x'", "database"),
        ("DELETE FROM shop_db.main.orders", "duckdb"),
        ("SELECT 1; SELECT 2", "duckdb"),
        ("COPY (SELECT 1) TO 'x'", "duckdb"),
        (
            "SELECT * FROM postgres_query('shop_db', 'SELECT 1')",
            "duckdb",
        ),
        ("SELECT * FROM mssql_exec('shop_db', 'SELECT 1')", "duckdb"),
        (
            "SELECT * FROM databricks_query('shop_db', 'SELECT 1')",
            "duckdb",
        ),
    ];

    for (idx, (sql, query_in)) in cases.iter().enumerate() {
        let id = (idx + 1) as u64;
        serve.send(&json!({
            "id": id,
            "do": "query",
            "in": query_in,
            "sql": sql,
            "into": out_dir.to_str().unwrap()
        }));
        let reply = serve.recv();
        assert_eq!(reply["id"], id, "{sql}: {reply:#}");
        assert_eq!(reply["error"]["code"], "refused", "{sql}: {reply:#}");
    }

    assert!(serve.wait_exit().success());
}

#[test]
fn a_duckdb_query_joins_the_database_to_the_protocols_tables() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");

    // A minimal Protocol with its own DuckDB file.
    let proto_dir = dir.path().join("proto");
    std::fs::create_dir_all(proto_dir.join("models")).unwrap();
    std::fs::write(
        proto_dir.join("arcform.yaml"),
        "name: proto\ndb: proto.duckdb\nsteps:\n  - name: regions\n    sql: models/regions.sql\n",
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("models/regions.sql"),
        "CREATE OR REPLACE TABLE regions AS SELECT 1 AS customer_id, 'north' AS region UNION ALL SELECT 2, 'south';\n",
    )
    .unwrap();

    // Run the Protocol once so proto.duckdb exists.
    let run1 = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&proto_dir)
        .args(["run"])
        .output()
        .unwrap();
    assert!(
        run1.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&run1.stdout),
        String::from_utf8_lossy(&run1.stderr)
    );
    let proto_db = proto_dir.join("proto.duckdb");
    assert!(proto_db.is_file());

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "shop_db": { "type": "duckdb", "path": "shop.duckdb" }
        },
        "protocol": proto_db.to_str().unwrap()
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    let out_dir = dir.path().join("joined");
    serve.send(&json!({
        "id": 1,
        "do": "query",
        "in": "duckdb",
        "sql": "SELECT r.region, count(*) AS orders FROM shop_db.main.orders o JOIN regions r ON o.customer_id = r.customer_id GROUP BY r.region ORDER BY r.region",
        "into": out_dir.to_str().unwrap()
    }));
    let reply = serve.recv();
    assert_eq!(reply["id"], 1, "{reply:#}");
    assert!(reply.get("ok").is_some(), "{reply:#}");
    let parquet = reply["ok"]["files"][0]["path"].as_str().unwrap();
    assert_eq!(
        run_duckdb(
            dir.path(),
            &format!("SELECT region, orders FROM read_parquet('{parquet}') ORDER BY region")
        ),
        "north,4\nsouth,4"
    );

    // While the browsing session is STILL open, a fresh `arc run` of the Protocol must be
    // able to open proto.duckdb straight away (the read-only attach was detached).
    let run2 = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&proto_dir)
        .args(["run", "--force"])
        .output()
        .unwrap();
    assert!(
        run2.status.success(),
        "Protocol could not open its database while session stayed open:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run2.stdout),
        String::from_utf8_lossy(&run2.stderr)
    );

    assert!(serve.wait_exit().success());
}

/// 900 subtractions are some 2,700 levels of JSON: past the 128 `serde_json` reads by
/// default, at which the gate refused a query, and the 256 DuckDB writes back.
#[test]
fn a_deeply_nested_query_is_answered_and_the_session_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");
    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": { "shop_db": { "type": "duckdb", "path": "shop.duckdb" } }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    let sql = format!("SELECT 1000{} AS n", " - 1".repeat(900));
    for (id, place) in [(1, "duckdb"), (2, "database")] {
        serve.send(&json!({
            "id": id,
            "do": "query",
            "in": place,
            "sql": sql,
            "into": dir.path().join(place).to_str().unwrap()
        }));
        let reply = serve.recv();
        assert_eq!(reply["id"], id, "{reply:#}");
        assert!(reply.get("ok").is_some(), "in {place}: {reply:#}");
        let parquet = reply["ok"]["files"][0]["path"].as_str().unwrap();
        assert_eq!(
            run_duckdb(
                dir.path(),
                &format!("SELECT n FROM read_parquet('{parquet}')")
            ),
            "100"
        );
    }
    assert!(serve.wait_exit().success());
}

#[test]
fn closing_stdin_ends_the_process() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "shop_db": { "type": "duckdb", "path": "shop.duckdb" }
        }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    let closed_at = Instant::now();
    let status = serve.wait_exit();
    let elapsed = closed_at.elapsed();
    assert_eq!(status.code(), Some(0));
    assert!(
        elapsed < Duration::from_secs(2),
        "closing stdin took {elapsed:?}"
    );
}

#[test]
fn a_bad_line_is_answered_and_the_session_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "shop_db": { "type": "duckdb", "path": "shop.duckdb" }
        }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    // Malformed JSON
    serve.send_raw("{not valid json");
    let r1 = serve.recv();
    assert_eq!(r1["id"], Value::Null);
    assert_eq!(r1["error"]["code"], "refused");

    // Unknown action with an id
    serve.send(&json!({ "id": 7, "do": "drop_everything" }));
    let r2 = serve.recv();
    assert_eq!(r2["id"], 7);
    assert_eq!(r2["error"]["code"], "refused");

    // Valid request after bad lines still succeeds.
    serve.send(&json!({ "id": 8, "do": "tables" }));
    let r3 = serve.recv();
    assert_eq!(r3["id"], 8);
    assert_eq!(r3["ok"].as_array().unwrap().len(), 3);

    assert!(serve.wait_exit().success());
}

#[test]
fn secrets_on_the_first_line_never_come_back() {
    let dir = tempfile::tempdir().unwrap();
    let secret = "super-secret-password-991122";
    let malformed = format!(
        r#"{{"connections": {{"shop": {{"type": "duckdb", "path": "shop.duckdb"}}}}, "secrets": {{"SHOP_PW": "{secret}""#
    );

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir.path())
        .args(["database", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in CLEARED {
        cmd.env_remove(var);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{malformed}\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = common::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));

    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains(secret),
        "secret leaked to stdout: {stdout}"
    );
    assert!(
        !stderr.contains(secret),
        "secret leaked to stderr: {stderr}"
    );
    let parsed: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(parsed["error"]["code"], "refused");
}

#[test]
fn multi_connection_session_requires_on_and_joins_across_connections_in_duckdb() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "a.duckdb");
    run_duckdb(
        dir.path(),
        "ATTACH 'b.duckdb' AS b; USE b; CREATE TABLE tiers(customer_id BIGINT, tier VARCHAR); \
         INSERT INTO tiers VALUES (1, 'gold'), (2, 'silver');",
    );

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "shop": { "type": "duckdb", "path": "a.duckdb" },
            "crm": { "type": "duckdb", "path": "b.duckdb" }
        }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    // Omitting `on` when two connections are open is refused for single-connection verbs.
    serve.send(&json!({ "id": 1, "do": "tables" }));
    let missing_on = serve.recv();
    assert_eq!(missing_on["id"], 1);
    assert_eq!(missing_on["error"]["code"], "refused");

    // Passing `on` selects the named connection.
    serve.send(&json!({ "id": 2, "do": "tables", "on": "crm" }));
    let crm_tables = serve.recv();
    assert_eq!(crm_tables["id"], 2);
    assert_eq!(crm_tables["ok"][0]["name"], "tiers");

    // `query` with `"in": "duckdb"` sees both connections without needing `on`.
    let out_dir = dir.path().join("cross");
    serve.send(&json!({
        "id": 3,
        "do": "query",
        "in": "duckdb",
        "sql": "SELECT t.tier, count(*) AS n FROM shop.main.orders o JOIN crm.main.tiers t ON o.customer_id = t.customer_id GROUP BY t.tier ORDER BY t.tier",
        "into": out_dir.to_str().unwrap()
    }));
    let joined = serve.recv();
    assert_eq!(joined["id"], 3, "{joined:#}");
    let path = joined["ok"]["files"][0]["path"].as_str().unwrap();
    assert_eq!(
        run_duckdb(
            dir.path(),
            &format!("SELECT tier, n FROM read_parquet('{path}') ORDER BY tier")
        ),
        "gold,4\nsilver,4"
    );

    assert!(serve.wait_exit().success());
}

#[test]
fn arc_database_query_runs_in_database_and_duckdb_and_refuses_writes() {
    let dir = tempfile::tempdir().unwrap();
    make_duckdb_shop(dir.path(), "shop.duckdb");
    let conn_json = r#"{"type": "duckdb", "path": "shop.duckdb"}"#;

    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(dir.path()).arg("database").args(args);
        for var in CLEARED {
            cmd.env_remove(var);
        }
        cmd.output().unwrap()
    };

    // --in database (default)
    let out = run(&[
        "query",
        "SELECT id, amount FROM orders ORDER BY id",
        "--into",
        "q1",
        "--rows",
        "3",
        "--connection-json",
        conn_json,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["files"][0]["rows"], 3);
    assert_eq!(val["method"], "query");

    // --in duckdb
    let out = run(&[
        "query",
        "SELECT count(*) AS total FROM db.main.orders",
        "--in",
        "duckdb",
        "--into",
        "q2",
        "--connection-json",
        conn_json,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["files"][0]["rows"], 1);
    assert_eq!(val["method"], "duckdb");

    // Refuses write SQL
    let bad = run(&[
        "query",
        "DELETE FROM orders",
        "--into",
        "q3",
        "--connection-json",
        conn_json,
        "--json",
    ]);
    assert_eq!(bad.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(err["error"], "refused");
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn sqlite_file_is_browsed_and_queried_over_a_session() {
    let dir = tempfile::tempdir().unwrap();
    run_duckdb(
        dir.path(),
        "LOAD sqlite; ATTACH 'shop.db' AS shop (TYPE sqlite); USE shop;
         CREATE TABLE customers(id BIGINT PRIMARY KEY, email VARCHAR UNIQUE);
         INSERT INTO customers VALUES (1, 'a@example.com'), (2, 'b@example.com');
         CREATE TABLE orders(id BIGINT PRIMARY KEY, customer_id BIGINT REFERENCES customers(id), amount DOUBLE);
         INSERT INTO orders VALUES (10, 1, 12.5), (11, 2, 20.0);",
    );

    let mut serve = ServeChild::spawn(dir.path());
    serve.send(&json!({
        "connections": {
            "crm": { "type": "sqlite", "path": "shop.db" }
        }
    }));
    assert_eq!(serve.recv(), json!({ "ready": true }));

    serve.send(&json!({ "id": 1, "do": "tables" }));
    let tables = serve.recv();
    assert_eq!(tables["ok"].as_array().unwrap().len(), 2);

    let out_dir = dir.path().join("q");
    serve.send(&json!({
        "id": 2,
        "do": "query",
        "in": "database",
        "sql": "SELECT id, amount FROM orders ORDER BY id",
        "into": out_dir.to_str().unwrap()
    }));
    let queried = serve.recv();
    assert_eq!(queried["id"], 2, "{queried:#}");
    assert_eq!(queried["ok"]["files"][0]["rows"], 2);
    let path = queried["ok"]["files"][0]["path"].as_str().unwrap();
    assert_eq!(
        run_duckdb(
            dir.path(),
            &format!("SELECT id, amount FROM read_parquet('{path}') ORDER BY id")
        ),
        "10,12.5\n11,20.0"
    );

    assert!(serve.wait_exit().success());
}
