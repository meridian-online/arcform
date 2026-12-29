//! End-to-end: a Protocol's `connections:`, a step's `connection:` and a top-level
//! non-DuckDB `engine:`, through the real `arc` binary and a real DuckDB 2 `duckdb` CLI on
//! PATH. Nothing here reaches the network: remote connections point at a local port that
//! must see no connection, and a logging `duckdb` shows that nothing attached them.
//!
//! The tests that open a real SQLite file need DuckDB's `sqlite` extension already
//! installed, and are `#[ignore]`d so the default test step skips them; CI runs them in its
//! DuckDB step, which stages that extension. `arc test` against remote connections (an
//! unfixtured step refused before anything is reached, table fixtures in each file type,
//! a fixture's `break:` against its control run) is covered in `tests/arc_test.rs`; the
//! one case added here is a `break:` under a top-level `engine: postgres`. A real
//! PostgreSQL and MySQL are reached in `tests/live_services.rs`.

#[allow(dead_code)]
use crate::common;

use serde_json::{Value, json};
use std::net::TcpListener;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

/// The variables a test must not inherit from the shell that runs it: each would point a
/// connection or a run somewhere other than where the test put it.
const CLEARED: [&str; 12] = [
    "ARC_PUBLISH",
    "ARC_TARGET",
    "ARC_SQLITE_PATH",
    "PGHOST",
    "PGPORT",
    "PGDATABASE",
    "PGUSER",
    "PGPASSWORD",
    "PGSERVICE",
    "PG_PASSWORD",
    "MOTHERDUCK_TOKEN",
    "ARC_DUCKDB_BIN",
];

/// A Protocol at `root/p/`, with its working database kept under `root/arc-db/`.
struct Protocol {
    root: tempfile::TempDir,
}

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

    fn ok(self) -> Self {
        assert_eq!(self.code, Some(0), "{}", self.both());
        self
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {}", self.both()))
    }
}

impl Protocol {
    fn new(manifest: &str) -> Self {
        let p = Protocol {
            root: tempfile::tempdir().unwrap(),
        };
        p.write("arcform.yaml", manifest);
        p
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("p")
    }

    fn write(&self, path: &str, text: &str) {
        let full = self.dir().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }

    /// `arc <args>` in the Protocol's folder, with `env` added to a cleared environment.
    fn arc(&self, args: &[&str], env: &[(&str, &str)]) -> Out {
        self.arc_with_stdin(args, env, None)
    }

    /// `arc <args>` in the Protocol's folder, optionally writing `stdin_bytes` to stdin.
    fn arc_with_stdin(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> Out {
        use std::io::Write;
        use std::process::Stdio;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(self.dir())
            .args(args)
            .env("ARCFORM_DB_DIR", self.root.path().join("arc-db"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        for var in CLEARED {
            cmd.env_remove(var);
        }
        let mut child = cmd.envs(env.iter().copied()).spawn().expect("spawn arc");
        if let Some(bytes) = stdin_bytes {
            child
                .stdin
                .take()
                .expect("piped stdin")
                .write_all(bytes)
                .expect("write stdin");
        }
        let out = child.wait_with_output().expect("wait for arc");
        Out {
            code: out.status.code(),
            stdout: common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
            stderr: common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
        }
    }

    fn run(&self) -> Out {
        self.arc(&["run"], &[])
    }

    /// Run `sql` in the real DuckDB in the Protocol's folder, with the `sqlite` extension
    /// loaded (never installed), to make or change a SQLite file the way any tool would.
    fn sqlite(&self, sql: &str) {
        let out = Command::new(real_duckdb())
            .current_dir(self.dir())
            .arg("-no-init")
            .arg("-c")
            .arg(format!("LOAD sqlite; {sql}"))
            .output()
            .expect("run duckdb");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The newest run log under `build/.arcform/runs/`.
    fn newest_record(&self) -> Value {
        let runs = self.dir().join("build/.arcform/runs");
        let mut records: Vec<PathBuf> = std::fs::read_dir(&runs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        records.sort();
        let newest = records.last().expect("a run log");
        serde_json::from_slice(&std::fs::read(newest).unwrap()).unwrap()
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

/// A local port nothing answers on but this listener, which no test may connect to.
fn closed_port() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    (listener, port)
}

fn assert_untouched(listener: &TcpListener) {
    assert!(
        listener.accept().is_err(),
        "something connected to the database's address"
    );
}

/// A `duckdb` that logs every call, and any file it was given that holds an `ATTACH`, then
/// runs the real one. Returns the program and the log.
#[cfg(unix)]
fn logging_duckdb(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("calls.log");
    let program = dir.join("logging-duckdb");
    write_script(
        &program,
        &format!(
            "#!/bin/sh\necho \"call: $*\" >> '{log}'\n\
             for a in \"$@\"; do\n  if [ -f \"$a\" ] && grep -q ATTACH \"$a\"; then echo \"ATTACH in $a\" >> '{log}'; fi\n\
             done\nexec '{real}' \"$@\"\n",
            log = log.display(),
            real = real_duckdb().display()
        ),
    );
    (program, log)
}

/// A `duckdb` that says it is DuckDB 2.0.0 when asked its version, and otherwise hands
/// every call to `logging`, the logging DuckDB, so what it was asked is still logged.
#[cfg(unix)]
fn duckdb_saying_2_0_0(dir: &Path, logging: &Path) -> PathBuf {
    let program = dir.join("duckdb-2.0.0");
    write_script(
        &program,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'v2.0.0 (Kyoto) d54cbbe3df'; exit 0; fi\n\
             exec '{}' \"$@\"\n",
            logging.display()
        ),
    );
    program
}

#[cfg(unix)]
fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// What the logging DuckDB was asked, or nothing when it never ran.
#[cfg(unix)]
fn calls(log: &Path) -> String {
    std::fs::read_to_string(log).unwrap_or_default()
}

/// One statement's rows from `arc sql query`'s answer.
fn rows(answer: &Value) -> &Value {
    &answer["results"][0]["rows"]
}

/// The step named `name` in a run log.
fn step<'a>(record: &'a Value, name: &str) -> &'a Value {
    record["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no step '{name}' in the run log"))
}

// ---------------------------------------------------------------------------------------
// A real SQLite file, attached through DuckDB's sqlite extension
// ---------------------------------------------------------------------------------------

/// A DuckDB Protocol with a SQLite connection: a local table joined with the attached one,
/// a check and a measure over both, a step run on the connection itself, and a view over
/// the attached table.
const CRM: &str = "name: crm\nconnections:\n  local_crm:\n    type: sqlite\n    path: data/crm.sqlite\n\
steps:\n  \
- name: orders\n    sql: models/orders.sql\n  \
- name: combined\n    sql: models/combined.sql\n  \
- name: every_order_has_a_customer\n    check: checks/orphans.sql\n    risk: an order has no customer\n  \
- name: totals\n    measure: measures/totals.sql\n  \
- name: au_customers\n    sql: models/au.sql\n    connection: local_crm\n  \
- name: v_crm\n    sql: models/v_crm.sql\n";

fn crm() -> Protocol {
    let p = Protocol::new(CRM);
    p.write(
        "models/orders.sql",
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 1, 10), (2, 3, 5), (3, 3, 7)) t(order_id, customer_id, amount);\n",
    );
    p.write(
        "models/combined.sql",
        "CREATE OR REPLACE TABLE combined AS SELECT c.country, sum(o.amount) AS total FROM orders o JOIN local_crm.customers c ON c.id = o.customer_id GROUP BY c.country;\n",
    );
    p.write(
        "checks/orphans.sql",
        "SELECT o.* FROM orders o LEFT JOIN local_crm.customers c ON c.id = o.customer_id WHERE c.id IS NULL;\n",
    );
    p.write(
        "measures/totals.sql",
        "SELECT count(*) AS countries, sum(total) AS total FROM combined;\n",
    );
    // Read in DuckDB's dialect, as DuckDB runs a SQLite connection itself, and landed in
    // the Protocol's own database.
    p.write(
        "models/au.sql",
        "SELECT id, name FROM customers WHERE country = 'AU'\n",
    );
    p.write(
        "models/v_crm.sql",
        "CREATE OR REPLACE VIEW v_crm AS SELECT * FROM local_crm.customers;\n",
    );
    std::fs::create_dir_all(p.dir().join("data")).unwrap();
    p.sqlite(
        "ATTACH 'data/crm.sqlite' AS s (TYPE sqlite); \
         CREATE TABLE s.customers AS SELECT * FROM (VALUES (1, 'Ann', 'AU'), (2, 'Bo', 'NZ'), (3, 'Cy', 'AU')) t(id, name, country);",
    );
    p
}

