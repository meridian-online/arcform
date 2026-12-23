//! Protocols run against real services, through the real `arc` binary: PostgreSQL, MySQL,
//! MongoDB, an S3-compatible store, FTP and SFTP servers, and an HTTP server that echoes
//! what it is sent.
//!
//! `scripts/test-services.sh up` starts them in Docker at the addresses in
//! `tests/services/services.env`, which these tests read too. Each test is `#[ignore]`d with
//! the service it needs, so a machine without them reports each by name as ignored, and CI's
//! `services` job starts them and runs every one. Asked to run with its service missing, a
//! test fails rather than returning early.
//!
//! arc attaches PostgreSQL and MySQL, and reads and writes S3 and HTTP, itself. It has no
//! operator for MongoDB, FTP or SFTP, so those tests reach the service the way a Protocol
//! can today, from a `uv@1` step or a `command:`.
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

    /// `arc <args>` in the Protocol's folder, which must succeed; its standard output.
    fn arc(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(self.path(""))
            .args(args)
            .env("ARCFORM_DB_DIR", self.root.path().join("arc-db"))
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .output()
            .expect("spawn arc");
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
    let p = Protocol::new(&format!(
        "name: live
connections:
  app_db:
    type: {kind}
    host: {host}
    port: {port}
    database: {database}
    read_only: false
    credentials:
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
// File servers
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
