//! End-to-end: `arc database tables`, `describe` and `sample`, through the real `arc`
//! binary, over a SQLite file and a DuckDB file made in each test by a real DuckDB 2
//! `duckdb` on PATH. Nothing here reaches the network.
//!
//! The tests that open a SQLite file need DuckDB's `sqlite` extension already installed,
//! and the one that checks a password is scrubbed needs its `postgres` extension: a
//! listener in the test accepts the connection and hangs up, so DuckDB is handed the
//! password and fails with the PostgreSQL client's own error. They are `#[ignore]`d so the default test step skips them; CI runs them in
//! its DuckDB step, which stages both. A real PostgreSQL and MySQL are listed, described
//! and sampled in `tests/live_services.rs`.

use crate::common;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The variables a test must not inherit from the shell that runs it: each would point a
/// connection somewhere other than where the test put it.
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

const SQLITE: &str = r#"{"type": "sqlite", "path": "shop.db"}"#;
const DUCKDB: &str = r#"{"type": "duckdb", "path": "shop.duckdb"}"#;

/// What one `arc` command did: its exit code, and its output with ANSI codes stripped.
struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Out {
    fn both(&self) -> String {
        format!("stdout:\n{}\nstderr:\n{}", self.stdout, self.stderr)
    }

    /// The JSON a command that succeeded printed.
    fn json(&self) -> Value {
        assert_eq!(self.code, Some(0), "{}", self.both());
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {}", self.both()))
    }

    /// The JSON error a command that failed printed, which must be all of its standard
    /// output and come with exit 1.
    fn error(&self) -> Value {
        assert_eq!(self.code, Some(1), "{}", self.both());
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {}", self.both()))
    }
}

/// A folder holding the database a test reads, and nothing else.
struct Shop {
    root: tempfile::TempDir,
}

impl Shop {
    fn dir(&self) -> &Path {
        self.root.path()
    }

    /// `arc database <args>` in the folder, with `stdin` written to its standard input.
    fn arc_with_stdin(&self, args: &[&str], stdin: &str) -> Out {
        self.arc_under(&[], args, stdin)
    }

    /// `arc database <args>` in the folder with `vars` set in its environment.
    fn arc_under(&self, vars: &[(&str, &str)], args: &[&str], stdin: &str) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(self.dir())
            .arg("database")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in CLEARED {
            cmd.env_remove(var);
        }
        cmd.envs(vars.iter().copied());
        let mut child = cmd.spawn().expect("spawn arc");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().expect("wait for arc");
        Out {
            code: out.status.code(),
            stdout: common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
            stderr: common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
        }
    }

    fn arc(&self, args: &[&str]) -> Out {
        self.arc_with_stdin(args, "")
    }

    /// Run `sql` in the real DuckDB in the folder.
    fn duckdb(&self, sql: &str) -> String {
        let out = Command::new(real_duckdb())
            .current_dir(self.dir())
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

    /// The SHA-256 of a file in the folder.
    fn sha256(&self, file: &str) -> String {
        format!(
            "{:x}",
            Sha256::digest(std::fs::read(self.dir().join(file)).unwrap())
        )
    }

    /// The names of the files in the folder, sorted.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

/// The `duckdb` on PATH, which every test here runs.
fn real_duckdb() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("duckdb"))
                .find(|c| c.is_file())
        })
        .expect("these tests run a real DuckDB, and found no `duckdb` on PATH")
}

/// The tables every test reads: 5,000 customers, 20,000 orders that each name one, a
/// view whose name holds a space, and visits that name a customer with no key declared.
/// Every customer from 1 to 5,000 has orders, and no order names another.
const TABLES: &str = "
    CREATE TABLE customers(id BIGINT PRIMARY KEY, email VARCHAR UNIQUE);
    INSERT INTO customers SELECT i, 'c' || i || '@example.com' FROM range(1, 5001) t(i);
    CREATE TABLE orders(id BIGINT PRIMARY KEY, customer_id BIGINT REFERENCES customers(id),
                        amount DOUBLE);
    INSERT INTO orders SELECT i, 1 + (i * 7) % 5000, i * 1.5 FROM range(1, 20001) t(i);
    CREATE VIEW \"Order Items\" AS SELECT id, amount FROM orders;
    CREATE TABLE visits(id BIGINT PRIMARY KEY, customer_id BIGINT, \"select\" VARCHAR);
    INSERT INTO visits SELECT i, 1 + (i * 3) % 5000, 'x' FROM range(1, 3001) t(i);
";

/// `shop.db`, a SQLite file holding [`TABLES`], made through DuckDB's `sqlite` extension
/// (loaded, never installed).
fn sqlite_shop() -> Shop {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    shop.duckdb(&format!(
        "LOAD sqlite; ATTACH 'shop.db' AS shop (TYPE sqlite); USE shop; {TABLES}"
    ));
    shop
}

/// `shop.duckdb`, a DuckDB file holding [`TABLES`].
fn duckdb_shop() -> Shop {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    shop.duckdb(&format!("ATTACH 'shop.duckdb' AS shop; USE shop; {TABLES}"));
    shop
}

/// The entry of `tables` named `name`.
fn entry<'a>(tables: &'a Value, name: &str) -> &'a Value {
    tables["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("no table {name} in {tables:#}"))
}

/// The file of `sample` that holds `table`.
fn file<'a>(sample: &'a Value, table: &str) -> &'a Value {
    sample["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["table"] == table)
        .unwrap_or_else(|| panic!("no file for {table} in {sample:#}"))
}