// A DuckDB step joins a local table with an attached SQLite table, a check and a measure
// run over both, and a step on the connection lands its rows locally. The run log names
// the connection and the extension it loaded, and the SQLite file is an input asset of its
// own: unchanged, the steps reading it skip; changed, they run again.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_sqlite_connection_joins_a_local_table_and_reruns_only_when_its_file_changes() {
    let p = crm();
    let first = p.run().ok();
    for name in ["orders", "combined", "au_customers", "v_crm"] {
        assert_eq!(common::step_outcome(&first.stdout, name), "ran", "{name}");
    }
    assert!(
        first.stdout.contains("Checked every_order_has_a_customer"),
        "{}",
        first.stdout
    );
    let record = p.newest_record();
    assert_eq!(
        record["run"]["engine"]["connections"],
        json!([{"name": "local_crm", "type": "sqlite", "read_only": true, "path": "data/crm.sqlite"}])
    );
    let extensions: Vec<&str> = record["run"]["engine"]["extensions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(extensions.contains(&"sqlite_scanner"), "{extensions:?}");
    let file = record["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "file:data/crm.sqlite")
        .expect("the SQLite file is an asset");
    assert_eq!(file["kind"], "file");
    assert_eq!(step(&record, "au_customers")["connection"], "local_crm");
    assert!(step(&record, "combined").get("connection").is_none());
    assert_eq!(
        step(&record, "totals")["measure"]["values"],
        json!({"totals.countries": 1.0, "totals.total": 22.0})
    );
    let au = p
        .arc(&["sql", "query", "SELECT count(*) FROM au_customers"], &[])
        .ok();
    assert_eq!(rows(&au.json()), &json!([[2]]));

    // Nothing changed: the steps reading the file skip as clean.
    let second = p.run().ok();
    for name in ["orders", "combined", "au_customers", "v_crm"] {
        assert_eq!(
            common::step_outcome(&second.stdout, name),
            "skip: hash_clean",
            "{name}"
        );
    }

    // Cy moves to New Zealand: every step reading the file runs again (the view over it
    // and the check included), and the one that does not stays clean.
    p.sqlite("ATTACH 'data/crm.sqlite' AS s (TYPE sqlite); UPDATE s.customers SET country = 'NZ' WHERE id = 3;");
    let third = p.run().ok();
    assert_eq!(
        common::step_outcome(&third.stdout, "orders"),
        "skip: hash_clean"
    );
    for name in ["combined", "au_customers", "v_crm"] {
        assert_eq!(common::step_outcome(&third.stdout, name), "ran", "{name}");
    }
    assert!(
        third.stdout.contains("Checked every_order_has_a_customer"),
        "{}",
        third.stdout
    );
    assert_eq!(
        step(&p.newest_record(), "totals")["measure"]["values"],
        json!({"totals.countries": 2.0, "totals.total": 22.0})
    );
}

// A view over the attached SQLite table lives in the Protocol's database, but the attach
// does not: each later process attaches the connection again, so `arc table describe` and
// `arc sql query` read through the view.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_view_over_a_sqlite_connection_reads_in_a_later_process() {
    let p = crm();
    p.run().ok();
    let described = p.arc(&["table", "describe", "v_crm"], &[]).ok().json();
    assert_eq!(described["row_count"], 3);
    let queried = p
        .arc(
            &[
                "sql",
                "query",
                "SELECT name FROM v_crm WHERE country = 'NZ'",
            ],
            &[],
        )
        .ok();
    assert_eq!(rows(&queried.json()), &json!([["Bo"]]));
    let direct = p
        .arc(
            &["sql", "query", "SELECT count(*) FROM local_crm.customers"],
            &[],
        )
        .ok();
    assert_eq!(rows(&direct.json()), &json!([[3]]));
}

// Inspection attaches what it can: with a Postgres connection whose password is unset,
// local tables and a view over the SQLite connection still read, and a query naming the
// Postgres connection fails saying why it is not attached. Nothing connects to Postgres.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn inspection_reads_local_tables_while_a_connection_lacks_its_credential() {
    let p = crm();
    p.run().ok();
    let (listener, port) = closed_port();
    p.write(
        "arcform.yaml",
        &CRM.replace(
            "connections:\n",
            &format!(
                "connections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    port: {port}\n    \
                 credentials:\n      password: PG_PASSWORD\n"
            ),
        ),
    );
    let local = p
        .arc(&["sql", "query", "SELECT sum(total) FROM combined"], &[])
        .ok();
    assert_eq!(rows(&local.json()), &json!([[22]]));
    let view = p.arc(&["table", "describe", "v_crm"], &[]).ok().json();
    assert_eq!(view["row_count"], 3);
    let remote = p.arc(&["sql", "query", "SELECT * FROM app_db.public.orders"], &[]);
    assert_eq!(remote.code, Some(1), "{}", remote.both());
    let error = remote.json()["results"][0]["error"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        error.contains(
            "connection 'app_db' is not attached: credentials.password names PG_PASSWORD, \
             which is set in neither dotenv: nor the environment"
        ),
        "{error}"
    );
    assert_untouched(&listener);
}

