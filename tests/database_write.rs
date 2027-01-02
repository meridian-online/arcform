//! `database_write@1`, end to end through the real `arc` binary: a table of a Protocol
//! written to a table in a database file, replaced or added to, and each case in which
//! the step refuses to write.
//!
//! Most tests write to a DuckDB file, which needs no extension. Those in [`sqlite`] write
//! to a SQLite file, which needs DuckDB's `sqlite` extension already installed, so they
//! are `#[ignore]`d for the default test step and run in CI's `test-duckdb-lineage` job
//! (locally: `cargo test --workspace --test tools database_write:: -- --include-ignored`). Every
//! test runs a SQL step, so each needs a DuckDB 2 `duckdb` CLI on PATH. The same step
//! against a PostgreSQL and a MySQL server is in `tests/live_services.rs`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

#[allow(unused_imports)]
use crate::common;

/// The kind of file a test writes to.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Duckdb,
    Sqlite,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Duckdb => "duckdb",
            Kind::Sqlite => "sqlite",
        }
    }
}

/// Two regions, as the step's table first holds them.
const TWO: &str = "('north', 10), ('south', 20)";
/// Three, one of them new.
const THREE: &str = "('north', 11), ('south', 21), ('west', 31)";

/// A Protocol whose `summary` step makes `region_summary` and whose `send` step writes
/// it to `region_summary` in the database file `data/app.<kind>`.
struct Shop {
    _root: tempfile::TempDir,
    dir: PathBuf,
    kind: Kind,
}

impl Shop {
    /// `send` is the rest of the step's `with:`, after `table`, `connection` and `into`.
    fn new(kind: Kind, send: &str) -> Self {
        Self::with_manifest(kind, &manifest(kind, "read_only: false", send, ""))
    }

    fn with_manifest(kind: Kind, manifest: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("shop");
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(dir.join("arcform.yaml"), manifest).unwrap();
        let shop = Shop {
            _root: root,
            dir,
            kind,
        };
        shop.rows(TWO);
        // The file is there before the first run: a connection names a database that
        // exists, and arc makes tables in it, not the database.
        shop.app("CREATE TABLE app_db.main.__made (x INTEGER); DROP TABLE app_db.main.__made;");
        shop
    }

    /// Set the rows `summary` makes, as `(region, amount)` values.
    fn rows(&self, values: &str) {
        self.model(&format!(
            "SELECT * FROM (VALUES {values}) AS t(region, amount)"
        ));
    }

    /// Set the query `summary` makes its table from.
    fn model(&self, select: &str) {
        std::fs::write(
            self.dir.join("models/summary.sql"),
            format!("CREATE OR REPLACE TABLE region_summary AS {select};\n"),
        )
        .unwrap();
    }

    fn file(&self) -> PathBuf {
        self.dir.join(format!("data/app.{}", self.kind.name()))
    }

    /// A DuckDB of the test's own with the database file `path` attached as `app_db`.
    fn open(&self, path: &Path) -> duckdb::Connection {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let options = match self.kind {
            Kind::Duckdb => "",
            Kind::Sqlite => " (TYPE sqlite)",
        };
        if self.kind == Kind::Sqlite {
            conn.execute_batch("LOAD sqlite;").unwrap();
        }
        conn.execute_batch(&format!("ATTACH '{}' AS app_db{options};", path.display()))
            .unwrap();
        conn
    }

    /// Run `sql` in the database file, where it is `app_db`.
    fn app(&self, sql: &str) {
        self.open(&self.file())
            .execute_batch(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// The rows of `sql`, read from the database file, each as text, sorted.
    fn read(&self, sql: &str) -> Vec<String> {
        self.read_at(&self.file(), sql)
    }

    fn read_at(&self, path: &Path, sql: &str) -> Vec<String> {
        let conn = self.open(path);
        let mut statement = conn
            .prepare(&format!("SELECT t::VARCHAR FROM ({sql}) AS t ORDER BY 1"))
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// What `region_summary` holds in the database file.
    fn summary(&self) -> Vec<String> {
        self.read("SELECT region, amount FROM app_db.main.region_summary")
    }

    fn arc(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", self.dir.join("../history"))
            .env_remove("ARC_PUBLISH")
            .env_remove("ARC_TARGET")
            .args(args)
            .output()
            .expect("spawn arc");
        (
            out.status.code(),
            common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
            common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
        )
    }

    fn logs(&self) -> BTreeSet<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.dir.join("build/.arcform/runs")) else {
            return BTreeSet::new();
        };
        entries
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect()
    }

    /// One `arc run` that must succeed, returning the whole parsed run log and what the
    /// run printed.
    fn run_log(&self) -> (Value, String) {
        let before = self.logs();
        let (code, stdout, stderr) = self.arc(&["run"]);
        assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let after = self.logs();
        let new: Vec<_> = after.difference(&before).collect();
        assert_eq!(new.len(), 1, "one run writes one run log: {new:?}");
        let log: Value = serde_json::from_slice(&std::fs::read(new[0]).unwrap()).unwrap();
        (log, format!("{stdout}{stderr}"))
    }

    /// One `arc run` that must succeed, returning the `send` step's report and what the
    /// run printed.
    fn run(&self) -> (Value, String) {
        let (log, out) = self.run_log();
        let send = log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "send")
            .unwrap_or_else(|| panic!("no send step in {log}"));
        (send["report"].clone(), out)
    }

    /// The rows of `sql`, read from the Protocol's own DuckDB database (`build/shop.duckdb`).
    fn protocol_rows(&self, sql: &str) -> Vec<String> {
        let conn = duckdb::Connection::open(self.dir.join("build/shop.duckdb")).unwrap();
        let mut statement = conn
            .prepare(&format!("SELECT t::VARCHAR FROM ({sql}) AS t ORDER BY 1"))
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// One `arc run` that must fail, returning everything it printed.
    fn run_fails(&self) -> String {
        self.run_fails_with(&["run"])
    }

    fn run_fails_with(&self, args: &[&str]) -> String {
        let (code, stdout, stderr) = self.arc(args);
        assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        format!("{stdout}{stderr}")
    }
}

/// The manifest: `connection` is the connection's last line, `send` the rest of the
/// write step's `with:`, and `between` any steps between the two.
fn manifest(kind: Kind, connection: &str, send: &str, between: &str) -> String {
    let kind = kind.name();
    format!(
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: {kind}\n    path: data/app.{kind}\n    {connection}\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n{between}  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app_db\n      into: region_summary\n{send}"
    )
}

const REPLACE: &str = "      mode: replace\n";
const REPLACE_EXISTING: &str = "      mode: replace\n      existing: true\n";
const ADD_NEW: &str = "      mode: add_new\n      key: [region]\n";

fn rows(pairs: &[(&str, i64)]) -> Vec<String> {
    let mut rows: Vec<String> = pairs
        .iter()
        .map(|(region, amount)| format!("{{'region': {region}, 'amount': {amount}}}"))
        .collect();
    rows.sort();
    rows
}

fn replace_creates_then_refills(kind: Kind) {
    let shop = Shop::new(kind, REPLACE);
    let (report, _) = shop.run();
    assert_eq!(report["connection"], "app_db", "{report}");
    assert_eq!(report["into"], "main.region_summary", "{report}");
    assert_eq!(report["created"], true, "{report}");
    assert_eq!(report["deleted"], 0, "{report}");
    assert_eq!(report["inserted"], 2, "{report}");
    assert_eq!(report["already_present"], 0, "{report}");
    assert_eq!(report["added_columns"], serde_json::json!([]), "{report}");
    assert!(report["seconds"].is_number(), "{report}");
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));

    shop.rows(THREE);
    let (report, _) = shop.run();
    assert_eq!(report["created"], false, "{report}");
    assert_eq!(report["deleted"], 2, "{report}");
    assert_eq!(report["inserted"], 3, "{report}");
    assert_eq!(
        shop.summary(),
        rows(&[("north", 11), ("south", 21), ("west", 31)])
    );
}

#[test]
fn replace_creates_a_missing_table_then_refills_it() {
    replace_creates_then_refills(Kind::Duckdb);
}

fn replace_keeps_index_and_view(kind: Kind) {
    let shop = Shop::new(kind, REPLACE_EXISTING);
    shop.app(
        "CREATE TABLE app_db.main.region_summary (region VARCHAR, amount BIGINT); \
         INSERT INTO app_db.main.region_summary VALUES ('old', 1); \
         CREATE INDEX by_region ON app_db.main.region_summary (region); \
         CREATE VIEW app_db.main.big_regions AS \
         SELECT region FROM region_summary WHERE amount > 15;",
    );
    let (report, _) = shop.run();
    assert_eq!(report["created"], false, "{report}");
    assert_eq!(report["deleted"], 1, "{report}");
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));
    assert_eq!(
        shop.read("SELECT region FROM app_db.main.big_regions"),
        ["{'region': south}"]
    );
    let index = match kind {
        Kind::Duckdb => {
            "SELECT index_name AS name FROM duckdb_indexes() WHERE database_name = 'app_db'"
        }
        Kind::Sqlite => {
            "SELECT name FROM sqlite_query('app_db', \
             'SELECT name FROM sqlite_master WHERE type = ''index''')"
        }
    };
    assert_eq!(shop.read(index), ["{'name': by_region}"]);
}

#[test]
fn replace_keeps_the_tables_index_and_view() {
    replace_keeps_index_and_view(Kind::Duckdb);
}

fn failure_leaves_old_rows(kind: Kind) {
    let shop = Shop::new(kind, REPLACE_EXISTING);
    shop.app(
        "CREATE TABLE app_db.main.region_summary \
         (region VARCHAR, amount BIGINT CHECK (amount < 100)); \
         INSERT INTO app_db.main.region_summary VALUES ('old', 1), ('older', 2);",
    );
    shop.rows("('north', 10), ('south', 200), ('west', 30)");
    let said = shop.run_fails();
    assert!(said.contains("failed and was undone"), "{said}");
    assert_eq!(
        shop.summary(),
        rows(&[("old", 1), ("older", 2)]),
        "the old rows are all there"
    );
}

#[test]
fn a_failure_part_way_leaves_the_old_rows() {
    failure_leaves_old_rows(Kind::Duckdb);
}

fn add_new_adds_once(kind: Kind) {
    let shop = Shop::new(kind, ADD_NEW);
    shop.rows(THREE);
    let (report, _) = shop.run();
    assert_eq!(report["created"], true, "{report}");
    assert_eq!(report["inserted"], 3, "{report}");

    // A value someone edits by hand is theirs: the row's key is there, so it is left.
    shop.app("UPDATE app_db.main.region_summary SET amount = 999 WHERE region = 'north';");
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 0, "{report}");
    assert_eq!(report["already_present"], 3, "{report}");
    assert_eq!(report["deleted"], 0, "{report}");
    assert_eq!(
        shop.summary(),
        rows(&[("north", 999), ("south", 21), ("west", 31)])
    );

    shop.rows("('north', 11), ('east', 41)");
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 1, "{report}");
    assert_eq!(report["already_present"], 1, "{report}");
    assert_eq!(
        shop.summary(),
        rows(&[("east", 41), ("north", 999), ("south", 21), ("west", 31)])
    );
}

#[test]
fn add_new_twice_adds_once_and_leaves_existing_rows_alone() {
    add_new_adds_once(Kind::Duckdb);
}

/// A table that was there before the Protocol, holding one row.
const THEIRS: &str = "CREATE TABLE app_db.main.region_summary (region VARCHAR, amount BIGINT); \
     INSERT INTO app_db.main.region_summary VALUES ('theirs', 7);";

#[test]
fn each_refusal_says_why_and_writes_nothing() {
    // The connection is read-only, said or left unsaid.
    for setting in ["read_only: true", "options: {}"] {
        let shop = Shop::with_manifest(
            Kind::Duckdb,
            &manifest(Kind::Duckdb, setting, REPLACE_EXISTING, ""),
        );
        shop.app(THEIRS);
        let said = shop.run_fails();
        assert!(
            said.contains(
                "connection 'app_db' is read-only. Set read_only: false on it to let this \
                 Protocol write there"
            ),
            "{setting}: {said}"
        );
        assert_eq!(shop.summary(), rows(&[("theirs", 7)]), "{setting}");
    }

    // The step has a column the table lacks, and lacks one the table needs.
    let shop = Shop::new(Kind::Duckdb, REPLACE_EXISTING);
    shop.app(
        "CREATE TABLE app_db.main.region_summary \
         (region VARCHAR, total BIGINT NOT NULL, noted VARCHAR, \
         seen TIMESTAMP NOT NULL DEFAULT current_timestamp); \
         INSERT INTO app_db.main.region_summary (region, total) VALUES ('theirs', 7);",
    );
    let said = shop.run_fails();
    assert!(
        said.contains(
            "main.region_summary does not match send: send has amount, which \
             main.region_summary lacks; main.region_summary needs total, which send lacks"
        ),
        "{said}"
    );
    assert_eq!(
        shop.read("SELECT region, total FROM app_db.main.region_summary"),
        ["{'region': theirs, 'total': 7}"]
    );

    // Other tables point at the rows a replace would delete.
    let shop = Shop::new(Kind::Duckdb, REPLACE_EXISTING);
    shop.app(
        "CREATE TABLE app_db.main.region_summary (region VARCHAR PRIMARY KEY, amount BIGINT); \
         INSERT INTO app_db.main.region_summary VALUES ('theirs', 7); \
         CREATE TABLE app_db.main.stores \
         (id INTEGER, region VARCHAR REFERENCES region_summary (region)); \
         INSERT INTO app_db.main.stores VALUES (1, 'theirs');",
    );
    let said = shop.run_fails();
    assert!(
        said.contains("main.region_summary cannot be replaced: main.stores point to its rows"),
        "{said}"
    );
    assert_eq!(shop.summary(), rows(&[("theirs", 7)]));

    // A key that some row leaves empty, and one two rows share.
    let shop = Shop::new(Kind::Duckdb, ADD_NEW);
    shop.rows("('north', 10), (NULL, 20), (NULL, 30)");
    let said = shop.run_fails();
    assert!(said.contains("2 rows of send have no region"), "{said}");
    shop.rows("('north', 10), ('north', 20), ('south', 30)");
    let said = shop.run_fails();
    assert!(
        said.contains("1 values of region appear more than once in send"),
        "{said}"
    );
    assert_eq!(
        shop.read("SELECT table_name FROM duckdb_tables() WHERE database_name = 'app_db'"),
        Vec::<String>::new(),
        "no table was made"
    );

    // A view is not a table.
    let shop = Shop::new(Kind::Duckdb, REPLACE_EXISTING);
    shop.app("CREATE VIEW app_db.main.region_summary AS SELECT 'theirs' AS region, 7 AS amount;");
    let said = shop.run_fails();
    assert!(said.contains("main.region_summary is a view"), "{said}");
}

#[test]
fn a_lookalike_table_made_elsewhere_is_refused() {
    let shop = Shop::new(Kind::Duckdb, REPLACE);
    shop.app(THEIRS);
    let said = shop.run_fails();
    assert!(
        said.contains(
            "main.region_summary already exists in app_db, and this Protocol did not make \
             it. If you mean to use it, add existing: true to step 'send'"
        ),
        "{said}"
    );
    assert_eq!(
        shop.summary(),
        rows(&[("theirs", 7)]),
        "the row is still there"
    );
}

#[test]
fn a_connection_pointed_elsewhere_is_refused() {
    let shop = Shop::new(Kind::Duckdb, REPLACE);
    shop.run();
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));

    // The same connection name, now naming a second file that holds a table of the
    // same name: not the table this step made.
    let second = shop.dir.join("data/second.duckdb");
    shop.open(&second).execute_batch(THEIRS).unwrap();
    let elsewhere = manifest(Kind::Duckdb, "read_only: false", REPLACE, "")
        .replace("data/app.duckdb", "data/second.duckdb");
    std::fs::write(shop.dir.join("arcform.yaml"), elsewhere).unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("already exists in app_db, and this Protocol did not make it"),
        "{said}"
    );
    assert_eq!(
        shop.read_at(
            &second,
            "SELECT region, amount FROM app_db.main.region_summary"
        ),
        rows(&[("theirs", 7)])
    );
}

