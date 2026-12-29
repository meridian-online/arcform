//! Protocols run against real services, through the real `arc` binary: PostgreSQL, MySQL,
//! SQL Server, MongoDB, an S3-compatible store, an Azure Blob emulator, HDFS, FTP and SFTP
//! servers, and an HTTP server that echoes what it is sent.
//!
//! `scripts/test-services.sh up` starts them in Docker at the addresses in
//! `tests/services/services.env`, which these tests read too. Each test is `#[ignore]`d with
//! the service it needs, so a machine without them reports each by name as ignored, and CI's
//! `services` job starts them and runs every one. Asked to run with its service missing, a
//! test fails rather than returning early.
//!
//! arc reaches each of them itself save MongoDB, which it has no operator for, so that test
//! goes through a `uv@1` step. FTP and SFTP are reached from a `command:` as well.
//!
//! The services outlive a test run, so every test names what it writes with [`unique`].

#[allow(dead_code)]
mod common;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/services/services.env");

/// One setting from `tests/services/services.env`.
fn setting(key: &str) -> String {
    std::fs::read_to_string(FILE)
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("{FILE} sets no {key}"))
        .to_string()
}

/// `host:port` of `service`, which must be listening.
fn address(service: &str) -> String {
    let at = format!(
        "{}:{}",
        setting("ARC_TEST_HOST"),
        setting(&format!("ARC_TEST_{service}_PORT"))
    );
    let socket = at.to_socket_addrs().unwrap().next().unwrap();
    if let Err(e) = TcpStream::connect_timeout(&socket, Duration::from_secs(5)) {
        panic!("{service} is not at {at} ({e}): run scripts/test-services.sh up");
    }
    at
}

/// A name no other test or earlier run has used, safe as a table, a key and a file name.
fn unique(prefix: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    format!("{prefix}_{}_{}", std::process::id(), now.as_nanos())
}

/// A Protocol at `root/p/`, with its working database under `root/arc-db/`, and the
/// variables its runs are given.
struct Protocol {
    root: tempfile::TempDir,
    env: Vec<(&'static str, String)>,
}

impl Protocol {
    fn new(manifest: &str) -> Self {
        let p = Protocol {
            root: tempfile::tempdir().unwrap(),
            env: Vec::new(),
        };
        p.write("arcform.yaml", manifest);
        p
    }

    fn env(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.env.push((key, value.into()));
        self
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.path().join("p").join(path)
    }

    fn write(&self, path: &str, text: &str) {
        let full = self.path(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.path(path)).unwrap()
    }

    fn spawn(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(self.path(""))
            .args(args)
            .env("ARCFORM_DB_DIR", self.root.path().join("arc-db"))
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .output()
            .expect("spawn arc")
    }

    /// `arc run --publish`, which must fail; everything it printed.
    fn run_fails(&self) -> String {
        let out = self.spawn(&["run", "--publish"]);
        let said = common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
            + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success(), "the run succeeded:\n{said}");
        said
    }

    /// `arc run`, which must fail; everything it printed.
    fn run_fails_plain(&self) -> String {
        let out = self.spawn(&["run"]);
        let said = common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
            + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success(), "the run succeeded:\n{said}");
        said
    }

    /// `arc <args>` in the Protocol's folder, which must succeed; its standard output.
    fn arc(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        let stdout = common::strip_ansi(&String::from_utf8_lossy(&out.stdout));
        assert!(
            out.status.success(),
            "arc {args:?} failed:\nstdout:\n{stdout}\nstderr:\n{}",
            common::strip_ansi(&String::from_utf8_lossy(&out.stderr))
        );
        stdout
    }

    /// The rows a query of the Protocol's own database returns.
    fn rows(&self, sql: &str) -> Value {
        let answer: Value = serde_json::from_str(&self.arc(&["sql", "query", sql])).unwrap();
        answer["results"][0]["rows"].clone()
    }

    /// Every run log the Protocol has, as text. There must be one, or a test that a secret
    /// is in none of them would check nothing.
    fn run_logs(&self) -> String {
        let logs: String = std::fs::read_dir(self.path("build/.arcform/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        assert!(!logs.is_empty(), "the run left no run log");
        logs
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// ---------------------------------------------------------------------------------------
// Databases
// ---------------------------------------------------------------------------------------

/// Through a connection of type `kind`: a DuckDB step writes a table in the database, one
/// joins it with a local table, and a step on the connection sends its query there word for
/// word. `greeting` is that query, in the database's own SQL. Its rows land locally, and
/// the password reaches no run log.
fn a_connection_writes_joins_and_passes_through(kind: &str, schema: &str, greeting: &str) {
    let at = address(&kind.to_uppercase());
    let (host, port) = at.split_once(':').unwrap();
    let orders = unique("orders");
    let password = setting("ARC_TEST_PASSWORD");
    let options = if kind == "mssql" {
        "    options:\n      trust_server_certificate: \"true\"\n"
    } else {
        ""
    };
    let p = Protocol::new(&format!(
        "name: live
connections:
  app_db:
    type: {kind}
    host: {host}
    port: {port}
    database: {database}
    read_only: false
{options}    credentials:
      user: ARC_LIVE_USER
      password: ARC_LIVE_PASSWORD
steps:
  - name: customers
    sql: customers.sql
  - name: send_orders
    sql: send_orders.sql
  - name: by_customer
    sql: by_customer.sql
  - name: big_orders
    sql: big_orders.sql
    connection: app_db
  - name: greeting
    sql: greeting.sql
    connection: app_db
",
        database = setting("ARC_TEST_DATABASE"),
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", &password);
    p.write(
        "customers.sql",
        "CREATE OR REPLACE TABLE customers AS SELECT * FROM (VALUES (1, 'Ann'), (2, 'Bo')) t(id, name);\n",
    );
    p.write(
        "send_orders.sql",
        &format!(
            "CREATE TABLE app_db.{schema}.{orders} AS SELECT * FROM (VALUES (1, 10), (2, 5), (2, 7)) t(customer_id, amount);\n"
        ),
    );
    p.write(
        "by_customer.sql",
        &format!(
            "CREATE OR REPLACE TABLE by_customer AS SELECT c.name, sum(o.amount)::INTEGER AS total FROM app_db.{schema}.{orders} o JOIN customers c ON c.id = o.customer_id GROUP BY c.name;\n"
        ),
    );
    p.write(
        "big_orders.sql",
        &format!("SELECT customer_id, amount FROM {schema}.{orders} WHERE amount > 6;\n"),
    );
    p.write("greeting.sql", greeting);

    p.arc(&["run"]);
    assert_eq!(
        p.rows("SELECT name, total FROM by_customer ORDER BY name"),
        json!([["Ann", 10], ["Bo", 12]])
    );
    assert_eq!(
        p.rows("SELECT customer_id, amount FROM big_orders ORDER BY amount"),
        json!([[2, 7], [1, 10]])
    );
    assert_eq!(
        p.rows("SELECT name, note, one FROM greeting"),
        json!([["O'Brien", "a 'quoted' note", 1]])
    );
    assert!(
        !p.run_logs().contains(&password),
        "the password is in a run log"
    );
}

#[test]
#[ignore = "needs PostgreSQL: scripts/test-services.sh up"]
fn postgres_is_written_joined_and_queried() {
    a_connection_writes_joins_and_passes_through(
        "postgres",
        "public",
        "SELECT 'O''Brien' AS name, $$a 'quoted' note$$ AS note, 1::int4 AS one;\n",
    );
}

#[test]
#[ignore = "needs MySQL: scripts/test-services.sh up"]
fn mysql_is_written_joined_and_queried() {
    a_connection_writes_joins_and_passes_through(
        "mysql",
        &setting("ARC_TEST_DATABASE"),
        "SELECT 'O''Brien' AS name, \"a 'quoted' note\" AS note, 1 AS `one`;\n",
    );
}

#[test]
#[ignore = "needs SQL Server: scripts/test-services.sh up"]
fn mssql_is_joined_and_queried() {
    a_connection_writes_joins_and_passes_through(
        "mssql",
        "dbo",
        "SELECT TOP 1 N'O''Brien' AS name, N'a ''quoted'' note' AS note, CAST(1 AS INT) AS one;\n",
    );

    // Also verify reading a `[dbo].[Order Items]` table with an `IDENTITY` column via
    // both direct DuckDB table access and T-SQL passthrough.
    let server = Server::at("mssql");
    let schema = unique("ms_join");
    server.execute(&[
        &format!("CREATE SCHEMA [{schema}]"),
        &format!(
            "CREATE TABLE [{schema}].[Order Items] (\
             id INT IDENTITY(1,1) PRIMARY KEY, \
             sku NVARCHAR(20) NOT NULL, \
             qty INT NOT NULL)"
        ),
        &format!("INSERT INTO [{schema}].[Order Items] (sku, qty) VALUES (N'A1', 3), (N'B2', 5)"),
    ]);
    let p = Protocol::new(&format!(
        "name: live
connections:
  app_db:
    type: mssql
    host: {host}
    port: {port}
    database: {database}
    options:
      trust_server_certificate: \"true\"
    credentials:
      user: ARC_LIVE_USER
      password: ARC_LIVE_PASSWORD
steps:
  - name: direct
    sql: direct.sql
  - name: passed
    sql: passed.sql
    connection: app_db
",
        host = server.host,
        port = server.port,
        database = setting("ARC_TEST_DATABASE"),
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    p.write(
        "direct.sql",
        &format!(
            "CREATE OR REPLACE TABLE direct AS \
             SELECT id, sku, qty FROM app_db.\"{schema}\".\"Order Items\" ORDER BY id;\n"
        ),
    );
    p.write(
        "passed.sql",
        &format!("SELECT TOP 2 [id], [sku], [qty] FROM [{schema}].[Order Items] ORDER BY [id];\n"),
    );
    p.arc(&["run"]);
    assert_eq!(
        p.rows("SELECT id, sku, qty FROM direct ORDER BY id"),
        json!([[1, "A1", 3], [2, "B2", 5]])
    );
    assert_eq!(
        p.rows("SELECT id, sku, qty FROM passed ORDER BY id"),
        json!([[1, "A1", 3], [2, "B2", 5]])
    );
    server.execute(&[
        &format!("DROP TABLE [{schema}].[Order Items]"),
        &format!("DROP SCHEMA [{schema}]"),
    ]);
}

/// The `duckdb` on PATH, which the `arc database` tests set a server up with.
fn real_duckdb() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("duckdb"))
                .find(|c| c.is_file())
        })
        .expect("these tests set a server up with a real DuckDB, and found no `duckdb` on PATH")
}

/// A PostgreSQL or MySQL server of the test services, reached with the services' own
/// user through the real `duckdb`, to set up what `arc database` is then asked about.
struct Server {
    kind: &'static str,
    host: String,
    port: String,
}

impl Server {
    fn at(kind: &'static str) -> Self {
        let at = address(&kind.to_uppercase());
        let (host, port) = at.split_once(':').unwrap();
        Server {
            kind,
            host: host.to_string(),
            port: port.to_string(),
        }
    }

    /// Run `sql` in a DuckDB that has the server attached read-write as `up`; what it
    /// printed, as CSV with no header.
    fn duckdb(&self, sql: &str) -> String {
        let attach = if self.kind == "mssql" {
            format!(
                "LOAD mssql; SET mssql_warn_non_utf8_collation = false; \
                 ATTACH 'Server={},{};Database={};User Id={};Password={};TrustServerCertificate=yes' \
                 AS up (TYPE mssql);",
                self.host,
                self.port,
                setting("ARC_TEST_DATABASE"),
                setting("ARC_TEST_USER"),
                setting("ARC_TEST_PASSWORD"),
            )
        } else {
            let database = match self.kind {
                "postgres" => "dbname",
                _ => "database",
            };
            format!(
                "LOAD {kind}; ATTACH 'host={} port={} {database}={} user={} password={}' AS up (TYPE {kind});",
                self.host,
                self.port,
                setting("ARC_TEST_DATABASE"),
                setting("ARC_TEST_USER"),
                setting("ARC_TEST_PASSWORD"),
                kind = self.kind,
            )
        };
        let out = Command::new(real_duckdb())
            .args(["-no-init", "-csv", "-noheader", "-c"])
            .arg(format!("{attach}\n{sql}"))
            .output()
            .expect("run duckdb");
        assert!(
            out.status.success(),
            "{sql}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Run each statement on the server, in its own SQL.
    fn execute(&self, statements: &[&str]) {
        let calls: String = statements
            .iter()
            .map(|sql| {
                if self.kind == "mssql" {
                    format!("SELECT mssql_exec('up', '{}');\n", sql.replace('\'', "''"))
                } else {
                    format!(
                        "CALL {}_execute('up', '{}');\n",
                        self.kind,
                        sql.replace('\'', "''")
                    )
                }
            })
            .collect();
        self.duckdb(&calls);
    }

    /// What the server answers `sql` with, in its own SQL.
    fn query(&self, sql: &str) -> String {
        let func = if self.kind == "mssql" {
            "mssql_scan"
        } else {
            match self.kind {
                "postgres" => "postgres_query",
                _ => "mysql_query",
            }
        };
        self.duckdb(&format!(
            "SELECT * FROM {func}('up', '{}');",
            sql.replace('\'', "''")
        ))
    }

    /// The `--connection-json` that names this server, signing in with the variables
    /// [`Server::arc`] sets.
    fn connection(&self) -> String {
        let mut obj = json!({
            "type": self.kind,
            "host": self.host,
            "port": self.port.parse::<u16>().unwrap(),
            "database": setting("ARC_TEST_DATABASE"),
            "credentials": {"user": "ARC_LIVE_USER", "password": "ARC_LIVE_PASSWORD"},
        });
        if self.kind == "mssql" {
            obj["options"] = json!({"trust_server_certificate": "true"});
        }
        obj.to_string()
    }

    /// `arc database <args> --connection-json <this server> --json` signed in as `user`:
    /// whether it succeeded, and the JSON it printed.
    fn arc_as(&self, user: &str, password: &str, args: &[&str]) -> (bool, Value) {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .arg("database")
            .args(args)
            .args(["--connection-json", &self.connection(), "--json"])
            .env("ARC_LIVE_USER", user)
            .env("ARC_LIVE_PASSWORD", password)
            .output()
            .expect("spawn arc");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let said = format!(
            "arc database {args:?}:\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !said.contains(password),
            "the password was printed:\n{said}"
        );
        (
            out.status.success(),
            serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {said}")),
        )
    }

    /// The same as the services' own user, which must succeed.
    fn arc(&self, args: &[&str]) -> Value {
        let (ok, answer) = self.arc_as(
            &setting("ARC_TEST_USER"),
            &setting("ARC_TEST_PASSWORD"),
            args,
        );
        assert!(ok, "arc database {args:?} failed: {answer:#}");
        answer
    }
}

/// The entry of `named` whose `key` is `value`.
fn one<'a>(named: &'a Value, key: &str, value: &str) -> &'a Value {
    named
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry[key] == value)
        .unwrap_or_else(|| panic!("nothing with {key} {value} in {named:#}"))
}

/// What a sample of `orders` and the parents it brought must hold: no more rows than
/// asked for, spread through the table, and every customer an order names.
fn assert_sample_joins(server: &Server, sample: &Value, orders: &str, customers: &str) {
    assert_eq!(sample["stopped_by"], Value::Null, "{sample:#}");
    let orders_file = one(&sample["files"], "table", orders);
    let customers_file = one(&sample["files"], "table", customers);
    assert_eq!(customers_file["parents_of"], orders);
    let rows = orders_file["rows"].as_u64().unwrap();
    assert!((1..=1000).contains(&rows), "{sample:#}");
    let (orders_path, customers_path) = (
        orders_file["path"].as_str().unwrap(),
        customers_file["path"].as_str().unwrap(),
    );
    let checked = server.duckdb(&format!(
        "SELECT count(*), max(id) > 5000,
                (SELECT count(*) FROM read_parquet('{orders_path}') o WHERE o.customer_id
                 NOT IN (SELECT id FROM read_parquet('{customers_path}'))),
                (SELECT count(*) FROM read_parquet('{customers_path}') c WHERE c.id
                 NOT IN (SELECT customer_id FROM read_parquet('{orders_path}')))
         FROM read_parquet('{orders_path}')"
    ));
    assert_eq!(checked, format!("{rows},true,0,0"), "{sample:#}");
}

// `arc database` against a real PostgreSQL: the server's own row estimate and kept
// statistics, a sample by `TABLESAMPLE` with the parents its keys name, types DuckDB has
// no like for, a password of characters that mean something to SQL and to a connection
// string, and a query the server is made to stop when its time runs out.
#[test]
#[ignore = "needs PostgreSQL: scripts/test-services.sh up"]
fn postgres_is_listed_described_and_sampled() {
    let server = Server::at("postgres");
    let schema = unique("shop");
    let reader = unique("reader");
    let password = r#"it's;a"te\st"#;
    server.execute(&[
        &format!("CREATE SCHEMA {schema}"),
        &format!(
            "CREATE TABLE {schema}.customers(id bigint PRIMARY KEY, email text UNIQUE, tier text)"
        ),
        &format!(
            "INSERT INTO {schema}.customers SELECT i, 'c' || i || '@example.com',
             CASE WHEN i % 10 = 0 THEN NULL WHEN i % 2 = 0 THEN 'gold' ELSE 'basic' END
             FROM generate_series(1, 5000) i"
        ),
        &format!(
            "CREATE TABLE {schema}.orders(id bigint PRIMARY KEY,
             customer_id bigint REFERENCES {schema}.customers(id), amount numeric(12, 2))"
        ),
        &format!(
            "INSERT INTO {schema}.orders SELECT i, 1 + (i * 7) % 5000, i * 1.5
             FROM generate_series(1, 20000) i"
        ),
        &format!("CREATE TYPE {schema}.mood AS ENUM ('glad', 'sad')"),
        &format!(
            "CREATE TABLE {schema}.odd(id uuid PRIMARY KEY, doc jsonb, tags text[],
             feeling {schema}.mood, at inet)"
        ),
        &format!(
            "INSERT INTO {schema}.odd VALUES
             ('6f1c1f0e-8a4f-4c3b-9d0a-1b2c3d4e5f60', '{{\"a\": [1, 2]}}', '{{x,\"y z\"}}', 'glad', '10.0.0.1'),
             ('6f1c1f0e-8a4f-4c3b-9d0a-1b2c3d4e5f61', NULL, NULL, NULL, NULL)"
        ),
        &format!(
            "CREATE VIEW {schema}.\"Slow View\" AS SELECT pg_sleep(30)::text AS slept, 1 AS one"
        ),
        &format!("ANALYZE {schema}.customers"),
        &format!("ANALYZE {schema}.orders"),
        &format!(
            "CREATE ROLE {reader} LOGIN PASSWORD '{}'",
            password.replace('\'', "''")
        ),
        &format!("GRANT USAGE ON SCHEMA {schema} TO {reader}"),
        &format!("GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO {reader}"),
    ]);
    let (orders, customers) = (format!("{schema}.orders"), format!("{schema}.customers"));

    // The list: the server's estimate, never a count.
    let tables = server.arc(&["tables"]);
    let listed = |name: &str| {
        tables["tables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["schema"] == schema.as_str() && t["name"] == name)
            .unwrap_or_else(|| panic!("no {schema}.{name} in {tables:#}"))
    };
    let estimate = listed("orders")["estimated_rows"].as_f64().unwrap();
    assert!((18_000.0..=22_000.0).contains(&estimate), "{estimate}");
    assert_eq!(listed("orders")["kind"], "table");
    assert!(listed("orders")["estimated_bytes"].as_u64().unwrap() > 100_000);
    assert_eq!(
        listed("orders")["columns"],
        json!(["id", "customer_id", "amount"])
    );
    assert_eq!(listed("Slow View")["kind"], "view");
    assert_eq!(listed("Slow View")["estimated_rows"], Value::Null);
    // The server's own catalogue is not listed.
    assert!(
        tables["tables"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["schema"] != "pg_catalog" && t["schema"] != "information_schema")
    );

    // One table: its keys both ways, and the statistics ANALYZE left.
    let described = server.arc(&["describe", &customers]);
    assert_eq!(described["primary_key"], json!(["id"]));
    assert_eq!(described["unique_keys"], json!([["email"]]));
    let link = json!({
        "from": orders, "columns": ["customer_id"], "to": customers, "references": ["id"],
    });
    assert_eq!(described["referenced_by"], json!([link]));
    assert_eq!(
        server.arc(&["describe", &orders])["foreign_keys"],
        json!([link])
    );
    let tier = one(&described["columns"], "name", "tier");
    assert_eq!(tier["type"], "text");
    assert_eq!(tier["nullable"], true);
    let empty = tier["stats"]["empty_share"].as_f64().unwrap();
    assert!((0.05..=0.15).contains(&empty), "{tier:#}");
    let common = tier["stats"]["common"].as_array().unwrap();
    let share = |value: &str| {
        common
            .iter()
            .find(|c| c[0] == value)
            .unwrap_or_else(|| panic!("no {value} in {tier:#}"))[1]
            .as_f64()
            .unwrap()
    };
    assert!((0.45..=0.55).contains(&share("basic")), "{tier:#}");
    assert!((0.35..=0.45).contains(&share("gold")), "{tier:#}");
    assert_eq!(tier["stats"]["distinct"], 2.0, "{tier:#}");
    assert_eq!(one(&described["columns"], "name", "id")["nullable"], false);

    // A sample by the server's own sampling, with the customers its orders name.
    let into = tempfile::tempdir().unwrap();
    let dir = into.path().to_str().unwrap();
    let sample = server.arc(&["sample", &orders, "--into", dir]);
    assert_eq!(sample["method"], "tablesample system", "{sample:#}");
    assert_eq!(sample["files"].as_array().unwrap().len(), 2, "{sample:#}");
    assert_sample_joins(&server, &sample, &orders, &customers);

    // `arc database <args> --json` on this server with one of its settings changed.
    let with = |key: &str, value: &str, args: &[&str]| -> Value {
        let mut connection: Value = serde_json::from_str(&server.connection()).unwrap();
        connection[key] = json!(value);
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .arg("database")
            .args(args)
            .args(["--json", "--connection-json", &connection.to_string()])
            .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
            .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"))
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
    };
    // A database that is not there is told apart from a server that is not.
    let refused = with("database", "no_such_database", &["tables"]);
    assert_eq!(refused["error"], "not_found", "{refused:#}");
    // A connection set to one schema lists and describes that schema, a name with no
    // schema meaning one there, and says so when asked for a table in another.
    let listed = with("schema", &schema, &["tables"]);
    assert!(
        listed["tables"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["schema"] == schema.as_str()),
        "{listed:#}"
    );
    let described = with("schema", &schema, &["describe", "odd"]);
    assert_eq!(described["schema"], schema.as_str(), "{described:#}");
    assert_eq!(one(&described["columns"], "name", "doc")["as_text"], true);
    let other = with("schema", &schema, &["describe", "public.anything"]);
    assert_eq!(other["error"], "not_found", "{other:#}");
    assert!(
        other["message"].as_str().unwrap().contains(&schema),
        "{other:#}"
    );

    // Types DuckDB has no like for are described by the server's names, and sampled.
    let odd = server.arc(&["describe", &format!("{schema}.odd")]);
    let kind = |name: &str| one(&odd["columns"], "name", name)["type"].clone();
    assert_eq!(kind("id"), "uuid");
    assert_eq!(kind("doc"), "jsonb");
    assert_eq!(kind("tags"), "text[]");
    assert_eq!(kind("feeling"), format!("{schema}.mood"));
    assert_eq!(one(&odd["columns"], "name", "doc")["as_text"], true);
    assert_eq!(one(&odd["columns"], "name", "id")["as_text"], false);
    let sample = server.arc(&["sample", &format!("{schema}.odd"), "--into", dir]);
    assert_eq!(sample["files"][0]["rows"], 2, "{sample:#}");
    assert_eq!(
        server.duckdb(&format!(
            "SELECT id::VARCHAR, doc::VARCHAR, tags::VARCHAR, feeling::VARCHAR, \"at\"::VARCHAR
             FROM read_parquet('{}') WHERE doc IS NOT NULL",
            sample["files"][0]["path"].as_str().unwrap()
        )),
        "6f1c1f0e-8a4f-4c3b-9d0a-1b2c3d4e5f60,\"{\"\"a\"\": [1, 2]}\",\"[x, y z]\",glad,10.0.0.1/32"
    );

    // A key of a type with no plain text form (a uuid) still finds its parents.
    server.execute(&[
        &format!(
            "CREATE TABLE {schema}.notes(id int PRIMARY KEY,
             odd_id uuid REFERENCES {schema}.odd(id), on_day date)"
        ),
        &format!(
            "INSERT INTO {schema}.notes VALUES
             (1, '6f1c1f0e-8a4f-4c3b-9d0a-1b2c3d4e5f60', '2024-02-29'), (2, NULL, NULL)"
        ),
    ]);
    let sample = server.arc(&["sample", &format!("{schema}.notes"), "--into", dir]);
    let parents = one(&sample["files"], "table", &format!("{schema}.odd"));
    assert_eq!(parents["rows"], 1, "{sample:#}");
    assert_eq!(parents["parents_of"], format!("{schema}.notes"));

    // A partition asked for by name has the key it takes from its partitioned table,
    // once, and that table has it once too, however many partitions there are.
    server.execute(&[
        &format!(
            "CREATE TABLE {schema}.visits(id int, yr int,
             note_id int REFERENCES {schema}.notes(id), PRIMARY KEY (id, yr))
             PARTITION BY RANGE (yr)"
        ),
        &format!(
            "CREATE TABLE {schema}.visits_2026 PARTITION OF {schema}.visits
             FOR VALUES FROM (2026) TO (2027)"
        ),
        &format!(
            "CREATE TABLE {schema}.visits_2027 PARTITION OF {schema}.visits
             FOR VALUES FROM (2027) TO (2028)"
        ),
        &format!("INSERT INTO {schema}.visits VALUES (1, 2026, 1), (2, 2026, 2), (3, 2027, 1)"),
    ]);
    for (table, rows) in [("visits_2026", 2), ("visits", 3)] {
        let table = format!("{schema}.{table}");
        let described = server.arc(&["describe", &table]);
        assert_eq!(
            described["foreign_keys"],
            json!([{
                "from": table, "columns": ["note_id"],
                "to": format!("{schema}.notes"), "references": ["id"],
            }]),
            "{described:#}"
        );
        let sample = server.arc(&["sample", &table, "--into", dir]);
        assert_eq!(sample["files"][0]["rows"], rows, "{sample:#}");
        let parents = one(&sample["files"], "table", &format!("{schema}.notes"));
        assert_eq!(parents["columns"], json!(["note_id"]), "{sample:#}");
    }
    // The table pointed at sees the key from the partitioned table alone.
    let notes = server.arc(&["describe", &format!("{schema}.notes")]);
    assert_eq!(
        notes["referenced_by"].as_array().unwrap().len(),
        1,
        "{notes:#}"
    );

    // A password that would end a SQL string, a statement and a quoted setting signs in.
    let (ok, as_reader) = server.arc_as(&reader, password, &["describe", &orders]);
    assert!(ok, "{as_reader:#}");
    assert_eq!(as_reader["primary_key"], json!(["id"]));
    // The wrong one is a sign-in error, and no table is written to through any of this.
    let (ok, refused) = server.arc_as(&reader, "not-the-password", &["tables"]);
    assert!(!ok);
    assert_eq!(refused["error"], "sign_in", "{refused:#}");

    // A query that would run for thirty seconds is stopped at its limit, by the server.
    let started = std::time::Instant::now();
    let slow = format!("{schema}.\"Slow View\"");
    let stopped = server.arc(&["sample", &slow, "--into", dir, "--seconds", "3"]);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(15), "took {took:?}");
    assert_eq!(stopped["stopped_by"], "time", "{stopped:#}");
    assert_eq!(stopped["files"], json!([]));
    assert_eq!(
        server.query(&format!(
            "SELECT count(*) FROM pg_stat_activity WHERE state = 'active'
             AND pid <> pg_backend_pid() AND query LIKE '%{schema}%'"
        )),
        "0",
        "the server is still running the query"
    );
    // The view is still described, without being run.
    let started = std::time::Instant::now();
    let view = server.arc(&["describe", &slow]);
    assert_eq!(view["columns"][0]["name"], "slept");
    assert!(started.elapsed() < Duration::from_secs(15));

    server.execute(&[
        &format!("DROP SCHEMA {schema} CASCADE"),
        &format!("DROP ROLE {reader}"),
    ]);
}

