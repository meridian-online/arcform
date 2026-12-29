//! `arc operation record read-table` and `arc operation record query-in-database`:
//! reading a table or running a query in a declared database connection, recorded
//! as a step of a Protocol and run by `arc run`.
//!
//! The test that opens a SQLite file needs DuckDB's `sqlite` extension already
//! installed, so it is `#[ignore]`d for the default test step and runs in CI's
//! `test-duckdb-lineage` job (locally: `cargo test --workspace --test tools database_operations:: -- --include-ignored`).
//! A companion test runs both operations end-to-end against a DuckDB file
//! connection with no extension needed.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};

use arcform::spec::{Manifest, OperationRequest, RecordedStep, operation_model, record_step};
use serde_json::{Map, Value, json};

const MANIFEST_SQLITE: &str = "\
name: shop
engine: duckdb
db: shop.duckdb

connections:
  shop_db:
    type: sqlite
    path: data/shop.sqlite
  archive_db:
    type: sqlite
    path: data/archive.sqlite

steps: []
";

const MANIFEST_DUCKDB: &str = "\
name: shop
engine: duckdb
db: shop.duckdb

connections:
  shop_db:
    type: duckdb
    path: data/source.duckdb

steps: []
";

const MANIFEST_NO_CONNECTIONS: &str = "\
name: shop
engine: duckdb
db: shop.duckdb

steps: []
";

const MANIFEST_POSTGRES: &str = "\
name: shop
engine: duckdb
db: shop.duckdb

connections:
  pg_db:
    type: postgres
    host: localhost
    database: app
  mysql_db:
    type: mysql
    host: localhost
    database: app

steps: []
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new(manifest: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("shop");
        let history = root.path().join("history");
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("arcform.yaml"), manifest).unwrap();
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

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(
            root: &std::path::Path,
            dir: &std::path::Path,
            out: &mut BTreeMap<PathBuf, Vec<u8>>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let rel = path.strip_prefix(root).unwrap().to_path_buf();
                    out.insert(rel, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.dir, &self.dir, &mut out);
        out
    }

    fn duckdb_cli(&self, sql: &str) {
        let bin = real_duckdb();
        let out = Command::new(&bin)
            .current_dir(&self.dir)
            .arg("-no-init")
            .arg("-c")
            .arg(sql)
            .output()
            .expect("run duckdb");
        assert!(
            out.status.success(),
            "duckdb failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

fn real_duckdb() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("duckdb"))
                .find(|c| c.is_file())
        })
        .expect("these tests run a real DuckDB, and found no `duckdb` on PATH")
}