fn new_column_is_added(kind: Kind) {
    let shop = Shop::new(kind, REPLACE);
    shop.run();

    shop.model("SELECT *, amount * 0.1 AS tax FROM (VALUES ('north', 10)) AS t(region, amount)");
    let (report, _) = shop.run();
    assert_eq!(
        report["added_columns"],
        serde_json::json!(["tax"]),
        "{report}"
    );
    assert_eq!(report["created"], false, "{report}");
    assert_eq!(
        shop.read("SELECT region, amount, tax FROM app_db.main.region_summary"),
        ["{'region': north, 'amount': 10, 'tax': 1.0}"]
    );
    // The added column is remembered: the next run adds nothing.
    let (report, _) = shop.run();
    assert_eq!(report["added_columns"], serde_json::json!([]), "{report}");

    // A column that has gone, or changed its type, is the author's to settle.
    shop.model("SELECT region, amount FROM (VALUES ('north', 10)) AS t(region, amount)");
    let said = shop.run_fails();
    assert!(
        said.contains(
            "main.region_summary does not match send: send no longer has tax, which it had \
             when it made main.region_summary"
        ),
        "{said}"
    );
    shop.model(
        "SELECT region, amount::VARCHAR AS amount, 1.0::DOUBLE AS tax \
         FROM (VALUES ('north', 10)) AS t(region, amount)",
    );
    let said = shop.run_fails();
    assert!(
        said.contains("amount was INTEGER when send made main.region_summary, and is now VARCHAR"),
        "{said}"
    );
    assert_eq!(
        shop.read("SELECT region, amount, tax FROM app_db.main.region_summary"),
        ["{'region': north, 'amount': 10, 'tax': 1.0}"]
    );
}

#[test]
fn a_new_column_is_added_to_a_table_the_step_made() {
    new_column_is_added(Kind::Duckdb);
}

#[test]
fn existing_true_lets_a_fresh_machine_write() {
    let shop = Shop::new(Kind::Duckdb, REPLACE);
    shop.run();

    // Another computer has the Protocol and the database, and none of arc's records.
    std::fs::remove_dir_all(shop.dir.join("build")).unwrap();
    shop.rows(THREE);
    let said = shop.run_fails();
    assert!(said.contains("add existing: true to step 'send'"), "{said}");
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));

    std::fs::remove_dir_all(shop.dir.join("build")).unwrap();
    std::fs::write(
        shop.dir.join("arcform.yaml"),
        manifest(Kind::Duckdb, "read_only: false", REPLACE_EXISTING, ""),
    )
    .unwrap();
    let (report, said) = shop.run();
    assert_eq!(report["created"], false, "{report}");
    assert_eq!(report["deleted"], 2, "{report}");
    assert_eq!(report["inserted"], 3, "{report}");
    assert!(!said.contains("To run this on another computer"), "{said}");
}

#[test]
fn the_run_that_creates_the_table_prints_the_line_to_add() {
    let shop = Shop::new(Kind::Duckdb, REPLACE);
    let (_, said) = shop.run();
    assert!(
        said.contains("To run this on another computer, add existing: true to step 'send'"),
        "{said}"
    );
    // The table is there now, so a second run has nothing to say of it.
    let (_, said) = shop.run();
    assert!(!said.contains("To run this on another computer"), "{said}");
}

#[test]
fn replace_with_no_rows_empties_the_table_and_says_so() {
    let shop = Shop::new(Kind::Duckdb, REPLACE);
    shop.run();
    shop.model("SELECT * FROM (VALUES ('north', 10)) AS t(region, amount) WHERE false");
    let (report, said) = shop.run();
    assert_eq!(report["deleted"], 2, "{report}");
    assert_eq!(report["inserted"], 0, "{report}");
    assert!(
        said.contains("send had no rows, so main.region_summary is now empty"),
        "{said}"
    );
    assert_eq!(shop.summary(), Vec::<String>::new());
}

#[test]
fn a_failing_error_check_stops_the_write() {
    let check = "  - name: amounts_are_small\n    check: checks/small.sql\n    \
                 risk: a large amount is sent to the app\n";
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        &manifest(Kind::Duckdb, "read_only: false", REPLACE_EXISTING, check),
    );
    std::fs::create_dir_all(shop.dir.join("checks")).unwrap();
    std::fs::write(
        shop.dir.join("checks/small.sql"),
        "SELECT region FROM region_summary WHERE amount >= 20;\n",
    )
    .unwrap();
    shop.app(THEIRS);
    let said = shop.run_fails();
    assert!(said.contains("amounts_are_small"), "{said}");
    assert_eq!(shop.summary(), rows(&[("theirs", 7)]));
}

/// The check guards the step whatever schema the step spells its table with.
#[test]
fn a_failing_error_check_stops_a_write_of_a_table_named_with_its_schema() {
    let check = "  - name: amounts_are_small\n    check: checks/small.sql\n    \
                 risk: a large amount is sent to the app\n";
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        &manifest(Kind::Duckdb, "read_only: false", REPLACE_EXISTING, check)
            .replace("table: region_summary", "table: main.region_summary"),
    );
    std::fs::create_dir_all(shop.dir.join("checks")).unwrap();
    std::fs::write(
        shop.dir.join("checks/small.sql"),
        "SELECT region FROM region_summary WHERE amount >= 20;\n",
    )
    .unwrap();
    shop.app(THEIRS);
    let said = shop.run_fails();
    assert!(said.contains("amounts_are_small"), "{said}");
    assert_eq!(shop.summary(), rows(&[("theirs", 7)]));

    // And a check of the table placed after the step is refused, as for a bare name.
    let after = "  - name: amounts_are_small\n    check: checks/small.sql\n    \
                 risk: a large amount is sent to the app\n";
    let late = manifest(Kind::Duckdb, "read_only: false", REPLACE_EXISTING, "") + after;
    for table in ["table: region_summary", "table: main.region_summary"] {
        std::fs::write(
            shop.dir.join("arcform.yaml"),
            late.replace("table: region_summary", table),
        )
        .unwrap();
        let said = shop.run_fails();
        assert!(said.contains("amounts_are_small"), "{table}: {said}");
        assert_eq!(shop.summary(), rows(&[("theirs", 7)]), "{table}");
    }
}

#[test]
fn read_only_on_the_command_line_refuses_the_write() {
    let shop = Shop::new(Kind::Duckdb, REPLACE);
    shop.run();
    shop.rows(THREE);
    let said = shop.run_fails_with(&["run", "--read-only", "app_db"]);
    assert!(said.contains("connection 'app_db' is read-only"), "{said}");
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));
}

#[cfg(unix)]
#[test]
fn snowflake_read_only_refuses_write_without_starting_python() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let bin_dir = dir.join("trap_bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let marker = dir.join("uv_was_invoked");
    let trap_uv = bin_dir.join("uv");
    std::fs::write(
        &trap_uv,
        format!(
            "#!/bin/sh\necho invoked > '{}'\nexit 99\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&trap_uv, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(
        dir.join("arcform.yaml"),
        "name: sf_ro_test\n\
         connections:\n\
         \x20 wh:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-test\n\
         \x20   database: ANALYTICS\n\
         \x20   schema: PUBLIC\n\
         \x20   read_only: false\n\
         \x20   credentials:\n\
         \x20     token: SF_RO_TEST_TOKEN\n\
         steps:\n\
         \x20 - name: summary\n\
         \x20   sql: summary.sql\n\
         \x20 - name: send\n\
         \x20   op: database_write@1\n\
         \x20   with:\n\
         \x20     table: summary\n\
         \x20     connection: wh\n\
         \x20     into: PUBLIC.out_tbl\n\
         \x20     mode: replace\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id;\n",
    )
    .unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let path_with_trap = format!("{}:{orig_path}", bin_dir.display());
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .args(["run", "--read-only", "wh"])
        .env("PATH", path_with_trap)
        .env("SF_RO_TEST_TOKEN", "never-sent-secret-token")
        .output()
        .expect("run arc");
    let said = common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "expected refusal, got:\n{said}");
    assert!(
        said.contains("connection 'wh' is read-only"),
        "expected read-only refusal, got:\n{said}"
    );
    assert!(
        !marker.exists(),
        "--read-only must refuse the Snowflake write without starting uv/Python"
    );
    assert!(
        !said.contains("never-sent-secret-token"),
        "secret token leaked in output:\n{said}"
    );
}