/// Cancelling a running PostgreSQL query in `arc database serve` stops the query inside
/// PostgreSQL via `pg_cancel_backend`, leaving no `pg_sleep` in `pg_stat_activity`.
#[test]
#[ignore = "needs PostgreSQL: scripts/test-services.sh up"]
fn a_cancelled_postgres_query_stops_in_the_server() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let server = Server::at("postgres");
    let tag = unique("cancel_sleep");
    let into = tempfile::tempdir().unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["database", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc database serve");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |val: &Value| {
        writeln!(stdin, "{}", serde_json::to_string(val).unwrap()).unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "arc database serve closed stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    };

    let conn: Value = serde_json::from_str(&server.connection()).unwrap();
    send(&json!({
        "connections": { "pg": conn },
        "secrets": {
            "ARC_LIVE_USER": setting("ARC_TEST_USER"),
            "ARC_LIVE_PASSWORD": setting("ARC_TEST_PASSWORD"),
        }
    }));
    assert_eq!(recv(), json!({ "ready": true }));

    send(&json!({
        "id": 1,
        "do": "query",
        "in": "database",
        "sql": format!("SELECT pg_sleep(30)::text AS slept, '{tag}' AS tag"),
        "into": into.path().to_str().unwrap(),
        "seconds": 30
    }));

    // Wait until PostgreSQL actually shows the sleep query as active.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let active = server.query(&format!(
            "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' \
             AND pid <> pg_backend_pid() AND query LIKE '%{tag}%'"
        ));
        if active.trim() != "0" || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let cancelled_at = std::time::Instant::now();
    send(&json!({ "do": "cancel", "id": 1 }));
    let reply = recv();
    assert_eq!(reply["id"], 1, "{reply:#}");
    assert_eq!(reply["error"]["code"], "cancelled", "{reply:#}");
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(5),
        "cancel took too long: {:?}",
        cancelled_at.elapsed()
    );

    // One second after cancel, `pg_stat_activity` must hold no `pg_sleep` for this query.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        server.query(&format!(
            "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' \
             AND pid <> pg_backend_pid() AND query LIKE '%{tag}%'"
        )),
        "0",
        "PostgreSQL is still running the cancelled pg_sleep query"
    );

    // The session stays usable for subsequent requests.
    send(&json!({ "id": 2, "do": "tables" }));
    let next = recv();
    assert_eq!(next["id"], 2, "{next:#}");
    assert!(next.get("ok").is_some(), "{next:#}");

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// A PostgreSQL connection terminated by the server is opened again once before the
/// request fails; once the server stops answering, the session returns `unreachable`.
#[test]
#[ignore = "needs PostgreSQL: scripts/test-services.sh up"]
fn a_dropped_connection_is_opened_again_once() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::process::Stdio;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let server = Server::at("postgres");
    let upstream = format!("{}:{}", server.host, server.port);

    // Local TCP proxy in front of PostgreSQL so we can simulate the server stopping
    // without disturbing the shared PostgreSQL container.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let alive = Arc::new(AtomicBool::new(true));
    let sockets: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let proxy_thread = {
        let alive = Arc::clone(&alive);
        let sockets = Arc::clone(&sockets);
        std::thread::spawn(move || {
            while alive.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(backend) = TcpStream::connect(&upstream) else {
                            continue;
                        };
                        let _ = client.set_nonblocking(false);
                        let _ = backend.set_nonblocking(false);
                        {
                            let mut list = sockets.lock().unwrap();
                            if let Ok(c) = client.try_clone() {
                                list.push(c);
                            }
                            if let Ok(b) = backend.try_clone() {
                                list.push(b);
                            }
                        }
                        if let (Ok(mut c_in), Ok(mut b_out)) =
                            (client.try_clone(), backend.try_clone())
                        {
                            std::thread::spawn(move || {
                                let _ = std::io::copy(&mut c_in, &mut b_out);
                                let _ = b_out.shutdown(Shutdown::Write);
                            });
                        }
                        std::thread::spawn(move || {
                            let mut b_in = backend;
                            let mut c_out = client;
                            let _ = std::io::copy(&mut b_in, &mut c_out);
                            let _ = c_out.shutdown(Shutdown::Write);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        })
    };

    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["database", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc database serve");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |val: &Value| {
        writeln!(stdin, "{}", serde_json::to_string(val).unwrap()).unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "arc database serve closed stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    };

    let conn = json!({
        "type": "postgres",
        "host": "127.0.0.1",
        "port": proxy_port,
        "database": setting("ARC_TEST_DATABASE"),
        "credentials": { "user": "ARC_LIVE_USER", "password": "ARC_LIVE_PASSWORD" },
    });
    send(&json!({
        "connections": { "pg": conn },
        "secrets": {
            "ARC_LIVE_USER": setting("ARC_TEST_USER"),
            "ARC_LIVE_PASSWORD": setting("ARC_TEST_PASSWORD"),
        }
    }));
    assert_eq!(recv(), json!({ "ready": true }));

    // 1. Initial tables call works.
    send(&json!({ "id": 1, "do": "tables" }));
    let first = recv();
    assert_eq!(first["id"], 1, "{first:#}");
    assert!(first.get("ok").is_some(), "{first:#}");

    // 2. Terminate only this child's backend(s) in PostgreSQL so parallel live tests are
    // unaffected; the next `tables` reopens once and answers cleanly.
    let _ = server.query(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE application_name LIKE 'arc_browse_{}_%' AND pid <> pg_backend_pid()",
        child.id()
    ));
    send(&json!({ "id": 2, "do": "tables" }));
    let reconnected = recv();
    assert_eq!(reconnected["id"], 2, "{reconnected:#}");
    assert!(
        reconnected.get("ok").is_some(),
        "expected reconnect after pg_terminate_backend: {reconnected:#}"
    );

    // 3. Stop the proxy so the server no longer answers; the next request returns `unreachable`.
    alive.store(false, Ordering::SeqCst);
    for sock in sockets.lock().unwrap().drain(..) {
        let _ = sock.shutdown(Shutdown::Both);
    }
    let _ = proxy_thread.join();

    send(&json!({ "id": 3, "do": "tables" }));
    let down = recv();
    assert_eq!(down["id"], 3, "{down:#}");
    assert_eq!(down["error"]["code"], "unreachable", "{down:#}");

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

// `arc database` against a real MySQL: the keys `information_schema` holds, a histogram
// the server keeps, a sample at even intervals along the primary key with the parents its
// keys name, and a query the server is made to stop when its time runs out.
#[test]
#[ignore = "needs MySQL: scripts/test-services.sh up"]
fn mysql_is_listed_described_and_sampled() {
    let server = Server::at("mysql");
    let database = setting("ARC_TEST_DATABASE");
    let (customers, orders, odd, slow) = (
        unique("customers"),
        unique("orders"),
        unique("odd"),
        unique("slow"),
    );
    server.execute(&[
        &format!(
            "CREATE TABLE {customers}(id BIGINT PRIMARY KEY, email VARCHAR(80) UNIQUE,
             tier VARCHAR(10))"
        ),
        &format!(
            "CREATE TABLE {orders}(id BIGINT PRIMARY KEY, customer_id BIGINT,
             amount DECIMAL(12, 2), FOREIGN KEY (customer_id) REFERENCES {customers}(id))"
        ),
        &format!(
            "CREATE TABLE {odd}(id INT PRIMARY KEY, doc JSON, feeling ENUM('glad', 'sad'),
             place POINT, `select` VARCHAR(10))"
        ),
        &format!(
            "INSERT INTO {odd} VALUES (1, '{{\"a\": [1, 2]}}', 'glad', POINT(1, 2), 'it''s'),
             (2, NULL, NULL, NULL, NULL)"
        ),
        &format!("CREATE VIEW {slow} AS SELECT SLEEP(30) AS slept, 1 AS one"),
    ]);
    server.duckdb(&format!(
        "INSERT INTO up.{database}.{customers} SELECT i, 'c' || i || '@example.com',
         CASE WHEN i % 10 = 0 THEN NULL WHEN i % 2 = 0 THEN 'gold' ELSE 'basic' END
         FROM range(1, 5001) t(i);
         INSERT INTO up.{database}.{orders} SELECT i * 3, 1 + (i * 7) % 5000, i * 1.5
         FROM range(1, 20001) t(i);"
    ));
    server.execute(&[
        &format!("ANALYZE TABLE {customers}"),
        &format!("ANALYZE TABLE {orders}"),
        &format!("ANALYZE TABLE {customers} UPDATE HISTOGRAM ON tier"),
    ]);
    let named = |table: &str| format!("{database}.{table}");

    // The list is the connection's database alone, with the server's loose estimate.
    let tables = server.arc(&["tables"]);
    assert!(
        tables["tables"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["schema"] == database.as_str()),
        "{tables:#}"
    );
    let listed = one(&tables["tables"], "name", &orders);
    assert_eq!(listed["kind"], "table");
    let estimate = listed["estimated_rows"].as_f64().unwrap();
    assert!((10_000.0..=30_000.0).contains(&estimate), "{estimate}");
    assert_eq!(listed["columns"], json!(["id", "customer_id", "amount"]));
    assert_eq!(one(&tables["tables"], "name", &slow)["kind"], "view");

    // One table: its keys both ways, and the histogram the server keeps.
    let described = server.arc(&["describe", &customers]);
    assert_eq!(described["schema"], database.as_str());
    assert_eq!(described["primary_key"], json!(["id"]));
    assert_eq!(described["unique_keys"], json!([["email"]]));
    assert_eq!(described["transactional"], true);
    let link = json!({
        "from": named(&orders), "columns": ["customer_id"],
        "to": named(&customers), "references": ["id"],
    });
    assert_eq!(described["referenced_by"], json!([link]));
    assert_eq!(
        server.arc(&["describe", &named(&orders)])["foreign_keys"],
        json!([link])
    );
    let tier = one(&described["columns"], "name", "tier");
    assert_eq!(tier["type"], "varchar(10)");
    let empty = tier["stats"]["empty_share"].as_f64().unwrap();
    assert!((0.05..=0.15).contains(&empty), "{tier:#}");
    let common = tier["stats"]["common"].as_array().unwrap();
    let basic = common
        .iter()
        .find(|c| c[0] == "basic")
        .unwrap_or_else(|| panic!("no basic in {tier:#}"))[1]
        .as_f64()
        .unwrap();
    assert!((0.45..=0.55).contains(&basic), "{tier:#}");

    // A sample at intervals along the key, with the customers its orders name.
    let into = tempfile::tempdir().unwrap();
    let dir = into.path().to_str().unwrap();
    let sample = server.arc(&["sample", &orders, "--into", dir]);
    assert_eq!(sample["method"], "key intervals", "{sample:#}");
    assert_eq!(sample["files"].as_array().unwrap().len(), 2, "{sample:#}");
    assert_eq!(sample["files"][0]["rows"], 1000, "{sample:#}");
    assert_sample_joins(&server, &sample, &named(&orders), &named(&customers));

    // Types DuckDB has no like for are described by the server's names, and sampled.
    let described = server.arc(&["describe", &odd]);
    let kind = |name: &str| one(&described["columns"], "name", name)["type"].clone();
    assert_eq!(kind("doc"), "json");
    assert_eq!(kind("feeling"), "enum('glad','sad')");
    assert_eq!(kind("place"), "point");
    assert_eq!(one(&described["columns"], "name", "doc")["as_text"], true);
    let sample = server.arc(&["sample", &odd, "--into", dir]);
    assert_eq!(sample["method"], "limit", "{sample:#}");
    assert_eq!(sample["files"][0]["rows"], 2, "{sample:#}");
    assert_eq!(
        server.duckdb(&format!(
            "SELECT feeling::VARCHAR, \"select\" FROM read_parquet('{}') WHERE id = 1",
            sample["files"][0]["path"].as_str().unwrap()
        )),
        "glad,\"it's\""
    );

    // A key held as bytes still finds its parents: it is sent to the server as bytes.
    let (devices, readings) = (unique("devices"), unique("readings"));
    server.execute(&[
        &format!("CREATE TABLE {devices}(id BINARY(16) PRIMARY KEY, label VARCHAR(10))"),
        &format!(
            "CREATE TABLE {readings}(id INT PRIMARY KEY, device_id BINARY(16),
             FOREIGN KEY (device_id) REFERENCES {devices}(id))"
        ),
        &format!(
            "INSERT INTO {devices} VALUES
             (UNHEX('00112233445566778899AABBCCDDEEFF'), 'a'),
             (UNHEX('FFEEDDCCBBAA99887766554433221100'), 'b'),
             (UNHEX('27005C3B2D2D0A0D1A00FF80C3A9E282'), 'c'),
             (UNHEX('0102030405060708090A0B0C0D0E0F10'), 'unused')"
        ),
        &format!(
            "INSERT INTO {readings} VALUES
             (1, UNHEX('00112233445566778899AABBCCDDEEFF')),
             (2, UNHEX('FFEEDDCCBBAA99887766554433221100')),
             (3, UNHEX('27005C3B2D2D0A0D1A00FF80C3A9E282')),
             (4, UNHEX('00112233445566778899AABBCCDDEEFF')), (5, NULL)"
        ),
    ]);
    let sample = server.arc(&["sample", &readings, "--into", dir]);
    let parents = one(&sample["files"], "table", &named(&devices));
    assert_eq!(parents["rows"], 3, "{sample:#}");
    assert_eq!(
        server.duckdb(&format!(
            "SELECT string_agg(label, '+' ORDER BY label) FROM read_parquet('{}')",
            parents["path"].as_str().unwrap()
        )),
        "a+b+c"
    );

    // A key held as TINYINT(1) is a number, not true or false: each value finds its own
    // parent, and one past 1 is kept.
    let (kinds, things) = (unique("kinds"), unique("things"));
    server.execute(&[
        &format!("CREATE TABLE {kinds}(id TINYINT(1) PRIMARY KEY, label VARCHAR(10))"),
        &format!("INSERT INTO {kinds} VALUES (0, 'zero'), (1, 'one'), (2, 'two'), (5, 'five')"),
        &format!(
            "CREATE TABLE {things}(id INT PRIMARY KEY, kind TINYINT(1),
             FOREIGN KEY (kind) REFERENCES {kinds}(id))"
        ),
        &format!("INSERT INTO {things} VALUES (1, 1), (2, 2), (3, 5), (4, 5)"),
    ]);
    let sample = server.arc(&["sample", &things, "--into", dir]);
    let file_of = |table: &str| {
        one(&sample["files"], "table", &named(table))["path"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        server.duckdb(&format!(
            "SELECT string_agg(kind::VARCHAR, '+' ORDER BY id) FROM read_parquet('{}')",
            file_of(&things)
        )),
        "1+2+5+5",
        "{sample:#}"
    );
    assert_eq!(
        server.duckdb(&format!(
            "SELECT string_agg(label, '+' ORDER BY id) FROM read_parquet('{}')",
            file_of(&kinds)
        )),
        "one+two+five",
        "{sample:#}"
    );

    // A unique key and a foreign key that share a name are each described, and once.
    let shared = unique("shared");
    server.execute(&[&format!(
        "CREATE TABLE {shared}(id INT PRIMARY KEY, code INT, customer_id BIGINT,
         UNIQUE KEY same (code), KEY by_customer (customer_id),
         CONSTRAINT same FOREIGN KEY (customer_id) REFERENCES {customers}(id))"
    )]);
    let described = server.arc(&["describe", &shared]);
    assert_eq!(described["unique_keys"], json!([["code"]]), "{described:#}");
    assert_eq!(
        described["foreign_keys"],
        json!([{
            "from": named(&shared), "columns": ["customer_id"],
            "to": named(&customers), "references": ["id"],
        }]),
        "{described:#}"
    );

    // The wrong password is a sign-in error.
    let (ok, refused) = server.arc_as(&setting("ARC_TEST_USER"), "not-the-password", &["tables"]);
    assert!(!ok);
    assert_eq!(refused["error"], "sign_in", "{refused:#}");

    // A query that would run for thirty seconds is stopped at its limit, by the server.
    let started = std::time::Instant::now();
    let stopped = server.arc(&["sample", &slow, "--into", dir, "--seconds", "3"]);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(15), "took {took:?}");
    assert_eq!(stopped["stopped_by"], "time", "{stopped:#}");
    assert_eq!(stopped["files"], json!([]));
    assert_eq!(
        server.query(&format!(
            "SELECT COUNT(*) FROM information_schema.PROCESSLIST
             WHERE ID <> CONNECTION_ID() AND INFO LIKE '%{slow}%'"
        )),
        "0",
        "the server is still running the query"
    );

    server.execute(&[
        &format!("DROP VIEW {slow}"),
        &format!("DROP TABLE {shared}"),
        &format!("DROP TABLE {things}"),
        &format!("DROP TABLE {kinds}"),
        &format!("DROP TABLE {readings}"),
        &format!("DROP TABLE {devices}"),
        &format!("DROP TABLE {odd}"),
        &format!("DROP TABLE {orders}"),
        &format!("DROP TABLE {customers}"),
    ]);
}