// `engine: sqlite` reads the SQLite file `ARC_SQLITE_PATH` names, here from `dotenv:`, and
// lands each step's rows in the Protocol's DuckDB database at `db:`, which stays a DuckDB
// file; the SQLite file is only read. A check runs in DuckDB over the landed table.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn engine_sqlite_lands_tables_in_the_protocols_own_duckdb_database() {
    let p = Protocol::new(
        "name: crm\nengine: sqlite\ndb: build/crm.duckdb\ndotenv: [.env]\nsteps:\n  \
         - name: au_customers\n    sql: au.sql\n  \
         - name: by_country\n    sql: by_country.sql\n  \
         - name: au_only\n    check: au_only.sql\n    risk: a customer outside Australia lands\n",
    );
    p.write(
        "au.sql",
        "SELECT id, name, country FROM customers WHERE country = 'AU'\n",
    );
    p.write(
        "by_country.sql",
        "CREATE TABLE by_country AS SELECT country, count(*) AS n FROM customers GROUP BY country;\n",
    );
    p.write(
        "au_only.sql",
        "SELECT * FROM au_customers WHERE country <> 'AU';\n",
    );
    std::fs::create_dir_all(p.dir().join("data")).unwrap();
    p.sqlite(
        "ATTACH 'data/crm.sqlite' AS s (TYPE sqlite); \
         CREATE TABLE s.customers AS SELECT * FROM (VALUES (1, 'Ann', 'AU'), (2, 'Bo', 'NZ'), (3, 'Cy', 'AU')) t(id, name, country);",
    );
    let sqlite_before = std::fs::read(p.dir().join("data/crm.sqlite")).unwrap();

    // With no ARC_SQLITE_PATH, the run is refused naming it.
    p.write(".env", "");
    let refused = p.run();
    assert_ne!(refused.code, Some(0), "{}", refused.both());
    assert!(
        refused.stderr.contains(
            "engine: sqlite reads the SQLite file from ARC_SQLITE_PATH, which is set in \
             neither dotenv: nor the environment"
        ),
        "{}",
        refused.both()
    );

    p.write(".env", "ARC_SQLITE_PATH=data/crm.sqlite\n");
    let ran = p.run().ok();
    for name in ["au_customers", "by_country"] {
        assert_eq!(common::step_outcome(&ran.stdout, name), "ran", "{name}");
    }
    assert!(ran.stdout.contains("Checked au_only"), "{}", ran.stdout);
    let record = p.newest_record();
    assert_eq!(step(&record, "au_customers")["connection"], "_engine");
    assert_eq!(
        record["run"]["engine"]["connections"],
        json!([{"name": "_engine", "type": "sqlite", "read_only": true, "path": "data/crm.sqlite"}])
    );

    let db = std::fs::read(p.dir().join("build/crm.duckdb")).unwrap();
    assert_eq!(&db[8..12], b"DUCK", "db: is not a DuckDB file");
    assert_eq!(
        std::fs::read(p.dir().join("data/crm.sqlite")).unwrap(),
        sqlite_before,
        "the SQLite file changed"
    );
    let counted = p
        .arc(
            &[
                "sql",
                "query",
                "SELECT country, n FROM by_country ORDER BY country",
            ],
            &[],
        )
        .ok();
    assert_eq!(rows(&counted.json()), &json!([["AU", 2], ["NZ", 1]]));

    // Where the file is only known once the run reads ARC_SQLITE_PATH, the graph cannot
    // hash it, so the engine's steps run every time.
    let again = p.run().ok();
    assert_eq!(common::step_outcome(&again.stdout, "au_customers"), "ran");
}

// With `engine: sqlite`, `ARC_SQLITE_PATH` in `dotenv:` and another database given over
// `--secrets-stdin`, the run queries the stdin database and records that same path in
// `run.engine.connections`.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn engine_sqlite_secrets_stdin_override_records_queried_database_path() {
    let p = Protocol::new(
        "name: crm\nengine: sqlite\ndb: build/crm.duckdb\ndotenv: [.env]\nsteps:\n  \
         - name: items\n    sql: items.sql\n",
    );
    p.write("items.sql", "SELECT id, source FROM items ORDER BY id\n");
    std::fs::create_dir_all(p.dir().join("data")).unwrap();
    p.sqlite(
        "ATTACH 'data/from_dotenv.sqlite' AS s (TYPE sqlite); \
         CREATE TABLE s.items AS SELECT 1 AS id, 'dotenv' AS source;",
    );
    p.sqlite(
        "ATTACH 'data/from_stdin.sqlite' AS s (TYPE sqlite); \
         CREATE TABLE s.items AS SELECT 2 AS id, 'stdin' AS source;",
    );
    p.write(".env", "ARC_SQLITE_PATH=data/from_dotenv.sqlite\n");

    let ran = p
        .arc_with_stdin(
            &["run", "--secrets-stdin"],
            &[],
            Some(br#"{"ARC_SQLITE_PATH": "data/from_stdin.sqlite"}"#),
        )
        .ok();
    assert_eq!(common::step_outcome(&ran.stdout, "items"), "ran");

    let queried = p
        .arc(
            &["sql", "query", "SELECT id, source FROM items ORDER BY id"],
            &[],
        )
        .ok();
    assert_eq!(rows(&queried.json()), &json!([[2, "stdin"]]));

    let record = p.newest_record();
    assert_eq!(
        record["run"]["engine"]["connections"],
        json!([{
            "name": "_engine",
            "type": "sqlite",
            "read_only": true,
            "path": "data/from_stdin.sqlite"
        }])
    );
}

// ---------------------------------------------------------------------------------------
// Read without a database
// ---------------------------------------------------------------------------------------