fn ok(out: &Output, what: &str) -> String {
    assert!(
        out.status.success(),
        "{what} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stdout.clone()).expect("stdout is UTF-8")
}

fn fail(out: &Output, what: &str) -> String {
    assert!(
        !out.status.success(),
        "{what} succeeded unexpectedly:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    )
}

#[test]
fn read_table_records_sql_that_names_the_connection() {
    let p = Protocol::new(MANIFEST_SQLITE);

    let out = p.arc(&[
        "operation",
        "record",
        "read-table",
        "--name",
        "orders_all",
        "--arg",
        "connection=shop_db",
        "--arg",
        "table=main.orders",
        "--json",
    ]);
    let recorded: Value = serde_json::from_str(&ok(&out, "record read-table all columns")).unwrap();
    assert_eq!(recorded["step"], "orders_all");
    assert_eq!(recorded["model"], "models/01_orders_all.sql");
    assert!(
        recorded.get("connection").is_none(),
        "read-table runs as DuckDB SQL and sets no step connection: {recorded}"
    );

    let model = p.read("models/01_orders_all.sql");
    assert_eq!(model.lines().next(), Some("-- generated: read-table"));
    assert!(
        model.ends_with(
            "CREATE OR REPLACE TABLE \"orders_all\" AS\nSELECT *\nFROM shop_db.main.orders;\n"
        ),
        "unexpected SQL:\n{model}"
    );

    // Selected columns and table without explicit schema.
    let out_cols = p.arc(&[
        "operation",
        "record",
        "read-table",
        "--name",
        "orders_narrow",
        "--arg",
        "connection=shop_db",
        "--arg",
        "table=orders",
        "--arg",
        "columns=id, amount",
    ]);
    ok(&out_cols, "record read-table selected columns");
    let model_cols = p.read("models/02_orders_narrow.sql");
    assert!(
        model_cols.ends_with("CREATE OR REPLACE TABLE \"orders_narrow\" AS\nSELECT id, amount\nFROM shop_db.orders;\n"),
        "unexpected SQL:\n{model_cols}"
    );

    // Manifest has neither step marked with `connection:`.
    let manifest = Manifest::load(&p.dir).unwrap();
    assert_eq!(manifest.top_level_steps().len(), 2);
    assert_eq!(manifest.top_level_steps()[0].connection, None);
    assert_eq!(manifest.top_level_steps()[1].connection, None);

    // `arc operation read` reads the step back with as_recorded = true.
    let read_out = ok(
        &p.arc(&["operation", "read", "orders_all"]),
        "operation read",
    );
    let read_json: Value = serde_json::from_str(&read_out).unwrap();
    assert_eq!(read_json["operation"], "read-table");
    assert_eq!(read_json["as_recorded"], true);
    assert_eq!(read_json["arguments"]["connection"], "shop_db");
    assert_eq!(read_json["arguments"]["table"], "main.orders");
}

#[test]
fn read_table_quotes_names_that_need_it() {
    let p = Protocol::new(MANIFEST_SQLITE);

    let out = p.arc(&[
        "operation",
        "record",
        "read-table",
        "--name",
        "order_items",
        "--arg",
        "connection=shop_db",
        "--arg",
        "table=main.\"Order Items\"",
        "--arg",
        "columns=[\"id\", \"select\", \"unit price\"]",
    ]);
    ok(
        &out,
        "record read-table with quoted table and reserved column",
    );

    let model = p.read("models/01_order_items.sql");
    assert!(
        model.ends_with(
            "CREATE OR REPLACE TABLE \"order_items\" AS\nSELECT id, \"select\", \"unit price\"\nFROM shop_db.main.\"Order Items\";\n"
        ),
        "unexpected SQL:\n{model}"
    );

    // Reserved words as schema and table names are quoted too.
    let out_reserved = p.arc(&[
        "operation",
        "record",
        "read-table",
        "--name",
        "reserved_read",
        "--arg",
        "connection=shop_db",
        "--arg",
        "table=order.select",
    ]);
    ok(
        &out_reserved,
        "record read-table with reserved schema and table",
    );
    let model_reserved = p.read("models/02_reserved_read.sql");
    assert!(
        model_reserved.ends_with(
            "CREATE OR REPLACE TABLE \"reserved_read\" AS\nSELECT *\nFROM shop_db.\"order\".\"select\";\n"
        ),
        "unexpected SQL:\n{model_reserved}"
    );

    // Duplicate columns, empty columns, and malformed table names are refused.
    let before = p.snapshot();
    for bad_args in [
        vec!["connection=shop_db", "table=main.orders", "columns=id,ID"],
        vec!["connection=shop_db", "table=main.orders", "columns=[]"],
        vec!["connection=shop_db", "table=a.b.c"],
        vec!["connection=shop_db", "table="],
        vec!["connection=shop_db", "table=\"unclosed"],
    ] {
        let mut cmd = vec!["operation", "record", "read-table", "--name", "bad"];
        for arg in bad_args {
            cmd.push("--arg");
            cmd.push(arg);
        }
        fail(&p.arc(&cmd), "bad read-table args");
    }
    assert_eq!(p.snapshot(), before, "refused requests left files behind");
}

#[test]
fn query_in_database_records_connection_on_the_step() {
    let p = Protocol::new(MANIFEST_SQLITE);
    let query = "SELECT id, amount FROM orders WHERE amount > 10";

    let out = p.arc(&[
        "operation",
        "record",
        "query-in-database",
        "--name",
        "big_orders",
        "--arg",
        "connection=shop_db",
        "--arg",
        &format!("query={query}"),
        "--json",
    ]);
    let recorded: Value = serde_json::from_str(&ok(&out, "record query-in-database")).unwrap();
    assert_eq!(recorded["step"], "big_orders");
    assert_eq!(recorded["model"], "models/01_big_orders.sql");
    assert_eq!(recorded["connection"], "shop_db");

    let manifest = Manifest::load(&p.dir).unwrap();
    assert_eq!(manifest.top_level_steps().len(), 1);
    assert_eq!(
        manifest.top_level_steps()[0].connection.as_deref(),
        Some("shop_db")
    );

    let model = p.read("models/01_big_orders.sql");
    assert_eq!(
        model.lines().next(),
        Some("-- generated: query-in-database")
    );
    assert!(
        model.ends_with(&format!("{query}\n")),
        "query should be written as given:\n{model}"
    );
    assert!(
        !model.contains("CREATE OR REPLACE TABLE"),
        "passthrough query must not wrap in CREATE TABLE:\n{model}"
    );

    // `arc operation read` reads it back with as_recorded = true.
    let read_out = ok(
        &p.arc(&["operation", "read", "big_orders"]),
        "operation read",
    );
    let read_json: Value = serde_json::from_str(&read_out).unwrap();
    assert_eq!(read_json["operation"], "query-in-database");
    assert_eq!(read_json["as_recorded"], true);
    assert_eq!(read_json["arguments"]["connection"], "shop_db");
    assert_eq!(read_json["arguments"]["query"], query);

    // `arc operation update` updates the connection in arcform.yaml as well as the query,
    // and includes `"connection"` in its `--json` output.
    let updated = p.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--arg",
        "connection=archive_db",
        "--arg",
        "query=SELECT id FROM orders",
        "--json",
    ]);
    let updated_json: Value = serde_json::from_str(&ok(&updated, "operation update")).unwrap();
    assert_eq!(updated_json["connection"], "archive_db");
    let manifest_after = Manifest::load(&p.dir).unwrap();
    assert_eq!(
        manifest_after.top_level_steps()[0].connection.as_deref(),
        Some("archive_db")
    );
    let model_after = p.read("models/01_big_orders.sql");
    assert!(
        model_after.ends_with("SELECT id FROM orders\n"),
        "{model_after}"
    );

    // Switching from query-in-database to read-table clears `connection:` from arcform.yaml
    // and omits `"connection"` from `--json`.
    let to_read = p.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--operation",
        "read-table",
        "--arg",
        "connection=shop_db",
        "--arg",
        "table=main.orders",
        "--json",
    ]);
    let to_read_json: Value =
        serde_json::from_str(&ok(&to_read, "operation update to read-table")).unwrap();
    assert!(
        to_read_json.get("connection").is_none(),
        "read-table update must omit connection: {to_read_json}"
    );
    let manifest_read = Manifest::load(&p.dir).unwrap();
    assert_eq!(manifest_read.top_level_steps()[0].connection, None);

    // Switching back from read-table to query-in-database adds `connection:` back.
    let to_query = p.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--operation",
        "query-in-database",
        "--arg",
        "connection=shop_db",
        "--arg",
        "query=SELECT id FROM orders",
        "--json",
    ]);
    let to_query_json: Value =
        serde_json::from_str(&ok(&to_query, "operation update to query-in-database")).unwrap();
    assert_eq!(to_query_json["connection"], "shop_db");
    let manifest_query = Manifest::load(&p.dir).unwrap();
    assert_eq!(
        manifest_query.top_level_steps()[0].connection.as_deref(),
        Some("shop_db")
    );

    // Updating a step with an undeclared connection is refused without touching disk.
    let before_bad_update = p.snapshot();
    let bad_update = p.arc(&[
        "operation",
        "update",
        "--step",
        "big_orders",
        "--arg",
        "connection=missing_db",
    ]);
    let bad_msg = fail(&bad_update, "operation update undeclared connection");
    assert!(bad_msg.contains("missing_db"), "{bad_msg}");
    assert!(bad_msg.contains("shop_db"), "{bad_msg}");
    assert!(bad_msg.contains("archive_db"), "{bad_msg}");
    assert_eq!(p.snapshot(), before_bad_update);

    // Updating a non-query-in-database step that carries `connection:` in arcform.yaml
    // to `read-table` clears that stale `connection:` key.
    ok(
        &p.arc(&[
            "operation",
            "record",
            "read-file",
            "--name",
            "from_file",
            "--arg",
            "path=data/orders.csv",
        ]),
        "record read-file",
    );
    let yaml_with_conn = p.read("arcform.yaml").replace(
        "  - name: from_file\n    sql: models/02_from_file.sql\n",
        "  - name: from_file\n    sql: models/02_from_file.sql\n    connection: shop_db\n",
    );
    std::fs::write(p.dir.join("arcform.yaml"), yaml_with_conn).unwrap();
    assert_eq!(
        Manifest::load(&p.dir).unwrap().top_level_steps()[1]
            .connection
            .as_deref(),
        Some("shop_db")
    );
    ok(
        &p.arc(&[
            "operation",
            "update",
            "--step",
            "from_file",
            "--operation",
            "read-table",
            "--arg",
            "connection=shop_db",
            "--arg",
            "table=main.orders",
        ]),
        "update non-query-in-database step with connection to read-table",
    );
    assert_eq!(
        Manifest::load(&p.dir).unwrap().top_level_steps()[1].connection,
        None
    );
}