#[cfg(unix)]
#[test]
fn snowflake_subprocess_timeout_open_pipe_and_missing_auth_behave_safely() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Missing auth slot on a Snowflake write connection refuses before step 1.
    let no_auth = tempfile::tempdir().unwrap();
    let step1_ran = no_auth.path().join("step1_ran");
    std::fs::write(
        no_auth.path().join("arcform.yaml"),
        format!(
            "name: sf_no_auth\n\
             connections:\n\
             \x20 wh:\n\
             \x20   type: snowflake\n\
             \x20   host: acme-test\n\
             \x20   database: ANALYTICS\n\
             \x20   schema: PUBLIC\n\
             \x20   read_only: false\n\
             steps:\n\
             \x20 - name: prepare\n\
             \x20   command: \"echo ran > '{}'\"\n\
             \x20   produces: [step1_ran]\n\
             \x20 - name: send\n\
             \x20   depends_on: [prepare]\n\
             \x20   op: database_write@1\n\
             \x20   with:\n\
             \x20     table: summary\n\
             \x20     connection: wh\n\
             \x20     into: PUBLIC.out_tbl\n\
             \x20     mode: replace\n",
            step1_ran.display()
        ),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(no_auth.path())
        .args(["run"])
        .output()
        .expect("run arc");
    let said = common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("needs one of credentials.refresh_token"),
        "expected missing auth refusal before step 1:\n{said}"
    );
    assert!(
        !step1_ran.exists(),
        "step 1 must not run when Snowflake write connection has no auth slot"
    );

    // 2. Fake `uv` emits `committing` milestone, spawns a sleeping descendant, and times out:
    //    must kill the descendant, report non-retryable unsure, and never retry under `retry:`.
    let td = tempfile::tempdir().unwrap();
    let bin_dir = td.path().join("fake_bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let calls_file = td.path().join("uv_calls");
    let child_pid_file = td.path().join("child_pid");
    let fake_uv = bin_dir.join("uv");
    std::fs::write(
        &fake_uv,
        format!(
            "#!/bin/sh\n\
             echo x >> '{}'\n\
             sleep 30 &\n\
             echo $! > '{}'\n\
             echo '{{\"progress\":\"committing\"}}'\n\
             wait\n",
            calls_file.display(),
            child_pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td.path().join("arcform.yaml"),
        "name: sf_timeout_test\n\
         connections:\n\
         \x20 wh:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-test\n\
         \x20   database: ANALYTICS\n\
         \x20   schema: PUBLIC\n\
         \x20   read_only: false\n\
         \x20   credentials:\n\
         \x20     token: SF_TEST_TOK\n\
         steps:\n\
         \x20 - name: summary\n\
         \x20   sql: summary.sql\n\
         \x20 - name: send\n\
         \x20   op: database_write@1\n\
         \x20   timeout_sec: 1\n\
         \x20   retry:\n\
         \x20     max_attempts: 3\n\
         \x20     backoff_sec: 0\n\
         \x20   with:\n\
         \x20     table: summary\n\
         \x20     connection: wh\n\
         \x20     into: PUBLIC.out_tbl\n\
         \x20     mode: replace\n",
    )
    .unwrap();
    std::fs::write(
        td.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id;\n",
    )
    .unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let trapped_path = format!("{}:{orig_path}", bin_dir.display());
    // Set the secret token to `"committing"` to verify SecretScrubber does NOT redact raw
    // stdout before progress-milestone parsing (which would misclassify this as retryable!).
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td.path())
        .args(["run"])
        .env("PATH", &trapped_path)
        .env("SF_TEST_TOK", "committing")
        .output()
        .expect("run arc");
    let said = common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("while Snowflake was"),
        "expected committing-unsure error even when secret collides with milestone keyword:\n{said}"
    );
    assert!(
        !said.contains("timed out"),
        "committing timeout must be unsure, not retryable StepTimeout:\n{said}"
    );
    let calls = std::fs::read_to_string(&calls_file).unwrap_or_default();
    assert_eq!(
        calls.lines().count(),
        1,
        "unsure committing timeout must never be retried: {calls:?}"
    );
    let pid_str = std::fs::read_to_string(&child_pid_file)
        .expect("fake uv must record its background descendant pid before emitting milestone");
    let pid: i32 = pid_str
        .trim()
        .parse()
        .expect("recorded descendant pid must be a valid integer");
    // Give the OS a brief moment to reap the killed descendant.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "descendant pid {pid} must be terminated on timeout");

    // 3. Fake `uv` creates a step-made table on run 1, then on run 2 emits `alter_committed`
    //    for a new column and exits 0 while a background process holds stderr open past timeout:
    //    must report non-retryable unsure, never retry, AND record the committed added column
    //    in `_arcform_state.made_table`.
    let td2 = tempfile::tempdir().unwrap();
    let bin2 = td2.path().join("fake_bin");
    std::fs::create_dir_all(&bin2).unwrap();
    let calls2 = td2.path().join("uv_calls");
    let fake_uv2 = bin2.join("uv");
    std::fs::write(
        &fake_uv2,
        format!(
            "#!/bin/sh\n\
             echo x >> '{}'\n\
             echo '{{\"database\":\"ANALYTICS\",\"schema\":\"PUBLIC\",\"table\":\"out_tbl\",\"into\":\"PUBLIC.out_tbl\",\"created\":true,\"deleted\":0,\"inserted\":1,\"already_present\":0,\"added_columns\":[],\"made_here\":true}}'\n\
             exit 0\n",
            calls2.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv2, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td2.path().join("arcform.yaml"),
        format!(
            "db: build/sf_open_pipe.duckdb\n{}",
            std::fs::read_to_string(td.path().join("arcform.yaml")).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        td2.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id;\n",
    )
    .unwrap();
    let trapped_path2 = format!("{}:{orig_path}", bin2.display());
    let out2_create = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td2.path())
        .args(["run"])
        .env("PATH", &trapped_path2)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc create");
    assert!(
        out2_create.status.success(),
        "run 1 create failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out2_create.stdout),
        String::from_utf8_lossy(&out2_create.stderr)
    );

    // Run 2: emit `alter_committed` for `extra` and exit 0 with stderr held open past timeout.
    std::fs::write(&calls2, "").unwrap();
    std::fs::write(
        &fake_uv2,
        format!(
            "#!/bin/sh\n\
             echo x >> '{}'\n\
             echo '{{\"progress\":\"alter_committed\",\"column\":\"extra\",\"duck_type\":\"BIGINT\"}}'\n\
             sleep 3 >/dev/null &\n\
             exit 0\n",
            calls2.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv2, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td2.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id, 2::BIGINT AS extra;\n",
    )
    .unwrap();
    let out2 = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td2.path())
        .args(["run"])
        .env("PATH", &trapped_path2)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc");
    let said2 = common::strip_ansi(&String::from_utf8_lossy(&out2.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out2.stderr));
    assert!(!out2.status.success(), "{said2}");
    assert!(
        said2.contains("output pipe remained open past the step's time limit"),
        "expected ExitedWithOpenPipe unsure error:\n{said2}"
    );
    let calls2_text = std::fs::read_to_string(&calls2).unwrap_or_default();
    assert_eq!(
        calls2_text.lines().count(),
        1,
        "exit-0 open-pipe must never be retried: {calls2_text:?}"
    );
    let state_db = duckdb::Connection::open(td2.path().join("build/sf_open_pipe.duckdb")).unwrap();
    let made_table_json: String = state_db
        .query_row(
            "SELECT made_table FROM _arcform_state WHERE step_name = 'send'",
            [],
            |r| r.get(0),
        )
        .expect("made_table recorded for send");
    assert!(
        made_table_json.contains("\"extra\"") && made_table_json.contains("\"BIGINT\""),
        "ExitedWithOpenPipe (stderr open) must still record alter_committed columns in made_table: {made_table_json}"
    );
    drop(state_db);

    // 3b. Same open-pipe scenario with stdout ITSELF held open past timeout (no `>/dev/null`
    //     redirect): exercises `CapturedPipe::finish_or_partial` returning `Err(partial)` and
    //     must still record the committed added column in `_arcform_state.made_table`.
    std::fs::write(&calls2, "").unwrap();
    std::fs::write(
        &fake_uv2,
        format!(
            "#!/bin/sh\n\
             echo x >> '{}'\n\
             echo '{{\"progress\":\"alter_committed\",\"column\":\"extra2\",\"duck_type\":\"VARCHAR\"}}'\n\
             sleep 3 &\n\
             exit 0\n",
            calls2.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv2, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td2.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id, 2::BIGINT AS extra, 'x' AS extra2;\n",
    )
    .unwrap();
    let out2b = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td2.path())
        .args(["run"])
        .env("PATH", &trapped_path2)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc stdout-open");
    let said2b = common::strip_ansi(&String::from_utf8_lossy(&out2b.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out2b.stderr));
    assert!(!out2b.status.success(), "{said2b}");
    assert!(
        said2b.contains("output pipe remained open past the step's time limit"),
        "expected ExitedWithOpenPipe unsure error for stdout-open:\n{said2b}"
    );
    let calls2b_text = std::fs::read_to_string(&calls2).unwrap_or_default();
    assert_eq!(
        calls2b_text.lines().count(),
        1,
        "exit-0 stdout-open must never be retried: {calls2b_text:?}"
    );
    let state_db2 = duckdb::Connection::open(td2.path().join("build/sf_open_pipe.duckdb")).unwrap();
    let made_table_json2: String = state_db2
        .query_row(
            "SELECT made_table FROM _arcform_state WHERE step_name = 'send'",
            [],
            |r| r.get(0),
        )
        .expect("made_table recorded for send after stdout-open");
    assert!(
        made_table_json2.contains("\"extra2\"") && made_table_json2.contains("\"VARCHAR\""),
        "ExitedWithOpenPipe (stdout open) must still record alter_committed columns in made_table: {made_table_json2}"
    );

    // 4. Fake `uv` emits a pre-DDL `timeout` trailer inside the step's wall-clock limit:
    //    arc must map it to `Error::StepTimeout` so `retry: { on: [timeout] }` retries it.
    let td3 = tempfile::tempdir().unwrap();
    let bin3 = td3.path().join("fake_bin");
    std::fs::create_dir_all(&bin3).unwrap();
    let calls3 = td3.path().join("uv_calls");
    let fake_uv3 = bin3.join("uv");
    std::fs::write(
        &fake_uv3,
        format!(
            "#!/bin/sh\n\
             echo x >> '{}'\n\
             echo 'the step time limit ran out' >&2\n\
             echo 'arc-snowflake-error: {{\"kind\":\"timeout\",\"message\":\"the step time limit ran out\",\"added_columns\":[]}}' >&2\n\
             exit 1\n",
            calls3.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv3, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td3.path().join("arcform.yaml"),
        "name: sf_retry_timeout_test\n\
         connections:\n\
         \x20 wh:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-test\n\
         \x20   database: ANALYTICS\n\
         \x20   schema: PUBLIC\n\
         \x20   read_only: false\n\
         \x20   credentials:\n\
         \x20     token: SF_TEST_TOK\n\
         steps:\n\
         \x20 - name: summary\n\
         \x20   sql: summary.sql\n\
         \x20 - name: send\n\
         \x20   op: database_write@1\n\
         \x20   timeout_sec: 30\n\
         \x20   retry:\n\
         \x20     max_attempts: 2\n\
         \x20     backoff_sec: 0\n\
         \x20     on: [timeout]\n\
         \x20   with:\n\
         \x20     table: summary\n\
         \x20     connection: wh\n\
         \x20     into: PUBLIC.out_tbl\n\
         \x20     mode: replace\n",
    )
    .unwrap();
    std::fs::write(
        td3.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id;\n",
    )
    .unwrap();
    let trapped_path3 = format!("{}:{orig_path}", bin3.display());
    let out3 = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td3.path())
        .args(["run"])
        .env("PATH", &trapped_path3)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc");
    let said3 = common::strip_ansi(&String::from_utf8_lossy(&out3.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out3.stderr));
    assert!(!out3.status.success(), "{said3}");
    assert!(
        said3.contains("timed out"),
        "expected StepTimeout message for kind=timeout trailer:\n{said3}"
    );
    let calls3_text = std::fs::read_to_string(&calls3).unwrap_or_default();
    assert_eq!(
        calls3_text.lines().count(),
        2,
        "kind=timeout trailer must be retried by retry.on: [timeout]: {calls3_text:?}"
    );

    // 5. Fake `uv` emits a `failed` trailer (e.g. an earlier Snowflake warehouse timeout):
    //    arc must map it to `Stop::Failed` (not `Stop::TimedOut`), preserving the Snowflake
    //    message and NOT retrying under `retry: { on: [timeout] }`.
    let td4 = tempfile::tempdir().unwrap();
    let bin4 = td4.path().join("fake_bin");
    std::fs::create_dir_all(&bin4).unwrap();
    let calls4 = td4.path().join("uv_calls");
    let fake_uv4 = bin4.join("uv");
    std::fs::write(
        &fake_uv4,
        format!(
            "#!/bin/sh\n\
             echo x >> '{}'\n\
             echo 'warehouse timeout of 60 second(s)' >&2\n\
             echo 'arc-snowflake-error: {{\"kind\":\"failed\",\"message\":\"warehouse timeout of 60 second(s)\",\"added_columns\":[]}}' >&2\n\
             exit 1\n",
            calls4.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv4, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td4.path().join("arcform.yaml"),
        std::fs::read_to_string(td3.path().join("arcform.yaml")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        td4.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id;\n",
    )
    .unwrap();
    let trapped_path4 = format!("{}:{orig_path}", bin4.display());
    let out4 = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td4.path())
        .args(["run"])
        .env("PATH", &trapped_path4)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc");
    let said4 = common::strip_ansi(&String::from_utf8_lossy(&out4.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out4.stderr));
    assert!(!out4.status.success(), "{said4}");
    assert!(
        said4.contains("warehouse timeout of 60 second(s)"),
        "expected preserved Snowflake message for kind=failed trailer:\n{said4}"
    );
    let calls4_text = std::fs::read_to_string(&calls4).unwrap_or_default();
    assert_eq!(
        calls4_text.lines().count(),
        1,
        "kind=failed trailer must not be retried by retry.on: [timeout]: {calls4_text:?}"
    );

    // 6. Fake `uv` emits a mutating milestone (`creating`) before a `timeout` trailer:
    //    once a mutating milestone has been emitted, arc must not map it to retryable
    //    `Stop::TimedOut` under `retry: { on: [timeout] }`.
    let td5 = tempfile::tempdir().unwrap();
    let bin5 = td5.path().join("fake_bin");
    std::fs::create_dir_all(&bin5).unwrap();
    let calls5 = td5.path().join("uv_calls");
    let fake_uv5 = bin5.join("uv");
    std::fs::write(
        &fake_uv5,
        format!(
            "#!/bin/sh\n\
             echo x >> '{}'\n\
             echo '{{\"progress\":\"creating\"}}'\n\
             echo 'the step time limit ran out' >&2\n\
             echo 'arc-snowflake-error: {{\"kind\":\"timeout\",\"message\":\"the step time limit ran out\",\"added_columns\":[]}}' >&2\n\
             exit 1\n",
            calls5.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv5, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td5.path().join("arcform.yaml"),
        std::fs::read_to_string(td3.path().join("arcform.yaml")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        td5.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT 1 AS id;\n",
    )
    .unwrap();
    let trapped_path5 = format!("{}:{orig_path}", bin5.display());
    let out5 = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td5.path())
        .args(["run"])
        .env("PATH", &trapped_path5)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc");
    let said5 = common::strip_ansi(&String::from_utf8_lossy(&out5.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out5.stderr));
    assert!(!out5.status.success(), "{said5}");
    let calls5_text = std::fs::read_to_string(&calls5).unwrap_or_default();
    assert_eq!(
        calls5_text.lines().count(),
        1,
        "kind=timeout after a mutating milestone must not retry under retry.on: [timeout]: {calls5_text:?}"
    );

    // 7. `mode: add_new` with a NULL or duplicate key refuses locally in DuckDB before
    //    starting `uv` (pins `check_snowflake_add_new_keys`).
    let td6 = tempfile::tempdir().unwrap();
    let bin6 = td6.path().join("fake_bin");
    std::fs::create_dir_all(&bin6).unwrap();
    let calls6 = td6.path().join("uv_calls");
    let fake_uv6 = bin6.join("uv");
    std::fs::write(
        &fake_uv6,
        format!("#!/bin/sh\necho x >> '{}'\nexit 99\n", calls6.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fake_uv6, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        td6.path().join("arcform.yaml"),
        "name: sf_bad_keys\n\
         connections:\n\
         \x20 wh:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-test\n\
         \x20   database: ANALYTICS\n\
         \x20   schema: PUBLIC\n\
         \x20   read_only: false\n\
         \x20   credentials:\n\
         \x20     token: SF_TEST_TOK\n\
         steps:\n\
         \x20 - name: summary\n\
         \x20   sql: summary.sql\n\
         \x20 - name: send\n\
         \x20   op: database_write@1\n\
         \x20   with:\n\
         \x20     table: summary\n\
         \x20     connection: wh\n\
         \x20     into: PUBLIC.out_tbl\n\
         \x20     mode: add_new\n\
         \x20     key: [id]\n",
    )
    .unwrap();
    std::fs::write(
        td6.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT * FROM (VALUES (1), (1)) AS t(id);\n",
    )
    .unwrap();
    let trapped_path6 = format!("{}:{orig_path}", bin6.display());
    let out6 = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td6.path())
        .args(["run"])
        .env("PATH", &trapped_path6)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc duplicate key");
    let said6 = common::strip_ansi(&String::from_utf8_lossy(&out6.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out6.stderr));
    assert!(!out6.status.success(), "{said6}");
    assert!(
        said6.contains("appear more than once in send"),
        "expected local duplicate-key refusal:\n{said6}"
    );
    assert!(
        !calls6.exists(),
        "uv must not be started when DuckDB add_new duplicate-key validation fails"
    );

    // Same project with a single NULL key (no duplicate): must refuse locally via the
    // `nulls > 0` branch of `check_snowflake_add_new_keys` before starting `uv`.
    std::fs::write(
        td6.path().join("summary.sql"),
        "CREATE OR REPLACE TABLE summary AS SELECT * FROM (VALUES (1), (NULL)) AS t(id);\n",
    )
    .unwrap();
    let out6_null = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(td6.path())
        .args(["run"])
        .env("PATH", &trapped_path6)
        .env("SF_TEST_TOK", "tok-test-value")
        .output()
        .expect("run arc null key");
    let said6_null = common::strip_ansi(&String::from_utf8_lossy(&out6_null.stdout))
        + &common::strip_ansi(&String::from_utf8_lossy(&out6_null.stderr));
    assert!(!out6_null.status.success(), "{said6_null}");
    assert!(
        said6_null.contains("1 rows of send have no id"),
        "expected local NULL-key refusal:\n{said6_null}"
    );
    assert!(
        !calls6.exists(),
        "uv must not be started when DuckDB add_new NULL-key validation fails"
    );
}

#[test]
fn arc_test_and_no_publish_leave_the_database_alone() {
    let shop = Shop::new(Kind::Duckdb, REPLACE_EXISTING);
    shop.app(THEIRS);

    let (code, stdout, stderr) = shop.arc(&["run", "--no-publish"]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(shop.summary(), rows(&[("theirs", 7)]));

    std::fs::write(
        shop.dir.join("tests.yaml"),
        "- name: the summary is made\n  risk: the summary stops building\n",
    )
    .unwrap();
    let (code, stdout, stderr) = shop.arc(&["test"]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("Passed the summary is made"), "{stdout}");
    assert_eq!(shop.summary(), rows(&[("theirs", 7)]));
}

#[test]
fn a_name_with_a_space_and_a_reserved_word_is_written_as_itself() {
    let send = "      mode: add_new\n      key: [select]\n";
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        &manifest(Kind::Duckdb, "read_only: false", send, "")
            .replace("into: region_summary", "into: '\"Order Items\"'"),
    );
    shop.model("SELECT * FROM (VALUES (1, 'tea'), (2, 'coffee')) AS t(\"select\", \"Item Name\")");
    let (report, _) = shop.run();
    assert_eq!(report["into"], "main.\"Order Items\"", "{report}");
    assert_eq!(report["inserted"], 2, "{report}");
    let (report, _) = shop.run();
    assert_eq!(report["already_present"], 2, "{report}");
    assert_eq!(
        shop.read("SELECT \"select\", \"Item Name\" FROM app_db.main.\"Order Items\""),
        [
            "{'select': 1, 'Item Name': tea}",
            "{'select': 2, 'Item Name': coffee}"
        ]
    );
}

#[test]
fn a_connection_that_is_not_declared_is_refused_when_the_protocol_is_read() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        &manifest(Kind::Duckdb, "read_only: false", REPLACE, "")
            .replace("connection: app_db", "connection: warehouse"),
    );
    let said = shop.run_fails();
    assert!(
        said.contains("step 'send': connection 'warehouse' is not declared under connections:"),
        "{said}"
    );
    assert!(said.contains("which declares app_db"), "{said}");
    assert!(
        !shop.dir.join("build/shop.duckdb").exists(),
        "no step ran before the refusal"
    );
}

/// A key the table would store as another value is compared as that other: a
/// fraction written to a whole-number column is the whole number there, so a second
/// run finds it and adds nothing, and two fractions that would be one number are
/// refused as one key twice.
#[test]
fn a_key_is_compared_as_the_table_holds_it() {
    let send = "      mode: add_new\n      key: [amount]\n      existing: true\n";
    let shop = Shop::new(Kind::Duckdb, send);
    shop.app("CREATE TABLE app_db.main.region_summary (region VARCHAR, amount INTEGER);");
    shop.model("SELECT * FROM (VALUES ('north', 1.2)) AS t(region, amount)");
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 1, "{report}");
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 0, "{report}");
    assert_eq!(report["already_present"], 1, "{report}");
    assert_eq!(shop.summary(), rows(&[("north", 1)]));

    shop.model("SELECT * FROM (VALUES ('south', 2.2), ('west', 2.4)) AS t(region, amount)");
    let said = shop.run_fails();
    assert!(
        said.contains("1 values of amount appear more than once in send"),
        "{said}"
    );
    assert_eq!(shop.summary(), rows(&[("north", 1)]));
}

/// A column the step put in a table it made, which the table has since lost, is not
/// put back: the rows there would hold nothing in it, and as a key every row would be
/// new.
#[test]
fn a_column_the_made_table_has_lost_is_refused() {
    let shop = Shop::new(Kind::Duckdb, ADD_NEW);
    shop.run();
    shop.app("ALTER TABLE app_db.main.region_summary DROP COLUMN region;");
    let said = shop.run_fails();
    assert!(
        said.contains(
            "main.region_summary does not match send: main.region_summary no longer has \
             region, which send put there"
        ),
        "{said}"
    );
    assert_eq!(
        shop.read("SELECT amount FROM app_db.main.region_summary"),
        ["{'amount': 10}", "{'amount': 20}"]
    );
}