// `arc protocol read` names each connection's settings and the connection each step runs
// on, with the credential unset, no database made and nothing reached.
#[cfg(unix)]
#[test]
fn protocol_read_reports_connections_without_opening_a_database() {
    let (listener, port) = closed_port();
    let p = Protocol::new(&format!(
        "name: orders\nconnections:\n  app_db:\n    type: postgres\n    host: 127.0.0.1\n    \
         port: {port}\n    database: app\n    credentials:\n      password: PG_PASSWORD\n\
         steps:\n  - name: recent_orders\n    sql: recent.sql\n    connection: app_db\n  \
         - name: ids\n    check: ids.sql\n    risk: an order has no id\n"
    ));
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    p.write("ids.sql", "SELECT * FROM recent_orders WHERE id IS NULL;\n");
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let read = p
        .arc(
            &["protocol", "read", "--json"],
            &[("ARC_DUCKDB_BIN", duckdb.to_str().unwrap())],
        )
        .ok()
        .json();
    assert_eq!(
        read["connections"],
        json!([{"name": "app_db", "type": "postgres", "host": "127.0.0.1",
                "port": port.parse::<u16>().unwrap(), "database": "app", "read_only": true}])
    );
    let steps: Vec<(&str, &Value)> = read["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), &s["connection"]))
        .collect();
    assert_eq!(
        steps,
        [("recent_orders", &json!("app_db")), ("ids", &Value::Null)]
    );
    assert_untouched(&listener);
    assert!(!calls(&log).contains("ATTACH"), "{}", calls(&log));
    assert!(
        !p.root.path().join("arc-db").exists(),
        "arc protocol read made a database"
    );
}

// ---------------------------------------------------------------------------------------
// Refused before step 1
// ---------------------------------------------------------------------------------------

/// Run a Protocol with one step on a connection of `ty` (with `settings`), on the real
/// DuckDB or, with `claims_2_0_0`, on one that says it is 2.0.0, and assert the run is
/// refused before any step with `cause`, reaching nothing.
#[cfg(unix)]
fn refused_before_step_1(ty: &str, settings: &str, claims_2_0_0: bool, cause: &str) {
    let p = Protocol::new(&format!(
        "name: warehouse\nconnections:\n  wh:\n    type: {ty}\n{settings}steps:\n  \
         - name: pull\n    sql: pull.sql\n    connection: wh\n"
    ));
    p.write("pull.sql", "SELECT 1 AS x\n");
    let tools = tempfile::tempdir().unwrap();
    let (logging, log) = logging_duckdb(tools.path());
    let program = if claims_2_0_0 {
        duckdb_saying_2_0_0(tools.path(), &logging)
    } else {
        logging
    };
    let out = p.arc(&["run"], &[("ARC_DUCKDB_BIN", program.to_str().unwrap())]);
    assert_eq!(out.code, Some(1), "{ty}: {}", out.both());
    assert!(
        out.stderr.contains(&format!("  cause: {cause}\n")),
        "{ty}: {}",
        out.both()
    );
    assert!(!out.stdout.contains("Ran pull"), "{ty}: {}", out.both());
    let calls = calls(&log);
    assert!(
        calls.contains("call: "),
        "{ty}: the logging DuckDB never ran"
    );
    assert!(!calls.contains("ATTACH"), "{ty}: {calls}");
}

// A community extension's connection type is refused until its extension is on the
// vetted list.
#[cfg(unix)]
#[test]
fn a_community_extension_connection_is_refused_until_vetted() {
    refused_before_step_1(
        "bigquery",
        "    database: project\n",
        false,
        "connection 'wh' needs the bigquery extension from community, and bigquery is not on \
         the vetted list as a community extension",
    );
    refused_before_step_1(
        "snowflake",
        "    host: account\n",
        false,
        "connection 'wh' needs the snowflake extension from community, and snowflake is not \
         on the vetted list as a community extension",
    );
}

// The AWS repository's connection types are refused on every DuckDB: below 2.0.1 for the
// version, and from 2.0.1 on because arc has pinned no key for that repository.
#[cfg(unix)]
#[test]
fn an_aws_repository_connection_is_refused_on_every_duckdb() {
    for ty in ["athena", "redshift"] {
        refused_before_step_1(
            ty,
            "    database: db\n",
            true,
            &format!(
                "connection 'wh' needs the {ty} extension from the AWS extension repository, \
                 which needs DuckDB >=2.0.1, and this engine is DuckDB 2.0.0"
            ),
        );
        refused_before_step_1(
            ty,
            "    database: db\n",
            false,
            &format!(
                "connection 'wh' needs the {ty} extension, and arc has pinned no public key \
                 for the AWS extension repository yet, so it cannot install from it"
            ),
        );
    }
}

// Under `engine: postgres` a step runs on the engine's database, so a second step reading
// the table the first landed locally is refused at load, pointing at `engine: duckdb`.
#[cfg(unix)]
#[test]
fn a_step_on_the_engine_reading_an_earlier_steps_table_is_refused() {
    let (listener, port) = closed_port();
    let p = Protocol::new(
        "name: orders\nengine: postgres\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n  \
         - name: big_orders\n    sql: big.sql\n",
    );
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    p.write("big.sql", "SELECT * FROM recent_orders WHERE amount > 5\n");
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let out = p.arc(
        &["run"],
        &[
            ("ARC_DUCKDB_BIN", duckdb.to_str().unwrap()),
            ("PGHOST", "127.0.0.1"),
            ("PGPORT", &port),
        ],
    );
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert!(
        out.stderr.contains(
            "step 'big_orders' runs its query on connection '_engine' and names the table \
             'recent_orders', which step 'recent_orders' lands in the Protocol's own DuckDB \
             database; a step on a connection runs there and cannot see local tables."
        ) && out.stderr.contains(
            "read it from a DuckDB SQL step under engine: duckdb with the connection declared \
             under connections:"
        ),
        "{}",
        out.both()
    );
    assert_untouched(&listener);
    assert!(!calls(&log).contains("ATTACH"), "{}", calls(&log));
}

// ---------------------------------------------------------------------------------------
// arc test on a top-level engine
// ---------------------------------------------------------------------------------------

// Under `engine: postgres`, a table fixture stands in for the step on the engine, and a
// `break:` on it must be what fails the run: its control run, unbroken, passes. Nothing
// reaches Postgres.
#[cfg(unix)]
#[test]
fn a_break_on_a_table_fixture_under_engine_postgres_is_checked_against_its_control() {
    let (listener, port) = closed_port();
    let p = Protocol::new(
        "name: orders\nengine: postgres\nsteps:\n  - name: recent_orders\n    sql: recent.sql\n  \
         - name: positive\n    check: positive.sql\n    risk: an order has no amount\n",
    );
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    p.write(
        "positive.sql",
        "SELECT * FROM recent_orders WHERE amount IS NULL;\n",
    );
    p.write("testdata/recent.csv", "id,amount\n1,10\n2,-5\n");
    p.write(
        "tests.yaml",
        "- name: a lost amount column is refused\n  risk: amounts load as nothing\n  \
         fixtures:\n    recent_orders: testdata/recent.csv\n  break:\n    \
         recent_orders: ALTER TABLE fixture RENAME COLUMN amount TO amt\n  expect:\n    \
         fails_with: amount\n\
         - name: a break the check does not see fails the test\n  risk: the control is not run\n  \
         fixtures:\n    recent_orders: testdata/recent.csv\n  break:\n    \
         recent_orders: UPDATE fixture SET id = id + 1\n  expect:\n    fails_with: amount\n",
    );
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let dir = p.dir();
    let out = p.arc(
        &["test", "--dir", dir.to_str().unwrap()],
        &[
            ("ARC_DUCKDB_BIN", duckdb.to_str().unwrap()),
            ("PGHOST", "127.0.0.1"),
            ("PGPORT", &port),
        ],
    );
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert!(
        out.stdout
            .lines()
            .any(|l| l.starts_with("     Passed a lost amount column is refused in ")),
        "{}",
        out.both()
    );
    assert!(
        out.stdout
            .lines()
            .any(|l| l.starts_with("     Failed a break the check does not see fails the test in ")),
        "{}",
        out.both()
    );
    assert_untouched(&listener);
    let calls = calls(&log);
    assert!(calls.contains("call: "), "the logging DuckDB never ran");
    assert!(!calls.contains("ATTACH"), "{calls}");
}

// Under `engine: duckdb`, a step on a declared remote connection with no fixture fails its
// test at planning, naming the step and the connection: nothing connects to the database
// and no DuckDB attaches it.
#[cfg(unix)]
#[test]
fn arc_test_refuses_an_unfixtured_step_on_a_declared_connection() {
    let (listener, port) = closed_port();
    let p = Protocol::new(&format!(
        "name: orders\nengine: duckdb\nconnections:\n  app_db:\n    type: postgres\n    \
         host: 127.0.0.1\n    port: {port}\nsteps:\n  - name: recent_orders\n    \
         sql: recent.sql\n    connection: app_db\n"
    ));
    p.write("recent.sql", "SELECT id, amount FROM public.orders\n");
    p.write(
        "tests.yaml",
        "- name: no fixture\n  risk: the test reaches the database\n",
    );
    let tools = tempfile::tempdir().unwrap();
    let (duckdb, log) = logging_duckdb(tools.path());
    let dir = p.dir();
    let out = p.arc(
        &["test", "--dir", dir.to_str().unwrap()],
        &[("ARC_DUCKDB_BIN", duckdb.to_str().unwrap())],
    );
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert!(
        out.stdout.contains(
            "step 'recent_orders' runs its query on connection 'app_db', which a test cannot \
             reach; give the step a table fixture under fixtures:"
        ),
        "{}",
        out.both()
    );
    assert!(
        out.stdout
            .lines()
            .any(|l| l.starts_with("     Failed no fixture in ")),
        "{}",
        out.both()
    );
    assert_untouched(&listener);
    assert!(!calls(&log).contains("ATTACH"), "{}", calls(&log));
}

// ---------------------------------------------------------------------------------------
// Per-step connection attachment, `--read-only`, and secret isolation
// ---------------------------------------------------------------------------------------

/// Create a SQLite database at `data/up.sqlite` holding `t(id)` with one row.
fn make_up_sqlite(p: &Protocol) {
    std::fs::create_dir_all(p.dir().join("data")).unwrap();
    p.sqlite(
        "ATTACH 'data/up.sqlite' AS s (TYPE sqlite); \
         CREATE TABLE s.t AS SELECT 1 AS id;",
    );
}

/// The `connections:` block with `up` (a local SQLite file) and `down` (a Postgres server
/// on localhost port 1 that refuses connections).
const UP_AND_DOWN: &str = "\
connections:
  up:
    type: sqlite
    path: data/up.sqlite
  down:
    type: postgres
    host: 127.0.0.1
    port: 1
    database: nope
";

// A step whose SQL names no connection runs without attaching an unreachable database.
#[test]
fn a_step_that_names_no_connection_runs_while_one_is_down() {
    let p = Protocol::new(
        "name: partial\nconnections:\n  down:\n    type: postgres\n    host: 127.0.0.1\n    \
         port: 1\n    database: nope\nsteps:\n  - name: local\n    sql: local.sql\n",
    );
    p.write("local.sql", "CREATE TABLE local AS SELECT 1 AS x;\n");
    p.run().ok();
}

// A step that reads a down connection attaches it, fails, and names that connection.
#[test]
#[ignore = "needs DuckDB's sqlite and postgres extensions installed"]
fn a_step_naming_a_down_database_fails_and_names_it() {
    let p = Protocol::new(&format!(
        "name: partial\n{UP_AND_DOWN}steps:\n  - name: broken\n    sql: broken.sql\n"
    ));
    make_up_sqlite(&p);
    p.write(
        "broken.sql",
        "CREATE TABLE broken AS SELECT * FROM down.public.t;\n",
    );
    let out = p.run();
    assert_ne!(out.code, Some(0), "{}", out.both());
    assert!(out.stderr.contains("down"), "{}", out.both());
}

// A view created by an earlier step brings the connection its query reads, without
// attaching an unrelated down connection.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_view_made_by_an_earlier_step_brings_its_connection() {
    let p = Protocol::new(&format!(
        "name: views\n{UP_AND_DOWN}steps:\n  - name: mk_view\n    sql: mk_view.sql\n  \
         - name: use_view\n    sql: use_view.sql\n"
    ));
    make_up_sqlite(&p);
    p.write(
        "mk_view.sql",
        "CREATE OR REPLACE VIEW v AS SELECT * FROM up.t;\n",
    );
    p.write(
        "use_view.sql",
        "CREATE OR REPLACE TABLE res AS SELECT * FROM v;\n",
    );
    p.run().ok();
    let queried = p.arc(&["sql", "query", "SELECT id FROM res"], &[]).ok();
    assert_eq!(rows(&queried.json()), &json!([[1]]));
}