/// What `tables` must say of [`TABLES`] in a database of either kind.
fn assert_lists_the_shop(tables: &Value) {
    let orders = entry(tables, "orders");
    assert_eq!(orders["schema"], "main");
    assert_eq!(orders["kind"], "table");
    assert_eq!(orders["estimated_rows"], 20_000);
    assert_eq!(orders["columns"], json!(["id", "customer_id", "amount"]));
    assert_eq!(entry(tables, "customers")["estimated_rows"], 5_000);
    let items = entry(tables, "Order Items");
    assert_eq!(items["kind"], "view");
    assert_eq!(items["estimated_rows"], Value::Null);
    assert_eq!(items["columns"], json!(["id", "amount"]));
    let names: Vec<&str> = tables["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Order Items", "customers", "orders", "visits"]);
}

/// What `describe` must say of `orders` and `customers` in a database of either kind.
fn assert_describes_the_shop(shop: &Shop, connection: &str) {
    let describe = |table: &str| {
        shop.arc(&["describe", table, "--connection-json", connection, "--json"])
            .json()
    };
    let link = json!({
        "from": "main.orders", "columns": ["customer_id"],
        "to": "main.customers", "references": ["id"],
    });
    let orders = describe("orders");
    assert_eq!(orders["schema"], "main");
    assert_eq!(orders["name"], "orders");
    assert_eq!(orders["primary_key"], json!(["id"]));
    assert_eq!(orders["foreign_keys"], json!([link]));
    assert_eq!(orders["referenced_by"], json!([]));
    assert_eq!(orders["transactional"], true);
    let columns: Vec<&str> = orders["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(columns, ["id", "customer_id", "amount"]);
    assert_eq!(orders["columns"][2]["as_text"], false);
    assert_eq!(orders["columns"][2]["stats"], Value::Null);

    let customers = describe("main.customers");
    assert_eq!(customers["primary_key"], json!(["id"]));
    assert_eq!(customers["unique_keys"], json!([["email"]]));
    assert_eq!(customers["foreign_keys"], json!([]));
    assert_eq!(customers["referenced_by"], json!([link]));

    // A name is matched whatever its case, and answered as the database spells it.
    assert_eq!(describe("MAIN.ORDERS")["name"], "orders");
    // A column named for a keyword is itself.
    assert_eq!(describe("visits")["columns"][2]["name"], "select");
}

/// What `sample` must write for `orders` in a database of either kind.
fn assert_samples_the_shop(shop: &Shop, connection: &str) {
    let sample = shop
        .arc(&[
            "sample",
            "orders",
            "--into",
            "out",
            "--connection-json",
            connection,
            "--json",
        ])
        .json();
    assert_eq!(sample["files"].as_array().unwrap().len(), 2, "{sample:#}");
    assert_eq!(sample["method"], "reservoir");
    assert_eq!(sample["stopped_by"], Value::Null);
    let orders = file(&sample, "main.orders");
    assert_eq!(orders["rows"], 1_000);
    assert_eq!(orders["parents_of"], Value::Null);
    let customers = file(&sample, "main.customers");
    assert_eq!(customers["parents_of"], "main.orders");
    assert_eq!(orders["columns"], json!([]));
    assert_eq!(customers["columns"], json!(["customer_id"]));
    assert_eq!(customers["references"], json!(["id"]));
    let (orders, customers) = (
        orders["path"].as_str().unwrap(),
        customers["path"].as_str().unwrap(),
    );
    assert!(Path::new(orders).is_absolute(), "{orders}");
    assert!(
        Path::new(orders).starts_with(shop.dir().canonicalize().unwrap().join("out")),
        "{orders}"
    );
    // Every customer an order in the sample names is in the customers file, and no other.
    assert_eq!(
        shop.duckdb(&format!(
            "SELECT count(*), count(DISTINCT o.customer_id),
                    (SELECT count(*) FROM read_parquet('{orders}') o
                     WHERE o.customer_id NOT IN (SELECT id FROM read_parquet('{customers}'))),
                    (SELECT count(*) FROM read_parquet('{customers}') c
                     WHERE c.id NOT IN (SELECT customer_id FROM read_parquet('{orders}')))
             FROM read_parquet('{orders}') o"
        )),
        format!("1000,{},0,0", sample["files"][1]["rows"].as_u64().unwrap())
    );
    // The sample is not the first thousand rows.
    assert_ne!(
        shop.duckdb(&format!("SELECT max(id) FROM read_parquet('{orders}')")),
        "1000"
    );
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn tables_lists_tables_and_views_with_counts() {
    let shop = sqlite_shop();
    let tables = shop
        .arc(&["tables", "--connection-json", SQLITE, "--json"])
        .json();
    assert_lists_the_shop(&tables);
    // SQLite keeps no size.
    assert_eq!(entry(&tables, "orders")["estimated_bytes"], Value::Null);

    // For a reader: a line a table, the name written as it would be asked for.
    let out = shop.arc(&["tables", "--connection-json", SQLITE]);
    assert_eq!(out.code, Some(0), "{}", out.both());
    assert_eq!(
        out.stdout,
        "main.\"Order Items\"  view\n\
         main.customers      table  ~5000 rows\n\
         main.orders         table  ~20000 rows\n\
         main.visits         table  ~3000 rows\n"
    );
}

/// A view left over a table that has gone costs its own columns and no other table's.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_view_over_a_table_that_has_gone_keeps_the_other_columns() {
    let shop = sqlite_shop();
    shop.duckdb(
        "LOAD sqlite; ATTACH 'shop.db' AS shop (TYPE sqlite); USE shop; \
         CREATE TABLE gone (x INTEGER); CREATE VIEW lost AS SELECT x FROM gone; DROP TABLE gone;",
    );
    let tables = shop
        .arc(&["tables", "--connection-json", SQLITE, "--json"])
        .json();
    assert_eq!(entry(&tables, "lost")["columns"], json!([]));
    assert!(
        entry(&tables, "customers")["columns"]
            .as_array()
            .unwrap()
            .contains(&json!("email")),
        "{tables}"
    );
    // A view that can be read still lists its columns.
    assert_ne!(entry(&tables, "Order Items")["columns"], json!([]));
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn describe_gives_keys_in_both_directions() {
    let shop = sqlite_shop();
    assert_describes_the_shop(&shop, SQLITE);

    let out = shop.arc(&["describe", "customers", "--connection-json", SQLITE]);
    assert_eq!(out.code, Some(0), "{}", out.both());
    for line in [
        "main.customers\n",
        "primary key: id\n",
        "unique: email\n",
        "pointed at by: main.orders (customer_id -> id)\n",
    ] {
        assert!(out.stdout.contains(line), "{line:?} in {}", out.stdout);
    }
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_sample_brings_the_parents_its_keys_name() {
    let shop = sqlite_shop();
    assert_samples_the_shop(&shop, SQLITE);
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_name_with_a_space_can_be_described_and_sampled() {
    let shop = sqlite_shop();
    let asked = "main.\"Order Items\"";
    let described = shop
        .arc(&["describe", asked, "--connection-json", SQLITE, "--json"])
        .json();
    assert_eq!(described["name"], "Order Items");
    assert_eq!(described["columns"][1]["name"], "amount");
    // A view declares no keys and says nothing of which columns may be empty.
    assert_eq!(described["primary_key"], json!([]));
    assert_eq!(described["columns"][0]["nullable"], Value::Null);

    let sample = shop
        .arc(&[
            "sample",
            asked,
            "--into",
            "out",
            "--rows",
            "50",
            "--connection-json",
            SQLITE,
            "--json",
        ])
        .json();
    assert_eq!(sample["files"].as_array().unwrap().len(), 1, "{sample:#}");
    assert_eq!(sample["files"][0]["table"], asked);
    assert_eq!(sample["files"][0]["rows"], 50);
    let path = sample["files"][0]["path"].as_str().unwrap();
    assert!(path.ends_with("main.Order_Items.parquet"), "{path}");
    assert_eq!(
        shop.duckdb(&format!("SELECT count(amount) FROM read_parquet('{path}')")),
        "50"
    );
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_missing_table_is_not_found_and_exits_1() {
    let shop = sqlite_shop();
    for args in [
        vec!["describe", "nope"],
        vec!["describe", "elsewhere.orders"],
        vec!["sample", "nope", "--into", "out"],
        vec!["sample", "orders", "--into", "out", "--with", "nope"],
    ] {
        let mut args = args;
        args.extend(["--connection-json", SQLITE, "--json"]);
        let out = shop.arc(&args);
        let error = out.error();
        assert_eq!(error["error"], "not_found", "{args:?}: {}", out.both());
        assert!(
            error["message"].as_str().unwrap().contains("nope")
                || error["message"].as_str().unwrap().contains("elsewhere"),
            "{error}"
        );
        // Under --json the error is on stdout alone.
        assert_eq!(out.stderr, "", "{args:?}");
    }
    // Without --json it is on stderr, and stdout is empty.
    let out = shop.arc(&["describe", "nope", "--connection-json", SQLITE]);
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.contains("database describe (not_found)") && out.stderr.contains("main.nope"),
        "{}",
        out.stderr
    );
    // A name arc cannot read is refused before the database is asked.
    let out = shop.arc(&["describe", "a.b.c", "--connection-json", SQLITE, "--json"]);
    assert_eq!(out.error()["error"], "refused", "{}", out.both());
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn nothing_is_written_to_the_database() {
    let shop = sqlite_shop();
    let before = shop.sha256("shop.db");
    let files = shop.files();
    // A read-write connection is still read through read-only.
    let writable = r#"{"type": "sqlite", "path": "shop.db", "read_only": false}"#;
    for connection in [SQLITE, writable] {
        shop.arc(&["tables", "--connection-json", connection, "--json"])
            .json();
        shop.arc(&[
            "describe",
            "orders",
            "--connection-json",
            connection,
            "--json",
        ])
        .json();
        let into = tempfile::tempdir().unwrap();
        shop.arc(&[
            "sample",
            "orders",
            "--into",
            into.path().to_str().unwrap(),
            "--with",
            "visits",
            "--connection-json",
            connection,
            "--json",
        ])
        .json();
    }
    assert_eq!(shop.sha256("shop.db"), before);
    // No journal, lock or other file is left beside it.
    assert_eq!(shop.files(), files);
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn with_follows_a_link_no_key_declares() {
    let shop = sqlite_shop();
    let sample = |also: &[&str]| {
        let mut args = vec!["sample", "visits", "--into", "out"];
        for table in also {
            args.extend(["--with", table]);
        }
        args.extend(["--connection-json", SQLITE, "--json"]);
        shop.arc(&args).json()
    };
    // visits declares no key, so nothing is followed unless a table is named.
    assert_eq!(sample(&[])["files"].as_array().unwrap().len(), 1);
    // Named, customers is followed through visits.customer_id; orders has no column
    // visits could point at it by, since `id` is each table's own key.
    let followed = sample(&["customers", "orders"]);
    assert_eq!(
        followed["files"].as_array().unwrap().len(),
        2,
        "{followed:#}"
    );
    let customers = file(&followed, "main.customers");
    assert_eq!(customers["parents_of"], "main.visits");
    let (visits, customers) = (
        followed["files"][0]["path"].as_str().unwrap(),
        customers["path"].as_str().unwrap(),
    );
    assert_eq!(
        shop.duckdb(&format!(
            "SELECT count(*) FROM read_parquet('{visits}') v
             WHERE v.customer_id NOT IN (SELECT id FROM read_parquet('{customers}'))"
        )),
        "0"
    );
}

#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_declared_connection_is_opened_by_its_name() {
    let shop = sqlite_shop();
    std::fs::write(
        shop.dir().join("arcform.yaml"),
        "name: shop\nconnections:\n  crm:\n    type: sqlite\n    path: shop.db\n\
         steps:\n  - name: a\n    sql: a.sql\n",
    )
    .unwrap();
    assert_lists_the_shop(
        &shop
            .arc(&["tables", "--connection", "crm", "--json"])
            .json(),
    );
    // From another folder, with --dir.
    let elsewhere = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(elsewhere.path())
        .args([
            "database",
            "describe",
            "orders",
            "--connection",
            "crm",
            "--json",
            "--dir",
        ])
        .arg(shop.dir())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let described: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(described["primary_key"], json!(["id"]));

    let out = shop.arc(&["tables", "--connection", "warehouse", "--json"]);
    let error = out.error();
    assert_eq!(error["error"], "refused");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("'warehouse'") && message.contains("crm"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------------------
// DuckDB files
// ---------------------------------------------------------------------------------------

#[test]
fn a_duckdb_file_is_listed_described_and_sampled() {
    let shop = duckdb_shop();
    let before = shop.sha256("shop.duckdb");
    let tables = shop
        .arc(&["tables", "--connection-json", DUCKDB, "--json"])
        .json();
    assert_lists_the_shop(&tables);
    assert_describes_the_shop(&shop, DUCKDB);
    assert_samples_the_shop(&shop, DUCKDB);
    assert_eq!(shop.sha256("shop.duckdb"), before);
}

/// A DuckDB file in the storage format that holds triggers has a table's own named.
#[test]
fn a_duckdb_files_triggers_are_named() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    shop.duckdb(
        "ATTACH 'shop.duckdb' AS shop (STORAGE_VERSION 'v2.0.0'); USE shop;
         CREATE TABLE orders(id INT); CREATE TABLE log(id INT); CREATE TABLE quiet(id INT);
         CREATE TRIGGER zed AFTER INSERT ON orders FOR EACH STATEMENT INSERT INTO log VALUES (1);
         CREATE TRIGGER abe AFTER DELETE ON orders FOR EACH STATEMENT INSERT INTO log VALUES (2);
         CREATE TRIGGER other AFTER DELETE ON quiet FOR EACH STATEMENT INSERT INTO log VALUES (3);",
    );
    let describe = |table: &str| {
        shop.arc(&["describe", table, "--connection-json", DUCKDB, "--json"])
            .json()
    };
    assert_eq!(describe("orders")["triggers"], json!(["abe", "zed"]));
    assert_eq!(describe("log")["triggers"], json!([]));
}

/// The checks the SQLite tests make of names, errors, `--with` and the text a person
/// reads, made of a DuckDB file, which needs no extension and so runs everywhere.
#[test]
fn a_duckdb_file_answers_in_text_follows_with_and_refuses_what_it_cannot_do() {
    let shop = duckdb_shop();
    let arc = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["--connection-json", DUCKDB]);
        shop.arc(&args)
    };
    // Without --json each answer is text on stdout, exit 0.
    let tables = arc(&["tables"]);
    assert_eq!(tables.code, Some(0), "{}", tables.both());
    assert!(
        tables.stdout.contains("main.customers") && tables.stdout.contains("main.orders"),
        "{}",
        tables.stdout
    );
    let described = arc(&["describe", "orders"]);
    assert_eq!(described.code, Some(0), "{}", described.both());
    assert!(
        described.stdout.contains("customer_id") && described.stdout.contains("main.customers"),
        "{}",
        described.stdout
    );
    let sampled = arc(&["sample", "orders", "--into", "text", "--rows", "10"]);
    assert_eq!(sampled.code, Some(0), "{}", sampled.both());
    assert!(
        sampled.stdout.contains("main.orders") && sampled.stdout.contains("main.customers"),
        "{}",
        sampled.stdout
    );

    // visits declares no key: a table it is sampled --with is followed by column name.
    let alone = arc(&["sample", "visits", "--into", "alone", "--json"]).json();
    assert_eq!(alone["files"].as_array().unwrap().len(), 1, "{alone:#}");
    let followed = arc(&[
        "sample",
        "visits",
        "--into",
        "followed",
        "--with",
        "customers",
        "--json",
    ])
    .json();
    assert_eq!(
        followed["files"].as_array().unwrap().len(),
        2,
        "{followed:#}"
    );
    assert_eq!(
        file(&followed, "main.customers")["parents_of"],
        "main.visits"
    );

    // A view with a space in its name is described and sampled by its quoted name.
    let asked = "main.\"Order Items\"";
    let view = arc(&["describe", asked, "--json"]).json();
    assert_eq!(view["name"], "Order Items");
    assert_eq!(view["primary_key"], json!([]));
    assert_eq!(view["columns"][0]["nullable"], Value::Null);
    let sample = arc(&["sample", asked, "--into", "view", "--rows", "50", "--json"]).json();
    assert_eq!(sample["files"].as_array().unwrap().len(), 1, "{sample:#}");
    assert_eq!(sample["files"][0]["table"], asked);
    assert_eq!(sample["files"][0]["rows"], 50);
    let path = sample["files"][0]["path"].as_str().unwrap();
    assert!(path.ends_with("main.Order_Items.parquet"), "{path}");

    // A folder that cannot be made fails the sample, which then writes nowhere else.
    let out = arc(&["sample", "orders", "--into", "shop.duckdb", "--json"]);
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert_eq!(out.error()["error"], "failed", "{}", out.both());
    assert!(
        out.error()["message"]
            .as_str()
            .unwrap()
            .contains("could not make the folder"),
        "{}",
        out.both()
    );
    assert!(!shop.root.path().join("main.orders.parquet").exists());

    // Without --json an error is on stderr, and stdout stays empty.
    let out = arc(&["describe", "nope"]);
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.contains("database describe (not_found)") && out.stderr.contains("main.nope"),
        "{}",
        out.stderr
    );
    // A table that is not there is not_found, and exit 1, from describe and from sample,
    // asked for itself or --with another.
    for args in [
        vec!["describe", "nope", "--json"],
        vec!["sample", "nope", "--into", "nope", "--json"],
        vec![
            "sample", "orders", "--into", "also", "--with", "nope", "--json",
        ],
    ] {
        let out = arc(&args);
        assert_eq!(out.code, Some(1), "{args:?}: {}", out.both());
        assert_eq!(out.error()["error"], "not_found", "{args:?}");
    }
    // A name arc cannot read is refused, wherever it is given, and nothing is made.
    for args in [
        vec!["describe", "a.b.c", "--json"],
        vec!["sample", "a.b.c", "--into", "bad", "--json"],
        vec![
            "sample", "visits", "--into", "bad", "--with", "a.b.c", "--json",
        ],
    ] {
        let out = arc(&args);
        assert_eq!(out.code, Some(1), "{args:?}: {}", out.both());
        assert_eq!(out.error()["error"], "refused", "{args:?}");
    }
    assert!(!shop.root.path().join("bad").exists());
}

/// Two keys to one parent give two files, and each says which key chose its rows.
#[test]
fn two_keys_to_one_parent_each_say_which_they_are() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    shop.duckdb(
        "ATTACH 'shop.duckdb' AS shop; USE shop;
         CREATE TABLE addresses(id BIGINT PRIMARY KEY, street VARCHAR);
         INSERT INTO addresses SELECT i, 's' || i FROM range(1, 1001) t(i);
         CREATE TABLE parcels(id BIGINT PRIMARY KEY,
             sent_from BIGINT REFERENCES addresses(id),
             sent_to BIGINT REFERENCES addresses(id));
         INSERT INTO parcels SELECT i, 1 + i % 400, 401 + i % 600 FROM range(1, 3001) t(i);",
    );
    let sample = shop
        .arc(&[
            "sample",
            "parcels",
            "--into",
            "out",
            "--rows",
            "30",
            "--connection-json",
            DUCKDB,
            "--json",
        ])
        .json();
    let files = sample["files"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{sample:#}");
    let parcels = files[0]["path"].as_str().unwrap();
    for column in ["sent_from", "sent_to"] {
        let parents = files
            .iter()
            .find(|f| f["columns"] == json!([column]))
            .unwrap_or_else(|| panic!("no file for {column}: {sample:#}"));
        assert_eq!(parents["table"], "main.addresses");
        assert_eq!(parents["references"], json!(["id"]));
        // Every address this key names is in this key's file.
        let missing = shop.duckdb(&format!(
            "SELECT count(*) FROM read_parquet('{parcels}') p WHERE p.{column} NOT IN (
                 SELECT id FROM read_parquet('{}'))",
            parents["path"].as_str().unwrap()
        ));
        assert_eq!(missing.trim(), "0", "{column}");
    }
    // For a reader, each line names its key.
    let out = shop.arc(&[
        "sample",
        "parcels",
        "--into",
        "text",
        "--connection-json",
        DUCKDB,
    ]);
    assert_eq!(out.code, Some(0), "{}", out.both());
    for key in ["sent_from", "sent_to"] {
        let line = format!("(parents of main.parcels by {key})");
        assert!(out.stdout.contains(&line), "{line} in {}", out.stdout);
    }
}

#[test]
fn a_key_of_two_columns_is_described_and_followed_in_its_own_order() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    // trips holds the key's columns in the other order from the key itself.
    shop.duckdb(
        "ATTACH 'shop.duckdb' AS shop; USE shop;
         CREATE TABLE places(region VARCHAR, code BIGINT, label VARCHAR,
             PRIMARY KEY (region, code));
         INSERT INTO places SELECT 'r' || (i % 7), i, 'p' || i FROM range(1, 2001) t(i);
         CREATE TABLE trips(id BIGINT PRIMARY KEY, place_code BIGINT, place_region VARCHAR,
             FOREIGN KEY (place_region, place_code) REFERENCES places(region, code));
         INSERT INTO trips SELECT i, 1 + (i * 13) % 2000, 'r' || ((1 + (i * 13) % 2000) % 7)
             FROM range(1, 5001) t(i);",
    );
    let described = shop
        .arc(&["describe", "trips", "--connection-json", DUCKDB, "--json"])
        .json();
    assert_eq!(
        described["foreign_keys"],
        json!([{
            "from": "main.trips", "columns": ["place_region", "place_code"],
            "to": "main.places", "references": ["region", "code"],
        }]),
        "{described:#}"
    );
    let sample = shop
        .arc(&[
            "sample",
            "trips",
            "--into",
            "out",
            "--rows",
            "40",
            "--connection-json",
            DUCKDB,
            "--json",
        ])
        .json();
    let (trips, places) = (
        file(&sample, "main.trips")["path"].as_str().unwrap(),
        file(&sample, "main.places")["path"].as_str().unwrap(),
    );
    // Every sampled trip has its place, and no place is there that no trip names.
    let unmatched = |from: &str, other: &str| {
        shop.duckdb(&format!(
            "SELECT count(*) FROM read_parquet('{from}') a WHERE NOT EXISTS (
                 SELECT 1 FROM read_parquet('{other}') b
                 WHERE a.{0} = b.{1} AND a.{2} = b.{3})",
            if from == trips { "place_code" } else { "code" },
            if from == trips { "code" } else { "place_code" },
            if from == trips {
                "place_region"
            } else {
                "region"
            },
            if from == trips {
                "region"
            } else {
                "place_region"
            },
        ))
    };
    assert_eq!(unmatched(trips, places), "0");
    assert_eq!(unmatched(places, trips), "0");
    // Two trips may share a place, so the places are as many as the sample names.
    assert_eq!(
        file(&sample, "main.places")["rows"].to_string(),
        shop.duckdb(&format!(
            "SELECT count(DISTINCT (place_region, place_code)) FROM read_parquet('{trips}')"
        )),
        "{sample:#}"
    );
}

#[test]
fn a_parent_that_cannot_be_written_fails_the_sample() {
    let shop = duckdb_shop();
    // A folder stands where the parent's file would be written.
    std::fs::create_dir_all(shop.dir().join("out/main.customers.parquet")).unwrap();
    let out = shop.arc(&[
        "sample",
        "orders",
        "--into",
        "out",
        "--rows",
        "5",
        "--connection-json",
        DUCKDB,
        "--json",
    ]);
    // A sample that came back without its parent would read as one with no keys.
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert!(out.error()["error"].is_string(), "{}", out.both());
}

#[test]
fn a_sample_stops_at_its_time_limit_and_says_so() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    shop.duckdb(
        "ATTACH 'shop.duckdb' AS shop; USE shop;
         CREATE VIEW endless AS SELECT i FROM range(1000000000000) t(i);",
    );
    let started = Instant::now();
    let out = shop.arc(&[
        "sample",
        "endless",
        "--into",
        "out",
        "--seconds",
        "1",
        "--connection-json",
        DUCKDB,
        "--json",
    ]);
    let sample = out.json();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(sample["stopped_by"], "time", "{sample:#}");
    assert_eq!(sample["files"], json!([]));
    // The file it was part way through writing is not left behind.
    let left: Vec<_> = std::fs::read_dir(shop.dir().join("out")).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");

    // A limit of no time at all stops the sample before its first file, and that is
    // still a sample that was stopped, not an error.
    let none = shop
        .arc(&[
            "sample",
            "endless",
            "--into",
            "none",
            "--seconds",
            "0",
            "--connection-json",
            DUCKDB,
            "--json",
        ])
        .json();
    assert_eq!(none["stopped_by"], "time", "{none:#}");
    assert_eq!(none["files"], json!([]));
}