/// A Protocol may read one table of a database file, write another table of the same
/// file with `database_write@1`, and read the file again in a later SQL step: order
/// validation accepts it, and the later step re-runs whenever the write changes.
fn read_write_then_read_again_reruns_later_step(kind: Kind) {
    let kind_name = kind.name();
    let shop = Shop::with_manifest(
        kind,
        &format!(
            "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
             connections:\n  app_db:\n    type: {kind_name}\n    path: data/app.{kind_name}\n    \
             read_only: false\n\n\
             steps:\n  - name: summary\n    sql: models/summary.sql\n  \
             - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
             connection: app_db\n      into: summary\n      mode: replace\n  \
             - name: after\n    sql: models/after.sql\n"
        ),
    );
    shop.app(
        "CREATE TABLE app_db.main.orders AS \
         SELECT * FROM (VALUES ('north', 4), ('north', 6), ('south', 20)) AS t(region, amount);",
    );
    shop.model("SELECT region, sum(amount)::INTEGER AS amount FROM app_db.main.orders GROUP BY 1");
    std::fs::write(
        shop.dir.join("models/after.sql"),
        "CREATE OR REPLACE TABLE after_summary AS \
         SELECT region, amount FROM app_db.main.summary;\n",
    )
    .unwrap();

    let (log1, _) = shop.run_log();
    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(step_state(&log1, "summary"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send"), "success", "{log1}");
    assert_eq!(step_state(&log1, "after"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT region, amount FROM after_summary"),
        rows(&[("north", 10), ("south", 20)])
    );

    // An unchanged re-run skips `summary` (its baseline advanced past `send`'s disjoint
    // table write); `send` still runs (`always_runs`).
    let (log_unchanged, _) = shop.run_log();
    assert_eq!(
        step_state(&log_unchanged, "summary"),
        "skipped",
        "{log_unchanged}"
    );
    assert_eq!(
        step_state(&log_unchanged, "send"),
        "success",
        "{log_unchanged}"
    );

    // Add a new order in the database file outside the Protocol; the next run must pick
    // it up, write the updated summary, and re-run `after` with the new rows.
    shop.app("INSERT INTO app_db.main.orders VALUES ('west', 31);");
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "summary"), "success", "{log2}");
    assert_eq!(step_state(&log2, "send"), "success", "{log2}");
    assert_eq!(step_state(&log2, "after"), "success", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT region, amount FROM after_summary"),
        rows(&[("north", 10), ("south", 20), ("west", 31)])
    );

    // Changing the written table from a step that does not read the file still re-runs
    // `after` when `send` writes new rows.
    shop.rows(THREE);
    let (log3, _) = shop.run_log();
    assert_eq!(step_state(&log3, "summary"), "success", "{log3}");
    assert_eq!(step_state(&log3, "send"), "success", "{log3}");
    assert_eq!(step_state(&log3, "after"), "success", "{log3}");
    assert_eq!(
        shop.protocol_rows("SELECT region, amount FROM after_summary"),
        rows(&[("north", 11), ("south", 21), ("west", 31)])
    );
}

#[test]
fn read_write_then_read_again_reruns_later_step_when_write_changes() {
    read_write_then_read_again_reruns_later_step(Kind::Duckdb);
}

/// The same read -> write -> read order works when a SQL step writes to the database file,
/// and the later reader re-runs when the write changes.
#[test]
fn sql_read_write_then_read_same_database_file_passes_order_and_reruns_later_step() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    sql: models/send.sql\n  \
         - name: after\n    sql: models/after.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders AS \
         SELECT * FROM (VALUES ('north', 4), ('north', 6), ('south', 20)) AS t(region, amount);",
    );
    shop.model("SELECT region, sum(amount)::INTEGER AS amount FROM app_db.main.orders GROUP BY 1");
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "CREATE OR REPLACE TABLE app_db.main.summary AS \
         SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/after.sql"),
        "CREATE OR REPLACE TABLE after_summary AS \
         SELECT region, amount FROM app_db.main.summary;\n",
    )
    .unwrap();

    let (log1, _) = shop.run_log();
    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(step_state(&log1, "summary"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send"), "success", "{log1}");
    assert_eq!(step_state(&log1, "after"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT region, amount FROM after_summary"),
        rows(&[("north", 10), ("south", 20)])
    );

    shop.app("INSERT INTO app_db.main.orders VALUES ('west', 31);");
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "summary"), "success", "{log2}");
    assert_eq!(step_state(&log2, "send"), "success", "{log2}");
    assert_eq!(step_state(&log2, "after"), "success", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT region, amount FROM after_summary"),
        rows(&[("north", 10), ("south", 20), ("west", 31)])
    );
}

/// An unchanged re-run of a SQL read -> INSERT -> read Protocol on one database file
/// skips every step without repeating the INSERT, while an external edit to the source
/// table re-runs the chain.
#[test]
fn sql_read_insert_then_read_skips_unchanged_and_reruns_on_external_change() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    sql: models/send.sql\n  \
         - name: after\n    sql: models/after.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders AS \
         SELECT * FROM (VALUES ('north', 4), ('north', 6), ('south', 20)) AS t(region, amount); \
         CREATE TABLE app_db.main.history (region VARCHAR, amount INTEGER);",
    );
    shop.model("SELECT region, sum(amount)::INTEGER AS amount FROM app_db.main.orders GROUP BY 1");
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.history SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/after.sql"),
        "CREATE OR REPLACE TABLE after_history AS \
         SELECT count(*)::INTEGER AS n FROM app_db.main.history;\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "summary"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send"), "success", "{log1}");
    assert_eq!(step_state(&log1, "after"), "success", "{log1}");
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );
    assert_eq!(
        shop.protocol_rows("SELECT n FROM after_history"),
        ["{'n': 2}"]
    );

    // Run 2 with nothing changed: every step skips and the INSERT does not duplicate rows.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "summary"), "skipped", "{log2}");
    assert_eq!(step_state(&log2, "send"), "skipped", "{log2}");
    assert_eq!(step_state(&log2, "after"), "skipped", "{log2}");
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );

    // External edit to `orders`: the chain re-runs and `after` picks up the new rows.
    shop.app("INSERT INTO app_db.main.orders VALUES ('west', 31);");
    let (log3, _) = shop.run_log();
    assert_eq!(step_state(&log3, "summary"), "success", "{log3}");
    assert_eq!(step_state(&log3, "send"), "success", "{log3}");
    assert_eq!(step_state(&log3, "after"), "success", "{log3}");
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 5}"]
    );
    assert_eq!(
        shop.protocol_rows("SELECT n FROM after_history"),
        ["{'n': 5}"]
    );

    // Run 4 with nothing changed again: every step skips cleanly.
    let (log4, _) = shop.run_log();
    assert_eq!(step_state(&log4, "summary"), "skipped", "{log4}");
    assert_eq!(step_state(&log4, "send"), "skipped", "{log4}");
    assert_eq!(step_state(&log4, "after"), "skipped", "{log4}");
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 5}"]
    );
}

/// A reader sitting between two INSERT writers on one database file tracks the file via
/// `input_hash`; advancing both `artifact_hash` and `input_hash` after a disjoint write
/// keeps an unchanged re-run from repeating either INSERT, while an external edit still
/// re-runs the whole chain.
#[test]
fn sql_read_insert_read_insert_skips_unchanged_and_reruns_on_external_change() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    sql: models/send.sql\n  \
         - name: after\n    sql: models/after.sql\n  \
         - name: send2\n    sql: models/send2.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders AS \
         SELECT * FROM (VALUES ('north', 4), ('north', 6), ('south', 20)) AS t(region, amount); \
         CREATE TABLE app_db.main.history (region VARCHAR, amount INTEGER); \
         CREATE TABLE app_db.main.audit (region VARCHAR, amount INTEGER);",
    );
    shop.model("SELECT region, sum(amount)::INTEGER AS amount FROM app_db.main.orders GROUP BY 1");
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.history SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/after.sql"),
        "CREATE OR REPLACE TABLE audit_staging AS SELECT region, amount FROM app_db.main.history;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/send2.sql"),
        "INSERT INTO app_db.main.audit SELECT region, amount FROM audit_staging;\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    for s in ["summary", "send", "after", "send2"] {
        assert_eq!(step_state(&log1, s), "success", "{s}: {log1}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.audit"),
        ["{'n': 2}"]
    );

    // Run 2 unchanged: every step skips and neither table gains rows.
    let (log2, _) = shop.run_log();
    for s in ["summary", "send", "after", "send2"] {
        assert_eq!(step_state(&log2, s), "skipped", "{s}: {log2}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.audit"),
        ["{'n': 2}"]
    );

    // External edit to `orders`: the whole chain re-runs.
    shop.app("INSERT INTO app_db.main.orders VALUES ('west', 31);");
    let (log3, _) = shop.run_log();
    for s in ["summary", "send", "after", "send2"] {
        assert_eq!(step_state(&log3, s), "success", "{s}: {log3}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 5}"]
    );
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.audit"),
        ["{'n': 7}"]
    );

    // Run 4 unchanged: settles cleanly.
    let (log4, _) = shop.run_log();
    for s in ["summary", "send", "after", "send2"] {
        assert_eq!(step_state(&log4, s), "skipped", "{s}: {log4}");
    }
}

/// An unrelated later step that mutates a local table read by an earlier INSERT writer
/// (`summary` -> `send` (INSERT) -> `mark` (UPDATE local table) -> `send2` (INSERT))
/// must not block `send`'s `artifact_hash` from advancing past `send2`, nor absorb
/// `mark`'s run into `send`'s `input_hash`.
#[test]
fn later_local_table_update_does_not_block_rebaseline_or_repeat_insert() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    sql: models/send.sql\n  \
         - name: mark\n    sql: models/mark.sql\n  \
         - name: send2\n    sql: models/send2.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.history (region VARCHAR, amount INTEGER); \
         CREATE TABLE app_db.main.audit (region VARCHAR, amount INTEGER);",
    );
    shop.rows(TWO);
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.history SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/mark.sql"),
        "UPDATE region_summary SET amount = amount + 1;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/send2.sql"),
        "INSERT INTO app_db.main.audit SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    for s in ["summary", "send", "mark", "send2"] {
        assert_eq!(step_state(&log1, s), "success", "{s}: {log1}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.audit"),
        ["{'n': 2}"]
    );

    // Run 2 unchanged: every step skips and neither table gains rows.
    let (log2, _) = shop.run_log();
    for s in ["summary", "send", "mark", "send2"] {
        assert_eq!(step_state(&log2, s), "skipped", "{s}: {log2}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.audit"),
        ["{'n': 2}"]
    );
}

/// Deleting an earlier upstream mutator (`fix`) and editing a later writer (`send2`) in a
/// multi-writer Protocol (`summary` -> `fix` -> `send0` -> `send` -> `send2`) must not
/// block `send`'s `artifact_hash` from advancing past `send2` when `send` does not track
/// the file in `input_hash`, so a following unchanged run skips `send` and keeps the
/// `history` row count intact.
#[test]
fn deleted_upstream_mutator_does_not_block_rebaseline_or_repeat_insert() {
    let manifest_with_fix = "\
name: shop
engine: duckdb
db: build/shop.duckdb

connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false

steps:
  - name: summary
    sql: models/summary.sql
  - name: fix
    sql: models/fix.sql
  - name: send0
    sql: models/send0.sql
  - name: send
    sql: models/send.sql
  - name: send2
    sql: models/send2.sql
";
    let shop = Shop::with_manifest(Kind::Duckdb, manifest_with_fix);
    shop.app(
        "CREATE TABLE app_db.main.log0 (region VARCHAR, amount INTEGER); \
         CREATE TABLE app_db.main.history (region VARCHAR, amount INTEGER); \
         CREATE TABLE app_db.main.audit (region VARCHAR, amount INTEGER);",
    );
    shop.rows(TWO);
    std::fs::write(
        shop.dir.join("models/fix.sql"),
        "UPDATE region_summary SET amount = amount + 1;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/send0.sql"),
        "INSERT INTO app_db.main.log0 SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.history SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/send2.sql"),
        "INSERT INTO app_db.main.audit SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    for s in ["summary", "fix", "send0", "send", "send2"] {
        assert_eq!(step_state(&log1, s), "success", "{s}: {log1}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );

    // Delete `fix` from the manifest and edit `send2`'s SQL.
    let manifest_without_fix = "\
name: shop
engine: duckdb
db: build/shop.duckdb

connections:
  app_db:
    type: duckdb
    path: data/app.duckdb
    read_only: false

steps:
  - name: summary
    sql: models/summary.sql
  - name: send0
    sql: models/send0.sql
  - name: send
    sql: models/send.sql
  - name: send2
    sql: models/send2.sql
";
    std::fs::write(shop.dir.join("arcform.yaml"), manifest_without_fix).unwrap();
    std::fs::write(
        shop.dir.join("models/send2.sql"),
        "-- edited\nINSERT INTO app_db.main.audit SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();

    // Run 2: `send0` and `send` skip; `send2` runs and advances `send0`/`send`'s baselines.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "summary"), "skipped", "{log2}");
    assert_eq!(step_state(&log2, "send0"), "skipped", "{log2}");
    assert_eq!(step_state(&log2, "send"), "skipped", "{log2}");
    assert_eq!(step_state(&log2, "send2"), "success", "{log2}");
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );

    // Run 3 unchanged: every step skips and `history` still has 2 rows (no duplication).
    let (log3, _) = shop.run_log();
    for s in ["summary", "send0", "send", "send2"] {
        assert_eq!(step_state(&log3, s), "skipped", "{s}: {log3}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );
}

/// A step reading a view stored in the local database file over a table that a later step
/// mutates is not re-baselined, so it re-runs on the next run to pick up the new rows.
#[test]
fn reader_of_database_view_over_mutated_table_reruns_after_write() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_view\n    sql: models/read_view.sql\n  \
         - name: send\n    sql: models/send.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.history (region VARCHAR, amount INTEGER); \
         CREATE VIEW app_db.main.history_view AS SELECT * FROM app_db.main.history;",
    );
    std::fs::write(
        shop.dir.join("models/read_view.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.history_view;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.history VALUES ('north', 10);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_view"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send"), "success", "{log1}");
    assert_eq!(shop.protocol_rows("SELECT n FROM seen"), ["{'n': 0}"]);

    // Run 2: `read_view` was not re-baselined (its relation is a view), so it re-runs and
    // sees the row `send` inserted in Run 1; `send` itself stays skipped.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_view"), "success", "{log2}");
    assert_eq!(step_state(&log2, "send"), "skipped", "{log2}");
    assert_eq!(shop.protocol_rows("SELECT n FROM seen"), ["{'n': 1}"]);

    // Run 3: both settle cleanly.
    let (log3, _) = shop.run_log();
    assert_eq!(step_state(&log3, "read_view"), "skipped", "{log3}");
    assert_eq!(step_state(&log3, "send"), "skipped", "{log3}");
}

/// A step reading a stored database view over an untouched base table (`orders_view` over
/// `orders`) expands to its base table, proves disjoint from `history`, and skips on an
/// unchanged re-run without repeating the `INSERT`, while an external edit to `orders`
/// still re-runs the chain.
#[test]
fn reader_of_view_over_untouched_table_skips_unchanged_and_reruns_on_external_change() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    sql: models/send.sql\n  \
         - name: after\n    sql: models/after.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders AS \
         SELECT * FROM (VALUES ('north', 4), ('north', 6), ('south', 20)) AS t(region, amount); \
         CREATE VIEW app_db.main.orders_view AS SELECT region, amount FROM app_db.main.orders; \
         CREATE TABLE app_db.main.history (region VARCHAR, amount INTEGER);",
    );
    shop.model(
        "SELECT region, sum(amount)::INTEGER AS amount FROM app_db.main.orders_view GROUP BY 1",
    );
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.history SELECT region, amount FROM region_summary;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/after.sql"),
        "CREATE OR REPLACE TABLE after_history AS \
         SELECT count(*)::INTEGER AS n FROM app_db.main.history;\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    for s in ["summary", "send", "after"] {
        assert_eq!(step_state(&log1, s), "success", "{s}: {log1}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );

    // Run 2 unchanged: `orders_view` expanded to `orders` (disjoint from `history`), so
    // every step skips and `history` does not gain duplicate rows.
    let (log2, _) = shop.run_log();
    for s in ["summary", "send", "after"] {
        assert_eq!(step_state(&log2, s), "skipped", "{s}: {log2}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 2}"]
    );

    // External edit to `orders`: the chain re-runs.
    shop.app("INSERT INTO app_db.main.orders VALUES ('west', 31);");
    let (log3, _) = shop.run_log();
    for s in ["summary", "send", "after"] {
        assert_eq!(step_state(&log3, s), "success", "{s}: {log3}");
    }
    assert_eq!(
        shop.read("SELECT count(*)::INTEGER AS n FROM app_db.main.history"),
        ["{'n': 5}"]
    );
}

/// A DuckDB trigger on a written table (`orders`) can mutate another table (`stock`) read
/// by an earlier step, so the earlier reader is not re-baselined and re-runs on the next
/// run to observe the trigger's change.
#[test]
fn reader_reruns_when_duckdb_trigger_modifies_read_table() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_stock\n    sql: models/read_stock.sql\n  \
         - name: write_order\n    sql: models/write_order.sql\n",
    );
    // Recreate `data/app.duckdb` in DuckDB 2.0 storage format so it can hold triggers.
    std::fs::remove_file(shop.file()).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "ATTACH '{}' AS app_db (STORAGE_VERSION 'v2.0.0'); \
         USE app_db; \
         CREATE TABLE stock (qty INTEGER); \
         INSERT INTO stock VALUES (0); \
         CREATE TABLE orders (id INTEGER); \
         CREATE TRIGGER bump_stock AFTER INSERT ON orders \
             FOR EACH STATEMENT UPDATE app_db.main.stock SET qty = qty + 1;",
        shop.file().display()
    ))
    .unwrap();
    drop(conn);

    std::fs::write(
        shop.dir.join("models/read_stock.sql"),
        "CREATE OR REPLACE TABLE seen_stock AS SELECT qty FROM app_db.main.stock;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_order.sql"),
        "INSERT INTO app_db.main.orders VALUES (1);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_stock"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_order"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT qty FROM seen_stock"),
        ["{'qty': 0}"]
    );

    // Run 2: `orders` has a trigger, so `read_stock` was not re-baselined and re-runs to
    // observe `qty = 1`; `write_order` stays skipped.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_stock"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_order"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT qty FROM seen_stock"),
        ["{'qty': 1}"]
    );

    // Run 3: both settle cleanly.
    let (log3, _) = shop.run_log();
    assert_eq!(step_state(&log3, "read_stock"), "skipped", "{log3}");
    assert_eq!(step_state(&log3, "write_order"), "skipped", "{log3}");
}