#[test]
fn query_in_database_refuses_a_write() {
    let p = Protocol::new(MANIFEST_POSTGRES);
    let before = p.snapshot();

    for bad_query in [
        "DELETE FROM orders",
        "WITH x AS (DELETE FROM orders RETURNING *) SELECT * FROM x",
        "INSERT INTO orders VALUES (1, 10)",
        "UPDATE orders SET amount = 0",
        "DROP TABLE orders",
        "SELECT 1; SELECT 2",
        "SELECT * INTO new_orders FROM orders",
        "CREATE TABLE other_table AS SELECT 1 AS n",
        "\u{feff}SELECT 1",
        "   ",
    ] {
        let out = p.arc(&[
            "operation",
            "record",
            "query-in-database",
            "--name",
            "bad_query",
            "--arg",
            "connection=pg_db",
            "--arg",
            &format!("query={bad_query}"),
        ]);
        let msg = fail(&out, &format!("record write query: {bad_query}"));
        assert!(
            !msg.trim().is_empty(),
            "refusal should explain why for {bad_query:?}"
        );

        // Also refused without a Protocol through operation_model.
        let mut args = Map::new();
        args.insert("connection".to_string(), json!("pg_db"));
        args.insert("query".to_string(), json!(bad_query));
        let empty = Map::new();
        let req = OperationRequest {
            long_name: "query-in-database",
            on: None,
            reads: &empty,
            name: "bad_query",
            arguments: &args,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        };
        assert!(
            operation_model(&req).is_err(),
            "operation_model must also refuse {bad_query:?}"
        );
    }

    assert_eq!(p.snapshot(), before, "refused writes left files behind");

    // MySQL version-hint multi-statement write is refused against a `type: mysql`
    // connection AND offline in `operation_model` (where the dialect is unknown).
    let mysql_hint_write = "SELECT 1 /*! ; DELETE FROM orders */";
    let mysql_out = p.arc(&[
        "operation",
        "record",
        "query-in-database",
        "--name",
        "bad_mysql_hint",
        "--arg",
        "connection=mysql_db",
        "--arg",
        &format!("query={mysql_hint_write}"),
    ]);
    fail(&mysql_out, "MySQL hint write on mysql connection");
    let mut hint_args = Map::new();
    hint_args.insert("connection".to_string(), json!("mysql_db"));
    hint_args.insert("query".to_string(), json!(mysql_hint_write));
    let empty_reads = Map::new();
    assert!(
        operation_model(&OperationRequest {
            long_name: "query-in-database",
            on: None,
            reads: &empty_reads,
            name: "bad_mysql_hint",
            arguments: &hint_args,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        })
        .is_err(),
        "operation_model must refuse destructive MySQL version hints offline"
    );
    assert_eq!(
        p.snapshot(),
        before,
        "refused MySQL hint write left files behind"
    );

    // Dialect-specific check: a query valid in DuckDB (`SELECT * EXCLUDE (id)`)
    // passes offline `operation_model` but is refused when recorded against a
    // `type: postgres` connection.
    let duckdb_only = "SELECT * EXCLUDE (id) FROM orders";
    let mut args = Map::new();
    args.insert("connection".to_string(), json!("pg_db"));
    args.insert("query".to_string(), json!(duckdb_only));
    let empty = Map::new();
    assert!(
        operation_model(&OperationRequest {
            long_name: "query-in-database",
            on: None,
            reads: &empty,
            name: "duckdb_only",
            arguments: &args,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        })
        .is_ok(),
        "DuckDB-valid query passes offline operation_model"
    );
    let pg_out = p.arc(&[
        "operation",
        "record",
        "query-in-database",
        "--name",
        "duckdb_only",
        "--arg",
        "connection=pg_db",
        "--arg",
        &format!("query={duckdb_only}"),
    ]);
    let pg_msg = fail(&pg_out, "DuckDB-only query on postgres connection");
    assert!(pg_msg.contains("postgres"), "{pg_msg}");
    assert_eq!(
        p.snapshot(),
        before,
        "refused dialect mismatch left files behind"
    );

    // Dialect-specific valid queries whose syntax another dialect's lexer would
    // misread as two statements record, read back with `as_recorded: true`, and
    // update cleanly against their matching connection type.
    for (step_name, conn, valid_query, updated_query) in [
        (
            "pg_dollar_quote",
            "pg_db",
            "SELECT $$a; SELECT 1$$ AS s",
            "SELECT id FROM orders /*! note; */",
        ),
        (
            "mysql_syntax",
            "mysql_db",
            "SELECT 'a\\'; SELECT 1 -- ' AS s",
            "SELECT 1 # comment; SELECT 2",
        ),
    ] {
        ok(
            &p.arc(&[
                "operation",
                "record",
                "query-in-database",
                "--name",
                step_name,
                "--arg",
                &format!("connection={conn}"),
                "--arg",
                &format!("query={valid_query}"),
            ]),
            &format!("record valid dialect-specific query on {conn}"),
        );
        let read_json: Value = serde_json::from_str(&ok(
            &p.arc(&["operation", "read", step_name]),
            &format!("operation read {step_name}"),
        ))
        .unwrap();
        assert_eq!(read_json["as_recorded"], true, "{read_json}");
        assert_eq!(read_json["arguments"]["query"], valid_query);

        ok(
            &p.arc(&[
                "operation",
                "update",
                "--step",
                step_name,
                "--arg",
                &format!("query={updated_query}"),
            ]),
            &format!("update valid dialect-specific query on {conn}"),
        );
        let updated_read: Value = serde_json::from_str(&ok(
            &p.arc(&["operation", "read", step_name]),
            &format!("operation read updated {step_name}"),
        ))
        .unwrap();
        assert_eq!(updated_read["as_recorded"], true, "{updated_read}");
        assert_eq!(updated_read["arguments"]["query"], updated_query);
    }

    // A hand-crafted model whose `-- operation:` header and body both hold a
    // write statement is still `as_recorded: false`.
    let crafted_yaml = format!(
        "{}  - name: forged_write\n    sql: models/99_forged_write.sql\n    connection: pg_db\n",
        p.read("arcform.yaml")
    );
    std::fs::write(p.dir.join("arcform.yaml"), crafted_yaml).unwrap();
    std::fs::write(
        p.dir.join("models/99_forged_write.sql"),
        "-- generated: query-in-database\n\
         -- operation: {\"arguments\":{\"connection\":\"pg_db\",\"query\":\"DELETE FROM orders\"},\"operation\":\"query-in-database\"}\n\
         DELETE FROM orders\n",
    )
    .unwrap();
    let forged_read: Value = serde_json::from_str(&ok(
        &p.arc(&["operation", "read", "forged_write"]),
        "operation read forged_write",
    ))
    .unwrap();
    assert_eq!(forged_read["as_recorded"], false, "{forged_read}");
}