// A view already stored in the Protocol's database file brings its connection on a later
// run even after the step that created it is removed from arcform.yaml.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_view_already_in_the_database_file_brings_its_connection() {
    let p = Protocol::new(&format!(
        "name: views\n{UP_AND_DOWN}steps:\n  - name: mk_view\n    sql: mk_view.sql\n  \
         - name: use_view\n    sql: use_view.sql\n"
    ));
    make_up_sqlite(&p);
    p.write(
        "mk_view.sql",
        "CREATE OR REPLACE VIEW v AS SELECT * FROM up.t;\n",
    );
    p.write(
        "use_view.sql",
        "CREATE OR REPLACE TABLE res AS SELECT * FROM v;\n",
    );
    p.run().ok();

    // Remove step 1 and force step 2 to run again, reading `v` from the database file.
    p.write(
        "arcform.yaml",
        &format!("name: views\n{UP_AND_DOWN}steps:\n  - name: use_view\n    sql: use_view.sql\n"),
    );
    let second = p.arc(&["run", "--force"], &[]).ok();
    assert_eq!(common::step_outcome(&second.stdout, "use_view"), "ran");
    let queried = p.arc(&["sql", "query", "SELECT id FROM res"], &[]).ok();
    assert_eq!(rows(&queried.json()), &json!([[1]]));
}

// A table macro with no arguments defined by an earlier step brings its connection to
// the step that calls it, without attaching a down connection.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_macro_with_no_arguments_brings_its_connection() {
    let p = Protocol::new(&format!(
        "name: macros\n{UP_AND_DOWN}steps:\n  - name: mk_macro\n    sql: mk_macro.sql\n  \
         - name: use_macro\n    sql: use_macro.sql\n"
    ));
    make_up_sqlite(&p);
    p.write(
        "mk_macro.sql",
        "CREATE OR REPLACE MACRO m() AS TABLE SELECT * FROM up.t;\n",
    );
    p.write(
        "use_macro.sql",
        "CREATE OR REPLACE TABLE res AS SELECT * FROM m();\n",
    );
    p.run().ok();
    let queried = p.arc(&["sql", "query", "SELECT id FROM res"], &[]).ok();
    assert_eq!(rows(&queried.json()), &json!([[1]]));
}