/// A step that reads a disjoint base table directly AND also reads a stored Protocol view
/// (defined in `on_init`) over the mutated table is not re-baselined, so it re-runs on
/// the next run.
#[test]
fn reader_via_protocol_view_over_mutated_table_reruns_after_write() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         hooks:\n  on_init:\n    name: define_view\n    sql: models/define_view.sql\n\n\
         steps:\n  - name: read_both\n    sql: models/read_both.sql\n  \
         - name: send\n    sql: models/send.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (region VARCHAR, amount INTEGER); \
         INSERT INTO app_db.main.orders VALUES ('north', 10); \
         CREATE TABLE app_db.main.history (region VARCHAR, amount INTEGER);",
    );
    std::fs::write(
        shop.dir.join("models/define_view.sql"),
        "CREATE OR REPLACE VIEW v_history AS SELECT * FROM app_db.main.history;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/read_both.sql"),
        "CREATE OR REPLACE TABLE seen AS \
         SELECT (SELECT count(*)::INTEGER FROM app_db.main.orders) AS orders_n, \
                (SELECT count(*)::INTEGER FROM v_history) AS history_n;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.history VALUES ('north', 10);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_both"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT orders_n, history_n FROM seen"),
        ["{'orders_n': 1, 'history_n': 0}"]
    );

    // Run 2: `read_both` reaches `app_db` indirectly via `v_history`, so it was not
    // re-baselined and re-runs to observe the row `send` inserted; `send` stays skipped.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_both"), "success", "{log2}");
    assert_eq!(step_state(&log2, "send"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT orders_n, history_n FROM seen"),
        ["{'orders_n': 1, 'history_n': 1}"]
    );
}

/// An earlier step reading `outer_view` -> `inner_view` -> `orders` must not be
/// re-baselined when a later step replaces `inner_view`: intermediate views passed
/// through during expansion count as dependencies of the reader.
#[test]
fn reader_of_outer_view_reruns_when_later_step_replaces_inner_view() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_outer\n    sql: models/read_outer.sql\n  \
         - name: update_inner\n    sql: models/update_inner.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (region VARCHAR, amount INTEGER); \
         INSERT INTO app_db.main.orders VALUES ('north', 10), ('south', 20); \
         CREATE VIEW app_db.main.inner_view AS \
             SELECT region, amount FROM app_db.main.orders WHERE region = 'north'; \
         CREATE VIEW app_db.main.outer_view AS \
             SELECT region, amount FROM app_db.main.inner_view;",
    );
    std::fs::write(
        shop.dir.join("models/read_outer.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT region, amount FROM app_db.main.outer_view ORDER BY region;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/update_inner.sql"),
        "CREATE OR REPLACE VIEW app_db.main.inner_view AS \
         SELECT region, amount FROM app_db.main.orders WHERE region = 'south';\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_outer"), "success", "{log1}");
    assert_eq!(step_state(&log1, "update_inner"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT region, amount FROM seen"),
        ["{'region': north, 'amount': 10}"]
    );

    // Run 2: `update_inner` replaced `inner_view` on run 1, so `read_outer` was not
    // re-baselined and re-runs to observe the new view definition.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_outer"), "success", "{log2}");
    assert_eq!(step_state(&log2, "update_inner"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT region, amount FROM seen"),
        ["{'region': south, 'amount': 20}"]
    );

    // Run 3: both settle cleanly.
    let (log3, _) = shop.run_log();
    assert_eq!(step_state(&log3, "read_outer"), "skipped", "{log3}");
    assert_eq!(step_state(&log3, "update_inner"), "skipped", "{log3}");
}

/// A stored view over an untouched table that calls a scalar macro stored in the same
/// DuckDB file can depend on a written table through the macro, so its reader must not be
/// re-baselined and must re-run after the write.
#[test]
fn reader_of_view_calling_database_macro_reruns_after_write() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_view\n    sql: models/read_view.sql\n  \
         - name: write_history\n    sql: models/write_history.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (region VARCHAR); \
         INSERT INTO app_db.main.orders VALUES ('north'); \
         CREATE TABLE app_db.main.history (amount INTEGER); \
         CREATE MACRO app_db.main.total() AS \
             (SELECT coalesce(sum(amount), 0)::INTEGER FROM app_db.main.history); \
         CREATE VIEW app_db.main.v AS \
             SELECT region, app_db.main.total() AS total FROM app_db.main.orders;",
    );
    std::fs::write(
        shop.dir.join("models/read_view.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT region, total FROM app_db.main.v;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_history.sql"),
        "INSERT INTO app_db.main.history VALUES (10);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_view"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_history"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT region, total FROM seen"),
        ["{'region': north, 'total': 0}"]
    );

    // Run 2: `v` calls user macro `total()`, so `read_view` was not re-baselined and
    // re-runs to observe the row `write_history` inserted; `write_history` stays skipped.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_view"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_history"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT region, total FROM seen"),
        ["{'region': north, 'total': 10}"]
    );
}

/// An earlier SQL step calling a scalar macro stored in the local DuckDB file directly
/// must not be re-baselined when a later step writes to another table in the same file.
#[test]
fn reader_calling_database_macro_directly_reruns_after_write() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_orders\n    sql: models/read_orders.sql\n  \
         - name: write_history\n    sql: models/write_history.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (region VARCHAR); \
         INSERT INTO app_db.main.orders VALUES ('north'); \
         CREATE TABLE app_db.main.history (amount INTEGER); \
         CREATE MACRO app_db.main.total() AS \
             (SELECT coalesce(sum(amount), 0)::INTEGER FROM app_db.main.history);",
    );
    std::fs::write(
        shop.dir.join("models/read_orders.sql"),
        "CREATE OR REPLACE TABLE seen AS \
         SELECT region, app_db.main.total() AS total FROM app_db.main.orders;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_history.sql"),
        "INSERT INTO app_db.main.history VALUES (10);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_orders"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_history"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT region, total FROM seen"),
        ["{'region': north, 'total': 0}"]
    );

    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_orders"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_history"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT region, total FROM seen"),
        ["{'region': north, 'total': 10}"]
    );
}

/// An earlier SQL step defining a `CREATE TEMP MACRO` whose body reads another table in
/// the local DuckDB file must fail closed on re-baselining so a later write to that table
/// causes the reader to re-run on the next run.
#[test]
fn reader_defining_temp_macro_reruns_after_write() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_orders\n    sql: models/read_orders.sql\n  \
         - name: write_history\n    sql: models/write_history.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (region VARCHAR); \
         INSERT INTO app_db.main.orders VALUES ('north'); \
         CREATE TABLE app_db.main.history (amount INTEGER);",
    );
    std::fs::write(
        shop.dir.join("models/read_orders.sql"),
        "CREATE TEMP MACRO total() AS \
             (SELECT coalesce(sum(amount), 0)::INTEGER FROM app_db.main.history);\n\
         CREATE OR REPLACE TABLE seen AS \
             SELECT region, total() AS total FROM app_db.main.orders;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_history.sql"),
        "INSERT INTO app_db.main.history VALUES (10);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_orders"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_history"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT region, total FROM seen"),
        ["{'region': north, 'total': 0}"]
    );

    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_orders"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_history"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT region, total FROM seen"),
        ["{'region': north, 'total': 10}"]
    );
}

/// An earlier write-only step must not be re-baselined when the later writer's table
/// carries a trigger that can mutate the earlier step's own table.
#[test]
fn write_only_step_reruns_when_later_writer_table_has_trigger() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: seed_history\n    sql: models/seed_history.sql\n  \
         - name: write_audit\n    sql: models/write_audit.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.history (id INTEGER); \
         CREATE TABLE app_db.main.audit (id INTEGER); \
         CREATE TRIGGER clear_history AFTER INSERT ON app_db.main.audit \
         FOR EACH STATEMENT DELETE FROM app_db.main.history;",
    );
    std::fs::write(
        shop.dir.join("models/seed_history.sql"),
        "INSERT INTO app_db.main.history VALUES (1);\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_audit.sql"),
        "INSERT INTO app_db.main.audit VALUES (1);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "seed_history"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_audit"), "success", "{log1}");
    assert!(shop.read("SELECT id FROM app_db.main.history").is_empty());

    // Run 2: `audit` has a trigger, so `seed_history` was not re-baselined and re-runs
    // because the database file changed after it ran.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "seed_history"), "success", "{log2}");
    assert_eq!(
        shop.read("SELECT id FROM app_db.main.history"),
        ["{'id': 1}"]
    );
}

/// An earlier SQL step that both reads one table (`orders`) and creates another
/// (`summary`) in the same local database file must not be re-baselined when a later step
/// mutates `summary`, so editing the later mutation rebuilds `summary` cleanly instead of
/// applying the mutation twice on a stale table.
#[test]
fn read_and_write_step_reruns_when_later_step_mutates_its_output_table() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: build_summary\n    sql: models/build_summary.sql\n  \
         - name: adjust_summary\n    sql: models/adjust_summary.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (region VARCHAR, amount INTEGER); \
         INSERT INTO app_db.main.orders VALUES ('north', 10);",
    );
    std::fs::write(
        shop.dir.join("models/build_summary.sql"),
        "CREATE OR REPLACE TABLE app_db.main.summary AS \
         SELECT region, sum(amount)::INTEGER AS total FROM app_db.main.orders GROUP BY 1;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/adjust_summary.sql"),
        "UPDATE app_db.main.summary SET total = total + 5;\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "build_summary"), "success", "{log1}");
    assert_eq!(step_state(&log1, "adjust_summary"), "success", "{log1}");
    assert_eq!(
        shop.read("SELECT region, total FROM app_db.main.summary"),
        ["{'region': north, 'total': 15}"]
    );

    // Edit the later mutation (`+ 5` -> `+ 7`): because `build_summary` was not
    // re-baselined past `adjust_summary`, it re-runs to rebuild `summary` from `orders`
    // (`10`) before `adjust_summary` applies `+ 7` (`17`, not `15 + 7 = 22`).
    std::fs::write(
        shop.dir.join("models/adjust_summary.sql"),
        "UPDATE app_db.main.summary SET total = total + 7;\n",
    )
    .unwrap();
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "build_summary"), "success", "{log2}");
    assert_eq!(step_state(&log2, "adjust_summary"), "success", "{log2}");
    assert_eq!(
        shop.read("SELECT region, total FROM app_db.main.summary"),
        ["{'region': north, 'total': 17}"]
    );
}

/// Quoted and dot-containing table names in `database_write@1`'s `into:` and in SQL
/// writes normalise to unquoted `(schema, table)` keys so overlapping earlier readers
/// are never re-baselined past writes to those tables.
#[test]
fn quoted_and_dotted_table_names_prevent_stale_rebaseline() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_quoted\n    sql: models/read_quoted.sql\n  \
         - name: payload\n    sql: models/payload.sql\n  \
         - name: send_quoted\n    op: database_write@1\n    with:\n      \
         table: payload\n      connection: app_db\n      into: 'main.\"Order Items\"'\n      \
         mode: replace\n      existing: true\n  \
         - name: write_dotted\n    sql: models/write_dotted.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.\"Order Items\" (region VARCHAR, amount INTEGER); \
         INSERT INTO app_db.main.\"Order Items\" VALUES ('north', 10); \
         CREATE TABLE app_db.main.\"a.b\" (x INTEGER); \
         INSERT INTO app_db.main.\"a.b\" VALUES (1);",
    );
    std::fs::write(
        shop.dir.join("models/read_quoted.sql"),
        "CREATE OR REPLACE TABLE seen AS \
         SELECT (SELECT sum(amount)::INTEGER FROM app_db.main.\"Order Items\") AS order_sum, \
                (SELECT sum(x)::INTEGER FROM app_db.main.\"a.b\") AS dotted_sum;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/payload.sql"),
        "CREATE OR REPLACE TABLE payload AS SELECT 'north' AS region, 25::INTEGER AS amount;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_dotted.sql"),
        "INSERT INTO app_db.main.\"a.b\" VALUES (2);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_quoted"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send_quoted"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_dotted"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT order_sum, dotted_sum FROM seen"),
        ["{'order_sum': 10, 'dotted_sum': 1}"]
    );

    // Run 2: neither `send_quoted` (`main."Order Items"`) nor `write_dotted` (`"a.b"`)
    // re-baselined `read_quoted`, so `read_quoted` re-runs and sees both updated totals.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_quoted"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_dotted"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT order_sum, dotted_sum FROM seen"),
        ["{'order_sum': 25, 'dotted_sum': 3}"]
    );
}