#[test]
fn renaming_or_changing_a_connection_keeps_unmodified_models_updatable() {
    // 1. Renaming a connection after recording `read-table` keeps `as_recorded: true`
    //    and lets `arc operation update` repoint the step to the new connection name.
    let rt = Protocol::new(MANIFEST_SQLITE);
    ok(
        &rt.arc(&[
            "operation",
            "record",
            "read-table",
            "--name",
            "orders_tbl",
            "--arg",
            "connection=shop_db",
            "--arg",
            "table=main.orders",
        ]),
        "record read-table before rename",
    );
    let renamed_yaml = rt.read("arcform.yaml").replace("shop_db:", "warehouse:");
    std::fs::write(rt.dir.join("arcform.yaml"), renamed_yaml).unwrap();

    let rt_read: Value = serde_json::from_str(&ok(
        &rt.arc(&["operation", "read", "orders_tbl"]),
        "operation read after read-table connection rename",
    ))
    .unwrap();
    assert_eq!(rt_read["as_recorded"], true, "{rt_read}");

    ok(
        &rt.arc(&[
            "operation",
            "update",
            "--step",
            "orders_tbl",
            "--arg",
            "connection=warehouse",
        ]),
        "update read-table after connection rename",
    );
    assert!(
        rt.read("models/01_orders_tbl.sql")
            .contains("FROM warehouse.main.orders;"),
        "{}",
        rt.read("models/01_orders_tbl.sql")
    );

    // 2. Renaming a connection after recording a Postgres-specific `query-in-database`
    //    keeps `as_recorded: true` and lets `arc operation update` migrate it.
    let pg = Protocol::new(MANIFEST_POSTGRES);
    ok(
        &pg.arc(&[
            "operation",
            "record",
            "query-in-database",
            "--name",
            "pg_step",
            "--arg",
            "connection=pg_db",
            "--arg",
            "query=SELECT $$a; SELECT 1$$ AS s",
        ]),
        "record postgres query-in-database",
    );
    let pg_renamed = pg
        .read("arcform.yaml")
        .replace("pg_db:", "pg_v2:")
        .replace("connection: pg_db", "connection: pg_v2");
    std::fs::write(pg.dir.join("arcform.yaml"), pg_renamed).unwrap();

    let pg_read: Value = serde_json::from_str(&ok(
        &pg.arc(&["operation", "read", "pg_step"]),
        "operation read after postgres connection rename",
    ))
    .unwrap();
    assert_eq!(pg_read["as_recorded"], true, "{pg_read}");

    ok(
        &pg.arc(&[
            "operation",
            "update",
            "--step",
            "pg_step",
            "--arg",
            "connection=pg_v2",
        ]),
        "update query-in-database after connection rename",
    );
    assert_eq!(
        Manifest::load(&pg.dir).unwrap().top_level_steps()[0]
            .connection
            .as_deref(),
        Some("pg_v2")
    );

    // 3. Changing a connection's `type:` from `duckdb` to `postgres` after recording
    //    a DuckDB-only query keeps `as_recorded: true` so `arc operation update`
    //    can migrate the SQL to valid Postgres SQL (while still refusing to keep
    //    the DuckDB-only SQL unchanged).
    let mig = Protocol::new(MANIFEST_DUCKDB);
    ok(
        &mig.arc(&[
            "operation",
            "record",
            "query-in-database",
            "--name",
            "orders_mig",
            "--arg",
            "connection=shop_db",
            "--arg",
            "query=SELECT * EXCLUDE (id) FROM orders",
        ]),
        "record duckdb query-in-database",
    );
    let mig_yaml = "\
name: shop
engine: duckdb
db: shop.duckdb

connections:
  shop_db:
    type: postgres
    host: localhost
    database: app

steps:
  - name: orders_mig
    sql: models/01_orders_mig.sql
    connection: shop_db
";
    std::fs::write(mig.dir.join("arcform.yaml"), mig_yaml).unwrap();

    let mig_read: Value = serde_json::from_str(&ok(
        &mig.arc(&["operation", "read", "orders_mig"]),
        "operation read after connection type change",
    ))
    .unwrap();
    assert_eq!(mig_read["as_recorded"], true, "{mig_read}");

    // Keeping the DuckDB-only SQL is still refused against the new `postgres` type.
    fail(
        &mig.arc(&[
            "operation",
            "update",
            "--step",
            "orders_mig",
            "--description",
            "still duckdb syntax",
        ]),
        "update keeping duckdb syntax on postgres connection",
    );

    // Migrating the SQL to valid Postgres syntax succeeds.
    ok(
        &mig.arc(&[
            "operation",
            "update",
            "--step",
            "orders_mig",
            "--arg",
            "query=SELECT amount FROM orders",
        ]),
        "update query-in-database after connection type change",
    );
    assert!(
        mig.read("models/01_orders_mig.sql")
            .ends_with("SELECT amount FROM orders\n"),
        "{}",
        mig.read("models/01_orders_mig.sql")
    );
}