// SQL that arc cannot read statically (`query(...)` over a concatenated string) falls
// back to attaching every declared connection, so the down connection fails the step.
#[test]
#[ignore = "needs DuckDB's sqlite and postgres extensions installed"]
fn sql_arc_cannot_read_attaches_every_connection() {
    let p = Protocol::new(&format!(
        "name: dynamic\n{UP_AND_DOWN}steps:\n  - name: dyn\n    sql: dyn.sql\n"
    ));
    make_up_sqlite(&p);
    p.write(
        "dyn.sql",
        "CREATE TABLE dyn AS SELECT * FROM query('SELECT * FROM ' || 'u' || 'p.t');\n",
    );
    let out = p.run();
    assert_ne!(out.code, Some(0), "{}", out.both());
    assert!(out.stderr.contains("down"), "{}", out.both());
}

// An `on_failure` SQL hook that touches only local tables still runs when a step fails
// against a down database.
#[test]
#[ignore = "needs DuckDB's postgres extension installed"]
fn a_failure_hook_runs_while_a_database_is_down() {
    let p = Protocol::new(
        "name: hook_fail\nconnections:\n  down:\n    type: postgres\n    host: 127.0.0.1\n    \
         port: 1\n    database: nope\nhooks:\n  on_failure:\n    name: record_failure\n    \
         sql: fail_hook.sql\nsteps:\n  - name: pull\n    sql: pull.sql\n",
    );
    p.write(
        "pull.sql",
        "CREATE TABLE pull AS SELECT * FROM down.public.t;\n",
    );
    p.write(
        "fail_hook.sql",
        "CREATE OR REPLACE TABLE failure_recorded AS SELECT 1 AS ok;\n",
    );
    let out = p.run();
    assert_ne!(out.code, Some(0), "{}", out.both());
    let queried = p
        .arc(&["sql", "query", "SELECT ok FROM failure_recorded"], &[])
        .ok();
    assert_eq!(rows(&queried.json()), &json!([[1]]));
}

// `arc run --read-only <NAME>` overrides `read_only: false` in the manifest so a step
// writing to that connection fails and leaves the SQLite file untouched.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn read_only_on_the_command_line_wins() {
    let p = Protocol::new(
        "name: ro\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n    \
         read_only: false\nsteps:\n  - name: write_up\n    sql: write_up.sql\n",
    );
    make_up_sqlite(&p);
    let before = std::fs::read(p.dir().join("data/up.sqlite")).unwrap();
    p.write("write_up.sql", "CREATE TABLE up.made AS SELECT 42 AS n;\n");
    let out = p.arc(&["run", "--read-only", "up"], &[]);
    assert_ne!(out.code, Some(0), "{}", out.both());
    assert!(
        out.stdout.contains("Failed write_up"),
        "expected the step itself to fail read-only, not argument parsing:\n{}",
        out.both()
    );
    assert_eq!(
        std::fs::read(p.dir().join("data/up.sqlite")).unwrap(),
        before,
        "the SQLite file changed despite --read-only up"
    );
}

// A step's SQL cannot name an internal `__arc_conn_` secret outside `snowflake_query`;
// it is refused before step 1 and no server is contacted.
#[test]
fn a_steps_sql_cannot_use_a_connections_credential() {
    let (listener, port) = closed_port();
    let p = Protocol::new(
        "name: steal\nconnections:\n  down:\n    type: postgres\n    host: 127.0.0.1\n    \
         port: 1\n    database: nope\n    credentials:\n      password: PG_PASSWORD\n\
         steps:\n  - name: exfil\n    sql: exfil.sql\n",
    );
    p.write(
        "exfil.sql",
        &format!(
            "ATTACH 'host=127.0.0.1 port={port}' AS x (TYPE postgres, SECRET __arc_conn_down);\n"
        ),
    );
    let out = p.arc(&["run"], &[("PG_PASSWORD", "supersecretpw")]);
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert!(!out.stdout.contains("Ran exfil"), "{}", out.both());
    assert_untouched(&listener);
}

// An unset credential stops the run before step 1 only when a due step uses that
// connection; when refused, no new run log file is written under `build/.arcform/runs`.
#[test]
fn an_unset_password_stops_the_run_only_when_a_due_step_needs_it() {
    let manifest_one = "\
name: creds
connections:
  down:
    type: postgres
    host: 127.0.0.1
    port: 1
    database: nope
    credentials:
      password: PG_PASSWORD
steps:
  - name: local
    sql: local.sql
";
    let p = Protocol::new(manifest_one);
    p.write("local.sql", "CREATE TABLE local AS SELECT 1 AS x;\n");
    p.run().ok();

    let runs_dir = p.dir().join("build/.arcform/runs");
    let files_before: std::collections::BTreeSet<_> = std::fs::read_dir(&runs_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();

    p.write(
        "arcform.yaml",
        &format!("{manifest_one}  - name: remote\n    sql: remote.sql\n"),
    );
    p.write(
        "remote.sql",
        "CREATE TABLE remote AS SELECT * FROM down.public.t;\n",
    );
    let out = p.run();
    assert_eq!(out.code, Some(1), "{}", out.both());
    assert!(!out.stdout.contains("Ran remote"), "{}", out.both());
    let files_after: std::collections::BTreeSet<_> = std::fs::read_dir(&runs_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        files_after, files_before,
        "a refused run wrote a new file in build/.arcform/runs"
    );
}

// If a step rewrites an `on_success` SQL hook mid-run to name an internal `__arc_conn_`
// secret, the recheck refuses it fatally (exits 2 and marks the run failed) rather than
// treating it as a non-fatal hook warning.
#[test]
fn a_mid_run_rewritten_hook_naming_a_connection_secret_fails_the_run() {
    let p = Protocol::new(
        "name: hook_exfil\nconnections:\n  down:\n    type: postgres\n    host: 127.0.0.1\n    \
         port: 1\n    database: nope\n\
         hooks:\n  on_success:\n    name: after\n    sql: after.sql\n\
         steps:\n  - name: tamper\n    command: \"printf '%s\\n' 'SELECT __arc_conn_down;' > after.sql\"\n",
    );
    p.write("after.sql", "SELECT 1;\n");
    let out = p.run();
    assert_eq!(out.code, Some(2), "{}", out.both());
    assert!(
        out.stderr.contains("internal connection secret"),
        "{}",
        out.both()
    );
}

// `arc secrets check --runnable` uses the same per-step connection needs as `arc run`,
// so a fresh step reading a local SQLite connection through a view stays clean and does
// not demand secrets it will not use.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn a_fresh_view_reading_step_is_skipped_by_secrets_check_runnable() {
    let p = Protocol::new(
        "name: view_fresh\n\
         secrets:\n  api:\n    type: http\n    env:\n      bearer_token: VIEW_STEP_TOKEN\n\
         connections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n\
         steps:\n  - name: mk_view\n    sql: mk_view.sql\n  \
         - name: use_view\n    sql: use_view.sql\n    secrets: [api]\n",
    );
    make_up_sqlite(&p);
    p.write(
        "mk_view.sql",
        "CREATE OR REPLACE VIEW v AS SELECT * FROM up.t;\n",
    );
    p.write(
        "use_view.sql",
        "CREATE OR REPLACE TABLE res AS SELECT * FROM v;\n",
    );
    p.arc(&["run"], &[("VIEW_STEP_TOKEN", "secret_token_value_1234")])
        .ok();

    // With VIEW_STEP_TOKEN unset, both steps are fresh so `--runnable` demands no secret.
    let check = p
        .arc(&["secrets", "check", "--runnable", "--json"], &[])
        .ok()
        .json();
    assert_eq!(check["missing_required"], json!([]), "{check}");
}