/// Session catalogue switches (`USE app_db`) in a writer and catalogue metadata queries
/// (`duckdb_tables()`) in a reader fail closed in `rebaseline_check` so earlier readers
/// re-run instead of skipping stale results.
#[test]
fn use_statement_and_catalog_metadata_query_prevent_stale_rebaseline() {
    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // 1. Writer switches catalogue with `USE app_db;` and mutates unqualified `orders`.
    let shop1 = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_orders\n    sql: models/read_orders.sql\n  \
         - name: write_with_use\n    sql: models/write_with_use.sql\n",
    );
    shop1.app(
        "CREATE TABLE app_db.main.orders (region VARCHAR, amount INTEGER); \
         INSERT INTO app_db.main.orders VALUES ('north', 10); \
         CREATE TABLE app_db.main.audit (id INTEGER);",
    );
    std::fs::write(
        shop1.dir.join("models/read_orders.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.orders;\n",
    )
    .unwrap();
    std::fs::write(
        shop1.dir.join("models/write_with_use.sql"),
        "INSERT INTO app_db.main.audit VALUES (1);\n\
         USE app_db;\n\
         INSERT INTO orders VALUES ('south', 20);\n",
    )
    .unwrap();

    let (log1, _) = shop1.run_log();
    assert_eq!(step_state(&log1, "read_orders"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_with_use"), "success", "{log1}");
    assert_eq!(shop1.protocol_rows("SELECT n FROM seen"), ["{'n': 1}"]);

    let (log2, _) = shop1.run_log();
    assert_eq!(step_state(&log2, "read_orders"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_with_use"), "skipped", "{log2}");
    assert_eq!(shop1.protocol_rows("SELECT n FROM seen"), ["{'n': 2}"]);

    // 2. Reader queries `duckdb_tables()` alongside a disjoint table read while a later
    // step creates a new table in `app_db`.
    let shop2 = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_catalog\n    sql: models/read_catalog.sql\n  \
         - name: create_extra\n    sql: models/create_extra.sql\n",
    );
    shop2.app(
        "CREATE TABLE app_db.main.orders (id INTEGER); \
         INSERT INTO app_db.main.orders VALUES (1);",
    );
    std::fs::write(
        shop2.dir.join("models/read_catalog.sql"),
        "CREATE OR REPLACE TABLE seen AS \
         SELECT (SELECT count(*)::INTEGER FROM app_db.main.orders) AS orders_n, \
                (SELECT count(*)::INTEGER FROM duckdb_tables() \
                 WHERE database_name = 'app_db') AS tables_n;\n",
    )
    .unwrap();
    std::fs::write(
        shop2.dir.join("models/create_extra.sql"),
        "CREATE OR REPLACE TABLE app_db.main.extra AS SELECT 1 AS id;\n",
    )
    .unwrap();

    let (clog1, _) = shop2.run_log();
    assert_eq!(step_state(&clog1, "read_catalog"), "success", "{clog1}");
    assert_eq!(step_state(&clog1, "create_extra"), "success", "{clog1}");
    assert_eq!(
        shop2.protocol_rows("SELECT orders_n, tables_n FROM seen"),
        ["{'orders_n': 1, 'tables_n': 1}"]
    );

    let (clog2, _) = shop2.run_log();
    assert_eq!(step_state(&clog2, "read_catalog"), "success", "{clog2}");
    assert_eq!(step_state(&clog2, "create_extra"), "skipped", "{clog2}");
    assert_eq!(
        shop2.protocol_rows("SELECT orders_n, tables_n FROM seen"),
        ["{'orders_n': 1, 'tables_n': 2}"]
    );

    // Case 3: bare DuckDB catalogue views (`FROM duckdb_tables`, `FROM pg_tables`) without
    // parentheses also read catalogue metadata and must not be re-baselined.
    let shop3 = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_bare_catalog\n    sql: models/read_bare_catalog.sql\n  \
         - name: create_extra\n    sql: models/create_extra.sql\n",
    );
    shop3.app(
        "CREATE TABLE app_db.main.orders (id INTEGER); \
         INSERT INTO app_db.main.orders VALUES (1);",
    );
    std::fs::write(
        shop3.dir.join("models/read_bare_catalog.sql"),
        "CREATE OR REPLACE TABLE seen AS \
         SELECT (SELECT count(*)::INTEGER FROM app_db.main.orders) AS orders_n, \
                (SELECT count(*)::INTEGER FROM duckdb_tables \
                 WHERE database_name = 'app_db') AS tables_n, \
                (SELECT count(*)::INTEGER FROM pg_tables \
                 WHERE schemaname = 'main') AS pg_n;\n",
    )
    .unwrap();
    std::fs::write(
        shop3.dir.join("models/create_extra.sql"),
        "CREATE OR REPLACE TABLE app_db.main.extra AS SELECT 1 AS id;\n",
    )
    .unwrap();

    let (blog1, _) = shop3.run_log();
    assert_eq!(
        step_state(&blog1, "read_bare_catalog"),
        "success",
        "{blog1}"
    );
    assert_eq!(step_state(&blog1, "create_extra"), "success", "{blog1}");
    assert_eq!(
        shop3.protocol_rows("SELECT orders_n, tables_n FROM seen"),
        ["{'orders_n': 1, 'tables_n': 1}"]
    );

    let (blog2, _) = shop3.run_log();
    assert_eq!(
        step_state(&blog2, "read_bare_catalog"),
        "success",
        "{blog2}"
    );
    assert_eq!(step_state(&blog2, "create_extra"), "skipped", "{blog2}");
    assert_eq!(
        shop3.protocol_rows("SELECT orders_n, tables_n FROM seen"),
        ["{'orders_n': 1, 'tables_n': 2}"]
    );
}

/// Rewriting a SQL file mid-run invalidates the pre-run `AssetGraph`'s table-disjointness
/// reading, so re-baselining must not advance an earlier reader past a rewritten writer or
/// advance a reader whose own SQL was rewritten when it ran.
#[test]
fn mid_run_sql_rewrite_prevents_stale_rebaseline() {
    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // Case 1: writer SQL file starts targeting `audit` at graph build, but an intermediate
    // command rewrites it to write `orders` before the writer executes.
    let shop1 = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_orders\n    sql: models/read_orders.sql\n  \
         - name: rewrite_send\n    command: |\n      \
           printf '%s\\n' 'INSERT INTO app_db.main.orders VALUES (2);' > models/send.sql\n      \
           printf 'ok\\n' > build/rewrote.txt\n    \
         preconditions:\n      - command: \"test -f build/rewrote.txt\"\n    \
         produces:\n      - build/rewrote.txt\n  \
         - name: send\n    sql: models/send.sql\n",
    );
    std::fs::create_dir_all(shop1.dir.join("build")).unwrap();
    shop1.app(
        "CREATE TABLE app_db.main.orders (id INTEGER); \
         INSERT INTO app_db.main.orders VALUES (1); \
         CREATE TABLE app_db.main.audit (id INTEGER);",
    );
    std::fs::write(
        shop1.dir.join("models/read_orders.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.orders;\n",
    )
    .unwrap();
    std::fs::write(
        shop1.dir.join("models/send.sql"),
        "INSERT INTO app_db.main.audit VALUES (99);\n",
    )
    .unwrap();

    let (log1, _) = shop1.run_log();
    assert_eq!(step_state(&log1, "read_orders"), "success", "{log1}");
    assert_eq!(step_state(&log1, "rewrite_send"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send"), "success", "{log1}");
    assert_eq!(shop1.protocol_rows("SELECT n FROM seen"), ["{'n': 1}"]);

    // Run 2: `send`'s executed SQL differed from the pre-run graph, so `read_orders` was
    // not re-baselined and re-runs to observe the newly inserted `orders` row.
    let (log2, _) = shop1.run_log();
    assert_eq!(step_state(&log2, "read_orders"), "success", "{log2}");
    assert_eq!(step_state(&log2, "rewrite_send"), "skipped", "{log2}");
    assert_eq!(step_state(&log2, "send"), "skipped", "{log2}");
    assert_eq!(shop1.protocol_rows("SELECT n FROM seen"), ["{'n': 2}"]);

    // Case 2: earlier reader's SQL is rewritten before it runs to read `audit`, then
    // restored before `write_audit` runs. `sql_changed_from_graph` must still prevent
    // re-baselining `read_orders` past `write_audit`.
    let shop2 = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: rewrite_reader\n    command: |\n      \
           printf '%s\\n' 'CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.audit;' > models/read_orders.sql\n      \
           printf 'ok\\n' > build/rewrote_reader.txt\n    \
         preconditions:\n      - command: \"test -f build/rewrote_reader.txt\"\n    \
         produces:\n      - build/rewrote_reader.txt\n  \
         - name: read_orders\n    sql: models/read_orders.sql\n  \
         - name: restore_reader\n    command: |\n      \
           printf '%s\\n' 'CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.orders;' > models/read_orders.sql\n      \
           printf 'ok\\n' > build/restored_reader.txt\n    \
         preconditions:\n      - command: \"test -f build/restored_reader.txt\"\n    \
         produces:\n      - build/restored_reader.txt\n  \
         - name: write_audit\n    sql: models/write_audit.sql\n",
    );
    std::fs::create_dir_all(shop2.dir.join("build")).unwrap();
    shop2.app(
        "CREATE TABLE app_db.main.orders (id INTEGER); \
         INSERT INTO app_db.main.orders VALUES (1), (2); \
         CREATE TABLE app_db.main.audit (id INTEGER);",
    );
    std::fs::write(
        shop2.dir.join("models/read_orders.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.orders;\n",
    )
    .unwrap();
    std::fs::write(
        shop2.dir.join("models/write_audit.sql"),
        "INSERT INTO app_db.main.audit VALUES (99);\n",
    )
    .unwrap();

    let (rlog1, _) = shop2.run_log();
    assert_eq!(step_state(&rlog1, "read_orders"), "success", "{rlog1}");
    assert_eq!(step_state(&rlog1, "write_audit"), "success", "{rlog1}");
    assert_eq!(shop2.protocol_rows("SELECT n FROM seen"), ["{'n': 0}"]);

    // Match the SQL text `read_orders` actually executed on run 1 so run 2 has a clean
    // `sql_hash` and staleness depends strictly on whether `write_audit` advanced
    // `read_orders`'s `artifact_hash` (blocked only by `sql_changed_from_graph` because
    // `restore_reader` put the original `orders` query back on disk before `write_audit`).
    std::fs::write(
        shop2.dir.join("models/read_orders.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.audit;\n",
    )
    .unwrap();

    // Run 2: `read_orders` re-runs (not skipped) because `sql_changed_from_graph` blocked
    // re-baselining, and sees `audit` count = 1 (distinct from both 0 and `orders`'s 2).
    let (rlog2, _) = shop2.run_log();
    assert_eq!(step_state(&rlog2, "read_orders"), "success", "{rlog2}");
    assert_eq!(step_state(&rlog2, "write_audit"), "skipped", "{rlog2}");
    assert_eq!(shop2.protocol_rows("SELECT n FROM seen"), ["{'n': 1}"]);
}

/// When `on_init` defines a Protocol view (`v_history`) over `app_db.main.history`, step 1
/// reads `app_db.main.orders` and `v_history`, step 2 drops `v_history`, and step 3
/// inserts into `app_db.main.history`, step 1's indirect connection reach captured when
/// step 1 ran must still block re-baselining so step 1 re-runs on the next run.
#[test]
fn dropped_protocol_view_still_prevents_rebaseline_of_earlier_reader() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         hooks:\n  on_init:\n    name: init_views\n    sql: models/on_init.sql\n\n\
         steps:\n  - name: read_both\n    sql: models/read_both.sql\n  \
         - name: drop_view\n    sql: models/drop_view.sql\n  \
         - name: write_history\n    sql: models/write_history.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (id INTEGER); \
         INSERT INTO app_db.main.orders VALUES (1); \
         CREATE TABLE app_db.main.history (id INTEGER);",
    );
    std::fs::write(
        shop.dir.join("models/on_init.sql"),
        "CREATE OR REPLACE VIEW v_history AS SELECT id FROM app_db.main.history;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/read_both.sql"),
        "CREATE OR REPLACE TABLE seen AS \
         SELECT (SELECT count(*)::INTEGER FROM app_db.main.orders) AS orders_n, \
                (SELECT count(*)::INTEGER FROM v_history) AS history_n;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/drop_view.sql"),
        "DROP VIEW IF EXISTS v_history;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_history.sql"),
        "INSERT INTO app_db.main.history VALUES (42);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "read_both"), "success", "{log1}");
    assert_eq!(step_state(&log1, "drop_view"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_history"), "success", "{log1}");
    assert_eq!(
        shop.protocol_rows("SELECT orders_n, history_n FROM seen"),
        ["{'orders_n': 1, 'history_n': 0}"]
    );

    // Run 2: `on_init` recreates `v_history`, and `read_both` was not re-baselined past
    // `write_history` even though `drop_view` dropped `v_history` in between.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "read_both"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_history"), "skipped", "{log2}");
    assert_eq!(
        shop.protocol_rows("SELECT orders_n, history_n FROM seen"),
        ["{'orders_n': 1, 'history_n': 1}"]
    );
}

/// When an earlier step reads both a local database table (`app_db.main.orders`) and a
/// file glob (`build/notes/*.csv`), and a later step mutates a disjoint table in the same
/// database while also writing a file matching the glob (`build/notes/b.csv`), post-write
/// re-baselining must not absorb the glob's changed digest into the earlier step's
/// `artifact_hash`: the earlier step must re-run on the next run and see `b.csv`.
#[test]
fn writer_file_side_effect_matching_earlier_glob_is_not_absorbed_by_rebaseline() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_orders_and_notes\n    sql: models/read_orders_and_notes.sql\n  \
         - name: write_audit_and_note\n    sql: models/write_audit_and_note.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (id INTEGER); \
         INSERT INTO app_db.main.orders VALUES (1); \
         CREATE TABLE app_db.main.audit (id INTEGER);",
    );
    std::fs::create_dir_all(shop.dir.join("build/notes")).unwrap();
    std::fs::write(shop.dir.join("build/notes/a.csv"), "id\n1\n").unwrap();
    std::fs::write(
        shop.dir.join("models/read_orders_and_notes.sql"),
        "CREATE OR REPLACE TABLE seen AS \
         SELECT (SELECT count(*)::INTEGER FROM app_db.main.orders) AS orders_n, \
                (SELECT count(*)::INTEGER FROM read_csv('build/notes/*.csv')) AS notes_n;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_audit_and_note.sql"),
        "INSERT INTO app_db.main.audit VALUES (1);\n\
         COPY (SELECT 2 AS id) TO 'build/notes/b.csv' (HEADER, FORMAT CSV);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(
        step_state(&log1, "read_orders_and_notes"),
        "success",
        "{log1}"
    );
    assert_eq!(
        step_state(&log1, "write_audit_and_note"),
        "success",
        "{log1}"
    );
    assert_eq!(
        shop.protocol_rows("SELECT orders_n, notes_n FROM seen"),
        ["{'orders_n': 1, 'notes_n': 1}"]
    );

    // Run 2: `write_audit_and_note` created `build/notes/b.csv` matching the earlier
    // step's glob, so `read_orders_and_notes` was not re-baselined and re-runs to see
    // both CSV files (`notes_n = 2`), while `write_audit_and_note` stays skipped.
    let (log2, _) = shop.run_log();
    assert_eq!(
        step_state(&log2, "read_orders_and_notes"),
        "success",
        "{log2}"
    );
    assert_eq!(
        step_state(&log2, "write_audit_and_note"),
        "skipped",
        "{log2}"
    );
    assert_eq!(
        shop.protocol_rows("SELECT orders_n, notes_n FROM seen"),
        ["{'orders_n': 1, 'notes_n': 2}"]
    );
}