/// Inserts the documents in the file named by its first argument into the collection named
/// by its second, then writes what the server holds there, a nested field and a total it
/// worked out, to the third.
const MONGO_SCRIPT: &str = r#"import json, os, sys
from pymongo import MongoClient

source, collection, out = sys.argv[1:]
client = MongoClient(os.environ["ARC_LIVE_MONGO_URL"], serverSelectionTimeoutMS=10000)
orders = client["arc_test"][collection]
orders.insert_many(json.load(open(source)))
rows = orders.aggregate([
    {"$project": {"_id": 0, "name": "$customer.name", "total": {"$sum": "$amounts"}}},
    {"$sort": {"name": 1}},
])
with open(out, "w") as f:
    for row in rows:
        f.write(json.dumps(row) + "\n")
"#;

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn mongodb_is_written_and_read_by_a_uv_step() {
    let at = address("MONGODB");
    let password = setting("ARC_TEST_PASSWORD");
    let p = Protocol::new(&format!(
        "name: live
steps:
  - name: fetch_orders
    op: uv@1
    with:
      script: orders.py
      sha256: {}
      deps: [pymongo==4.20.3]
      args: [new_orders.json, {}, orders.jsonl]
      reads: [new_orders.json]
      produces: [orders.jsonl]
  - name: orders
    sql: orders.sql
",
        sha256(MONGO_SCRIPT.as_bytes()),
        unique("orders"),
    ))
    .env(
        "ARC_LIVE_MONGO_URL",
        format!("mongodb://{}:{password}@{at}/", setting("ARC_TEST_USER")),
    );
    p.write("orders.py", MONGO_SCRIPT);
    p.write(
        "new_orders.json",
        r#"[{"customer": {"name": "Ann"}, "amounts": [10]}, {"customer": {"name": "Bo"}, "amounts": [5, 7]}]"#,
    );
    p.write(
        "orders.sql",
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM read_json('orders.jsonl');\n",
    );

    p.arc(&["run"]);
    assert_eq!(
        p.rows("SELECT name, total FROM orders ORDER BY name"),
        json!([["Ann", 10], ["Bo", 12]])
    );
}

/// A Protocol whose `summary` step makes `region_summary` and whose `send` step writes
/// it with `database_write@1` to `into` on `server`. `rest` is the rest of the step's
/// `with:`, each line indented by six spaces.
fn sends_to(server: &Server, into: &str, rest: &str) -> String {
    let options = if server.kind == "mssql" {
        "    options:\n      trust_server_certificate: \"true\"\n"
    } else {
        ""
    };
    format!(
        "name: live
connections:
  app_db:
    type: {kind}
    host: {host}
    port: {port}
    database: {database}
    read_only: false
{options}    credentials:
      user: ARC_LIVE_USER
      password: ARC_LIVE_PASSWORD
steps:
  - name: summary
    sql: summary.sql
  - name: send
    op: database_write@1
    with:
      table: region_summary
      connection: app_db
      into: {into}
{rest}",
        kind = server.kind,
        host = server.host,
        port = server.port,
        database = setting("ARC_TEST_DATABASE"),
    )
}

/// [`sends_to`] as a Protocol that signs in as the services' own user, with `rows` as
/// the query `summary` makes its table from.
fn sender(server: &Server, into: &str, rest: &str, rows: &str) -> Protocol {
    let p = Protocol::new(&sends_to(server, into, rest))
        .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
        .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    p.write(
        "summary.sql",
        &format!("CREATE OR REPLACE TABLE region_summary AS {rows};\n"),
    );
    p
}