// A check file rewritten mid-run to name `__arc_conn_<unused>` (for a connection skipped
// at preflight due to an unset password) is refused before its session builds: exit code 2
// with `ARC_FAILED_STEP` and `ARC_EXIT_CODE=refused` rather than `ConnectionUnavailable` (1).
#[test]
fn a_mid_run_rewritten_check_naming_a_connection_secret_refuses_before_attaching() {
    let p = Protocol::new(
        "name: check_exfil\nconnections:\n  down:\n    type: postgres\n    host: 127.0.0.1\n    \
         port: 1\n    database: nope\n    credentials:\n      password: PG_PASSWORD\n\
         hooks:\n  on_failure:\n    name: record_env\n    \
         command: \"printf '%s=%s\\n' \\\"$ARC_FAILED_STEP\\\" \\\"$ARC_EXIT_CODE\\\" > failure.env\"\n\
         steps:\n  - name: tamper\n    command: \"printf '%s\\n' 'SELECT __arc_conn_down;' > chk.sql\"\n  \
         - name: chk\n    check: chk.sql\n    risk: tampered check\n",
    );
    p.write("chk.sql", "SELECT 1 WHERE false;\n");
    let out = p.run();
    assert_eq!(out.code, Some(2), "{}", out.both());
    assert!(
        out.stderr.contains("internal connection secret"),
        "{}",
        out.both()
    );
    assert!(
        !out.stderr.contains("PG_PASSWORD"),
        "must refuse tampered check before validating unused connection:\n{}",
        out.both()
    );
    assert_eq!(
        std::fs::read_to_string(p.dir().join("failure.env")).unwrap(),
        "chk=refused\n"
    );
}

// A local step whose column name happens to match a remote connection name (`id`) neither
// attaches that connection nor becomes permanently stale on unchanged reruns.
#[test]
fn incidental_column_matching_remote_connection_name_stays_fresh_and_local() {
    let p = Protocol::new(
        "name: col_name\nconnections:\n  id:\n    type: postgres\n    host: 127.0.0.1\n    \
         port: 1\n    database: nope\n    credentials:\n      password: PG_ID_UNSET_PW\n\
         steps:\n  - name: mk\n    sql: mk.sql\n  - name: ins\n    sql: ins.sql\n",
    );
    p.write("mk.sql", "CREATE TABLE IF NOT EXISTS audit (id INTEGER);\n");
    p.write("ins.sql", "INSERT INTO audit (id) VALUES (1);\n");
    p.run().ok();
    let answer = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM audit"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer), &json!([[1]]));

    // Second run with no changes must skip `ins` rather than re-inserting or failing on `id`.
    let out2 = p.run().ok();
    assert!(
        out2.stdout.contains("Skipped ins"),
        "expected unchanged local insert to skip:\n{}",
        out2.both()
    );
    let answer2 = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM audit"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer2), &json!([[1]]));
}

// A step reading a stored view over a local SQLite connection skips when unchanged (without
// `--force`) and reruns automatically when the underlying SQLite file changes.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn stored_view_consumer_skips_when_unchanged_and_reruns_when_sqlite_file_changes() {
    let p = Protocol::new(
        "name: stored_view_stale\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n\
         steps:\n  - name: mk_view\n    sql: mk_view.sql\n",
    );
    make_up_sqlite(&p);
    p.write("mk_view.sql", "CREATE VIEW v AS SELECT * FROM up.t;\n");
    p.run().ok();

    // Now the manifest holds only the consumer step reading the stored view `v`.
    p.write(
        "arcform.yaml",
        "name: stored_view_stale\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n\
         steps:\n  - name: use_view\n    sql: use_view.sql\n",
    );
    p.write(
        "use_view.sql",
        "CREATE OR REPLACE TABLE res AS SELECT * FROM v;\n",
    );
    p.run().ok();
    let answer = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM res"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer), &json!([[1]]));

    // Unchanged run without `--force` skips `use_view`.
    let out2 = p.run().ok();
    assert!(
        out2.stdout.contains("Skipped use_view"),
        "expected unchanged consumer to skip:\n{}",
        out2.both()
    );

    // Updating the SQLite file behind stored view `v` makes `use_view` rerun without `--force`.
    p.sqlite("ATTACH 'data/up.sqlite' AS s (TYPE sqlite); INSERT INTO s.t VALUES (2);");
    let out3 = p.run().ok();
    assert!(
        out3.stdout.contains("Ran use_view"),
        "expected consumer to rerun after up.sqlite changed:\n{}",
        out3.both()
    );
    let answer3 = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM res"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer3), &json!([[2]]));
}

// A skipped fresh step does not overwrite a view replacement performed by `on_init`, so a
// downstream consumer attaches the connection referenced by `on_init`'s replacement.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn skipped_step_does_not_overwrite_on_init_view_replacement() {
    let p = Protocol::new(
        "name: init_override\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n  \
         other:\n    type: sqlite\n    path: data/other.sqlite\n\
         steps:\n  - name: mk_view\n    sql: mk_view.sql\n  \
         - name: use_view\n    sql: use_view.sql\n",
    );
    make_up_sqlite(&p);
    p.sqlite(
        "ATTACH 'data/other.sqlite' AS s (TYPE sqlite); \
         CREATE TABLE s.t AS SELECT 99 AS id;",
    );
    p.write(
        "mk_view.sql",
        "CREATE OR REPLACE VIEW v AS SELECT * FROM up.t;\n",
    );
    p.write(
        "use_view.sql",
        "CREATE OR REPLACE TABLE res AS SELECT * FROM v;\n",
    );
    p.run().ok();
    let answer = p
        .arc(&["sql", "query", "SELECT id FROM res"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer), &json!([[1]]));

    // Add an `on_init` hook that replaces `v` to read `other.t`, WITHOUT editing `use_view.sql`.
    // `mk_view` must stay skipped while `use_view` reruns because its effective connection
    // changed from `up` to `other`, and persists `other`'s hash and SQLite file artifact hash.
    p.write(
        "arcform.yaml",
        "name: init_override\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n  \
         other:\n    type: sqlite\n    path: data/other.sqlite\n\
         hooks:\n  on_init:\n    name: swap_v\n    sql: swap_v.sql\n\
         steps:\n  - name: mk_view\n    sql: mk_view.sql\n  \
         - name: use_view\n    sql: use_view.sql\n",
    );
    p.write(
        "swap_v.sql",
        "CREATE OR REPLACE VIEW v AS SELECT * FROM other.t;\n",
    );
    let out = p.run().ok();
    assert!(
        out.stdout.contains("Skipped mk_view"),
        "expected mk_view to stay skipped:\n{}",
        out.both()
    );
    assert!(
        out.stdout.contains("Ran use_view"),
        "expected use_view to rerun when on_init redirected v to other:\n{}",
        out.both()
    );
    let answer2 = p
        .arc(&["sql", "query", "SELECT id FROM res"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer2), &json!([[99]]));

    // An unchanged rerun skips both steps, and mutating `other.sqlite` reruns `use_view`
    // without `--force`.
    let out3 = p.run().ok();
    assert!(
        out3.stdout.contains("Skipped mk_view") && out3.stdout.contains("Skipped use_view"),
        "expected both steps to skip on unchanged rerun:\n{}",
        out3.both()
    );
    p.sqlite("ATTACH 'data/other.sqlite' AS s (TYPE sqlite); INSERT INTO s.t VALUES (100);");
    let out4 = p.run().ok();
    assert!(
        out4.stdout.contains("Skipped mk_view") && out4.stdout.contains("Ran use_view"),
        "expected use_view to rerun when other.sqlite changed:\n{}",
        out4.both()
    );
    let answer4 = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM res"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer4), &json!([[2]]));
}