/// `database_write@1` with an unqualified quoted dotted table name (`into: '"a.b"'`)
/// resolves to `("main", "a.b")` from `step.with["into"]` (not `("a", "b")`), so an
/// earlier reader of `app_db.main."a.b"` is not re-baselined past the write; and a SQL
/// writer executing `DROP SCHEMA ... CASCADE` beside a disjoint write fails closed so an
/// earlier reader of that schema is not re-baselined past the drop.
#[test]
fn database_write_dotted_unqualified_into_and_drop_schema_prevent_stale_rebaseline() {
    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // 1. `database_write@1` with `into: '"a.b"'` overlaps an earlier reader of
    // `app_db.main."a.b"`.
    let shop1 = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_dotted\n    sql: models/read_dotted.sql\n  \
         - name: payload\n    sql: models/payload.sql\n  \
         - name: send_dotted\n    op: database_write@1\n    with:\n      \
         table: payload\n      connection: app_db\n      into: '\"a.b\"'\n      \
         mode: replace\n      existing: true\n",
    );
    shop1.app(
        "CREATE TABLE app_db.main.\"a.b\" (x INTEGER); \
         INSERT INTO app_db.main.\"a.b\" VALUES (1);",
    );
    std::fs::write(
        shop1.dir.join("models/read_dotted.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT sum(x)::INTEGER AS total FROM app_db.main.\"a.b\";\n",
    )
    .unwrap();
    std::fs::write(
        shop1.dir.join("models/payload.sql"),
        "CREATE OR REPLACE TABLE payload AS SELECT 9::INTEGER AS x;\n",
    )
    .unwrap();

    let (log1, _) = shop1.run_log();
    assert_eq!(step_state(&log1, "read_dotted"), "success", "{log1}");
    assert_eq!(step_state(&log1, "send_dotted"), "success", "{log1}");
    assert_eq!(
        shop1.protocol_rows("SELECT total FROM seen"),
        ["{'total': 1}"]
    );

    let (log2, _) = shop1.run_log();
    assert_eq!(step_state(&log2, "read_dotted"), "success", "{log2}");
    assert_eq!(
        shop1.protocol_rows("SELECT total FROM seen"),
        ["{'total': 9}"]
    );

    // 2. A SQL writer running `DROP SCHEMA app_db.sales CASCADE` alongside a disjoint
    // insert into `app_db.main.audit` must not re-baseline an earlier reader of
    // `app_db.sales.orders`: on run 2 the reader re-runs (and fails because the schema
    // was dropped) rather than skipping with stale rows.
    let shop2 = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: read_sales\n    sql: models/read_sales.sql\n  \
         - name: audit_and_drop\n    sql: models/audit_and_drop.sql\n",
    );
    shop2.app(
        "CREATE SCHEMA app_db.sales; \
         CREATE TABLE app_db.sales.orders (id INTEGER); \
         INSERT INTO app_db.sales.orders VALUES (1); \
         CREATE TABLE app_db.main.audit (id INTEGER);",
    );
    std::fs::write(
        shop2.dir.join("models/read_sales.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.sales.orders;\n",
    )
    .unwrap();
    std::fs::write(
        shop2.dir.join("models/audit_and_drop.sql"),
        "INSERT INTO app_db.main.audit VALUES (1);\n\
         DROP SCHEMA app_db.sales CASCADE;\n",
    )
    .unwrap();

    let (dlog1, _) = shop2.run_log();
    assert_eq!(step_state(&dlog1, "read_sales"), "success", "{dlog1}");
    assert_eq!(step_state(&dlog1, "audit_and_drop"), "success", "{dlog1}");
    assert_eq!(shop2.protocol_rows("SELECT n FROM seen"), ["{'n': 1}"]);

    let said = shop2.run_fails();
    assert!(
        said.contains("read_sales") || said.contains("sales") || said.contains("orders"),
        "run 2 should re-run read_sales and fail on the dropped schema: {said}"
    );
}

/// A multi-statement step that reads a disjoint table on a local database connection AND
/// runs `EXPORT DATABASE <conn> TO ...` reads every table in that database, so a later
/// write to another table in the same database must not re-baseline the export step.
#[test]
fn export_database_of_local_connection_prevents_stale_rebaseline() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: export_app\n    sql: models/export_app.sql\n  \
         - name: write_audit\n    sql: models/write_audit.sql\n",
    );
    shop.app(
        "CREATE TABLE app_db.main.orders (id INTEGER); \
         INSERT INTO app_db.main.orders VALUES (1); \
         CREATE TABLE app_db.main.audit (id INTEGER);",
    );
    std::fs::write(
        shop.dir.join("models/export_app.sql"),
        "CREATE OR REPLACE TABLE seen AS SELECT count(*)::INTEGER AS n FROM app_db.main.orders;\n\
         EXPORT DATABASE app_db TO 'build/dump';\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/write_audit.sql"),
        "INSERT INTO app_db.main.audit VALUES (99);\n",
    )
    .unwrap();

    let step_state = |log: &Value, name: &str| {
        log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let (log1, _) = shop.run_log();
    assert_eq!(step_state(&log1, "export_app"), "success", "{log1}");
    assert_eq!(step_state(&log1, "write_audit"), "success", "{log1}");
    let dump_audit1 = std::fs::read_to_string(shop.dir.join("build/dump/audit.csv")).unwrap();
    assert!(!dump_audit1.contains("99"), "{dump_audit1}");

    // Run 2: `export_app` ran `EXPORT DATABASE app_db`, so it was not re-baselined past
    // `write_audit` and re-runs to include the new `audit` row in `build/dump/audit.csv`.
    let (log2, _) = shop.run_log();
    assert_eq!(step_state(&log2, "export_app"), "success", "{log2}");
    assert_eq!(step_state(&log2, "write_audit"), "skipped", "{log2}");
    let dump_audit2 = std::fs::read_to_string(shop.dir.join("build/dump/audit.csv")).unwrap();
    assert!(dump_audit2.contains("99"), "{dump_audit2}");
}

/// A Protocol may read one table of a database file and write another table of the
/// same file.
#[test]
fn a_file_is_read_and_then_written() {
    let shop = Shop::new(Kind::Duckdb, REPLACE);
    shop.app(
        "CREATE TABLE app_db.main.orders AS \
         SELECT * FROM (VALUES ('north', 4), ('north', 6), ('south', 20)) AS t(region, amount);",
    );
    shop.model("SELECT region, sum(amount)::INTEGER AS amount FROM app_db.main.orders GROUP BY 1");
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 2, "{report}");
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));
}

/// A Protocol whose only use of a connection is this step still has the connection's
/// credentials checked before its first step, counted by `arc secrets check
/// --runnable`, and left alone by a run that does not publish.
#[test]
fn a_missing_credential_is_found_before_the_first_step() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("arcform.yaml"),
        "name: shop\n\
         connections:\n  app_db:\n    type: postgres\n    host: db.invalid\n    \
         database: app\n    read_only: false\n    credentials:\n      \
         user: ARC_TEST_DATABASE_WRITE_NO_USER\n      \
         password: ARC_TEST_DATABASE_WRITE_NO_PASSWORD\n\
         steps:\n  - name: mark\n    command: echo ran > marked.txt\n    \
         produces: [marked.txt]\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app_db\n      into: region_summary\n      mode: replace\n",
    )
    .unwrap();
    let arc = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&dir)
            .env("ARCFORM_HISTORY_DIR", dir.join("../history"))
            .env("ARCFORM_DB_DIR", dir.join("../arc-db"))
            .env_remove("ARC_PUBLISH")
            .env_remove("ARC_TARGET")
            .env_remove("ARC_TEST_DATABASE_WRITE_NO_USER")
            .env_remove("ARC_TEST_DATABASE_WRITE_NO_PASSWORD")
            .args(args)
            .output()
            .expect("spawn arc");
        (
            out.status.code(),
            common::strip_ansi(&String::from_utf8_lossy(&out.stdout))
                + &common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
        )
    };

    let (code, said) = arc(&["run"]);
    assert_ne!(code, Some(0), "{said}");
    assert!(
        said.contains("ARC_TEST_DATABASE_WRITE_NO_PASSWORD"),
        "{said}"
    );
    assert!(
        !dir.join("marked.txt").exists(),
        "the first step ran before the credential was missed"
    );

    let (code, said) = arc(&["secrets", "check", "--runnable"]);
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("ARC_TEST_DATABASE_WRITE_NO_PASSWORD"),
        "{said}"
    );

    let (code, said) = arc(&["run", "--no-publish"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(dir.join("marked.txt").exists(), "{said}");
}

/// The step's table may be a view over another connection, which is attached for the
/// step as it is for a SQL step that reads the view.
#[test]
fn a_view_over_another_connection_is_sent() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n  up:\n    type: duckdb\n    path: data/up.duckdb\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app_db\n      into: region_summary\n      mode: replace\n",
    );
    shop.open(&shop.dir.join("data/up.duckdb"))
        .execute_batch(
            "CREATE TABLE app_db.main.regions AS \
             SELECT * FROM (VALUES ('north', 10), ('south', 20)) AS t(region, amount);",
        )
        .unwrap();
    std::fs::write(
        shop.dir.join("models/summary.sql"),
        "CREATE OR REPLACE VIEW region_summary AS SELECT * FROM up.main.regions;\n",
    )
    .unwrap();
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 2, "{report}");
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));
}

/// A database file that is one of the Protocol's inputs is refused before step 1,
/// though the connection and table together spell the file's own name.
#[test]
fn an_input_file_is_not_written_to() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         inputs:\n  theirs:\n    path: app.duckdb\n\n\
         connections:\n  app:\n    type: duckdb\n    path: app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app\n      into: duckdb\n      mode: replace\n",
    );
    let file = shop.dir.join("app.duckdb");
    shop.open(&file)
        .execute_batch("CREATE TABLE app_db.main.kept (x INTEGER);")
        .unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("conflicts with declared input inputs.theirs ('app.duckdb')"),
        "{said}"
    );
    let tables = shop.read_at(
        &file,
        "SELECT table_name FROM duckdb_tables() WHERE database_name = 'app_db'",
    );
    assert_eq!(tables, ["{'table_name': kept}"], "{said}");
}

/// Nor is it written to through a folder that is a link to the input's own.
#[cfg(unix)]
#[test]
fn an_input_file_is_not_written_to_through_a_link() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         inputs:\n  theirs:\n    path: given/app.duckdb\n\n\
         connections:\n  app:\n    type: duckdb\n    path: alias/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app\n      into: region_summary\n      mode: replace\n",
    );
    std::fs::create_dir_all(shop.dir.join("given")).unwrap();
    std::os::unix::fs::symlink(shop.dir.join("given"), shop.dir.join("alias")).unwrap();
    let file = shop.dir.join("given/app.duckdb");
    shop.open(&file)
        .execute_batch("CREATE TABLE app_db.main.kept (x INTEGER);")
        .unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("which is the declared input inputs.theirs"),
        "{said}"
    );
    let tables = shop.read_at(
        &file,
        "SELECT table_name FROM duckdb_tables() WHERE database_name = 'app_db'",
    );
    assert_eq!(tables, ["{'table_name': kept}"], "{said}");
}

/// Nor through a second name for the input's own file.
#[test]
fn an_input_file_is_not_written_to_through_a_hard_link() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         inputs:\n  theirs:\n    path: given.duckdb\n\n\
         connections:\n  app:\n    type: duckdb\n    path: other.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app\n      into: region_summary\n      mode: replace\n",
    );
    let file = shop.dir.join("given.duckdb");
    shop.open(&file)
        .execute_batch("CREATE TABLE app_db.main.kept (x INTEGER);")
        .unwrap();
    std::fs::hard_link(&file, shop.dir.join("other.duckdb")).unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("which is the declared input inputs.theirs"),
        "{said}"
    );
    let tables = shop.read_at(
        &file,
        "SELECT table_name FROM duckdb_tables() WHERE database_name = 'app_db'",
    );
    assert_eq!(tables, ["{'table_name': kept}"], "{said}");
}

/// Nor through a second name for a file inside a folder that is an input.
#[test]
fn a_file_in_an_input_folder_is_not_written_to_through_a_hard_link() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         inputs:\n  theirs:\n    path: given\n    kind: directory\n\n\
         connections:\n  app:\n    type: duckdb\n    path: other.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app\n      into: region_summary\n      mode: replace\n",
    );
    std::fs::create_dir_all(shop.dir.join("given/deep")).unwrap();
    let file = shop.dir.join("given/deep/app.duckdb");
    shop.open(&file)
        .execute_batch("CREATE TABLE app_db.main.kept (x INTEGER);")
        .unwrap();
    std::fs::hard_link(&file, shop.dir.join("other.duckdb")).unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("which is the declared input inputs.theirs"),
        "{said}"
    );
    let tables = shop.read_at(
        &file,
        "SELECT table_name FROM duckdb_tables() WHERE database_name = 'app_db'",
    );
    assert_eq!(tables, ["{'table_name': kept}"], "{said}");
}

/// Nor when `--input` stages the caller's file by hard link and a writable connection
/// names the caller's original path.
#[test]
fn the_original_of_a_staged_input_is_not_written_to() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         inputs:\n  theirs:\n    path: data/staged.duckdb\n\n\
         connections:\n  app:\n    type: duckdb\n    path: ../caller.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app\n      into: region_summary\n      mode: replace\n",
    );
    let caller = shop.dir.parent().unwrap().join("caller.duckdb");
    shop.open(&caller)
        .execute_batch("CREATE TABLE app_db.main.kept (x INTEGER);")
        .unwrap();
    let arg = format!("theirs={}", caller.display());
    let (code, stdout, stderr) = shop.arc(&["run", "--input", &arg]);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let said = format!("{stdout}{stderr}");
    assert!(
        said.contains("which is the declared input inputs.theirs"),
        "{said}"
    );
    let tables = shop.read_at(
        &caller,
        "SELECT table_name FROM duckdb_tables() WHERE database_name = 'app_db'",
    );
    assert_eq!(tables, ["{'table_name': kept}"], "{said}");
}

/// A key that is not a column of the step's table is refused by name, and a key
/// spelt in another case is the column it names.
#[test]
fn a_key_that_is_not_a_column_is_refused() {
    let shop = Shop::new(Kind::Duckdb, "      mode: add_new\n      key: [branch]\n");
    let said = shop.run_fails();
    assert!(
        said.contains("`key` names branch, which is not a column of `region_summary`"),
        "{said}"
    );
    assert!(
        shop.read("SELECT table_name FROM duckdb_tables() WHERE database_name = 'app_db'")
            .is_empty()
    );

    let shop = Shop::new(Kind::Duckdb, "      mode: add_new\n      key: [REGION]\n");
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 2, "{report}");
}

/// A table created with an uppercase schema spelling (`MAIN.region_summary`) is recorded
/// under the catalogue's spelling (`main.region_summary`), so the next run recognises
/// its own table instead of refusing it.
fn uppercase_schema_is_recognised_on_next_run(kind: Kind) {
    let kind_name = kind.name();
    let shop = Shop::with_manifest(
        kind,
        &format!(
            "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
             connections:\n  app_db:\n    type: {kind_name}\n    path: data/app.{kind_name}\n    \
             read_only: false\n\n\
             steps:\n  - name: summary\n    sql: models/summary.sql\n  \
             - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
             connection: app_db\n      into: MAIN.region_summary\n      mode: replace\n"
        ),
    );
    let (report, _) = shop.run();
    assert_eq!(report["created"], true, "{report}");
    assert_eq!(report["into"], "main.region_summary", "{report}");

    shop.rows(THREE);
    let (report, _) = shop.run();
    assert_eq!(report["created"], false, "{report}");
    assert_eq!(report["deleted"], 2, "{report}");
    assert_eq!(report["inserted"], 3, "{report}");
}