#[test]
fn an_undeclared_connection_is_refused_naming_those_declared() {
    let p = Protocol::new(MANIFEST_SQLITE);
    let before = p.snapshot();

    for (op, extra) in [
        ("read-table", "table=main.orders"),
        ("query-in-database", "query=SELECT 1"),
    ] {
        let out = p.arc(&[
            "operation",
            "record",
            op,
            "--name",
            "step_one",
            "--arg",
            "connection=missing_db",
            "--arg",
            extra,
        ]);
        let msg = fail(&out, &format!("{op} with undeclared connection"));
        assert!(msg.contains("missing_db"), "{op}: {msg}");
        assert!(msg.contains("shop_db"), "{op}: {msg}");
        assert!(msg.contains("archive_db"), "{op}: {msg}");
    }
    assert_eq!(p.snapshot(), before, "refused requests left files behind");

    // Protocol with no connections declared at all.
    let empty_p = Protocol::new(MANIFEST_NO_CONNECTIONS);
    let empty_before = empty_p.snapshot();
    let out = empty_p.arc(&[
        "operation",
        "record",
        "read-table",
        "--name",
        "step_one",
        "--arg",
        "connection=shop_db",
        "--arg",
        "table=main.orders",
    ]);
    let msg = fail(&out, "read-table with no connections declared");
    assert!(msg.contains("shop_db"), "{msg}");
    assert!(msg.contains("no connections"), "{msg}");
    assert_eq!(empty_p.snapshot(), empty_before);
}