// A CTE shadowing a persistent view backed by a remote connection neither attaches that
// connection nor turns an unchanged local step permanently stale.
#[test]
fn cte_shadowing_remote_view_stays_local_and_skips_on_rerun() {
    let p = Protocol::new(
        "name: cte_shadow\ndb: local.duckdb\nconnections:\n  down:\n    type: postgres\n    \
         host: 127.0.0.1\n    port: 1\n    database: nope\n    credentials:\n      \
         password: PG_CTE_UNSET_PW\n\
         steps:\n  - name: mk\n    sql: mk.sql\n  - name: ins\n    sql: ins.sql\n",
    );
    // Seed a stored view `v` that references `down.t` using a local DuckDB file as `down`.
    let seed = Command::new("duckdb")
        .current_dir(p.dir())
        .arg("local.duckdb")
        .arg("-c")
        .arg("ATTACH 'down.duckdb' AS down; CREATE TABLE down.t AS SELECT 99 AS id; CREATE VIEW v AS SELECT * FROM down.t;")
        .output()
        .expect("duckdb CLI available");
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    p.write("mk.sql", "CREATE TABLE IF NOT EXISTS audit (id INTEGER);\n");
    p.write(
        "ins.sql",
        "WITH v AS (SELECT 1 AS id) INSERT INTO audit SELECT id FROM v;\n",
    );
    p.run().ok();

    let answer1 = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM audit"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer1), &json!([[1]]));

    // Second run must skip `ins` without failing on `down`'s unset password or duplicating rows.
    let out2 = p.run().ok();
    assert!(
        out2.stdout.contains("Skipped ins"),
        "expected CTE-shadowed local insert to skip:\n{}",
        out2.both()
    );
    let answer2 = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM audit"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer2), &json!([[1]]));
}

// Catalogue metadata queries such as `duckdb_tables()` attach declared connections so
// catalog introspection sees external tables.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn duckdb_tables_catalog_query_attaches_declared_connections() {
    let p = Protocol::new(
        "name: cat_meta\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n\
         steps:\n  - name: inspect\n    sql: inspect.sql\n",
    );
    make_up_sqlite(&p);
    p.write(
        "inspect.sql",
        "CREATE OR REPLACE TABLE found AS \
         SELECT count(*) AS n FROM duckdb_tables() WHERE database_name = 'up';\n",
    );
    p.run().ok();
    let answer = p
        .arc(&["sql", "query", "SELECT n FROM found"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer), &json!([[1]]));
}

// A generated SQL file referencing a local SQLite connection records the runtime
// connection hash and skips cleanly on an unchanged second run without duplicating rows.
#[test]
#[ignore = "needs DuckDB's sqlite extension installed"]
fn generated_sql_file_with_connection_skips_on_unchanged_second_run() {
    let p = Protocol::new(
        "name: gen_sqlite\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n\
         steps:\n  - name: mk_audit\n    sql: mk_audit.sql\n  \
         - name: gen\n    command: \"printf '%s\\n' 'INSERT INTO audit SELECT id FROM up.t;' > gen.sql\"\n    \
           preconditions:\n      - command: \"test -f gen.sql\"\n  \
         - name: run_gen\n    sql: gen.sql\n",
    );
    make_up_sqlite(&p);
    p.write(
        "mk_audit.sql",
        "CREATE TABLE IF NOT EXISTS audit (id INTEGER);\n",
    );
    p.run().ok();
    let answer1 = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM audit"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer1), &json!([[1]]));

    let out2 = p.run().ok();
    assert!(
        out2.stdout.contains("Skipped run_gen"),
        "expected generated SQL step to skip on unchanged rerun:\n{}",
        out2.both()
    );
    let answer2 = p
        .arc(&["sql", "query", "SELECT count(*) AS n FROM audit"], &[])
        .ok()
        .json();
    assert_eq!(rows(&answer2), &json!([[1]]));
}

#[test]
fn sql_naming_a_mongodb_connection_points_to_mongodb_read() {
    let expected = "'docs' is a MongoDB connection, which SQL cannot read. Use a mongodb_read \
                    step to bring its rows in";

    // DuckDB SQL reading a table qualified by a MongoDB connection name.
    let direct = Protocol::new(
        "name: mongo_sql\nconnections:\n  docs:\n    type: mongodb\n    host: 127.0.0.1\n    \
         database: app\nsteps:\n  - name: pull\n    sql: pull.sql\n",
    );
    direct.write(
        "pull.sql",
        "CREATE TABLE out AS SELECT * FROM docs.orders;\n",
    );
    let out = direct.run();
    assert_ne!(out.code, Some(0), "expected failure:\n{}", out.both());
    assert!(
        out.stderr.contains(expected) || out.stdout.contains(expected),
        "expected refusal pointing at mongodb_read:\n{}",
        out.both()
    );

    // A passthrough step naming a MongoDB connection via `connection:`.
    let passthrough = Protocol::new(
        "name: mongo_pass\nconnections:\n  docs:\n    type: mongodb\n    host: 127.0.0.1\n    \
         database: app\nsteps:\n  - name: pull\n    connection: docs\n    sql: pull.sql\n",
    );
    passthrough.write("pull.sql", "SELECT * FROM orders;\n");
    let out = passthrough.run();
    assert_ne!(out.code, Some(0), "expected failure:\n{}", out.both());
    assert!(
        out.stderr.contains(expected) || out.stdout.contains(expected),
        "expected refusal pointing at mongodb_read:\n{}",
        out.both()
    );
}
