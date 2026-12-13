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
//! one case added here is a `break:` under a top-level `engine: postgres`.

#[allow(dead_code)]
mod common;

use serde_json::{Value, json};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(self.dir())
            .args(args)
            .env("ARCFORM_DB_DIR", self.root.path().join("arc-db"));
        for var in CLEARED {
            cmd.env_remove(var);
        }
        let out = cmd.envs(env.iter().copied()).output().expect("spawn arc");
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
// A live Postgres, on demand
// ---------------------------------------------------------------------------------------

/// The parts of a `postgresql://user:password@host:port/database` address.
struct Dsn {
    user: String,
    password: String,
    host: String,
    port: String,
    database: String,
}

fn parse_dsn(dsn: &str) -> Dsn {
    let usage = "ARC_TEST_PG_DSN must read postgresql://user:password@host:port/database";
    let rest = dsn
        .strip_prefix("postgresql://")
        .or_else(|| dsn.strip_prefix("postgres://"))
        .expect(usage);
    let (auth, place) = rest.rsplit_once('@').expect(usage);
    let (user, password) = auth.split_once(':').expect(usage);
    let (address, database) = place.split_once('/').expect(usage);
    let (host, port) = address.rsplit_once(':').expect(usage);
    Dsn {
        user: user.into(),
        password: password.into(),
        host: host.into(),
        port: port.into(),
        database: database.into(),
    }
}

// Against a real Postgres: a DuckDB step reads the attached catalogue, and a step on the
// connection sends its query there verbatim, quotes and all, landing its rows locally.
// The password never reaches the run log.
#[test]
#[ignore = "not run by CI: needs a live Postgres named by ARC_TEST_PG_DSN and DuckDB's postgres extension"]
fn a_live_postgres_attaches_and_passes_a_query_through() {
    let dsn = std::env::var("ARC_TEST_PG_DSN")
        .expect("set ARC_TEST_PG_DSN to postgresql://user:password@host:port/database");
    let dsn = parse_dsn(&dsn);
    let p = Protocol::new(&format!(
        "name: live\ndotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    \
         host: {}\n    port: {}\n    database: {}\n    credentials:\n      \
         user: ARC_LIVE_PG_USER\n      password: ARC_LIVE_PG_PASSWORD\nsteps:\n  \
         - name: schemata\n    sql: schemata.sql\n  \
         - name: greeting\n    sql: greeting.sql\n    connection: app_db\n",
        dsn.host, dsn.port, dsn.database
    ));
    p.write(
        ".env",
        &format!(
            "ARC_LIVE_PG_USER={}\nARC_LIVE_PG_PASSWORD={}\n",
            dsn.user, dsn.password
        ),
    );
    p.write(
        "schemata.sql",
        "CREATE OR REPLACE TABLE schemata AS SELECT count(*) AS n FROM app_db.information_schema.schemata;\n",
    );
    p.write(
        "greeting.sql",
        "SELECT 'O''Brien' AS name, $$dollar 'quoted'$$ AS note, 1::int4 AS one;\n",
    );
    p.run().ok();
    let greeting = p
        .arc(
            &["sql", "query", "SELECT name, note, one FROM greeting"],
            &[],
        )
        .ok();
    assert_eq!(
        rows(&greeting.json()),
        &json!([["O'Brien", "dollar 'quoted'", 1]])
    );
    let record = std::fs::read_to_string(
        std::fs::read_dir(p.dir().join("build/.arcform/runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .unwrap(),
    )
    .unwrap();
    assert!(
        !record.contains(&dsn.password),
        "the password is in the run log"
    );
}