/// `database_write@1` against a server of type `kind`, whose default schema is `schema`:
/// a table is created, replaced and added to, with values that are easy to lose read
/// back as they were sent; columns the server fills are left out of the step; and the
/// step is refused where a replace would break another table's rows. `epoch` is the
/// server's own SQL for a timestamp column `seen` as seconds since 1970, which must be
/// the moment that was sent whatever time zone the machine running the test is in.
fn a_database_is_replaced_added_to_and_refused(kind: &'static str, schema: &str, epoch: &str) {
    let server = Server::at(kind);
    let password = setting("ARC_TEST_PASSWORD");
    let (made, theirs, child) = (unique("made"), unique("theirs"), unique("child"));
    let manifest = |into: &str, rest: &str| sends_to(&server, &format!("{schema}.{into}"), rest);
    let p = Protocol::new(&manifest(&made, "      mode: replace\n"))
        .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
        .env("ARC_LIVE_PASSWORD", &password);
    let model = |select: &str| {
        p.write(
            "summary.sql",
            &format!("CREATE OR REPLACE TABLE region_summary AS {select};\n"),
        )
    };
    let report = || -> Value {
        let newest = std::fs::read_dir(p.path("build/.arcform/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .max()
            .expect("a run log");
        let log: Value = serde_json::from_slice(&std::fs::read(newest).unwrap()).unwrap();
        one(&log["steps"], "name", "send")["report"].clone()
    };

    // Created, with values that are easy to lose on the way.
    model(
        "SELECT * FROM (VALUES \
         ('north', 1234.5678::DECIMAL(18,4), TIMESTAMPTZ '2026-03-01 12:30:00+00', '🦆', '', NULL::VARCHAR), \
         ('south', -0.0001::DECIMAL(18,4), TIMESTAMPTZ '2026-03-01 23:59:59+10', 'ok', 'x', 'y')) \
         AS t(region, amount, seen, emoji, blank, missing)",
    );
    p.arc(&["run"]);
    let made_report = report();
    assert_eq!(made_report["created"], true, "{made_report}");
    assert_eq!(made_report["inserted"], 2, "{made_report}");
    let duck_lit = if kind == "mssql" { "N'🦆'" } else { "'🦆'" };
    let amount_str = if kind == "mssql" {
        "RTRIM(CAST(amount AS NCHAR(30)))"
    } else {
        "CAST(amount AS CHAR(30))"
    };
    let kept = server.query(&format!(
        "SELECT region, {amount_str} AS amount, {epoch} AS seen, \
         CASE WHEN emoji = {duck_lit} THEN 'duck' ELSE emoji END AS emoji, \
         CASE WHEN blank = '' THEN 'empty' ELSE blank END AS blank, \
         CASE WHEN missing IS NULL THEN 'null' ELSE missing END AS missing \
         FROM {schema}.{made} ORDER BY region"
    ));
    assert_eq!(
        kept,
        "north,1234.5678,1772368200,duck,empty,null\nsouth,-0.0001,1772373599,ok,x,y"
    );

    // Replaced: the table this Protocol made needs no `existing: true` on this machine.
    model(
        "SELECT * FROM (VALUES \
         ('north', 1::DECIMAL(18,4), TIMESTAMPTZ '2026-03-02 00:00:00+00', 'a', 'b', 'c'), \
         ('west', 2::DECIMAL(18,4), TIMESTAMPTZ '2026-03-02 00:00:00+00', 'a', 'b', 'c'), \
         ('east', 3::DECIMAL(18,4), TIMESTAMPTZ '2026-03-02 00:00:00+00', 'a', 'b', 'c')) \
         AS t(region, amount, seen, emoji, blank, missing)",
    );
    p.arc(&["run"]);
    let replaced = report();
    assert_eq!(replaced["created"], false, "{replaced}");
    assert_eq!(replaced["deleted"], 2, "{replaced}");
    assert_eq!(replaced["inserted"], 3, "{replaced}");

    // Added to: a row whose key is there is left, a value changed there included.
    p.write(
        "arcform.yaml",
        &manifest(&made, "      mode: add_new\n      key: [region]\n"),
    );
    server.execute(&[&format!(
        "UPDATE {schema}.{made} SET emoji = 'edited' WHERE region = 'north'"
    )]);
    model(
        "SELECT * FROM (VALUES \
         ('north', 9::DECIMAL(18,4), TIMESTAMPTZ '2026-03-03 00:00:00+00', 'z', 'z', 'z'), \
         ('centre', 4::DECIMAL(18,4), TIMESTAMPTZ '2026-03-03 00:00:00+00', 'a', 'b', 'c')) \
         AS t(region, amount, seen, emoji, blank, missing)",
    );
    p.arc(&["run"]);
    let added = report();
    assert_eq!(added["inserted"], 1, "{added}");
    assert_eq!(added["already_present"], 1, "{added}");
    assert_eq!(
        server.query(&format!(
            "SELECT region, emoji FROM {schema}.{made} ORDER BY region"
        )),
        "centre,a\neast,a\nnorth,edited\nwest,a"
    );

    // A table someone else made: a serial column and one with a default are left out
    // of the step, and one that may not be empty and has no default may not be.
    let serial = match kind {
        "postgres" => "id SERIAL PRIMARY KEY",
        "mssql" => "id INT IDENTITY(1,1) PRIMARY KEY",
        _ => "id INT AUTO_INCREMENT PRIMARY KEY",
    };
    server.execute(&[&format!(
        "CREATE TABLE {schema}.{theirs} ({serial}, region VARCHAR(50) NOT NULL, \
         amount DECIMAL(18,4), source VARCHAR(20) NOT NULL DEFAULT 'app')"
    )]);
    p.write("arcform.yaml", &manifest(&theirs, "      mode: replace\n"));
    model("SELECT * FROM (VALUES ('north', 1.5::DECIMAL(18,4))) AS t(region, amount)");
    let said = p.run_fails_plain();
    assert!(
        said.contains("and this Protocol did not make it")
            && said.contains("add existing: true to step 'send'"),
        "{said}"
    );
    p.write(
        "arcform.yaml",
        &manifest(&theirs, "      mode: replace\n      existing: true\n"),
    );
    p.arc(&["run"]);
    assert_eq!(
        server.query(&format!(
            "SELECT region, source FROM {schema}.{theirs} WHERE id IS NOT NULL"
        )),
        "north,app"
    );
    model("SELECT * FROM (VALUES (1.5::DECIMAL(18,4))) AS t(amount)");
    let said = p.run_fails_plain();
    assert!(
        said.contains(&format!("{schema}.{theirs} needs region, which send lacks")),
        "{said}"
    );

    // Another table points at its rows: a replace would delete what they point at.
    server.execute(&[&format!(
        "CREATE TABLE {schema}.{child} (region_id INT, \
         FOREIGN KEY (region_id) REFERENCES {schema}.{theirs} (id))"
    )]);
    model("SELECT * FROM (VALUES ('south', 2.5::DECIMAL(18,4))) AS t(region, amount)");
    let said = p.run_fails_plain();
    assert!(
        said.contains(&format!(
            "{schema}.{theirs} cannot be replaced: {schema}.{child} point to its rows"
        )),
        "{said}"
    );
    assert_eq!(
        server.query(&format!("SELECT region FROM {schema}.{theirs}")),
        "north"
    );
    assert!(
        !p.run_logs().contains(&password),
        "the password is in a run log"
    );
}

/// Ending the server's session part way through a replace leaves the rows that were
/// there. `rows` is the step's table, `writing` the server's own SQL that finds the
/// session doing the write once it is under way, and `end` what ends the session it finds.
fn a_session_ended_part_way_leaves_the_old_rows(
    kind: &'static str,
    schema: &str,
    table: &str,
    rows: &str,
    writing: &str,
    end: impl Fn(&str) -> String,
) {
    let server = Server::at(kind);
    let p = sender(
        &server,
        &format!("{schema}.{table}"),
        "      mode: replace\n      existing: true\n",
        rows,
    );
    let said = std::thread::scope(|scope| {
        let run = scope.spawn(|| p.spawn(&["run"]));
        let limit = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let session = server.query(writing);
            if let Some(session) = session.lines().next().filter(|line| !line.is_empty()) {
                server.execute(&[&end(session)]);
                break;
            }
            assert!(
                !run.is_finished(),
                "the run ended before its write was seen under way"
            );
            assert!(
                std::time::Instant::now() < limit,
                "the write was never seen under way"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = run.join().unwrap();
        let said = common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
            + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success(), "the run succeeded:\n{said}");
        said
    });
    assert!(said.contains("failed and was undone"), "{said}");
    assert_eq!(
        server.query(&format!(
            "SELECT region FROM {schema}.{table} ORDER BY region"
        )),
        "old\nolder",
        "the old rows are all there"
    );
}

#[test]
#[ignore = "needs PostgreSQL: scripts/test-services.sh up"]
fn postgres_is_replaced_added_to_and_refused() {
    a_database_is_replaced_added_to_and_refused(
        "postgres",
        "public",
        "CAST(EXTRACT(EPOCH FROM seen) AS BIGINT)",
    );

    // One partition of a table is not replaced: a table that refers to the whole table
    // can lose rows with it, and is not among the keys read for the partition.
    let server = Server::at("postgres");
    let (whole, part) = (unique("whole"), unique("part"));
    server.execute(&[
        &format!(
            "CREATE TABLE public.{whole} (region TEXT, amount INT) PARTITION BY RANGE (amount)"
        ),
        &format!(
            "CREATE TABLE public.{part} PARTITION OF public.{whole} FOR VALUES FROM (0) TO (1000)"
        ),
        &format!("INSERT INTO public.{part} VALUES ('old', 1)"),
    ]);
    let p = sender(
        &server,
        &format!("public.{part}"),
        "      mode: replace\n      existing: true\n",
        "SELECT * FROM (VALUES ('north', 10)) AS t(region, amount)",
    );
    let said = p.run_fails_plain();
    assert!(
        said.contains(&format!("public.{part} is one partition of a table")),
        "{said}"
    );
    assert_eq!(
        server.query(&format!("SELECT region FROM public.{part}")),
        "old"
    );

    // Nor is the whole table replaced while another table refers to one partition's
    // rows, which a delete from the whole table reaches.
    let child = unique("child");
    server.execute(&[
        &format!("ALTER TABLE public.{part} ADD UNIQUE (region)"),
        &format!(
            "CREATE TABLE public.{child} \
             (region TEXT REFERENCES public.{part} (region) ON DELETE CASCADE)"
        ),
        &format!("INSERT INTO public.{child} VALUES ('old')"),
    ]);
    let p = sender(
        &server,
        &format!("public.{whole}"),
        "      mode: replace\n      existing: true\n",
        "SELECT * FROM (VALUES ('north', 10)) AS t(region, amount)",
    );
    let said = p.run_fails_plain();
    assert!(
        said.contains(&format!(
            "public.{child} refers to the rows of a partition of public.{whole}"
        )),
        "{said}"
    );
    assert_eq!(
        server.query(&format!("SELECT region FROM public.{child}")),
        "old"
    );

    // A trigger holds the write at one row, after the old rows have been deleted.
    let server = Server::at("postgres");
    let table = unique("held");
    server.execute(&[
        &format!("CREATE TABLE public.{table} (region TEXT, amount INT)"),
        &format!("INSERT INTO public.{table} VALUES ('old', 1), ('older', 2)"),
        &format!(
            "CREATE FUNCTION public.{table}_wait() RETURNS trigger AS \
             $$ BEGIN PERFORM pg_sleep(60); RETURN NEW; END $$ LANGUAGE plpgsql"
        ),
        &format!(
            "CREATE TRIGGER wait BEFORE INSERT ON public.{table} FOR EACH ROW \
             WHEN (NEW.region = 'held') EXECUTE FUNCTION public.{table}_wait()"
        ),
    ]);
    a_session_ended_part_way_leaves_the_old_rows(
        "postgres",
        "public",
        &table,
        "SELECT * FROM (VALUES ('north', 10), ('held', 20), ('south', 30)) AS t(region, amount)",
        &format!(
            "SELECT pid::text FROM pg_stat_activity WHERE wait_event = 'PgSleep' \
             AND pid <> pg_backend_pid() AND query LIKE '%{table}%'"
        ),
        |pid| format!("SELECT pg_terminate_backend({pid})"),
    );
}

#[test]
#[ignore = "needs MySQL: scripts/test-services.sh up"]
fn mysql_is_replaced_added_to_and_refused() {
    let database = setting("ARC_TEST_DATABASE");
    a_database_is_replaced_added_to_and_refused(
        "mysql",
        &database,
        "CAST(UNIX_TIMESTAMP(seen) AS SIGNED)",
    );

    // A table whose storage cannot undo a failed write is refused before it is touched.
    let server = Server::at("mysql");
    let plain = unique("plain");
    server.execute(&[
        &format!(
            "CREATE TABLE {database}.{plain} (region VARCHAR(50), amount INT) ENGINE = MyISAM"
        ),
        &format!("INSERT INTO {database}.{plain} VALUES ('old', 1)"),
    ]);
    let p = sender(
        &server,
        &plain,
        "      mode: add_new\n      key: [region]\n      existing: true\n",
        "SELECT * FROM (VALUES ('north', 10)) AS t(region, amount)",
    );
    let said = p.run_fails_plain();
    assert!(
        said.contains(&format!(
            "{database}.{plain} uses MySQL's MyISAM storage, which cannot undo a failed write"
        )),
        "{said}"
    );
    assert_eq!(
        server.query(&format!("SELECT region FROM {database}.{plain}")),
        "old"
    );

    // A TINYINT(1) column holds small numbers, not only 0 and 1: each arrives as the
    // number it is, and as a key it matches the row that holds that number. A BIT(1)
    // column takes true and false, and a 1, as the 1 and 0 it holds.
    let rated = unique("rated");
    server.execute(&[
        &format!(
            "CREATE TABLE {database}.{rated} (region VARCHAR(50), stars TINYINT(1), open BIT(1))"
        ),
        &format!("INSERT INTO {database}.{rated} VALUES ('north', 5, 1)"),
    ]);
    let held = || {
        server.query(&format!(
            "SELECT region, CAST(stars AS SIGNED) AS stars, CAST(open AS UNSIGNED) AS open \
             FROM {database}.{rated} ORDER BY region"
        ))
    };
    let add = "      mode: add_new\n      key: [region, stars, open]\n      existing: true\n";
    let p = sender(
        &server,
        &rated,
        add,
        "SELECT * FROM (VALUES ('north', 5::TINYINT, true), ('south', 2::TINYINT, false)) \
         AS t(region, stars, open)",
    );
    for _ in 0..2 {
        p.arc(&["run"]);
        assert_eq!(
            held(),
            "north,5,1\nsouth,2,0",
            "a row whose key is there is not added again"
        );
    }
    let p = sender(
        &server,
        &rated,
        "      mode: replace\n      existing: true\n",
        "SELECT * FROM (VALUES ('east', 4::TINYINT, 1), ('west', 0::TINYINT, 0)) \
         AS t(region, stars, open)",
    );
    p.arc(&["run"]);
    assert_eq!(held(), "east,4,1\nwest,0,0");

    // A view over a MySQL table gives the numbers a TINYINT(1) column holds, not true
    // for each of them, to a step that adds its rows by that column.
    let (scored, sent) = (unique("scored"), unique("sent"));
    server.execute(&[
        &format!("CREATE TABLE {database}.{scored} (region VARCHAR(50), stars TINYINT(1))"),
        &format!("INSERT INTO {database}.{scored} VALUES ('north', 5), ('south', 2)"),
        &format!("CREATE TABLE {database}.{sent} (region VARCHAR(50), stars TINYINT(1))"),
    ]);
    let manifest = sends_to(
        &server,
        &sent,
        "      mode: add_new\n      key: [stars]\n      existing: true\n",
    )
    .replace(
        "steps:\n",
        &format!(
            "  source_db:\n    type: mysql\n    host: {}\n    port: {}\n    database: {database}\n    \
             credentials:\n      user: ARC_LIVE_USER\n      password: ARC_LIVE_PASSWORD\nsteps:\n",
            server.host, server.port
        ),
    );
    let p = Protocol::new(&manifest)
        .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
        .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    p.write(
        "summary.sql",
        &format!(
            "CREATE OR REPLACE VIEW region_summary AS \
             SELECT region, stars FROM source_db.{database}.{scored};\n"
        ),
    );
    p.arc(&["run"]);
    assert_eq!(
        server.query(&format!(
            "SELECT region, CAST(stars AS SIGNED) AS stars FROM {database}.{sent} ORDER BY region"
        )),
        "north,5\nsouth,2"
    );

    // First fill of a missing MySQL table: CREATE TABLE runs before BEGIN so a late
    // failure across multiple insert batches rolls back every row, leaving the table
    // empty and remembered so the next run fills it without `existing: true`.
    let first_fail = unique("first_fail");
    let p = sender(
        &server,
        &first_fail,
        "      mode: replace\n",
        "SELECT i::INTEGER AS id, \
         CASE WHEN i = 4999 THEN 'inf'::DOUBLE ELSE 1.0::DOUBLE END AS v \
         FROM range(5000) AS t(i)",
    );
    let said = p.run_fails_plain();
    assert!(
        said.contains("failed and its rows were undone") && said.contains("left there, empty"),
        "{said}"
    );
    assert_eq!(
        server.query(&format!("SELECT COUNT(*) FROM {database}.{first_fail}")),
        "0",
        "every row of the failed first fill must be rolled back"
    );
    p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT i::INTEGER AS id, 2.0::DOUBLE AS v FROM range(3) AS t(i);\n",
    );
    p.arc(&["run"]);
    assert_eq!(
        server.query(&format!("SELECT COUNT(*) FROM {database}.{first_fail}")),
        "3"
    );

    // MySQL commits ADD COLUMN before the transaction: if the following insert fails,
    // the record still captures the added column so a later run dropping it is refused.
    let add_fail = unique("add_fail");
    let p = sender(
        &server,
        &add_fail,
        "      mode: replace\n",
        "SELECT * FROM (VALUES ('north', 10)) AS t(region, amount)",
    );
    p.arc(&["run"]);
    p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES ('north', 10, 'inf'::DOUBLE)) AS t(region, amount, score);\n",
    );
    let said = p.run_fails_plain();
    assert!(said.contains("Added column(s) score stayed"), "{said}");
    p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES ('north', 10)) AS t(region, amount);\n",
    );
    let said = p.run_fails_plain();
    assert!(
        said.contains("send no longer has score"),
        "dropping a column MySQL already added must be refused:\n{said}"
    );
    p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES ('north', 10, 1.5::DOUBLE)) AS t(region, amount, score);\n",
    );
    p.arc(&["run"]);
    assert_eq!(
        server.query(&format!("SELECT region, amount FROM {database}.{add_fail}")),
        "north,10"
    );

    // A MySQL CHAR key strips trailing spaces when read back: `'north '` matches the
    // stored `'north'` on the next run instead of being treated as a new row.
    let padded = unique("padded");
    server.execute(&[&format!(
        "CREATE TABLE {database}.{padded} (region CHAR(10) PRIMARY KEY, amount INT)"
    )]);
    let p = sender(
        &server,
        &padded,
        "      mode: add_new\n      key: [region]\n      existing: true\n",
        "SELECT * FROM (VALUES ('north ', 10)) AS t(region, amount)",
    );
    for _ in 0..2 {
        p.arc(&["run"]);
        assert_eq!(
            server.query(&format!("SELECT region, amount FROM {database}.{padded}")),
            "north,10"
        );
    }

    // Enough rows that the insert is still under way when its session is ended.
    let table = unique("held");
    server.execute(&[
        &format!("CREATE TABLE {database}.{table} (region VARCHAR(50), amount INT)"),
        &format!("INSERT INTO {database}.{table} VALUES ('old', 1), ('older', 2)"),
    ]);
    a_session_ended_part_way_leaves_the_old_rows(
        "mysql",
        &database,
        &table,
        "SELECT 'r' || i AS region, i::INTEGER AS amount FROM range(3000000) AS t(i)",
        &format!(
            "SELECT CAST(ID AS CHAR) FROM information_schema.PROCESSLIST \
             WHERE ID <> CONNECTION_ID() AND INFO LIKE 'INSERT INTO%{table}%'"
        ),
        |id| format!("KILL {id}"),
    );
}