#[test]
fn created_table_with_uppercase_schema_is_recognised_on_next_run() {
    uppercase_schema_is_recognised_on_next_run(Kind::Duckdb);
}

/// A view defined through `.read` over another connection is still sent: the runner
/// reloads persistent views from the Protocol database once the `.read` step has run.
#[test]
fn a_view_defined_through_dot_read_over_another_connection_is_sent() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n  up:\n    type: duckdb\n    path: data/up.duckdb\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app_db\n      into: region_summary\n      mode: replace\n",
    );
    shop.open(&shop.dir.join("data/up.duckdb"))
        .execute_batch(
            "CREATE TABLE app_db.main.regions AS \
             SELECT * FROM (VALUES ('north', 10), ('south', 20)) AS t(region, amount);",
        )
        .unwrap();
    std::fs::write(
        shop.dir.join("models/view_body.sql"),
        "CREATE OR REPLACE VIEW region_summary AS SELECT * FROM up.main.regions;\n",
    )
    .unwrap();
    std::fs::write(
        shop.dir.join("models/summary.sql"),
        ".read models/view_body.sql\n",
    )
    .unwrap();
    let (report, _) = shop.run();
    assert_eq!(report["inserted"], 2, "{report}");
    assert_eq!(shop.summary(), rows(&[("north", 10), ("south", 20)]));
}

/// A connection-qualified `table:` (`up.regions`) is tracked on that connection in the
/// asset graph so an error check placed after `database_write` is refused as too late.
#[test]
fn a_connection_qualified_table_is_guarded_by_an_error_check() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n  up:\n    type: duckdb\n    path: data/up.duckdb\n\n\
         steps:\n  - name: send\n    op: database_write@1\n    with:\n      table: up.regions\n      \
         connection: app_db\n      into: region_summary\n      mode: replace\n  \
         - name: late_check\n    check: checks/late.sql\n    risk: bad rows sent\n",
    );
    std::fs::create_dir_all(shop.dir.join("checks")).unwrap();
    std::fs::write(
        shop.dir.join("checks/late.sql"),
        "SELECT region FROM up.regions WHERE amount < 0;\n",
    )
    .unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("step 'send' publishes before the error check 'late_check'"),
        "{said}"
    );
}

/// A table produced by another operator as `schema.table` is matched in the asset graph
/// when `database_write` reads `schema.table`, so placing `database_write` before that
/// operator is refused as a dependency order violation.
#[test]
fn an_operator_table_with_a_schema_is_ordered_before_database_write() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: send\n    op: database_write@1\n    with:\n      \
         table: staging.clean_regions\n      connection: app_db\n      \
         into: region_summary\n      mode: replace\n  \
         - name: make_clean\n    op: encrypt_column@1\n    with:\n      \
         input: region_summary\n      output: staging.clean_regions\n      \
         column: region\n      key_env: ARC_ENC_KEY\n",
    );
    let said = shop.run_fails();
    assert!(
        said.contains("staging.clean_regions") && said.contains("make_clean"),
        "{said}"
    );
}

/// An error check placed after `database_write` still guards a `schema.table` produced
/// by an earlier operator, even though the SQL check records the bare table name.
#[test]
fn an_error_check_guards_database_write_of_an_operator_table_with_a_schema() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: make_clean\n    op: encrypt_column@1\n    with:\n      \
         input: region_summary\n      output: staging.clean_regions\n      \
         column: region\n      key_env: ARC_ENC_KEY\n  \
         - name: send\n    op: database_write@1\n    with:\n      \
         table: staging.clean_regions\n      connection: app_db\n      \
         into: region_summary\n      mode: replace\n  \
         - name: late_check\n    check: checks/late.sql\n    risk: bad rows sent\n",
    );
    std::fs::create_dir_all(shop.dir.join("checks")).unwrap();
    std::fs::write(
        shop.dir.join("checks/late.sql"),
        "SELECT region FROM staging.clean_regions WHERE amount < 0;\n",
    )
    .unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("step 'send' publishes before the error check 'late_check'"),
        "{said}"
    );
}

/// Keeping the qualified read `staging.clean_regions` when an operator makes it does not
/// add a false ordering dependency on an unrelated later SQL step that creates bare
/// `clean_regions` in another schema.
#[test]
fn a_later_sql_table_sharing_the_bare_name_of_a_qualified_operator_table_is_allowed() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: make_clean\n    op: encrypt_column@1\n    with:\n      \
         input: region_summary\n      output: staging.clean_regions\n      \
         column: region\n      key_env: ARC_ENC_KEY\n  \
         - name: send\n    op: database_write@1\n    with:\n      \
         table: staging.clean_regions\n      connection: app_db\n      \
         into: region_summary\n      mode: replace\n  \
         - name: later\n    sql: models/later.sql\n",
    );
    std::fs::write(
        shop.dir.join("models/later.sql"),
        "CREATE OR REPLACE TABLE clean_regions AS SELECT * FROM staging.clean_regions;\n",
    )
    .unwrap();
    let (code, stdout, stderr) = shop.arc(&["protocol", "read", "--json"]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
}

/// A Unix DuckDB path carrying a colon is still treated as a local file and refused when
/// it names one of the Protocol's declared inputs.
#[cfg(unix)]
#[test]
fn a_colon_in_a_unix_duckdb_path_still_runs_the_input_check() {
    let shop = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         inputs:\n  theirs:\n    path: data/2026:01.duckdb\n\n\
         connections:\n  app:\n    type: duckdb\n    path: data/2026:01.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app\n      into: region_summary\n      mode: replace\n",
    );
    let file = shop.dir.join("data/2026:01.duckdb");
    shop.open(&file)
        .execute_batch("CREATE TABLE app_db.main.kept (x INTEGER);")
        .unwrap();
    let said = shop.run_fails();
    assert!(
        said.contains("conflicts with declared input inputs.theirs ('data/2026:01.duckdb')"),
        "{said}"
    );

    // Reaching the same colon-bearing input through a hard link also triggers the runtime
    // input-write guard (proving both asset validation and step_run treat it as a local file).
    let shop_link = Shop::with_manifest(
        Kind::Duckdb,
        "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
         inputs:\n  theirs:\n    path: data/2026:01.duckdb\n\n\
         connections:\n  app:\n    type: duckdb\n    path: data/alias:01.duckdb\n    \
         read_only: false\n\n\
         steps:\n  - name: summary\n    sql: models/summary.sql\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app\n      into: region_summary\n      mode: replace\n",
    );
    let link_src = shop_link.dir.join("data/2026:01.duckdb");
    shop_link
        .open(&link_src)
        .execute_batch("CREATE TABLE app_db.main.kept (x INTEGER);")
        .unwrap();
    std::fs::hard_link(&link_src, shop_link.dir.join("data/alias:01.duckdb")).unwrap();
    let said_link = shop_link.run_fails();
    assert!(
        said_link.contains("which is the declared input inputs.theirs"),
        "{said_link}"
    );
}

/// A command-only Protocol whose only connection use is `database_write` does not need
/// the DuckDB command under `arc run --no-publish`, which skips the publishing step.
#[test]
fn command_only_protocol_with_database_write_runs_under_no_publish_without_duckdb_cli() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("arcform.yaml"),
        "name: shop\n\
         connections:\n  app_db:\n    type: duckdb\n    path: data/app.duckdb\n    \
         read_only: false\n\
         steps:\n  - name: mark\n    command: echo ran > marked.txt\n    \
         produces: [marked.txt]\n  \
         - name: send\n    op: database_write@1\n    with:\n      table: region_summary\n      \
         connection: app_db\n      into: region_summary\n      mode: replace\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&dir)
        .env("ARCFORM_HISTORY_DIR", dir.join("../history"))
        .env("ARCFORM_DB_DIR", dir.join("../arc-db"))
        .env("ARC_DUCKDB_BIN", dir.join("no-such-duckdb"))
        .env_remove("ARC_PUBLISH")
        .env_remove("ARC_TARGET")
        .args(["run", "--no-publish"])
        .output()
        .expect("spawn arc");
    let stdout = common::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = common::strip_ansi(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir.join("marked.txt").exists(), "command step must run");
}

/// The same step against a SQLite file.
mod sqlite {
    use super::*;

    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn replace_creates_a_missing_table_then_refills_it() {
        replace_creates_then_refills(Kind::Sqlite);
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn replace_keeps_the_tables_index_and_view() {
        replace_keeps_index_and_view(Kind::Sqlite);
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn a_failure_part_way_leaves_the_old_rows() {
        failure_leaves_old_rows(Kind::Sqlite);
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn add_new_twice_adds_once_and_leaves_existing_rows_alone() {
        add_new_adds_once(Kind::Sqlite);
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn a_new_column_is_added_to_a_table_the_step_made() {
        new_column_is_added(Kind::Sqlite);
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn read_write_then_read_again_reruns_later_step_when_write_changes() {
        read_write_then_read_again_reruns_later_step(Kind::Sqlite);
    }

    /// A SQLite trigger on a written table (`orders`) can mutate another table (`stock`)
    /// read by an earlier step, so the earlier reader must not be re-baselined and must
    /// re-run on the next run to observe the trigger's change.
    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn reader_reruns_when_sqlite_trigger_modifies_read_table() {
        let shop = Shop::with_manifest(
            Kind::Sqlite,
            "name: shop\nengine: duckdb\ndb: build/shop.duckdb\n\n\
             connections:\n  app_db:\n    type: sqlite\n    path: data/app.sqlite\n    \
             read_only: false\n\n\
             steps:\n  - name: read_stock\n    sql: models/read_stock.sql\n  \
             - name: write_order\n    sql: models/write_order.sql\n",
        );
        let setup = Command::new("python3")
            .args([
                "-c",
                "import sqlite3, sys; con = sqlite3.connect(sys.argv[1]); \
                 con.executescript(\
                     'CREATE TABLE stock (qty INTEGER); \
                      INSERT INTO stock VALUES (0); \
                      CREATE TABLE orders (id INTEGER); \
                      CREATE TRIGGER bump_stock AFTER INSERT ON orders \
                      BEGIN UPDATE stock SET qty = qty + 1; END;'\
                 ); con.commit(); con.close()",
            ])
            .arg(shop.file())
            .output()
            .expect("spawn python3 to seed sqlite trigger");
        assert!(
            setup.status.success(),
            "python3 sqlite setup failed: {}",
            String::from_utf8_lossy(&setup.stderr)
        );
        std::fs::write(
            shop.dir.join("models/read_stock.sql"),
            "CREATE OR REPLACE TABLE seen_stock AS SELECT qty FROM app_db.main.stock;\n",
        )
        .unwrap();
        std::fs::write(
            shop.dir.join("models/write_order.sql"),
            "INSERT INTO app_db.main.orders VALUES (1);\n",
        )
        .unwrap();

        let step_state = |log: &Value, name: &str| {
            log["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == name)
                .unwrap_or_else(|| panic!("no step {name} in {log}"))["status"]["state"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let (log1, _) = shop.run_log();
        assert_eq!(step_state(&log1, "read_stock"), "success", "{log1}");
        assert_eq!(step_state(&log1, "write_order"), "success", "{log1}");
        assert_eq!(
            shop.protocol_rows("SELECT qty FROM seen_stock"),
            ["{'qty': 0}"]
        );

        // Run 2: `orders` has a trigger, so `read_stock` was not re-baselined and re-runs
        // to see the updated `stock` row (`qty = 1`); `write_order` stays skipped.
        let (log2, _) = shop.run_log();
        assert_eq!(step_state(&log2, "read_stock"), "success", "{log2}");
        assert_eq!(step_state(&log2, "write_order"), "skipped", "{log2}");
        assert_eq!(
            shop.protocol_rows("SELECT qty FROM seen_stock"),
            ["{'qty': 1}"]
        );

        // Run 3: both settle cleanly.
        let (log3, _) = shop.run_log();
        assert_eq!(step_state(&log3, "read_stock"), "skipped", "{log3}");
        assert_eq!(step_state(&log3, "write_order"), "skipped", "{log3}");
    }

    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn created_table_with_uppercase_schema_is_recognised_on_next_run() {
        uppercase_schema_is_recognised_on_next_run(Kind::Sqlite);
    }

    /// Run SQLite DDL directly against `shop.file()` via Python's built-in `sqlite3`
    /// module (DuckDB's SQLite extension has no `sqlite_execute` for triggers or
    /// `ON CONFLICT` clauses).
    fn sqlite_exec(shop: &Shop, sql: &str) {
        let program = if cfg!(windows) { "python" } else { "python3" };
        let out = Command::new(program)
            .args([
                "-c",
                "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.executescript(sys.argv[2]); c.close()",
            ])
            .arg(shop.file())
            .arg(sql)
            .output()
            .expect("run python sqlite3");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A trigger that drops inserted rows during a replace is caught before COMMIT and
    /// rolled back so the old rows remain untouched.
    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn a_trigger_dropping_rows_rolls_back_replace() {
        let shop = Shop::new(Kind::Sqlite, REPLACE_EXISTING);
        sqlite_exec(
            &shop,
            "CREATE TABLE region_summary (region TEXT, amount INTEGER);
             INSERT INTO region_summary VALUES ('old', 1);
             CREATE TRIGGER drop_south AFTER INSERT ON region_summary
             WHEN NEW.region = 'south' BEGIN
               DELETE FROM region_summary WHERE region = 'south';
             END;",
        );
        let said = shop.run_fails();
        assert!(
            said.contains("failed and was undone") && said.contains("ended with 1 row(s) after 2"),
            "{said}"
        );
        assert_eq!(shop.summary(), rows(&[("old", 1)]));
    }

    /// A SQLite column declared `UNIQUE ON CONFLICT REPLACE` cannot silently delete an
    /// existing row during `add_new`: the row-count check rolls the transaction back.
    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn unique_on_conflict_replace_rolls_back_add_new() {
        let shop = Shop::new(
            Kind::Sqlite,
            "      mode: add_new\n      key: [region]\n      existing: true\n",
        );
        sqlite_exec(
            &shop,
            "CREATE TABLE region_summary
             (region TEXT PRIMARY KEY, amount INTEGER UNIQUE ON CONFLICT REPLACE);
             INSERT INTO region_summary VALUES ('old', 10);",
        );
        // `north` is a new key, but its amount (10) collides with `old` under ON CONFLICT REPLACE.
        shop.rows("('north', 10)");
        let said = shop.run_fails();
        assert!(
            said.contains("failed and was undone")
                && said.contains("ended with 1 row(s) instead of 2"),
            "{said}"
        );
        assert_eq!(shop.summary(), rows(&[("old", 10)]));
    }

    /// A column SQLite fills by itself may be left out of the step; one it does not
    /// may not.
    #[test]
    #[ignore = "needs DuckDB's sqlite extension"]
    fn a_column_the_database_fills_may_be_left_out() {
        let shop = Shop::new(Kind::Sqlite, REPLACE_EXISTING);
        shop.app(
            "CREATE TABLE app_db.main.region_summary \
             (id INTEGER PRIMARY KEY, region VARCHAR NOT NULL, amount BIGINT, \
             source VARCHAR NOT NULL DEFAULT 'arc');",
        );
        let (report, _) = shop.run();
        assert_eq!(report["inserted"], 2, "{report}");
        assert_eq!(
            shop.read("SELECT region, source FROM app_db.main.region_summary"),
            [
                "{'region': north, 'source': arc}",
                "{'region': south, 'source': arc}"
            ]
        );

        shop.model("SELECT amount FROM (VALUES ('north', 10)) AS t(region, amount)");
        let said = shop.run_fails();
        assert!(
            said.contains("main.region_summary needs region, which send lacks"),
            "{said}"
        );
    }
}