// ---------------------------------------------------------------------------------------
// What is refused, and what an error may say
// ---------------------------------------------------------------------------------------

#[test]
#[ignore = "needs DuckDB's postgres extension installed"]
fn a_password_in_an_error_is_scrubbed() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    // A password of characters that mean something to SQL, a connection string and a URL.
    let password = "p@ss/w:rd#1'";
    let secrets = json!({"SHOP_USER": "shop", "SHOP_PASSWORD": password}).to_string();
    // Something answers at the address and hangs up on whoever connects, so that DuckDB
    // is handed the password and fails with the PostgreSQL client's own error.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            drop(connection);
        }
    });
    let connection = &format!(
        r#"{{"type": "postgres", "host": "127.0.0.1", "port": {port}, "database": "shop",
        "credentials": {{"user": "SHOP_USER", "password": "SHOP_PASSWORD"}}}}"#
    );
    for json in [true, false] {
        let mut args = vec![
            "tables",
            "--connection-json",
            connection.as_str(),
            "--secrets-stdin",
        ];
        if json {
            args.push("--json");
        }
        let out = shop.arc_with_stdin(&args, &secrets);
        assert_eq!(out.code, Some(1), "{}", out.both());
        // The failure is DuckDB's own, made after it was handed the password.
        assert!(
            out.both().contains("DuckDB could not attach it"),
            "{}",
            out.both()
        );
        for form in [password, "p@ss", "rd#1", "p@ss/w:rd#1''", "p@ss/w:rd#1\\'"] {
            assert!(!out.both().contains(form), "{form} in {}", out.both());
        }
        if json {
            assert_eq!(out.error()["error"], "unreachable", "{}", out.both());
        } else {
            assert!(out.stderr.contains("(unreachable)"), "{}", out.stderr);
        }
    }
}