// `arc database` against a real SQL Server: row and byte estimates from `sys.partitions`
// and `sys.allocation_units`, keys and triggers from `sys.*`, `[dbo].[Order Items]` with
// an `IDENTITY` column, a sample by `TABLESAMPLE` with the parents its keys name, XML
// marked `as_text`, a password of quote/semicolon/backslash, and a query stopped at its
// time limit.
#[test]
#[ignore = "needs SQL Server: scripts/test-services.sh up"]
fn mssql_is_listed_described_and_sampled() {
    let server = Server::at("mssql");
    let schema = unique("shop");
    let reader = unique("reader");
    let password = r#"it's;a"te\st"#;
    let items_table = format!("Order Items {}", unique("ms"));
    server.execute(&[
        &format!("CREATE SCHEMA [{schema}]"),
        &format!(
            "CREATE TABLE [{schema}].customers(\
             id BIGINT PRIMARY KEY, email NVARCHAR(80) UNIQUE, tier NVARCHAR(10))"
        ),
        &format!(
            "CREATE UNIQUE NONCLUSTERED INDEX ix_customers_id_tier_disabled \
             ON [{schema}].customers(id, tier)"
        ),
        &format!(
            "ALTER INDEX ix_customers_id_tier_disabled ON [{schema}].customers DISABLE"
        ),
        &format!(
            "CREATE TABLE [{schema}].orders(\
             id BIGINT PRIMARY KEY, \
             customer_id BIGINT REFERENCES [{schema}].customers(id), \
             amount DECIMAL(12, 2))"
        ),
        &format!(
            "CREATE TABLE [dbo].[{items_table}](\
             id INT IDENTITY(1,1) PRIMARY KEY, \
             order_id BIGINT REFERENCES [{schema}].orders(id), \
             qty INT NOT NULL)"
        ),
        &format!(
            "CREATE TRIGGER [{schema}].tr_orders_noop ON [{schema}].orders \
             AFTER INSERT AS BEGIN SET NOCOUNT ON; END"
        ),
        &format!(
            "CREATE TABLE [{schema}].odd(\
             id UNIQUEIDENTIFIER PRIMARY KEY, \
             doc XML, \
             raw VARBINARY(16), \
             seen DATETIMEOFFSET(6))"
        ),
        &format!(
            "INSERT INTO [{schema}].odd VALUES \
             ('6f1c1f0e-8a4f-4c3b-9d0a-1b2c3d4e5f60', '<a>1</a>', 0x00112233445566778899AABBCCDDEEFF, '2026-03-01 12:30:00+00:00'), \
             ('6f1c1f0e-8a4f-4c3b-9d0a-1b2c3d4e5f61', NULL, NULL, NULL)"
        ),
        &format!(
            "CREATE TABLE [{schema}].notes(\
             id INT PRIMARY KEY, \
             odd_id UNIQUEIDENTIFIER REFERENCES [{schema}].odd(id))"
        ),
        &format!(
            "INSERT INTO [{schema}].notes VALUES \
             (1, '6f1c1f0e-8a4f-4c3b-9d0a-1b2c3d4e5f60'), (2, NULL)"
        ),
        &format!(
            "CREATE TABLE [{schema}].events(\
             seen DATETIMEOFFSET(6) PRIMARY KEY, label NVARCHAR(30))"
        ),
        &format!(
            "INSERT INTO [{schema}].events VALUES \
             ('2026-03-01 12:30:00.123456+00:00', N'launch')"
        ),
        &format!(
            "CREATE TABLE [{schema}].event_notes(\
             id INT PRIMARY KEY, \
             event_seen DATETIMEOFFSET(6) REFERENCES [{schema}].events(seen))"
        ),
        &format!(
            "INSERT INTO [{schema}].event_notes VALUES \
             (1, '2026-03-01 12:30:00.123456+00:00')"
        ),
        &format!(
            "CREATE TABLE [{schema}].legacy_events(\
             seen DATETIME PRIMARY KEY, label NVARCHAR(30))"
        ),
        &format!(
            "INSERT INTO [{schema}].legacy_events VALUES \
             ('2026-03-01T12:30:00.123', N'tick')"
        ),
        &format!(
            "CREATE TABLE [{schema}].legacy_notes(\
             id INT PRIMARY KEY, \
             event_seen DATETIME REFERENCES [{schema}].legacy_events(seen))"
        ),
        &format!(
            "INSERT INTO [{schema}].legacy_notes VALUES \
             (1, '2026-03-01T12:30:00.123')"
        ),
        &format!(
            "CREATE TABLE [dbo].[Parent {schema}](\
             id INT PRIMARY KEY, label NVARCHAR(30))"
        ),
        &format!("INSERT INTO [dbo].[Parent {schema}] VALUES (1, N'outside')"),
        &format!(
            "CREATE TABLE [{schema}].cross_child(\
             id INT PRIMARY KEY, \
             parent_id INT REFERENCES [dbo].[Parent {schema}](id))"
        ),
        &format!("INSERT INTO [{schema}].cross_child VALUES (1, 1)"),
        &format!(
            "CREATE VIEW [{schema}].[Order Summary] AS \
             SELECT customer_id, COUNT(*) AS n FROM [{schema}].orders GROUP BY customer_id"
        ),
        &format!(
            "CREATE LOGIN [{reader}] WITH PASSWORD = N'{}', CHECK_POLICY = OFF, \
             DEFAULT_DATABASE = [{}]",
            password.replace('\'', "''"),
            setting("ARC_TEST_DATABASE")
        ),
        &format!("CREATE USER [{reader}] FOR LOGIN [{reader}]"),
        &format!("GRANT SELECT ON SCHEMA::[{schema}] TO [{reader}]"),
        &format!("GRANT VIEW DEFINITION ON SCHEMA::[{schema}] TO [{reader}]"),
    ]);
    server.duckdb(&format!(
        "INSERT INTO up.\"{schema}\".customers SELECT i, 'c' || i || '@example.com',
         CASE WHEN i % 10 = 0 THEN NULL WHEN i % 2 = 0 THEN 'gold' ELSE 'basic' END
         FROM range(1, 5001) t(i);
         INSERT INTO up.\"{schema}\".orders SELECT i, 1 + (i * 7) % 5000, i * 1.5
         FROM range(1, 20001) t(i);
         INSERT INTO up.dbo.\"{items_table}\" (order_id, qty)
         SELECT i, 1 + (i % 5) FROM range(1, 201) t(i);"
    ));

    let (orders, customers) = (format!("{schema}.orders"), format!("{schema}.customers"));
    let items_ref = format!("dbo.\"{items_table}\"");

    // `tables`: estimates from sys.partitions and sys.allocation_units, system schemas excluded.
    let tables = server.arc(&["tables"]);
    let listed = |sch: &str, name: &str| {
        tables["tables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["schema"] == sch && t["name"] == name)
            .unwrap_or_else(|| panic!("no {sch}.{name} in {tables:#}"))
    };
    assert_eq!(listed(&schema, "orders")["estimated_rows"], 20_000);
    assert_eq!(listed(&schema, "orders")["kind"], "table");
    assert!(
        listed(&schema, "orders")["estimated_bytes"]
            .as_u64()
            .unwrap()
            > 100_000
    );
    assert_eq!(
        listed(&schema, "orders")["columns"],
        json!(["id", "customer_id", "amount"])
    );
    assert_eq!(listed(&schema, "Order Summary")["kind"], "view");
    assert_eq!(
        listed(&schema, "Order Summary")["estimated_rows"],
        Value::Null
    );
    assert_eq!(listed("dbo", &items_table)["estimated_rows"], 200);
    assert!(
        tables["tables"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["schema"] != "sys" && t["schema"] != "INFORMATION_SCHEMA")
    );

    // `describe`: keys both ways, triggers, transactional, types, and `[dbo].[Order Items]`.
    let described = server.arc(&["describe", &customers]);
    assert_eq!(described["primary_key"], json!(["id"]));
    assert_eq!(described["unique_keys"], json!([["email"]]));
    assert_eq!(described["transactional"], true);
    let link = json!({
        "from": orders, "columns": ["customer_id"], "to": customers, "references": ["id"],
    });
    assert_eq!(described["referenced_by"], json!([link]));
    let orders_desc = server.arc(&["describe", &orders]);
    assert_eq!(orders_desc["foreign_keys"], json!([link]));
    assert_eq!(orders_desc["triggers"], json!(["tr_orders_noop"]));
    assert_eq!(one(&described["columns"], "name", "id")["nullable"], false);
    assert_eq!(one(&described["columns"], "name", "tier")["nullable"], true);

    let items_desc = server.arc(&["describe", &items_ref]);
    assert_eq!(items_desc["primary_key"], json!(["id"]));
    assert_eq!(
        items_desc["foreign_keys"],
        json!([{
            "from": items_ref, "columns": ["order_id"],
            "to": orders, "references": ["id"],
        }])
    );

    // Types DuckDB reads as text: XML is marked `as_text: true`, UUID is not.
    let odd = server.arc(&["describe", &format!("{schema}.odd")]);
    assert_eq!(
        one(&odd["columns"], "name", "id")["type"],
        "uniqueidentifier"
    );
    assert_eq!(one(&odd["columns"], "name", "id")["as_text"], false);
    assert_eq!(one(&odd["columns"], "name", "doc")["type"], "xml");
    assert_eq!(one(&odd["columns"], "name", "doc")["as_text"], true);

    // Sample `orders` with matching `customers` parents (deterministic row/join checks;
    // random page draws may hit either `tablesample system` or the `limit` fallback).
    let into = tempfile::tempdir().unwrap();
    let dir = into.path().to_str().unwrap();
    let sample = server.arc(&["sample", &orders, "--into", dir]);
    assert_eq!(sample["stopped_by"], Value::Null, "{sample:#}");
    assert!(
        matches!(
            sample["method"].as_str(),
            Some("tablesample system" | "limit")
        ),
        "{sample:#}"
    );
    assert_eq!(sample["files"].as_array().unwrap().len(), 2, "{sample:#}");
    let orders_file = one(&sample["files"], "table", &orders);
    let customers_file = one(&sample["files"], "table", &customers);
    assert_eq!(customers_file["parents_of"], orders);
    let rows = orders_file["rows"].as_u64().unwrap();
    assert!((1..=1000).contains(&rows), "{sample:#}");
    let checked = server.duckdb(&format!(
        "SELECT count(*), \
                (SELECT count(*) FROM read_parquet('{}') o WHERE o.customer_id \
                 NOT IN (SELECT id FROM read_parquet('{}'))), \
                (SELECT count(*) FROM read_parquet('{}') c WHERE c.id \
                 NOT IN (SELECT customer_id FROM read_parquet('{}'))) \
         FROM read_parquet('{}')",
        orders_file["path"].as_str().unwrap(),
        customers_file["path"].as_str().unwrap(),
        customers_file["path"].as_str().unwrap(),
        orders_file["path"].as_str().unwrap(),
        orders_file["path"].as_str().unwrap(),
    ));
    assert_eq!(checked, format!("{rows},0,0"), "{sample:#}");

    // Sampling a view always uses the `limit` fallback.
    let view_sample = server.arc(&[
        "sample",
        &format!("{schema}.\"Order Summary\""),
        "--into",
        dir,
        "--rows",
        "10",
    ]);
    assert_eq!(view_sample["method"], "limit", "{view_sample:#}");
    assert_eq!(view_sample["files"][0]["rows"], 10, "{view_sample:#}");

    // Sample `[dbo].[Order Items]` (table name with space) and bring its `orders` parents.
    let items_sample = server.arc(&["sample", &items_ref, "--into", dir]);
    assert_eq!(items_sample["files"][0]["rows"], 200, "{items_sample:#}");
    let items_parents = one(&items_sample["files"], "table", &orders);
    assert_eq!(items_parents["rows"], 200, "{items_sample:#}");

    // UUID foreign key still finds its parent row.
    let notes_sample = server.arc(&["sample", &format!("{schema}.notes"), "--into", dir]);
    let odd_parents = one(&notes_sample["files"], "table", &format!("{schema}.odd"));
    assert_eq!(odd_parents["rows"], 1, "{notes_sample:#}");

    // DATETIMEOFFSET and legacy DATETIME (.123 tick) foreign keys both find their parent row.
    let event_notes_sample =
        server.arc(&["sample", &format!("{schema}.event_notes"), "--into", dir]);
    let event_parents = one(
        &event_notes_sample["files"],
        "table",
        &format!("{schema}.events"),
    );
    assert_eq!(event_parents["rows"], 1, "{event_notes_sample:#}");

    let legacy_notes_sample =
        server.arc(&["sample", &format!("{schema}.legacy_notes"), "--into", dir]);
    let legacy_parents = one(
        &legacy_notes_sample["files"],
        "table",
        &format!("{schema}.legacy_events"),
    );
    assert_eq!(legacy_parents["rows"], 1, "{legacy_notes_sample:#}");

    // `query` in database mode supports T-SQL `ORDER BY` and `TOP`.
    let q = server.arc(&[
        "query",
        &format!("SELECT id, email FROM [{schema}].customers ORDER BY id"),
        "--into",
        dir,
        "--rows",
        "5",
    ]);
    assert_eq!(q["files"][0]["rows"], 5, "{q:#}");

    // Missing database is `not_found`; schema filter restricts `tables` and `describe`.
    let with = |key: &str, value: &str, args: &[&str]| -> Value {
        let mut connection: Value = serde_json::from_str(&server.connection()).unwrap();
        connection[key] = json!(value);
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .arg("database")
            .args(args)
            .args(["--json", "--connection-json", &connection.to_string()])
            .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
            .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"))
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
    };
    let missing_db = with("database", "no_such_database", &["tables"]);
    assert_eq!(missing_db["error"], "not_found", "{missing_db:#}");
    let listed_schema = with("schema", &schema, &["tables"]);
    let schema_tables = listed_schema["tables"].as_array().unwrap();
    assert!(
        schema_tables.iter().all(|t| t["schema"] == schema.as_str()),
        "{listed_schema:#}"
    );
    assert!(
        schema_tables.iter().any(|t| t["name"] == "orders")
            && schema_tables.iter().any(|t| t["name"] == "customers")
            && schema_tables.iter().all(|t| t["name"] != items_table),
        "{listed_schema:#}"
    );
    let other_schema = with("schema", &schema, &["describe", &items_ref]);
    assert_eq!(other_schema["error"], "not_found", "{other_schema:#}");
    assert!(
        other_schema["message"]
            .as_str()
            .unwrap_or_default()
            .contains(&schema),
        "{other_schema:#}"
    );
    // Sampling under a schema-scoped connection must not follow a foreign key into another schema.
    let scoped_sample = with(
        "schema",
        &schema,
        &["sample", &format!("{schema}.cross_child"), "--into", dir],
    );
    assert_eq!(
        scoped_sample["files"].as_array().unwrap().len(),
        1,
        "parent in dbo must not be sampled under schema filter: {scoped_sample:#}"
    );
    assert_eq!(
        scoped_sample["files"][0]["table"],
        format!("{schema}.cross_child")
    );

    // `arc database --connection` enforces the Protocol's `extensions:` pins before loading `mssql`.
    let (duck_ver, duck_plat): (String, String) = {
        let mem = duckdb::Connection::open_in_memory().unwrap();
        let ver: String = mem.query_row("SELECT version()", [], |r| r.get(0)).unwrap();
        let plat: String = mem
            .query_row("SELECT platform FROM pragma_platform()", [], |r| r.get(0))
            .unwrap();
        (ver, plat)
    };
    let bogus_pin = "0".repeat(64);
    let pinned_proto = Protocol::new(&format!(
        "name: pinned_mssql
extensions:
  mssql:
    {duck_ver}:
      {duck_plat}: \"{bogus_pin}\"
connections:
  app_db:
    type: mssql
    host: {}
    port: {}
    database: {}
    options:
      trust_server_certificate: \"true\"
    credentials:
      user: ARC_LIVE_USER
      password: ARC_LIVE_PASSWORD
",
        setting("ARC_TEST_HOST"),
        setting("ARC_TEST_MSSQL_PORT"),
        setting("ARC_TEST_DATABASE"),
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    let pin_out = pinned_proto.spawn(&["database", "tables", "--connection", "app_db", "--json"]);
    assert!(
        !pin_out.status.success(),
        "bogus mssql pin must be refused: {}",
        String::from_utf8_lossy(&pin_out.stdout)
    );
    let pin_json: Value = serde_json::from_slice(&pin_out.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: stdout={} stderr={}",
            String::from_utf8_lossy(&pin_out.stdout),
            String::from_utf8_lossy(&pin_out.stderr)
        )
    });
    assert_eq!(pin_json["error"], "refused", "{pin_json:#}");
    assert!(
        pin_json["message"]
            .as_str()
            .unwrap_or_default()
            .contains("pinned"),
        "{pin_json:#}"
    );

    // Special-character password signs in; wrong password is `sign_in`.
    let (ok, as_reader) = server.arc_as(&reader, password, &["describe", &orders]);
    assert!(ok, "{as_reader:#}");
    assert_eq!(as_reader["primary_key"], json!(["id"]));
    let (ok, refused) = server.arc_as(&reader, "not-the-password", &["tables"]);
    assert!(!ok);
    assert_eq!(refused["error"], "sign_in", "{refused:#}");

    // A slow query stops within the time limit, and the server stops running it.
    let started = std::time::Instant::now();
    let stopped = server.arc(&[
        "query",
        &format!(
            "SELECT COUNT(*) AS c FROM [{schema}].orders a \
             CROSS JOIN [{schema}].orders b CROSS JOIN [{schema}].orders c"
        ),
        "--into",
        dir,
        "--seconds",
        "2",
    ]);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(15), "took {took:?}");
    assert_eq!(stopped["stopped_by"], "time", "{stopped:#}");
    assert_eq!(stopped["files"], json!([]));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        server.query(&format!(
            "SELECT COUNT(*) FROM sys.dm_exec_requests r \
             CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t \
             WHERE r.session_id <> @@SPID AND t.text LIKE N'%{schema}%CROSS JOIN%'"
        )),
        "0",
        "the server is still running the timed-out query"
    );

    server.execute(&[
        &format!("DROP VIEW [{schema}].[Order Summary]"),
        &format!("DROP TABLE [{schema}].cross_child"),
        &format!("DROP TABLE [dbo].[Parent {schema}]"),
        &format!("DROP TABLE [{schema}].legacy_notes"),
        &format!("DROP TABLE [{schema}].legacy_events"),
        &format!("DROP TABLE [{schema}].event_notes"),
        &format!("DROP TABLE [{schema}].events"),
        &format!("DROP TABLE [{schema}].notes"),
        &format!("DROP TABLE [{schema}].odd"),
        &format!("DROP TABLE [dbo].[{items_table}]"),
        &format!("DROP TABLE [{schema}].orders"),
        &format!("DROP TABLE [{schema}].customers"),
        &format!("DROP USER [{reader}]"),
        &format!("DROP LOGIN [{reader}]"),
        &format!("DROP SCHEMA [{schema}]"),
    ]);
}

