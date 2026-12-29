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

    /// One `arc run` that must succeed, returning the `send` step's report and what the
    /// run printed.
    fn run(&self) -> (Value, String) {
        let before = self.logs();
        let (code, stdout, stderr) = self.arc(&["run"]);
        assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let after = self.logs();
        let new: Vec<_> = after.difference(&before).collect();
        assert_eq!(new.len(), 1, "one run writes one run log: {new:?}");
        let log: Value = serde_json::from_slice(&std::fs::read(new[0]).unwrap()).unwrap();
        let send = log["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "send")
            .unwrap_or_else(|| panic!("no send step in {log}"));
        (send["report"].clone(), format!("{stdout}{stderr}"))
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

/// A database file that is one of the Protocol's inputs is not written to, though the
/// connection and table together spell the file's own name.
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
        said.contains("which is the declared input inputs.theirs"),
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
        said.contains("which is the declared input inputs.theirs"),
        "{said}"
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