// A host that drops every packet (a reserved address nothing routes to) is given up on
// at the request's limit, where the operating system would wait a minute or more.
/// With no `port:`, the client takes its port from its own environment variable, so that
/// is the port arc tries first.
#[test]
fn a_port_set_in_the_environment_is_the_one_tried() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    // A port nothing listens on: bound, read, and let go.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    for (kind, var) in [("postgres", "PGPORT"), ("mysql", "MYSQL_TCP_PORT")] {
        let connection = format!(r#"{{"type": "{kind}", "host": "127.0.0.1"}}"#);
        let out = shop.arc_under(
            &[(var, closed.as_str())],
            &["tables", "--connection-json", &connection, "--json"],
            "",
        );
        assert_eq!(out.error()["error"], "unreachable", "{}", out.both());
        assert!(
            out.both()
                .contains(&format!("nothing answered at 127.0.0.1:{closed}: ")),
            "{kind}: {}",
            out.both()
        );
    }
}

#[test]
fn a_host_that_never_answers_is_unreachable_within_the_limit() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    for kind in ["mysql", "postgres"] {
        let connection = format!(r#"{{"type": "{kind}", "host": "10.255.255.1"}}"#);
        let started = Instant::now();
        let out = shop.arc(&[
            "sample",
            "orders",
            "--into",
            "out",
            "--seconds",
            "2",
            "--connection-json",
            &connection,
            "--json",
        ]);
        assert_eq!(out.error()["error"], "unreachable", "{}", out.both());
        // arc's own try of the address gave up, before DuckDB was asked to connect.
        assert!(
            out.both().contains("nothing answered at 10.255.255.1"),
            "{}",
            out.both()
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{kind} took {:?}",
            started.elapsed()
        );
    }
}