#[test]
#[ignore = "needs SQL Server: scripts/test-services.sh up"]
fn mssql_is_replaced_added_to_and_refused() {
    a_database_is_replaced_added_to_and_refused(
        "mssql",
        "dbo",
        "DATEDIFF_BIG(SECOND, CAST('1970-01-01 00:00:00+00:00' AS DATETIMEOFFSET), seen)",
    );

    // A trigger holds the write at one row, after the old rows have been deleted; killing
    // the session rolls back the transaction and leaves the old rows intact.
    let server = Server::at("mssql");
    let table = unique("held");
    server.execute(&[
        &format!("CREATE TABLE dbo.{table} (region NVARCHAR(50), amount INT)"),
        &format!("INSERT INTO dbo.{table} VALUES (N'old', 1), (N'older', 2)"),
        &format!(
            "CREATE TRIGGER dbo.{table}_wait ON dbo.{table} AFTER INSERT AS \
             BEGIN \
               IF EXISTS (SELECT 1 FROM inserted WHERE region = N'held') \
                 WAITFOR DELAY '00:01:00'; \
             END"
        ),
    ]);
    a_session_ended_part_way_leaves_the_old_rows(
        "mssql",
        "dbo",
        &table,
        "SELECT * FROM (VALUES ('north', 10), ('held', 20), ('south', 30)) AS t(region, amount)",
        &format!(
            "SELECT CAST(r.session_id AS VARCHAR(20)) AS sid \
             FROM sys.dm_exec_requests r \
             CROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t \
             WHERE r.wait_type = 'WAITFOR' AND r.session_id <> @@SPID \
               AND t.text LIKE N'%{table}%'"
        ),
        |sid| format!("KILL {sid}"),
    );
    server.execute(&[&format!("DROP TABLE dbo.{table}")]);

    // Restricted login without database-level VIEW DEFINITION: `mode: replace` must be
    // refused so an unseen `ON DELETE CASCADE` child table cannot lose rows, while
    // `mode: add_new` still succeeds.
    let (parent_tbl, child_tbl, writer) = (unique("parent"), unique("child"), unique("writer"));
    let writer_pw = "Writer-Pass-1!";
    server.execute(&[
        &format!("CREATE TABLE dbo.{parent_tbl} (id INT PRIMARY KEY, name NVARCHAR(50))"),
        &format!("INSERT INTO dbo.{parent_tbl} VALUES (1, N'keep')"),
        &format!(
            "CREATE TABLE dbo.{child_tbl} (\
             id INT PRIMARY KEY, \
             parent_id INT REFERENCES dbo.{parent_tbl}(id) ON DELETE CASCADE)"
        ),
        &format!("INSERT INTO dbo.{child_tbl} VALUES (10, 1)"),
        &format!(
            "CREATE LOGIN [{writer}] WITH PASSWORD = N'{writer_pw}', CHECK_POLICY = OFF, \
             DEFAULT_DATABASE = [{}]",
            setting("ARC_TEST_DATABASE")
        ),
        &format!("CREATE USER [{writer}] FOR LOGIN [{writer}]"),
        &format!("GRANT SELECT, INSERT, DELETE ON dbo.{parent_tbl} TO [{writer}]"),
    ]);
    let limited = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{parent_tbl}"),
        "      mode: replace\n      existing: true\n",
    ))
    .env("ARC_LIVE_USER", &writer)
    .env("ARC_LIVE_PASSWORD", writer_pw);
    limited.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS SELECT 2 AS id, 'new' AS name;\n",
    );
    let refused_replace = limited.run_fails_plain();
    assert!(
        refused_replace.contains("VIEW DEFINITION"),
        "{refused_replace}"
    );
    assert_eq!(
        server.query(&format!("SELECT COUNT(*) FROM dbo.{child_tbl}")),
        "1",
        "cascade child row must remain untouched"
    );
    // Even with database-level VIEW DEFINITION granted (and even if added to db_owner),
    // an explicit DENY VIEW DEFINITION or DENY CONTROL on the cascading child hides it
    // from sys.foreign_keys and must still refuse replace.
    server.execute(&[
        &format!(
            "GRANT VIEW DEFINITION ON DATABASE::[{}] TO [{writer}]",
            setting("ARC_TEST_DATABASE")
        ),
        &format!("ALTER ROLE db_owner ADD MEMBER [{writer}]"),
        &format!("DENY VIEW DEFINITION ON dbo.{child_tbl} TO [{writer}]"),
    ]);
    let refused_denied = limited.run_fails_plain();
    assert!(
        refused_denied.contains("VIEW DEFINITION"),
        "{refused_denied}"
    );
    assert_eq!(
        server.query(&format!("SELECT COUNT(*) FROM dbo.{parent_tbl}")),
        "1",
        "parent row must remain untouched"
    );
    assert_eq!(
        server.query(&format!("SELECT COUNT(*) FROM dbo.{child_tbl}")),
        "1",
        "cascade child row must remain untouched under db_owner + DENY VIEW DEFINITION"
    );
    server.execute(&[
        &format!("REVOKE VIEW DEFINITION ON dbo.{child_tbl} FROM [{writer}]"),
        &format!("ALTER ROLE db_owner DROP MEMBER [{writer}]"),
        &format!("DENY CONTROL ON dbo.{child_tbl} TO [{writer}]"),
    ]);
    let refused_control = limited.run_fails_plain();
    assert!(
        refused_control.contains("VIEW DEFINITION"),
        "{refused_control}"
    );
    assert_eq!(
        server.query(&format!("SELECT COUNT(*) FROM dbo.{parent_tbl}")),
        "1",
        "parent row must remain untouched under DENY CONTROL"
    );
    assert_eq!(
        server.query(&format!("SELECT COUNT(*) FROM dbo.{child_tbl}")),
        "1",
        "cascade child row must remain untouched under DENY CONTROL"
    );
    limited.write(
        "arcform.yaml",
        &sends_to(
            &server,
            &format!("dbo.{parent_tbl}"),
            "      mode: add_new\n      key: [id]\n      existing: true\n",
        ),
    );
    limited.arc(&["run"]);
    assert_eq!(
        server.query(&format!(
            "SELECT id, name FROM dbo.{parent_tbl} ORDER BY id"
        )),
        "1,keep\n2,new"
    );
    server.execute(&[
        &format!("DROP TABLE dbo.{child_tbl}"),
        &format!("DROP TABLE dbo.{parent_tbl}"),
        &format!("DROP USER [{writer}]"),
        &format!("DROP LOGIN [{writer}]"),
    ]);

    // Case-insensitive and fixed-width padded keys under SQL Server's column collation:
    // duplicates under CI/padding are refused, and matching keys are recognised as already present.
    let ci_tbl = unique("ci_keys");
    server.execute(&[
        &format!(
            "CREATE TABLE dbo.{ci_tbl} (\
             region NVARCHAR(50) COLLATE SQL_Latin1_General_CP1_CI_AS PRIMARY KEY, \
             code CHAR(10) COLLATE SQL_Latin1_General_CP1_CI_AS NOT NULL, \
             amount INT NOT NULL)"
        ),
        &format!("INSERT INTO dbo.{ci_tbl} VALUES (N'north', 'AB', 10)"),
    ]);
    let ci = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{ci_tbl}"),
        "      mode: add_new\n      key: [region, code]\n      existing: true\n",
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    ci.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES ('North', 'ab', 1), ('north   ', 'AB   ', 2)) AS t(region, code, amount);\n",
    );
    let dup_err = ci.run_fails_plain();
    assert!(dup_err.contains("appear more than once"), "{dup_err}");

    ci.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES ('North', 'ab   ', 99), ('South', 'CD', 20)) AS t(region, code, amount);\n",
    );
    ci.arc(&["run"]);
    assert_eq!(
        server.query(&format!(
            "SELECT region, RTRIM(code), amount FROM dbo.{ci_tbl} ORDER BY region"
        )),
        "north,AB,10\nSouth,CD,20"
    );
    // Running again adds 0 rows.
    ci.arc(&["run"]);
    let ci_newest = std::fs::read_dir(ci.path("build/.arcform/runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .max()
        .expect("a run log");
    let ci_log: Value = serde_json::from_slice(&std::fs::read(ci_newest).unwrap()).unwrap();
    let ci_report = one(&ci_log["steps"], "name", "send")["report"].clone();
    assert_eq!(ci_report["inserted"], 0, "{ci_report}");
    assert_eq!(ci_report["already_present"], 2, "{ci_report}");
    server.execute(&[&format!("DROP TABLE dbo.{ci_tbl}")]);

    // System-versioned temporal table: `GENERATED ALWAYS AS ROW START`/`END` period
    // columns fill themselves and may be omitted by the step.
    let temporal = unique("temporal");
    server.execute(&[&format!(
        "CREATE TABLE dbo.{temporal} (\
         id INT PRIMARY KEY, \
         amount INT NOT NULL, \
         valid_from DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL, \
         valid_to DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL, \
         PERIOD FOR SYSTEM_TIME (valid_from, valid_to)\
         ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.{temporal}_history))"
    )]);
    let temp_p = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{temporal}"),
        "      mode: replace\n      existing: true\n",
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    temp_p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES (1, 100), (2, 200)) AS t(id, amount);\n",
    );
    temp_p.arc(&["run"]);
    assert_eq!(
        server.query(&format!(
            "SELECT id, amount FROM dbo.{temporal} ORDER BY id"
        )),
        "1,100\n2,200"
    );
    server.execute(&[
        &format!("ALTER TABLE dbo.{temporal} SET (SYSTEM_VERSIONING = OFF)"),
        &format!("DROP TABLE dbo.{temporal}"),
        &format!("DROP TABLE dbo.{temporal}_history"),
    ]);

    // Composite key pairing a text column with TIMESTAMPTZ: creates the table on the
    // first run and adds 0 rows on the second run.
    let tz_tbl = unique("tz_key");
    let tz_p = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{tz_tbl}"),
        "      mode: add_new\n      key: [region, seen]\n",
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    tz_p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES \
           ('north', TIMESTAMPTZ '2026-03-01 12:30:00.123456+00', 10), \
           ('south', TIMESTAMPTZ '2026-03-01 23:59:59+10', 20)) \
         AS t(region, seen, amount);\n",
    );
    tz_p.arc(&["run"]);
    tz_p.arc(&["run"]);
    let tz_newest = std::fs::read_dir(tz_p.path("build/.arcform/runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .max()
        .expect("a run log");
    let tz_log: Value = serde_json::from_slice(&std::fs::read(tz_newest).unwrap()).unwrap();
    let tz_report = one(&tz_log["steps"], "name", "send")["report"].clone();
    assert_eq!(tz_report["inserted"], 0, "{tz_report}");
    assert_eq!(tz_report["already_present"], 2, "{tz_report}");
    server.execute(&[&format!("DROP TABLE dbo.{tz_tbl}")]);

    // Existing table with a legacy `datetime` key paired with an integer (no text column),
    // where the step holds microsecond timestamps: rounds through `datetime2` to match
    // stored `datetime` ticks on repeat runs.
    let dt_tbl = unique("dt_key");
    server.execute(&[&format!(
        "CREATE TABLE dbo.{dt_tbl} (id INT NOT NULL, seen DATETIME NOT NULL, amount INT NOT NULL)"
    )]);
    let dt_p = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{dt_tbl}"),
        "      mode: add_new\n      key: [id, seen]\n      existing: true\n",
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    dt_p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES \
           (1, TIMESTAMP '2026-03-01 12:30:00.123456', 10)) \
         AS t(id, seen, amount);\n",
    );
    dt_p.arc(&["run"]);
    dt_p.arc(&["run"]);
    let dt_newest = std::fs::read_dir(dt_p.path("build/.arcform/runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .max()
        .expect("a run log");
    let dt_log: Value = serde_json::from_slice(&std::fs::read(dt_newest).unwrap()).unwrap();
    let dt_report = one(&dt_log["steps"], "name", "send")["report"].clone();
    assert_eq!(dt_report["inserted"], 0, "{dt_report}");
    assert_eq!(dt_report["already_present"], 1, "{dt_report}");
    server.execute(&[&format!("DROP TABLE dbo.{dt_tbl}")]);

    // User-defined alias type (`CREATE TYPE ... FROM nvarchar(50)`): `describe` reports
    // `as_text: false` and `add_new` keyed on that alias adds only new rows.
    let alias_ty = unique("region_name");
    let alias_tbl = unique("alias_key");
    server.execute(&[
        &format!("CREATE TYPE dbo.{alias_ty} FROM NVARCHAR(50) NOT NULL"),
        &format!(
            "CREATE TABLE dbo.{alias_tbl} (region dbo.{alias_ty} PRIMARY KEY, amount INT NOT NULL)"
        ),
        &format!("INSERT INTO dbo.{alias_tbl} VALUES (N'north', 10)"),
    ]);
    let alias_desc = server.arc(&["describe", &format!("dbo.{alias_tbl}")]);
    assert_eq!(
        one(&alias_desc["columns"], "name", "region")["as_text"],
        false,
        "{alias_desc:#}"
    );
    let alias_p = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{alias_tbl}"),
        "      mode: add_new\n      key: [region]\n      existing: true\n",
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    alias_p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES ('North', 99), ('South', 20)) AS t(region, amount);\n",
    );
    alias_p.arc(&["run"]);
    assert_eq!(
        server.query(&format!(
            "SELECT region, amount FROM dbo.{alias_tbl} ORDER BY region"
        )),
        "north,10\nSouth,20"
    );
    server.execute(&[
        &format!("DROP TABLE dbo.{alias_tbl}"),
        &format!("DROP TYPE dbo.{alias_ty}"),
    ]);

    // Legacy `ntext` key column: `NOT EXISTS` casts destination column to `nvarchar(max)`
    // so SQL Server accepts `=`, and a repeat run adds 0 rows.
    let ntext_tbl = unique("ntext_key");
    server.execute(&[
        &format!("CREATE TABLE dbo.{ntext_tbl} (region NTEXT NOT NULL, amount INT NOT NULL)"),
        &format!("INSERT INTO dbo.{ntext_tbl} VALUES (N'north', 10)"),
    ]);
    let ntext_p = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{ntext_tbl}"),
        "      mode: add_new\n      key: [region]\n      existing: true\n",
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    ntext_p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS \
         SELECT * FROM (VALUES ('North', 99), ('South', 20)) AS t(region, amount);\n",
    );
    ntext_p.arc(&["run"]);
    ntext_p.arc(&["run"]);
    assert_eq!(
        server.query(&format!(
            "SELECT CAST(region AS NVARCHAR(50)) AS r, amount FROM dbo.{ntext_tbl} \
             ORDER BY CAST(region AS NVARCHAR(50))"
        )),
        "north,10\nSouth,20"
    );
    server.execute(&[&format!("DROP TABLE dbo.{ntext_tbl}")]);

    // Fixed-width `binary(8)` key: SQL Server zero-pads short values on storage, so a
    // repeat run with a 1-byte blob key reports 0 inserted and 1 already present.
    let bin_tbl = unique("bin_key");
    server.execute(&[&format!(
        "CREATE TABLE dbo.{bin_tbl} (k BINARY(8) PRIMARY KEY, amount INT NOT NULL)"
    )]);
    let bin_p = Protocol::new(&sends_to(
        &server,
        &format!("dbo.{bin_tbl}"),
        "      mode: add_new\n      key: [k]\n      existing: true\n",
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    bin_p.write(
        "summary.sql",
        "CREATE OR REPLACE TABLE region_summary AS SELECT '\\x01'::BLOB AS k, 42 AS amount;\n",
    );
    bin_p.arc(&["run"]);
    bin_p.arc(&["run"]);
    let bin_newest = std::fs::read_dir(bin_p.path("build/.arcform/runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .max()
        .expect("a run log");
    let bin_log: Value = serde_json::from_slice(&std::fs::read(bin_newest).unwrap()).unwrap();
    let bin_report = one(&bin_log["steps"], "name", "send")["report"].clone();
    assert_eq!(bin_report["inserted"], 0, "{bin_report}");
    assert_eq!(bin_report["already_present"], 1, "{bin_report}");
    server.execute(&[&format!("DROP TABLE dbo.{bin_tbl}")]);
}

// ---------------------------------------------------------------------------------------
// An S3-compatible store
// ---------------------------------------------------------------------------------------

/// `ducklake_write@1` publishes a lake into the bucket twice, so its catalogue is created
/// only if absent and then replaced only if unchanged, and each publish's readable copy is
/// read back by `opendal_fetch@1`. `arc storage ls` then lists what landed.
#[test]
#[ignore = "needs an S3-compatible store and --features opendal: scripts/test-services.sh up"]
fn s3_takes_a_lake_and_gives_back_its_objects() {
    let endpoint = format!("http://{}", address("S3"));
    let bucket = setting("ARC_TEST_S3_BUCKET");
    let password = setting("ARC_TEST_PASSWORD");
    let prefix = unique("lake");
    let credential = "type: s3
        env:
          key_id: ARC_LIVE_S3_KEY_ID
          secret: ARC_LIVE_S3_SECRET
          region: ARC_LIVE_S3_REGION
          endpoint: ARC_LIVE_S3_ENDPOINT";
    let p = Protocol::new(&format!(
        "name: live
steps:
  - name: codes
    sql: codes.sql
  - name: publish
    op: ducklake_write@1
    with:
      public_base: {endpoint}/{bucket}/
      catalog: {prefix}/catalog/test.ducklake
      data_path: {prefix}/data/
      runs: {prefix}/runs/
      local_catalog: build/lake/test.ducklake
      tables:
        - table: demo.codes
          from: build/codes.parquet
          descriptor: codes.datapackage.json
          readable_copy: {prefix}/demo/codes.parquet
      credential:
        bucket: {bucket}
        {credential}
  - name: fetch
    op: opendal_fetch@1
    depends_on: [codes.sql]
    with:
      from: s3://{bucket}/{prefix}/demo/codes.parquet
      to: build/fetched.parquet
      credential:
        {credential}
  - name: fetched
    sql: fetched.sql
"
    ))
    .env("ARC_LIVE_S3_KEY_ID", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_S3_SECRET", &password)
    .env("ARC_LIVE_S3_REGION", "us-east-1")
    .env("ARC_LIVE_S3_ENDPOINT", &endpoint);
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/lake/protocol/codes.datapackage.json"),
        p.path("codes.datapackage.json"),
    )
    .unwrap();
    p.write(
        "fetched.sql",
        "CREATE OR REPLACE TABLE fetched AS SELECT * FROM read_parquet('build/fetched.parquet');\n",
    );

    for label in ["first", "second"] {
        // 50 rows are past DuckLake's inlining limit, so the publish writes data files.
        p.write(
            "codes.sql",
            &format!(
                "COPY (SELECT printf('c%03d', range) AS code, '{label} ' || range AS label FROM range(50) ORDER BY code) TO 'build/codes.parquet' (FORMAT parquet);\n"
            ),
        );
        p.arc(&["run", "--publish"]);
        assert_eq!(
            p.rows("SELECT count(*), min(label) FROM fetched"),
            json!([[50, format!("{label} 0")]])
        );
    }
    assert!(
        !p.run_logs().contains(&password),
        "the secret is in a run log"
    );

    let listed = |folder: &str| -> Vec<String> {
        let answer: Value = serde_json::from_str(
            &p.arc(&[
                "storage",
                "ls",
                &format!("s3://{bucket}/{prefix}/{folder}"),
                "--credential-json",
                &json!({"type": "s3", "endpoint": endpoint, "region": "us-east-1",
                "env": {"key_id": "ARC_LIVE_S3_KEY_ID", "secret": "ARC_LIVE_S3_SECRET"}})
                .to_string(),
                "--json",
            ]),
        )
        .unwrap();
        answer["entries"]
            .as_array()
            .unwrap_or_else(|| panic!("{answer}"))
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(listed("demo/"), ["codes.parquet"]);
    assert_eq!(listed("runs/").len(), 2, "one run log for each publish");
}

// ---------------------------------------------------------------------------------------
// Every store: put, list and fetch
// ---------------------------------------------------------------------------------------

/// Sends three files to `base` with `opendal_put@1`, lists them with `opendal_list@1` and
/// takes them back with `opendal_fetch@1`: a small one, an empty one in a folder of its
/// own, and one large enough to go in parts. A second run sends a changed small file over
/// the first. `credential` is the YAML of the steps' `credential:` block, and `env` what
/// its variables hold; none of the values in `secrets` may reach a run log.
fn a_store_takes_lists_and_gives_back(
    base: &str,
    credential: &str,
    env: &[(&'static str, String)],
    secrets: &[String],
) {
    let folder = format!("{base}/{}", unique("put"));
    let step = |name: &str, op: &str, from: &str, to: &str, more: &str| {
        format!(
            "  - name: {name}\n    op: {op}@1\n    with:\n      from: {from}\n      to: {to}\n{more}      credential:\n        {credential}\n"
        )
    };
    let manifest = [
        "name: live\nsteps:\n".to_string(),
        step(
            "put_people",
            "opendal_put",
            "people.csv",
            &format!("{folder}/people.csv"),
            "",
        ),
        step(
            "put_empty",
            "opendal_put",
            "empty.txt",
            &format!("{folder}/deep/er/empty.txt"),
            "",
        ),
        step(
            "put_big",
            "opendal_put",
            "big.bin",
            &format!("{folder}/big.bin"),
            "",
        ),
        step(
            "list_all",
            "opendal_list",
            &format!("{folder}/"),
            "all.parquet",
            "",
        ),
        step(
            "list_top",
            "opendal_list",
            &format!("{folder}/"),
            "top.parquet",
            "      recursive: false\n",
        ),
        step(
            "get_people",
            "opendal_fetch",
            &format!("{folder}/people.csv"),
            "back/people.csv",
            "",
        ),
        step(
            "get_empty",
            "opendal_fetch",
            &format!("{folder}/deep/er/empty.txt"),
            "back/empty.txt",
            "",
        ),
        step(
            "get_big",
            "opendal_fetch",
            &format!("{folder}/big.bin"),
            "back/big.bin",
            "",
        ),
        "  - name: listed\n    sql: listed.sql\n".to_string(),
    ]
    .concat();
    let mut p = Protocol::new(&manifest);
    for (key, value) in env {
        p = p.env(key, value);
    }
    p.write(
        "listed.sql",
        "CREATE OR REPLACE TABLE listed AS
SELECT *, uri IN (SELECT uri FROM read_parquet('top.parquet')) AS top,
  abs(epoch(last_modified) - epoch(now())) < 86400 AS recent
FROM read_parquet('all.parquet');\n",
    );
    p.write("empty.txt", "");
    // Every eight bytes differ, so a part lost, repeated or out of order shows.
    let big: Vec<u8> = (0..2_500_000u64).flat_map(u64::to_le_bytes).collect();
    std::fs::write(p.path("big.bin"), &big).unwrap();

    for people in ["id,name\n1,Ann\n", "id,name\n1,Ann\n2,Bo\n"] {
        p.write("people.csv", people);
        // An unchanged fetch step is otherwise left alone on the second run.
        p.arc(&["run", "--publish", "--force"]);
        assert_eq!(p.read("back/people.csv"), people);
        assert_eq!(p.read("back/empty.txt"), "");
        assert!(
            std::fs::read(p.path("back/big.bin")).unwrap() == big,
            "big.bin came back changed"
        );
        let row = |path: &str, name: &str, size: usize, top: bool| {
            json!([format!("{folder}/{path}"), name, size, top, true])
        };
        assert_eq!(
            p.rows("SELECT uri, name, size, top, recent FROM listed ORDER BY uri"),
            json!([
                row("big.bin", "big.bin", big.len(), true),
                row("deep/er/empty.txt", "empty.txt", 0, false),
                row("people.csv", "people.csv", people.len(), true),
            ])
        );
    }
    let logs = p.run_logs();
    for secret in secrets {
        assert!(!logs.contains(secret), "a secret is in a run log");
    }

    // A mistyped folder must not look like an empty one. A bucket has no folders to miss.
    let mut missing = Protocol::new(&format!(
        "name: live\nsteps:\n{}",
        step(
            "list_missing",
            "opendal_list",
            &format!("{folder}/nowhere/"),
            "missing.parquet",
            "",
        )
    ));
    for (key, value) in env {
        missing = missing.env(key, value);
    }
    if base.starts_with("s3://") || base.starts_with("azblob://") {
        missing.arc(&["run", "--publish"]);
        assert!(missing.path("missing.parquet").exists());

        // There a path is the start of a key, which need not end at a `/`.
        let mut starting = Protocol::new(&format!(
            "name: live\nsteps:\n{}{}  - name: listed\n    sql: listed.sql\n",
            step(
                "list_pe",
                "opendal_list",
                &format!("{folder}/pe"),
                "pe.parquet",
                ""
            ),
            step(
                "list_de",
                "opendal_list",
                &format!("{folder}/de"),
                "de.parquet",
                "      recursive: false\n",
            ),
        ));
        for (key, value) in env {
            starting = starting.env(key, value);
        }
        starting.write(
            "listed.sql",
            "CREATE OR REPLACE TABLE listed AS
SELECT 'pe' AS start, name FROM read_parquet('pe.parquet')
UNION ALL SELECT 'de', name FROM read_parquet('de.parquet');\n",
        );
        starting.arc(&["run", "--publish"]);
        // `deep/` starts so too, and what it holds is below it.
        assert_eq!(
            starting.rows("SELECT start, name FROM listed"),
            json!([["pe", "people.csv"]])
        );
    } else {
        let said = missing.run_fails();
        assert!(said.contains("nowhere"), "{said}");
        assert!(!missing.path("missing.parquet").exists());
    }
}

#[test]
#[ignore = "needs an S3-compatible store and --features opendal: scripts/test-services.sh up"]
fn s3_takes_lists_and_gives_back() {
    let password = setting("ARC_TEST_PASSWORD");
    a_store_takes_lists_and_gives_back(
        &format!("s3://{}", setting("ARC_TEST_S3_BUCKET")),
        "{ type: s3, env: { key_id: ARC_LIVE_ID, secret: ARC_LIVE_SECRET, region: ARC_LIVE_REGION, endpoint: ARC_LIVE_ENDPOINT } }",
        &[
            ("ARC_LIVE_ID", setting("ARC_TEST_USER")),
            ("ARC_LIVE_SECRET", password.clone()),
            ("ARC_LIVE_REGION", "us-east-1".to_string()),
            ("ARC_LIVE_ENDPOINT", format!("http://{}", address("S3"))),
        ],
        &[password],
    );
}

#[test]
#[ignore = "needs Azurite and --features opendal: scripts/test-services.sh up"]
fn azure_takes_lists_and_gives_back() {
    let key = setting("ARC_TEST_AZURE_KEY");
    let account = setting("ARC_TEST_USER");
    a_store_takes_lists_and_gives_back(
        &format!("azblob://{}", setting("ARC_TEST_AZURE_CONTAINER")),
        "{ type: azure, env: { account_name: ARC_LIVE_ACCOUNT, account_key: ARC_LIVE_KEY, endpoint: ARC_LIVE_ENDPOINT } }",
        &[
            (
                "ARC_LIVE_ENDPOINT",
                format!("http://{}/{account}", address("AZURE")),
            ),
            ("ARC_LIVE_ACCOUNT", account),
            ("ARC_LIVE_KEY", key.clone()),
        ],
        &[key],
    );
}

#[test]
#[ignore = "needs HDFS and --features opendal: scripts/test-services.sh up"]
fn hdfs_takes_lists_and_gives_back() {
    a_store_takes_lists_and_gives_back(
        &format!("webhdfs://{}", address("HDFS")),
        "{ type: webhdfs, env: { username: ARC_LIVE_USER } }",
        &[("ARC_LIVE_USER", setting("ARC_TEST_USER"))],
        &[],
    );
}

#[test]
#[ignore = "needs an FTP server and --features opendal: scripts/test-services.sh up"]
fn ftp_takes_lists_and_gives_back() {
    let (user, password) = (setting("ARC_TEST_USER"), setting("ARC_TEST_PASSWORD"));
    a_store_takes_lists_and_gives_back(
        &format!("ftp://{}/home/{user}", address("FTP")),
        "{ type: ftp, env: { username: ARC_LIVE_USER, password: ARC_LIVE_PASSWORD } }",
        &[
            ("ARC_LIVE_USER", user),
            ("ARC_LIVE_PASSWORD", password.clone()),
        ],
        &[password],
    );
}

/// The SFTP server's keys, as lines of `known_hosts`.
fn sftp_host_keys() -> String {
    let at = address("SFTP");
    let (host, port) = at.split_once(':').unwrap();
    let out = Command::new("ssh-keyscan")
        .args(["-p", port, host])
        .output()
        .expect("spawn ssh-keyscan");
    let keys = String::from_utf8(out.stdout).unwrap();
    assert!(
        keys.contains("ssh-ed25519"),
        "ssh-keyscan found no key: {keys}"
    );
    keys
}

/// The fingerprint `ssh-keygen` gives the server's key of `kind`. arc prefers `ssh-ed25519`.
fn sftp_fingerprint(kind: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    let keys = sftp_host_keys();
    let line = keys.lines().find(|l| l.contains(kind)).unwrap();
    std::fs::write(&key, format!("{line}\n")).unwrap();
    let out = Command::new("ssh-keygen")
        .arg("-lf")
        .arg(&key)
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    said.split(' ')
        .nth(1)
        .unwrap_or_else(|| panic!("{said}"))
        .to_string()
}

#[test]
#[ignore = "needs an SFTP server and --features opendal: scripts/test-services.sh up"]
fn sftp_takes_lists_and_gives_back() {
    let (user, password) = (setting("ARC_TEST_USER"), setting("ARC_TEST_PASSWORD"));
    a_store_takes_lists_and_gives_back(
        &format!("sftp://{}/home/{user}", address("SFTP")),
        &format!(
            "{{ type: sftp, host_key: \"{}\", env: {{ username: ARC_LIVE_USER, password: ARC_LIVE_PASSWORD }} }}",
            sftp_fingerprint("ssh-ed25519")
        ),
        &[
            ("ARC_LIVE_USER", user),
            ("ARC_LIVE_PASSWORD", password.clone()),
        ],
        &[password],
    );
}

/// A Protocol of one step, which sends `a.txt` to `to` on the SFTP server, with a home
/// folder of its own to hold `known_hosts`.
fn sends_by_sftp(to: &str, credential: &str, known_hosts: &str) -> Protocol {
    let p = Protocol::new(&format!(
        "name: live\nsteps:\n  - name: send\n    op: opendal_put@1\n    with:\n      from: a.txt\n      to: sftp://{}/home/{}/{to}\n      credential: {credential}\n",
        address("SFTP"),
        setting("ARC_TEST_USER"),
    ));
    p.write("a.txt", "hello");
    p.write("home/.ssh/known_hosts", known_hosts);
    let home = p.path("home").display().to_string();
    p.env("HOME", home)
        .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
        .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"))
}

const SFTP_PASSWORD: &str =
    "{ type: sftp, env: { username: ARC_LIVE_USER, password: ARC_LIVE_PASSWORD } }";

/// A server is trusted by its line in `known_hosts`, and a private key signs in: the first
/// step's password installs the public key, and the second Protocol uses the private one.
#[test]
#[ignore = "needs an SFTP server and --features opendal: scripts/test-services.sh up"]
fn sftp_signs_in_with_a_key_to_a_known_host() {
    let known = sftp_host_keys();
    let install = sends_by_sftp(".ssh/authorized_keys", SFTP_PASSWORD, &known);
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "open sesame", "-f"])
        .arg(install.path("key"))
        .status()
        .expect("spawn ssh-keygen");
    assert!(made.success());
    install.write("a.txt", &install.read("key.pub"));
    install.arc(&["run", "--publish"]);

    let with_key = |passphrase: &str| {
        sends_by_sftp(
            &unique("by_key"),
            "{ type: sftp, env: { username: ARC_LIVE_USER, private_key_path: ARC_LIVE_KEY, passphrase: ARC_LIVE_PASSPHRASE } }",
            &known,
        )
        .env("ARC_LIVE_KEY", install.path("key").display().to_string())
        .env("ARC_LIVE_PASSPHRASE", passphrase)
    };
    with_key("open sesame").arc(&["run", "--publish"]);
    let said = with_key("open barley").run_fails();
    assert!(said.contains("passphrase is wrong"), "{said}");
    assert!(!said.contains("open barley"), "{said}");
}

/// Nothing is sent, a password least of all, to a server that is not the one meant. The
/// refusal gives the fingerprint offered, as `ssh-keygen` writes it, to check and set.
#[test]
#[ignore = "needs an SFTP server and --features opendal: scripts/test-services.sh up"]
fn sftp_refuses_a_server_it_does_not_know() {
    let to = unique("refused");
    let fingerprint = sftp_fingerprint("ssh-ed25519");
    let said = sends_by_sftp(&to, SFTP_PASSWORD, "").run_fails();
    assert!(said.contains("not in ~/.ssh/known_hosts"), "{said}");
    assert!(said.contains(&fingerprint), "{said}");

    let other = format!("SHA256:{}", "A".repeat(43));
    let pinned = SFTP_PASSWORD.replace("sftp,", &format!("sftp, host_key: \"{other}\","));
    let said = sends_by_sftp(&to, &pinned, &sftp_host_keys()).run_fails();
    assert!(
        said.contains(&fingerprint) && said.contains(&other),
        "{said}"
    );

    // A record of another of the server's keys does not get in the way of the one pinned,
    // and a record of the one pinned has the server offer it.
    let rsa: String = sftp_host_keys()
        .lines()
        .filter(|l| l.contains("ssh-rsa"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(!rsa.is_empty(), "the server has no RSA key to record");
    for pin in [fingerprint, sftp_fingerprint("ssh-rsa")] {
        let pinned = SFTP_PASSWORD.replace("sftp,", &format!("sftp, host_key: \"{pin}\","));
        sends_by_sftp(&to, &pinned, &rsa).arc(&["run", "--publish"]);
    }
}

// ---------------------------------------------------------------------------------------
// File servers, from a command
// ---------------------------------------------------------------------------------------

/// A Protocol whose first step sends `sent.csv` to a file server and fetches it back as
/// `fetched.csv` with `command`, which calls `tool`, and whose second loads what came back.
fn a_file_goes_and_comes_back(
    tool: &str,
    command: &str,
    files: &[(&str, &str)],
    executable: Option<&str>,
) {
    let p = Protocol::new(&format!(
        "name: live
steps:
  - name: exchange
    command: {command}
    depends_on: [sent.csv]
    produces: [fetched.csv]
    preconditions:
      - tool: {{ name: {tool}, contents: true }}
  - name: fetched
    sql: fetched.sql
",
        command = json!(command)
    ))
    .env("ARC_LIVE_USER", setting("ARC_TEST_USER"))
    .env("ARC_LIVE_PASSWORD", setting("ARC_TEST_PASSWORD"));
    p.write("sent.csv", "id,name\n1,Ann\n2,Bo\n");
    p.write(
        "fetched.sql",
        "CREATE OR REPLACE TABLE fetched AS SELECT * FROM read_csv('fetched.csv');\n",
    );
    for (path, text) in files {
        p.write(path, text);
    }
    #[cfg(unix)]
    if let Some(program) = executable {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p.path(program), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    p.arc(&["run"]);
    assert_eq!(p.read("fetched.csv"), p.read("sent.csv"));
    assert_eq!(
        p.rows("SELECT id, name FROM fetched ORDER BY id"),
        json!([[1, "Ann"], [2, "Bo"]])
    );
}

#[test]
#[ignore = "needs an FTP server: scripts/test-services.sh up"]
fn ftp_takes_a_file_and_gives_it_back() {
    let url = format!("ftp://{}/{}.csv", address("FTP"), unique("people"));
    let curl = "curl --silent --show-error --fail --max-time 30 --user \"$ARC_LIVE_USER:$ARC_LIVE_PASSWORD\"";
    a_file_goes_and_comes_back(
        "curl",
        &format!("{curl} --upload-file sent.csv {url} && {curl} --output fetched.csv {url}"),
        &[],
        None,
    );
}

// OpenSSH's own client, as the curl macOS ships has no SFTP. It takes a password only from
// a terminal or the program SSH_ASKPASS names, and `-b` turns passwords off unless
// BatchMode is set before it.
#[test]
#[ignore = "needs an SFTP server: scripts/test-services.sh up"]
fn sftp_takes_a_file_and_gives_it_back() {
    let at = address("SFTP");
    let (host, port) = at.split_once(':').unwrap();
    let name = format!("{}.csv", unique("people"));
    a_file_goes_and_comes_back(
        "sftp",
        &format!(
            "SSH_ASKPASS=./askpass.sh SSH_ASKPASS_REQUIRE=force sftp -q -F none -P {port} \
             -o BatchMode=no -o PreferredAuthentications=password -o NumberOfPasswordPrompts=1 \
             -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 \
             -b exchange.sftp \"$ARC_LIVE_USER@{host}\""
        ),
        &[
            ("askpass.sh", "#!/bin/sh\necho \"$ARC_LIVE_PASSWORD\"\n"),
            (
                "exchange.sftp",
                &format!("put sent.csv {name}\nget {name} fetched.csv\n"),
            ),
        ],
        Some("askpass.sh"),
    );
}

// ---------------------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------------------

/// The echo server answers with the request it received, so this reads what `http_fetch@1`
/// put on the wire: the query, a plain header and a header holding a secret.
#[test]
#[ignore = "needs an HTTP echo server: scripts/test-services.sh up"]
fn http_fetch_sends_its_query_and_headers() {
    let secret = "live-secret-7c1d";
    let p = Protocol::new(&format!(
        "name: live
steps:
  - name: echo
    op: http_fetch@1
    with:
      url: http://{}/anything/orders?page=2
      out: echo.json
      headers:
        X-Arc-Test: plain
      headers_env:
        Authorization: {{ env: ARC_LIVE_TOKEN, prefix: \"Bearer \" }}
",
        address("HTTP")
    ))
    .env("ARC_LIVE_TOKEN", secret);

    p.arc(&["run"]);
    let echo: Value = serde_json::from_str(&p.read("echo.json")).unwrap();
    assert_eq!(echo["method"], "GET", "{echo}");
    assert_eq!(echo["args"], json!({"page": ["2"]}), "{echo}");
    assert_eq!(echo["headers"]["X-Arc-Test"], json!(["plain"]), "{echo}");
    assert_eq!(
        echo["headers"]["Authorization"],
        json!([format!("Bearer {secret}")]),
        "{echo}"
    );
    assert!(
        !p.run_logs().contains(secret),
        "the token is in the run log"
    );
}

/// The echo server returns the method, headers and body a `POST` arrived with.
#[test]
#[ignore = "needs an HTTP echo server: scripts/test-services.sh up"]
fn http_fetch_posts_a_body_and_keeps_the_reply() {
    const ENVELOPE_BASE64: &str =
        "PEVudmVsb3BlPjxCb2R5PjxHZXRQcmljZSBpdGVtPSJhbGUiLz48L0JvZHk-PC9FbnZlbG9wZT4=";
    let envelope = "<Envelope><Body><GetPrice item=\"ale\"/></Body></Envelope>";
    let at = address("HTTP");
    let p = Protocol::new(&format!(
        "name: live
steps:
  - name: inline
    op: http_fetch@1
    with:
      url: http://{at}/post
      out: inline.json
      method: POST
      headers: {{ Content-Type: text/xml, SOAPAction: GetPrice }}
      body: '{envelope}'
  - name: from_file
    op: http_fetch@1
    with:
      url: http://{at}/put
      out: from_file.json
      method: PUT
      headers: {{ Content-Type: application/json }}
      body_file: ask.json
"
    ));
    p.write("ask.json", r#"{"page": 2}"#);
    p.arc(&["run"]);

    let reply = |file: &str| -> Value { serde_json::from_str(&p.read(file)).unwrap() };
    let inline = reply("inline.json");
    assert_eq!(inline["method"], "POST", "{inline}");
    assert_eq!(
        inline["headers"]["Soapaction"],
        json!(["GetPrice"]),
        "{inline}"
    );
    // The server gives back a body that is not a form, JSON or plain text in base64.
    let sent = format!("data:text/xml;base64,{ENVELOPE_BASE64}");
    assert_eq!(inline["data"], sent, "{inline}");
    let from_file = reply("from_file.json");
    assert_eq!(from_file["method"], "PUT", "{from_file}");
    assert_eq!(from_file["json"], json!({"page": 2}), "{from_file}");
}

/// A page and an XML document are fetched, and `read-elements` makes a table of each.
#[test]
#[ignore = "needs an HTTP echo server and DuckDB's webbed extension: scripts/test-services.sh up"]
fn elements_are_read_from_a_fetched_page_and_document() {
    let at = address("HTTP");
    let p = Protocol::new(&format!(
        "name: live
steps:
  - name: page
    op: http_fetch@1
    with: {{ url: \"http://{at}/html\", out: page.html }}
  - name: slideshow
    op: http_fetch@1
    with: {{ url: \"http://{at}/xml\", out: slideshow.xml }}
"
    ));
    let record = |name: &str, path: &str, format: &str, rows: &str, fields: Value| {
        p.arc(&[
            "operation",
            "record",
            "read-elements",
            "--name",
            name,
            "--arg",
            &format!("path={path}"),
            "--arg",
            &format!("format={format}"),
            "--arg",
            &format!("rows={rows}"),
            "--arg",
            &format!("fields={fields}"),
        ]);
    };
    record(
        "headings",
        "page.html",
        "html",
        "//h1",
        json!([{"name": "heading", "path": "."}]),
    );
    record(
        "slides",
        "slideshow.xml",
        "xml",
        "//slide",
        json!([{"name": "title", "path": "title"}, {"name": "kind", "path": "@type"}]),
    );
    p.arc(&["run"]);
    assert_eq!(
        p.rows("SELECT heading FROM headings"),
        json!([["Herman Melville - Moby-Dick"]])
    );
    assert_eq!(
        p.rows("SELECT title, kind FROM slides"),
        json!([["Wake up to WonderWidgets!", "all"], ["Overview", "all"]])
    );
}

/// Helper talking to either `arc-test-mongodb` (standalone) or `arc-test-mongodb-rs`
/// (one-member replica set) directly via `mongosh` in Docker for test setup and assertions.
struct MongoTestServer {
    container: &'static str,
    host: String,
    port: u16,
    database: String,
    user: String,
    password: String,
    replica_set: Option<String>,
    container_port: u16,
}

impl MongoTestServer {
    fn standalone() -> Self {
        let _ = address("MONGODB");
        Self {
            container: "arc-test-mongodb",
            host: setting("ARC_TEST_HOST"),
            port: setting("ARC_TEST_MONGODB_PORT").parse().unwrap(),
            database: setting("ARC_TEST_DATABASE"),
            user: setting("ARC_TEST_USER"),
            password: setting("ARC_TEST_PASSWORD"),
            replica_set: None,
            container_port: 27017,
        }
    }

    fn replica_set() -> Self {
        let _ = address("MONGODB_RS");
        let port: u16 = setting("ARC_TEST_MONGODB_RS_PORT").parse().unwrap();
        Self {
            container: "arc-test-mongodb-rs",
            host: setting("ARC_TEST_HOST"),
            port,
            database: setting("ARC_TEST_DATABASE"),
            user: setting("ARC_TEST_USER"),
            password: setting("ARC_TEST_PASSWORD"),
            replica_set: Some(setting("ARC_TEST_MONGODB_RS_NAME")),
            container_port: port,
        }
    }

    fn eval(&self, js: &str) -> String {
        let out = Command::new("docker")
            .args([
                "exec",
                self.container,
                "mongosh",
                "--quiet",
                "--host",
                "127.0.0.1",
                "--port",
                &self.container_port.to_string(),
                "--username",
                &self.user,
                "--password",
                &self.password,
                "--authenticationDatabase",
                "admin",
                &self.database,
                "--eval",
                js,
            ])
            .output()
            .expect("run docker exec mongosh");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "mongosh failed on {}:\nstdout:\n{stdout}\nstderr:\n{}",
            self.container,
            String::from_utf8_lossy(&out.stderr)
        );
        stdout.trim().to_string()
    }

    fn connection_yaml(&self, alias: &str, read_only: bool) -> String {
        let mut yaml = format!(
            "  {alias}:\n    type: mongodb\n    host: {}\n    port: {}\n    database: {}\n    \
             read_only: {read_only}\n    credentials:\n      user: MONGO_USER\n      \
             password: MONGO_PASSWORD\n",
            self.host, self.port, self.database
        );
        if let Some(rs) = &self.replica_set {
            yaml.push_str(&format!("    options:\n      replica_set: {rs}\n"));
        }
        yaml
    }

    fn connection_json(&self) -> String {
        let mut obj = json!({
            "type": "mongodb",
            "host": self.host,
            "port": self.port,
            "database": self.database,
            "credentials": {
                "user": "MONGO_USER",
                "password": "MONGO_PASSWORD",
            },
        });
        if let Some(rs) = &self.replica_set {
            obj["options"] = json!({ "replica_set": rs });
        }
        obj.to_string()
    }

    fn attach_env(&self, p: Protocol) -> Protocol {
        p.env("MONGO_USER", &self.user)
            .env("MONGO_PASSWORD", &self.password)
    }

    fn drop(&self, collection: &str) {
        let _ = self.eval(&format!("db.getCollection({collection:?}).drop();"));
    }
}

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn mongodb_is_browsed_and_read_with_nesting_kept() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let server = MongoTestServer::standalone();
    let coll = unique("mongo_browse");
    server.eval(&format!(
        "db.getCollection({coll:?}).insertMany([\
           {{ sku: 'A', total: 10, date_text: '2026-01-15', created: ISODate('2026-01-15T00:00:00Z'), customer: {{ name: 'Ann', city: 'Sydney' }}, tags: ['vip', 'early'], score: 42 }},\
           {{ sku: 'B', total: 50, date_text: '2026-06-20', created: ISODate('2026-06-20T00:00:00Z'), customer: {{ name: 'Bo', city: 'Melbourne' }}, tags: ['new'], score: 'pending' }}\
         ]);"
    ));

    let p = server.attach_env(Protocol::new(&format!(
        "name: mongo_browse_read\nconnections:\n{}steps:\n  \
         - name: read_all\n    op: mongodb_read@1\n    with:\n      connection: docs\n      \
           collection: {coll}\n      output: all_orders\n  \
         - name: read_fields\n    op: mongodb_read@1\n    with:\n      connection: docs\n      \
           collection: {coll}\n      output: projected\n      fields: [sku, customer]\n  \
         - name: read_pipe\n    op: mongodb_read@1\n    with:\n      connection: docs\n      \
           collection: {coll}\n      output: filtered\n      \
           pipeline: '[{{\"$sort\": {{\"total\": -1, \"sku\": 1}}}}, {{\"$limit\": 1}}, {{\"$project\": {{\"_id\": 0, \"sku\": 1, \"city\": \"$customer.city\"}}}}]'\n  \
         - name: read_extjson\n    op: mongodb_read@1\n    with:\n      connection: docs\n      \
           collection: {coll}\n      output: after_may\n      \
           pipeline: '[{{\"$match\": {{\"created\": {{\"$gte\": {{\"$date\": \"2026-05-01T00:00:00Z\"}}}}}}}}, {{\"$project\": {{\"_id\": 0, \"sku\": 1}}}}]'\n",
        server.connection_yaml("docs", true),
    )));

    // 1. One-shot CLI browse: tables, describe, sample.
    let tables: Value =
        serde_json::from_str(&p.arc(&["database", "tables", "--connection", "docs", "--json"]))
            .unwrap();
    let entry = tables["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == coll)
        .expect("collection listed");
    assert_eq!(entry["kind"], "collection");
    assert_eq!(entry["estimated_rows"], 2);
    assert_eq!(entry["columns"], json!([]));

    let described: Value = serde_json::from_str(&p.arc(&[
        "database",
        "describe",
        &coll,
        "--connection",
        "docs",
        "--json",
    ]))
    .unwrap();
    assert_eq!(described["primary_key"], json!(["_id"]));
    assert_eq!(described["transactional"], false);
    let cols = described["columns"].as_array().unwrap();
    let score_col = cols.iter().find(|c| c["name"] == "score").unwrap();
    assert_eq!(score_col["type"], "mixed");
    assert_eq!(score_col["as_text"], true);

    let sample_dir = tempfile::tempdir().unwrap();
    let sample_dir_str = sample_dir.path().to_str().unwrap();
    let sampled: Value = serde_json::from_str(&p.arc(&[
        "database",
        "sample",
        &coll,
        "--connection",
        "docs",
        "--into",
        sample_dir_str,
        "--json",
    ]))
    .unwrap();
    assert_eq!(sampled["method"], "$sample");
    assert_eq!(sampled["files"][0]["rows"], 2);

    // 2. Browsing session (`arc database serve`): tables + pipeline query + SQL refused.
    let mut serve = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(p.path(""))
        .args(["database", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc database serve");
    let mut stdin = serve.stdin.take().unwrap();
    let mut stdout = BufReader::new(serve.stdout.take().unwrap());
    let mut next_line = || -> Value {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "serve closed stdout");
        serde_json::from_str(line.trim()).unwrap()
    };
    writeln!(
        stdin,
        "{}",
        json!({
            "connections": { "docs": serde_json::from_str::<Value>(&server.connection_json()).unwrap() },
            "secrets": { "MONGO_USER": server.user, "MONGO_PASSWORD": server.password }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    assert_eq!(next_line(), json!({ "ready": true }));

    writeln!(
        stdin,
        "{}",
        json!({ "id": 1, "do": "tables", "on": "docs" })
    )
    .unwrap();
    stdin.flush().unwrap();
    let r1 = next_line();
    assert!(
        r1["ok"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == coll),
        "{r1:#}"
    );

    let serve_out = tempfile::tempdir().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "id": 2,
            "do": "query",
            "on": "docs",
            "in": "duckdb",
            "sql": "SELECT * FROM docs.orders",
            "into": serve_out.path().to_str().unwrap()
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let r2 = next_line();
    assert_eq!(r2["error"]["code"], "refused", "{r2:#}");
    assert!(
        r2["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Use a mongodb_read step"),
        "{r2:#}"
    );

    // MongoDB read-only pipeline query via `serve` (`in: "database"`), row limit, and $out refusal.
    let serve_q_all = tempfile::tempdir().unwrap();
    let pipe_sql = json!({
        "collection": coll,
        "pipeline": [
            { "$project": { "_id": 0, "sku": 1, "city": "$customer.city" } },
            { "$sort": { "sku": 1 } }
        ]
    })
    .to_string();
    writeln!(
        stdin,
        "{}",
        json!({
            "id": 3,
            "do": "query",
            "on": "docs",
            "in": "database",
            "sql": pipe_sql,
            "into": serve_q_all.path().to_str().unwrap()
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let r3 = next_line();
    assert_eq!(r3["ok"]["method"], "mongodb", "{r3:#}");
    assert_eq!(r3["ok"]["files"][0]["rows"], 2, "{r3:#}");

    let serve_q_one = tempfile::tempdir().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "id": 4,
            "do": "query",
            "on": "docs",
            "in": "database",
            "sql": pipe_sql,
            "rows": 1,
            "into": serve_q_one.path().to_str().unwrap()
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let r4 = next_line();
    assert_eq!(r4["ok"]["files"][0]["rows"], 1, "{r4:#}");

    let serve_q_bad = tempfile::tempdir().unwrap();
    let bad_pipe_sql = json!({
        "collection": coll,
        "pipeline": [{ "$out": "should_not_exist" }]
    })
    .to_string();
    writeln!(
        stdin,
        "{}",
        json!({
            "id": 5,
            "do": "query",
            "on": "docs",
            "in": "database",
            "sql": bad_pipe_sql,
            "into": serve_q_bad.path().to_str().unwrap()
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let r5 = next_line();
    assert_eq!(r5["error"]["code"], "refused", "{r5:#}");
    assert!(
        r5["error"]["message"]
            .as_str()
            .unwrap()
            .contains("writes to the database"),
        "{r5:#}"
    );

    // `$regex` beside `$ne` must keep `$ne` intact (not drop it via legacy regex decoding).
    let serve_q_regex = tempfile::tempdir().unwrap();
    let regex_pipe_sql = json!({
        "collection": coll,
        "pipeline": [
            { "$match": { "sku": { "$regex": "^[AB]$", "$options": "i", "$ne": "A" } } },
            { "$project": { "_id": 0, "sku": 1 } }
        ]
    })
    .to_string();
    writeln!(
        stdin,
        "{}",
        json!({
            "id": 6,
            "do": "query",
            "on": "docs",
            "in": "database",
            "sql": regex_pipe_sql,
            "into": serve_q_regex.path().to_str().unwrap()
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let r6 = next_line();
    assert_eq!(r6["ok"]["files"][0]["rows"], 1, "{r6:#}");

    // `sample` with `with` (related tables) is refused on MongoDB.
    let serve_sample_with = tempfile::tempdir().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "id": 7,
            "do": "sample",
            "on": "docs",
            "table": coll,
            "with": ["other_coll"],
            "into": serve_sample_with.path().to_str().unwrap()
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let r7 = next_line();
    assert_eq!(r7["error"]["code"], "refused", "{r7:#}");
    assert!(
        r7["error"]["message"].as_str().unwrap().contains("--with"),
        "{r7:#}"
    );
    drop(stdin);
    assert!(serve.wait().unwrap().success());

    // 3. `mongodb_read@1` via `arc run`: embedded doc -> STRUCT, array -> LIST,
    // mixed -> JSON, BSON date -> TIMESTAMPTZ, date-shaped BSON string -> VARCHAR.
    p.arc(&["run"]);
    let types = p.rows(
        "SELECT typeof(customer), typeof(tags), typeof(score), typeof(created), typeof(date_text) \
         FROM all_orders ORDER BY sku LIMIT 1",
    );
    let row = types[0].as_array().unwrap();
    assert!(
        row[0].as_str().unwrap().starts_with("STRUCT("),
        "expected STRUCT for embedded doc: {row:?}"
    );
    assert!(
        row[1].as_str().unwrap().ends_with("[]"),
        "expected LIST for array: {row:?}"
    );
    assert_eq!(
        row[2], "JSON",
        "expected JSON for mixed-type field: {row:?}"
    );
    assert_eq!(
        row[3], "TIMESTAMP WITH TIME ZONE",
        "expected TIMESTAMPTZ for BSON date: {row:?}"
    );
    assert_eq!(
        row[4], "VARCHAR",
        "expected VARCHAR for date-shaped BSON string: {row:?}"
    );

    assert_eq!(
        p.rows("SELECT sku, customer.name, len(tags), score::VARCHAR FROM all_orders ORDER BY sku"),
        json!([["A", "Ann", 2, "42"], ["B", "Bo", 1, "\"pending\""]])
    );
    assert_eq!(
        p.rows("SELECT sku, customer.city FROM projected ORDER BY sku"),
        json!([["A", "Sydney"], ["B", "Melbourne"]])
    );
    // Multi-key `$sort: {"total": -1, "sku": 1}` must sort by `total` first (returning B, not A).
    assert_eq!(
        p.rows("SELECT sku, city FROM filtered"),
        json!([["B", "Melbourne"]])
    );
    assert_eq!(p.rows("SELECT sku FROM after_may"), json!([["B"]]));

    // 4. `arc database query --in duckdb` against a Protocol with a MongoDB connection
    // succeeds when reading only Protocol tables, and refuses SQL naming `docs`.
    let proto_query_dir = tempfile::tempdir().unwrap();
    let proto_q: Value = serde_json::from_str(&p.arc(&[
        "database",
        "query",
        "SELECT sku FROM all_orders ORDER BY sku",
        "--connection",
        "docs",
        "--in",
        "duckdb",
        "--into",
        proto_query_dir.path().to_str().unwrap(),
        "--json",
    ]))
    .unwrap();
    assert_eq!(proto_q["files"][0]["rows"], 2, "{proto_q:#}");

    server.drop(&coll);
}

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn a_pipeline_that_writes_is_refused() {
    let server = MongoTestServer::standalone();
    let coll = unique("mongo_pipe_src");
    let sink = unique("mongo_pipe_evil");
    server.eval(&format!(
        "db.getCollection({coll:?}).insertOne({{ x: 1 }});"
    ));

    let bad_pipelines = [
        json!([{ "$out": sink }]),
        json!([{ "$merge": { "into": sink } }]),
        json!([{ "$facet": { "a": [{ "$match": {} }, { "$out": sink }] } }]),
        json!([{ "$facet": { "b": [{ "$merge": { "into": sink } }] } }]),
        json!([{ "$unionWith": { "coll": coll, "pipeline": [{ "$out": sink }] } }]),
        json!([{ "$unionWith": { "coll": coll, "pipeline": [{ "$merge": { "into": sink } }] } }]),
    ];

    for pipe in &bad_pipelines {
        let pipe_str = pipe.to_string();
        let p = server.attach_env(Protocol::new(&format!(
            "name: mongo_bad_pipe\nconnections:\n{}steps:\n  \
             - name: bad\n    op: mongodb_read@1\n    with:\n      connection: docs\n      \
               collection: {coll}\n      output: out\n      pipeline: {pipe_str:?}\n",
            server.connection_yaml("docs", true),
        )));
        let err = p.run_fails_plain();
        assert!(
            err.contains("writes to the database"),
            "pipeline {pipe_str} not refused cleanly:\n{err}"
        );
    }

    // Confirm none of the refused pipelines created the target collection.
    assert_eq!(
        server.eval(&format!("db.getCollectionNames().includes({sink:?})")),
        "false"
    );
    server.drop(&coll);
    server.drop(&sink);
}

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn mongodb_replace_keeps_the_old_documents_when_it_fails() {
    let server = MongoTestServer::standalone();
    let coll = unique("mongo_fail_replace");

    let p = server.attach_env(Protocol::new(&format!(
        "name: mongo_fail_replace\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll}\n      mode: replace\n",
        server.connection_yaml("docs", false),
    )));
    p.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS SELECT 'A' AS code, 1 AS n UNION ALL SELECT 'B', 2;\n",
    );
    // First run creates the collection and records it as made by this step.
    p.arc(&["run", "--publish"]);
    assert_eq!(
        server.eval(&format!("db.getCollection({coll:?}).countDocuments({{}})")),
        "2"
    );

    // Add a unique index on `code`: staging+swap copies this index onto staging before inserting.
    server.eval(&format!(
        "db.getCollection({coll:?}).createIndex({{ code: 1 }}, {{ unique: true }});"
    ));

    // Second run tries to replace with duplicate `code` values -> staging insert fails,
    // staging is dropped, and the original 2 documents stay intact.
    p.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS SELECT 'X' AS code, 10 AS n UNION ALL SELECT 'X', 20;\n",
    );
    let err = p.run_fails();
    assert!(
        err.to_lowercase().contains("duplicate") || err.contains("E11000"),
        "expected unique-index error:\n{err}"
    );
    assert_eq!(
        server.eval(&format!(
            "JSON.stringify(db.getCollection({coll:?}).find({{}}, {{_id: 0}}).sort({{code: 1}}).toArray())"
        )),
        r#"[{"code":"A","n":1},{"code":"B","n":2}]"#
    );
    // No leftover staging collections.
    assert_eq!(
        server.eval("db.getCollectionNames().filter(n => n.startsWith('__arc_stage_')).length"),
        "0"
    );

    server.drop(&coll);
}

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn replace_on_a_collection_made_elsewhere_needs_a_replica_set() {
    // 1. Standalone server: replacing a collection made elsewhere is refused, naming why.
    let standalone = MongoTestServer::standalone();
    let coll_sa = unique("mongo_ext_sa");
    standalone.eval(&format!(
        "db.getCollection({coll_sa:?}).insertOne({{ code: 'OLD', n: 1 }});"
    ));
    let p_sa = standalone.attach_env(Protocol::new(&format!(
        "name: mongo_ext_sa\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll_sa}\n      mode: replace\n      existing: true\n",
        standalone.connection_yaml("docs", false),
    )));
    p_sa.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS SELECT 'NEW' AS code, 2 AS n;\n",
    );
    let err = p_sa.run_fails();
    assert!(
        err.contains("replica set"),
        "expected refusal naming replica set:\n{err}"
    );
    assert_eq!(
        standalone.eval(&format!(
            "JSON.stringify(db.getCollection({coll_sa:?}).find({{}}, {{_id: 0}}).toArray())"
        )),
        r#"[{"code":"OLD","n":1}]"#
    );
    standalone.drop(&coll_sa);

    // 2. Replica set (`mongodb-rs`): refused without `existing: true`, succeeds in one
    // transaction with `existing: true`, and rolls back when a write violates a constraint.
    let rs = MongoTestServer::replica_set();
    let coll_rs = unique("mongo_ext_rs");
    rs.eval(&format!(
        "db.getCollection({coll_rs:?}).insertOne({{ code: 'OLD', n: 1 }});\
         db.getCollection({coll_rs:?}).createIndex({{ code: 1 }}, {{ unique: true }});"
    ));

    let p_no_existing = rs.attach_env(Protocol::new(&format!(
        "name: mongo_ext_no_flag\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll_rs}\n      mode: replace\n",
        rs.connection_yaml("docs", false),
    )));
    p_no_existing.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS SELECT 'NEW' AS code, 2 AS n;\n",
    );
    let err = p_no_existing.run_fails();
    assert!(
        err.contains("existing: true"),
        "expected refusal asking for existing: true:\n{err}"
    );

    let p_rs = rs.attach_env(Protocol::new(&format!(
        "name: mongo_ext_rs\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll_rs}\n      mode: replace\n      existing: true\n",
        rs.connection_yaml("docs", false),
    )));
    // First attempt fails mid-transaction (duplicate key) -> OLD doc must remain!
    p_rs.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS SELECT 'BAD' AS code, 1 AS n UNION ALL SELECT 'BAD', 2;\n",
    );
    let _ = p_rs.run_fails();
    assert_eq!(
        rs.eval(&format!(
            "JSON.stringify(db.getCollection({coll_rs:?}).find({{}}, {{_id: 0}}).toArray())"
        )),
        r#"[{"code":"OLD","n":1}]"#
    );

    // Valid replace commits in one transaction and replaces OLD with NEW1, NEW2.
    p_rs.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS SELECT 'NEW1' AS code, 10 AS n UNION ALL SELECT 'NEW2', 20;\n",
    );
    p_rs.arc(&["run", "--publish"]);
    assert_eq!(
        rs.eval(&format!(
            "JSON.stringify(db.getCollection({coll_rs:?}).find({{}}, {{_id: 0}}).sort({{code: 1}}).toArray())"
        )),
        r#"[{"code":"NEW1","n":10},{"code":"NEW2","n":20}]"#
    );

    rs.drop(&coll_rs);
}

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn add_new_leaves_existing_documents_alone() {
    let server = MongoTestServer::standalone();
    let coll = unique("mongo_add_new");
    server.eval(&format!(
        "db.getCollection({coll:?}).insertOne({{ sku: 'A', amount: 999, note: 'hand-edited' }});"
    ));

    let p = server.attach_env(Protocol::new(&format!(
        "name: mongo_add_new\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll}\n      mode: add_new\n      key: [SKU]\n      \
           existing: true\n",
        server.connection_yaml("docs", false),
    )));
    p.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS \
         SELECT 'A' AS sku, 10 AS amount UNION ALL SELECT 'B', 20;\n",
    );

    // First publish inserts B and leaves A completely untouched (amount=999, note='hand-edited').
    p.arc(&["run", "--publish"]);
    assert_eq!(
        server.eval(&format!(
            "JSON.stringify(db.getCollection({coll:?}).find({{}}, {{_id: 0}}).sort({{sku: 1}}).toArray())"
        )),
        r#"[{"sku":"A","amount":999,"note":"hand-edited"},{"sku":"B","amount":20}]"#
    );

    // Second publish adds nothing and still leaves both documents untouched.
    let second = p.arc(&["run", "--publish"]);
    let _ = second;
    assert_eq!(
        server.eval(&format!("db.getCollection({coll:?}).countDocuments({{}})")),
        "2"
    );

    // Standalone add_new rollback: with a unique index on a non-key column, a conflicting
    // second row rolls back the first newly inserted row and leaves pre-existing rows intact.
    server.eval(&format!(
        "db.getCollection({coll:?}).createIndex({{ amount: 1 }}, {{ unique: true }});"
    ));
    p.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS \
         SELECT 'C' AS sku, 30 AS amount UNION ALL SELECT 'D', 30;\n",
    );
    let err = p.run_fails();
    assert!(
        err.to_lowercase().contains("duplicate") || err.contains("E11000"),
        "expected unique-index error:\n{err}"
    );
    assert_eq!(
        server.eval(&format!(
            "JSON.stringify(db.getCollection({coll:?}).find({{}}, {{_id: 0}}).sort({{sku: 1}}).toArray())"
        )),
        r#"[{"sku":"A","amount":999,"note":"hand-edited"},{"sku":"B","amount":20}]"#
    );

    server.drop(&coll);
}

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn mongodb_write_preserves_bson_types_and_matches_date_keys() {
    let server = MongoTestServer::standalone();
    let coll = unique("mongo_types");

    let p = server.attach_env(Protocol::new(&format!(
        "name: mongo_types\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll}\n      mode: replace\n",
        server.connection_yaml("docs", false),
    )));
    p.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS \
         SELECT \
           TIMESTAMP '2026-12-28 10:30:00' AS at_ts, \
           DATE '2026-12-28' AS at_date, \
           CAST('12345678901234.5678' AS DECIMAL(18, 4)) AS amount, \
           [CAST('19.95' AS DECIMAL(10, 2)), CAST('20.00' AS DECIMAL(10, 2))] AS amounts, \
           '\\x01\\x02\\xFF'::BLOB AS payload, \
           '2026-12-28' AS plain_text;\n",
    );
    p.arc(&["run", "--publish"]);

    let bson_types = server.eval(&format!(
        "JSON.stringify(db.getCollection({coll:?}).aggregate([{{ $project: {{ \
           _id: 0, \
           at_ts: {{ $type: '$at_ts' }}, \
           at_date: {{ $type: '$at_date' }}, \
           amount: {{ $type: '$amount' }}, \
           amounts_elem: {{ $type: {{ $arrayElemAt: ['$amounts', 0] }} }}, \
           payload: {{ $type: '$payload' }}, \
           plain_text: {{ $type: '$plain_text' }} \
         }} }}]).toArray()[0])"
    ));
    assert_eq!(
        serde_json::from_str::<Value>(&bson_types).unwrap(),
        json!({
            "at_ts": "date",
            "at_date": "date",
            "amount": "decimal",
            "amounts_elem": "decimal",
            "payload": "binData",
            "plain_text": "string",
        })
    );

    // `add_new` keyed on a TIMESTAMP column matches the existing BSON date and inserts no duplicate.
    let p_add = server.attach_env(Protocol::new(&format!(
        "name: mongo_types_add\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll}\n      mode: add_new\n      key: [at_ts]\n      \
           existing: true\n",
        server.connection_yaml("docs", false),
    )));
    p_add.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS \
         SELECT TIMESTAMP '2026-12-28 10:30:00' AS at_ts, 'existing' AS tag \
         UNION ALL \
         SELECT TIMESTAMP '2026-12-29 10:30:00' AS at_ts, 'new' AS tag;\n",
    );
    p_add.arc(&["run", "--publish"]);
    assert_eq!(
        server.eval(&format!("db.getCollection({coll:?}).countDocuments({{}})")),
        "2"
    );

    server.drop(&coll);
}

#[test]
#[ignore = "needs MongoDB and uv: scripts/test-services.sh up"]
fn read_only_on_the_command_line_refuses_a_mongodb_write() {
    let server = MongoTestServer::standalone();
    let coll = unique("mongo_ro_cli");
    let p = server.attach_env(Protocol::new(&format!(
        "name: mongo_ro_cli\nconnections:\n{}steps:\n  \
         - name: rows\n    sql: rows.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: rows\n      \
           connection: docs\n      into: {coll}\n      mode: replace\n",
        server.connection_yaml("docs", false),
    )));
    p.write(
        "rows.sql",
        "CREATE OR REPLACE TABLE rows AS SELECT 1 AS n;\n",
    );

    let out = p.spawn(&["run", "--publish", "--read-only", "docs"]);
    let said = common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "expected refusal:\n{said}");
    assert!(
        said.contains("read-only"),
        "expected read-only refusal:\n{said}"
    );
    assert_eq!(
        server.eval(&format!("db.getCollectionNames().includes({coll:?})")),
        "false"
    );
    server.drop(&coll);
}