#[test]
#[ignore = "needs DuckDB's sqlite extension"]
fn both_run_and_land_rows() {
    let p = Protocol::new(MANIFEST_SQLITE);
    p.duckdb_cli(
        "LOAD sqlite; \
         ATTACH 'data/shop.sqlite' AS s (TYPE sqlite); \
         CREATE TABLE s.orders (id INTEGER, amount INTEGER); \
         INSERT INTO s.orders VALUES (1, 10), (2, 25), (3, 40); \
         CREATE TABLE s.\"Order Items\" (id INTEGER, \"select\" VARCHAR); \
         INSERT INTO s.\"Order Items\" VALUES (1, 'tea'), (2, 'coffee');",
    );

    ok(
        &p.arc(&[
            "operation",
            "record",
            "read-table",
            "--name",
            "all_orders",
            "--arg",
            "connection=shop_db",
            "--arg",
            "table=main.orders",
        ]),
        "record read-table all_orders",
    );
    ok(
        &p.arc(&[
            "operation",
            "record",
            "read-table",
            "--name",
            "items_selected",
            "--arg",
            "connection=shop_db",
            "--arg",
            "table=main.\"Order Items\"",
            "--arg",
            "columns=id,select",
        ]),
        "record read-table items_selected",
    );
    ok(
        &p.arc(&[
            "operation",
            "record",
            "query-in-database",
            "--name",
            "large_orders",
            "--arg",
            "connection=shop_db",
            "--arg",
            "query=SELECT id, amount FROM orders WHERE amount >= 25",
        ]),
        "record query-in-database large_orders",
    );

    ok(&p.arc(&["run"]), "arc run over SQLite connection");

    let con = duckdb::Connection::open(p.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let all_count: i64 = con
        .query_row("SELECT count(*) FROM all_orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(all_count, 3);

    let mut stmt = con
        .prepare("SELECT id, \"select\" FROM items_selected ORDER BY id")
        .unwrap();
    let items: Vec<(i32, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        items,
        vec![(1, "tea".to_string()), (2, "coffee".to_string())]
    );

    let large_sum: i64 = con
        .query_row("SELECT sum(amount) FROM large_orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(large_sum, 65);
}

#[test]
fn both_run_and_land_rows_over_duckdb_connection() {
    let p = Protocol::new(MANIFEST_DUCKDB);
    {
        let src = duckdb::Connection::open(p.dir.join("data/source.duckdb")).unwrap();
        src.execute_batch(
            "CREATE TABLE orders (id INTEGER, amount INTEGER); \
             INSERT INTO orders VALUES (1, 10), (2, 25), (3, 40); \
             CREATE TABLE \"Order Items\" (id INTEGER, \"select\" VARCHAR); \
             INSERT INTO \"Order Items\" VALUES (1, 'tea'), (2, 'coffee');",
        )
        .unwrap();
    }

    ok(
        &p.arc(&[
            "operation",
            "record",
            "read-table",
            "--name",
            "all_orders",
            "--arg",
            "connection=shop_db",
            "--arg",
            "table=main.orders",
        ]),
        "record read-table all_orders",
    );
    ok(
        &p.arc(&[
            "operation",
            "record",
            "read-table",
            "--name",
            "items_selected",
            "--arg",
            "connection=shop_db",
            "--arg",
            "table=main.\"Order Items\"",
            "--arg",
            "columns=id,select",
        ]),
        "record read-table items_selected",
    );
    ok(
        &p.arc(&[
            "operation",
            "record",
            "query-in-database",
            "--name",
            "large_orders",
            "--arg",
            "connection=shop_db",
            "--arg",
            "query=SELECT id, amount FROM orders WHERE amount >= 25",
        ]),
        "record query-in-database large_orders",
    );

    ok(&p.arc(&["run"]), "arc run over DuckDB connection");

    let con = duckdb::Connection::open(p.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let all_count: i64 = con
        .query_row("SELECT count(*) FROM all_orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(all_count, 3);

    let mut stmt = con
        .prepare("SELECT id, \"select\" FROM items_selected ORDER BY id")
        .unwrap();
    let items: Vec<(i32, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        items,
        vec![(1, "tea".to_string()), (2, "coffee".to_string())]
    );

    let large_sum: i64 = con
        .query_row("SELECT sum(amount) FROM large_orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(large_sum, 65);
}

#[test]
fn operation_model_and_record_step_carry_connection() {
    let empty = Map::new();

    // read-table has connection = None on OperationModel.
    let mut rt_args = Map::new();
    rt_args.insert("connection".to_string(), json!("shop_db"));
    rt_args.insert("table".to_string(), json!("main.orders"));
    let rt_model = operation_model(&OperationRequest {
        long_name: "read-table",
        on: None,
        reads: &empty,
        name: "orders",
        arguments: &rt_args,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    })
    .unwrap();
    assert_eq!(rt_model.connection, None);
    assert!(rt_model.model.contains("FROM shop_db.main.orders;"));

    // query-in-database has connection = Some("shop_db") on OperationModel.
    let mut q_args = Map::new();
    q_args.insert("connection".to_string(), json!("shop_db"));
    q_args.insert("query".to_string(), json!("SELECT 1 AS n"));
    let q_model = operation_model(&OperationRequest {
        long_name: "query-in-database",
        on: None,
        reads: &empty,
        name: "one",
        arguments: &q_args,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    })
    .unwrap();
    assert_eq!(q_model.connection.as_deref(), Some("shop_db"));
    assert!(q_model.model.ends_with("SELECT 1 AS n\n"));

    // record_step splices connection: onto the step and reads back faithfully.
    let p = Protocol::new(MANIFEST_DUCKDB);
    let step = RecordedStep {
        name: "direct_query".to_string(),
        sql: "SELECT 42 AS answer".to_string(),
        provenance: "test".to_string(),
        description: None,
        extensions: Vec::new(),
        stage: None,
        group: None,
        tags: Vec::new(),
        connection: Some("shop_db".to_string()),
    };
    let (_path, validated) = record_step(&p.dir, &step).unwrap();
    assert_eq!(
        validated.manifest().top_level_steps()[0]
            .connection
            .as_deref(),
        Some("shop_db")
    );

    // Passing `connection` on OperationRequest for read-table is refused.
    let err = operation_model(&OperationRequest {
        long_name: "read-table",
        on: None,
        reads: &empty,
        name: "orders",
        arguments: &rt_args,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: Some("shop_db"),
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("read-table"), "{err}");

    // Conflicting `connection` on OperationRequest vs query-in-database argument is refused.
    let err = operation_model(&OperationRequest {
        long_name: "query-in-database",
        on: None,
        reads: &empty,
        name: "one",
        arguments: &q_args,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: Some("other_db"),
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("disagrees"), "{err}");
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_operation_record_writes_same_bytes_and_connection_as_cli() {
    use std::io::Write;
    use std::process::Stdio;

    let cli_p = Protocol::new(MANIFEST_SQLITE);
    let mcp_p = Protocol::new(MANIFEST_SQLITE);

    ok(
        &cli_p.arc(&[
            "operation",
            "record",
            "read-table",
            "--name",
            "orders_tbl",
            "--arg",
            "connection=shop_db",
            "--arg",
            "table=main.orders",
            "--arg",
            "columns=id,amount",
        ]),
        "cli record read-table",
    );
    ok(
        &cli_p.arc(&[
            "operation",
            "record",
            "query-in-database",
            "--name",
            "big_orders",
            "--arg",
            "connection=shop_db",
            "--arg",
            "query=SELECT id FROM orders WHERE amount > 10",
        ]),
        "cli record query-in-database",
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&mcp_p.dir)
        .env("ARCFORM_HISTORY_DIR", &mcp_p.history)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc mcp");
    {
        let mut stdin = child.stdin.take().unwrap();
        for req in [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "operation_record",
                    "arguments": {
                        "operation": "read-table",
                        "name": "orders_tbl",
                        "arguments": {
                            "connection": "shop_db",
                            "table": "main.orders",
                            "columns": ["id", "amount"]
                        }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "operation_record",
                    "arguments": {
                        "operation": "query-in-database",
                        "name": "big_orders",
                        "arguments": {
                            "connection": "shop_db",
                            "query": "SELECT id FROM orders WHERE amount > 10"
                        }
                    }
                }
            }),
        ] {
            writeln!(stdin, "{req}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    let stdout = ok(&out, "arc mcp session");
    let responses: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(responses.len(), 2, "{responses:?}");
    assert_eq!(
        responses[0]["result"]["isError"], false,
        "{:?}",
        responses[0]
    );
    assert_eq!(
        responses[1]["result"]["isError"], false,
        "{:?}",
        responses[1]
    );
    assert_eq!(
        responses[1]["result"]["structuredContent"]["connection"],
        "shop_db"
    );

    assert_eq!(
        mcp_p.read("models/01_orders_tbl.sql"),
        cli_p.read("models/01_orders_tbl.sql")
    );
    assert_eq!(
        mcp_p.read("models/02_big_orders.sql"),
        cli_p.read("models/02_big_orders.sql")
    );
    assert_eq!(mcp_p.read("arcform.yaml"), cli_p.read("arcform.yaml"));
}