#[test]
fn a_credential_that_is_not_set_is_a_sign_in_error_naming_its_variable() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    let connection = r#"{"type": "postgres", "host": "127.0.0.1", "port": 1,
        "credentials": {"password": "ARC_TEST_UNSET_SHOP_PASSWORD"}}"#;
    let out = shop.arc(&["tables", "--connection-json", connection, "--json"]);
    let error = out.error();
    assert_eq!(error["error"], "sign_in", "{}", out.both());
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("ARC_TEST_UNSET_SHOP_PASSWORD"),
        "{error}"
    );
}

#[test]
fn what_arc_cannot_open_is_refused_without_repeating_a_secret() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    let refused = |args: &[&str], stdin: &str| {
        let out = shop.arc_with_stdin(args, stdin);
        let error = out.error();
        assert_eq!(error["error"], "refused", "{}", out.both());
        assert!(
            !out.both().contains("hunter2secret"),
            "a secret was repeated: {}",
            out.both()
        );
        error["message"].as_str().unwrap().to_string()
    };
    // A kind of database arc has no way into yet.
    assert_eq!(
        refused(
            &[
                "tables",
                "--json",
                "--connection-json",
                r#"{"type": "redshift", "database": "sales"}"#
            ],
            ""
        ),
        "arc cannot browse a redshift database"
    );
    // A secret where a setting belongs: in a field the entry does not have, in a value
    // of the wrong type, and inline in an address.
    for connection in [
        r#"{"type": "postgres", "password": "hunter2secret"}"#,
        r#"{"type": "postgres", "port": "hunter2secret"}"#,
        r#"{"type": "postgres", "host": "shop:hunter2secret@db.internal"}"#,
        r#"{"type": "postgres", "credentials": {"password": "hunter2secret!"}}"#,
        "hunter2secret",
    ] {
        refused(&["tables", "--json", "--connection-json", connection], "");
    }
    // Secrets on stdin that are not a JSON object of strings.
    refused(
        &[
            "tables",
            "--json",
            "--connection-json",
            DUCKDB,
            "--secrets-stdin",
        ],
        r#"{"SHOP_PASSWORD": ["hunter2secret"]}"#,
    );
    // No Protocol in the folder to declare the connection.
    refused(&["tables", "--json", "--connection", "crm"], "");

    // A file that is not there is not made.
    let out = shop.arc(&["tables", "--json", "--connection-json", SQLITE]);
    assert_eq!(out.error()["error"], "unreachable", "{}", out.both());
    assert!(!shop.dir().join("shop.db").exists());
}

#[test]
fn offline_missing_extension_reports_offline_failure() {
    let shop = Shop {
        root: tempfile::tempdir().unwrap(),
    };
    let scratch_home = tempfile::tempdir().unwrap();
    // An empty file satisfies the local-file existence check so open reaches extension install.
    std::fs::write(shop.dir().join("shop.db"), b"").unwrap();
    let home = scratch_home.path().to_str().unwrap();
    let out = shop.arc_under(
        &[("HOME", home), ("ARCFORM_OFFLINE", "1")],
        &["tables", "--json", "--connection-json", SQLITE],
        "",
    );
    let error = out.error();
    assert_eq!(error["error"], "failed", "{}", out.both());
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("ARCFORM_OFFLINE"),
        "expected offline install error naming ARCFORM_OFFLINE, got: {message}"
    );
}
