//! `arc operation record` and the `arc mcp` tool `operation_record`: an operation
//! recorded as a new step of a Protocol from its long name, the table it is
//! applied to, the step's name and its arguments, asked of the real `arc` binary.
//!
//!   1. **record** — `filter-rows` on `orders` writes one generated model whose
//!      first line names the operation and the table and nothing else, and adds
//!      one step to the end of `arcform.yaml`, every other byte kept; beside the
//!      lines the folder's log gains, nothing else in the Protocol's directory
//!      changes, so nothing ran;
//!   2. **run** — `arc run` then runs the step, and its table holds the rows the
//!      condition keeps and no other;
//!   3. **mcp** — the same request sent to `arc mcp` writes the same bytes,
//!      and the two versions it records name `mcp` where the terminal's name
//!      `terminal`; the way is in the history and the folder's log, and the
//!      spec and the model hold the same bytes either way;
//!   4. **describe** — `--description`, and the tool's `description`, write
//!      one line after `sql:` on the step, the same bytes both ways; the model
//!      is as it is without one; a description that is empty or spans lines is
//!      refused with the directory untouched; and a Protocol runs to the same
//!      tables with its descriptions as without them;
//!   5. **refuse** — no `where`, an argument the operation does not take, an
//!      operation arc does not hold, a condition holding a `;` outside a string or
//!      a comment, and a table no step makes are each refused with the directory
//!      untouched and a message naming the fault; a `;` inside a string or a
//!      comment, and any other condition, is recorded as written;
//!   6. **reads** — `--read table=orders` records the bytes `--on orders` does,
//!      and the tool's `reads` beside `on` records as `on` alone does; `--on`
//!      beside `--read table=`, and a `--read` with no `=`, are refused with
//!      the directory untouched.
//!
//! Every recording is a version of the Protocol, so each run points
//! `ARCFORM_HISTORY_DIR` at a directory of its own, outside the Protocol.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A Protocol whose one step makes the table `orders`. The comment and the blank
/// line are there to be kept.
const MANIFEST: &str = "\
# A shop's orders, and what is made from them.
name: shop
engine: duckdb
db: shop.duckdb

steps:
  - name: load_orders
    sql: models/01_orders.sql
";

/// The step that makes `orders`: one row at 100, one either side of it, and a
/// `note` holding a `;` inside a string.
const ORDERS_SQL: &str = "\
CREATE OR REPLACE TABLE orders AS
SELECT * FROM (VALUES (1, 50, 'a;b'), (2, 150, 'abc'), (3, 300, 'xyz'), (4, 100, 'a'))
    AS t(id, amount, note);
";

/// What recording `filter-rows` on `orders` as `big_orders` appends to `arcform.yaml`.
const APPENDED_STEP: &str = "  - name: big_orders\n    sql: models/02_big_orders.sql\n";

/// What recording the same step with the description [`WORTH_CHASING`] appends:
/// the step [`APPENDED_STEP`] is, and the description on the line after `sql:`.
const APPENDED_DESCRIBED_STEP: &str = "  - name: big_orders\n    sql: models/02_big_orders.sql\n    description: Keep the orders worth chasing\n";

/// The description recorded on `big_orders`.
const WORTH_CHASING: &str = "Keep the orders worth chasing";

/// The model that recording writes, byte for byte.
const BIG_ORDERS_MODEL: &str = "\
-- generated: filter-rows on orders
-- operation: {\"arguments\":{\"where\":\"amount > 100\"},\"on\":\"orders\",\"operation\":\"filter-rows\"}
CREATE OR REPLACE TABLE \"big_orders\" AS
SELECT *
FROM orders
WHERE amount > 100;
";

/// What recording `sort-rows` on `orders` as `by_amount` appends to `arcform.yaml`.
const APPENDED_SORT_STEP: &str = "  - name: by_amount\n    sql: models/02_by_amount.sql\n";

/// The model recording `sort-rows` on `orders` as `by_amount` writes, byte for byte.
const BY_AMOUNT_MODEL: &str = "\
-- generated: sort-rows on orders
-- operation: {\"arguments\":{\"order_by\":\"amount desc\"},\"on\":\"orders\",\"operation\":\"sort-rows\"}
CREATE OR REPLACE TABLE \"by_amount\" AS
SELECT *
FROM orders
ORDER BY amount desc;
";

/// A Protocol as it stands before anything is recorded, and a history store of
/// its own beside it, outside the Protocol's directory.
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
        Protocol {
            _root: root,
            dir,
            history,
        }
    }

    /// A Protocol whose one step makes the table `table`, written in quotes, holding
    /// the rows `orders` holds. The name is the caller's to choose from the words
    /// DuckDB does and does not read as a table bare.
    fn making(table: &str) -> Self {
        let protocol = Self::new();
        std::fs::write(
            protocol.dir.join("models/01_orders.sql"),
            ORDERS_SQL.replacen("TABLE orders", &format!("TABLE \"{table}\""), 1),
        )
        .unwrap();
        protocol
    }

    /// `arc operation record <operation> --on <on> --name <name> --arg <arg>`.
    fn record_on(&self, operation: &str, on: &str, name: &str, arg: &str) -> Output {
        self.arc(&[
            "operation",
            "record",
            operation,
            "--on",
            on,
            "--name",
            name,
            "--arg",
            arg,
        ])
    }

    /// The `id` of each row of `table` in the database `arc run` made, in the
    /// order a plain `SELECT` returns them.
    fn ids(&self, table: &str) -> Vec<i32> {
        let db = duckdb::Connection::open(self.dir.join("shop.duckdb")).expect("open shop.duckdb");
        let mut statement = db.prepare(&format!("SELECT id FROM \"{table}\"")).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Run the real `arc` binary with `args` in the Protocol's directory.
    fn arc(&self, args: &[&str]) -> Output {
        self.arc_from(&self.dir, args)
    }

    /// Run the real `arc` binary with `args` in `cwd`, with this Protocol's
    /// history store: the directory arc is run from is not this Protocol's, and
    /// a `--dir` names it.
    fn arc_from(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(cwd)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args)
            .output()
            .expect("spawn arc")
    }

    /// `arc operation record filter-rows --on orders --name big_orders` with
    /// `where` set to `condition`.
    fn record_filter(&self, condition: &str) -> Output {
        let arg = format!("where={condition}");
        self.arc(&[
            "operation",
            "record",
            "filter-rows",
            "--on",
            "orders",
            "--name",
            "big_orders",
            "--arg",
            &arg,
        ])
    }

    /// [`Protocol::record_filter`] with `--description` set to `description`.
    fn record_filter_described(&self, condition: &str, description: &str) -> Output {
        let arg = format!("where={condition}");
        self.arc(&[
            "operation",
            "record",
            "filter-rows",
            "--on",
            "orders",
            "--name",
            "big_orders",
            "--arg",
            &arg,
            "--description",
            description,
        ])
    }

    /// `arc operation record sort-rows --on orders --name by_amount` with
    /// `order_by` set to `order`.
    fn record_sort(&self, order: &str) -> Output {
        let arg = format!("order_by={order}");
        self.arc(&[
            "operation",
            "record",
            "sort-rows",
            "--on",
            "orders",
            "--name",
            "by_amount",
            "--arg",
            &arg,
        ])
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    /// The versions `arc history list` prints for this Protocol: each line's
    /// id, kind and the words after its size, which are the way.
    fn versions(&self) -> Vec<(String, String, String)> {
        let out = self.arc(&["history", "list"]);
        ok(&out, "arc history list");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let (head, way) = line.split_once(" bytes  ")?;
                let mut words = head.split_whitespace();
                Some((
                    words.next()?.to_string(),
                    words.next()?.to_string(),
                    way.to_string(),
                ))
            })
            .collect()
    }

    /// Every file under the Protocol's directory, by path relative to it, with
    /// its bytes, the folder's log's with each line's time, interface and version
    /// left out.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, files);
                } else {
                    let mut bytes = std::fs::read(&path).unwrap();
                    if path.file_name().is_some_and(|name| name == LOG) {
                        bytes = log_without_times(&bytes);
                    }
                    files.insert(path.strip_prefix(root).unwrap().to_path_buf(), bytes);
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(&self.dir, &self.dir, &mut files);
        files
    }
}

/// The log a Protocol's folder holds, one line per version arc records.
const LOG: &str = "protocol-versions.jsonl";

/// The folder's log with each line's time, interface and version id left out,
/// which differ between two Protocols that record the same versions at other
/// times or through another interface: what is left is each line's file, kind,
/// step and change.
fn log_without_times(bytes: &[u8]) -> Vec<u8> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| {
            let mut object: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(line).unwrap();
            for key in ["at", "interface", "version"] {
                object.remove(key);
            }
            format!("{}\n", serde_json::Value::Object(object))
        })
        .collect::<String>()
        .into_bytes()
}

/// The interface each line of the folder's log in `dir` names, in order.
#[cfg(feature = "mcp")]
fn ways_in_log(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(LOG))
        .unwrap()
        .lines()
        .map(|line| {
            let object: serde_json::Value = serde_json::from_str(line).unwrap();
            object["interface"].as_str().unwrap().to_string()
        })
        .collect()
}

fn ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `out` is a refusal: a non-zero exit, nothing on stdout, and a message on
/// stderr holding each of `named`.
fn refused(out: &Output, named: &[&str]) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "expected a refusal naming {named:?}; arc exited 0:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stdout.is_empty(),
        "a refusal prints nothing on stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    // Unindent continuation lines of a multi-line `error: ...` message so multi-line
    // needles (such as SQL inputs containing newlines) match verbatim.
    let unindented: String = stderr
        .lines()
        .map(|l| l.strip_prefix("       ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    for name in named {
        assert!(
            stderr.contains(name) || unindented.contains(name),
            "the refusal does not name {name}:\n{stderr}"
        );
    }
}

// ------------------------------------------------------------------ record

#[test]
fn record_writes_one_generated_model_and_appends_one_step() {
    let protocol = Protocol::new();
    let before = protocol.files();

    let out = protocol.record_filter("amount > 100");
    ok(&out, "arc operation record");

    assert_eq!(protocol.read("models/02_big_orders.sql"), BIG_ORDERS_MODEL);
    assert_eq!(
        protocol.read("models/02_big_orders.sql").lines().next(),
        Some("-- generated: filter-rows on orders"),
        "the first line names the operation and the table and nothing else"
    );
    assert_eq!(
        protocol.read("arcform.yaml"),
        format!("{MANIFEST}{APPENDED_STEP}"),
        "the step is appended and every other byte of arcform.yaml is kept"
    );

    // Recording runs nothing: the files the directory gained are the model and the
    // folder's log, and
    // every file it held is as it was, arcform.yaml apart.
    let mut after = protocol.files();
    let model = after
        .remove(Path::new("models/02_big_orders.sql"))
        .expect("the model was written");
    assert_eq!(model, BIG_ORDERS_MODEL.as_bytes());
    after.remove(Path::new("arcform.yaml"));
    after
        .remove(Path::new(LOG))
        .expect("the log names the versions recorded");
    let mut untouched = before;
    untouched.remove(Path::new("arcform.yaml"));
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        untouched.keys().collect::<Vec<_>>(),
        "recording added or removed a file other than the model"
    );
    assert_eq!(after, untouched, "recording changed a file it did not own");
}

// ------------------------------------------------------------------- reads

#[test]
fn a_read_of_the_table_role_records_the_bytes_on_records() {
    let by_on = Protocol::new();
    let by_read = Protocol::new();
    ok(
        &by_on.record_filter("amount > 100"),
        "arc operation record --on",
    );
    ok(
        &by_read.arc(&[
            "operation",
            "record",
            "filter-rows",
            "--read",
            "table=orders",
            "--name",
            "big_orders",
            "--arg",
            "where=amount > 100",
        ]),
        "arc operation record --read",
    );
    assert_eq!(by_read.read("models/02_big_orders.sql"), BIG_ORDERS_MODEL);
    assert_eq!(
        by_read.files(),
        by_on.files(),
        "`--read table=orders` left other bytes than `--on orders`"
    );
}

#[test]
fn on_beside_a_read_of_the_table_role_or_a_read_with_no_role_is_refused_with_the_directory_untouched()
 {
    let cases: [(&[&str], &[&str]); 2] = [
        (
            &["--on", "orders", "--read", "table=orders"],
            &["`on`", "`table`"],
        ),
        (
            &["--on", "orders", "--read", "orders"],
            &["`--read orders` must be ROLE=TABLE"],
        ),
    ];
    for (args, named) in cases {
        let protocol = Protocol::new();
        let before = protocol.files();
        let mut argv = vec!["operation", "record", "filter-rows"];
        argv.extend_from_slice(args);
        argv.extend_from_slice(&["--name", "big_orders", "--arg", "where=amount > 100"]);
        refused(&protocol.arc(&argv), named);
        assert_eq!(protocol.files(), before, "{args:?}: the directory changed");
    }
}

#[test]
fn a_read_of_the_table_role_given_twice_is_refused_as_a_list_with_the_directory_untouched() {
    let protocol = Protocol::new();
    let before = protocol.files();
    refused(
        &protocol.arc(&[
            "operation",
            "record",
            "filter-rows",
            "--read",
            "table=a",
            "--read",
            "table=b",
            "--name",
            "big_orders",
            "--arg",
            "where=amount > 100",
        ]),
        &["`table`", "not a list"],
    );
    assert_eq!(protocol.files(), before, "the directory changed");
}

#[test]
fn no_table_on_either_surface_is_refused_naming_both() {
    let protocol = Protocol::new();
    refused(
        &protocol.arc(&[
            "operation",
            "record",
            "filter-rows",
            "--name",
            "big_orders",
            "--arg",
            "where=amount > 100",
        ]),
        &["`--on`", "`--read table=`"],
    );
}

// ------------------------------------------------------------- description

#[test]
fn record_with_a_description_writes_it_after_sql_and_the_model_as_without_one() {
    let protocol = Protocol::new();
    ok(
        &protocol.record_filter_described("amount > 100", WORTH_CHASING),
        "arc operation record --description",
    );

    assert_eq!(
        protocol.read("arcform.yaml"),
        format!("{MANIFEST}{APPENDED_DESCRIBED_STEP}"),
        "the description is the line after sql:, at the step's indentation, and every \
         other byte of arcform.yaml is kept"
    );
    assert_eq!(
        protocol.read("models/02_big_orders.sql"),
        BIG_ORDERS_MODEL,
        "a description is on the step and not in the model"
    );
    let manifest = arcform::spec::Manifest::load(&protocol.dir).expect("the Protocol loads");
    let step = manifest.top_level_steps().last().unwrap();
    assert_eq!(step.name, "big_orders");
    assert_eq!(step.description.as_deref(), Some(WORTH_CHASING));
    assert_eq!(
        manifest.top_level_steps()[0].description,
        None,
        "a step written without a description reads back without one"
    );
}

#[test]
fn a_description_that_is_empty_or_spans_lines_is_refused_with_the_directory_untouched() {
    for (description, reason) in [
        ("", "is empty"),
        ("  ", "is empty"),
        ("Keep the orders\nworth chasing", "spans lines"),
        ("Keep the orders\r\nworth chasing", "spans lines"),
    ] {
        let protocol = Protocol::new();
        let before = protocol.files();
        refused(
            &protocol.record_filter_described("amount > 100", description),
            &["description", reason],
        );
        assert_eq!(
            protocol.files(),
            before,
            "{description:?}: the directory changed"
        );
    }
}

// A description is read and never run: the Protocol runs to the same tables with
// its descriptions as with those lines taken out.
#[test]
fn a_protocol_carrying_descriptions_runs_to_the_tables_it_runs_to_without_them() {
    let described = Protocol::new();
    ok(
        &described.record_filter_described("amount > 100", WORTH_CHASING),
        "arc operation record --description",
    );
    let manifest = described.read("arcform.yaml").replacen(
        "    sql: models/01_orders.sql\n",
        "    sql: models/01_orders.sql\n    description: 'Every order: one row each'\n",
        1,
    );
    std::fs::write(described.dir.join("arcform.yaml"), &manifest).unwrap();
    assert_eq!(manifest.matches("description:").count(), 2, "{manifest}");

    let bare = Protocol::new();
    for (path, bytes) in described.files() {
        std::fs::write(bare.dir.join(path), bytes).unwrap();
    }
    let without: String = manifest
        .lines()
        .filter(|line| !line.trim_start().starts_with("description:"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(without, format!("{MANIFEST}{APPENDED_STEP}"));
    std::fs::write(bare.dir.join("arcform.yaml"), without).unwrap();

    ok(&described.arc(&["run"]), "arc run, with descriptions");
    ok(&bare.arc(&["run"]), "arc run, without them");

    // The Protocol's tables, and not the ones arc keeps its own run logs in.
    let tables = |protocol: &Protocol| -> Vec<(String, Vec<String>)> {
        let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open");
        let names: Vec<String> = db
            .prepare(
                "SELECT table_name FROM information_schema.tables \
                 WHERE table_name NOT LIKE '\\_arcform\\_%' ESCAPE '\\' ORDER BY table_name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        names
            .into_iter()
            .map(|name| {
                let rows: Vec<String> = db
                    .prepare(&format!(
                        "SELECT t::VARCHAR FROM \"{name}\" AS t ORDER BY 1"
                    ))
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                (name, rows)
            })
            .collect()
    };
    let (with_them, without_them) = (tables(&described), tables(&bare));
    assert_eq!(
        with_them
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["big_orders", "orders"]
    );
    assert_eq!(
        with_them, without_them,
        "the Protocol ran to other tables with its descriptions than without them"
    );
}

// One recording in a Protocol whose history is empty lists two versions: the
// state it replaced and the state it wrote, each naming the terminal.
#[test]
fn each_recording_is_a_version_of_the_protocol() {
    let protocol = Protocol::new();
    ok(
        &protocol.record_filter("amount > 100"),
        "arc operation record",
    );

    let versions = protocol.versions();
    let seen: Vec<(&str, &str)> = versions
        .iter()
        .map(|(_, kind, way)| (kind.as_str(), way.as_str()))
        .collect();
    assert_eq!(
        seen,
        [("checkpoint", "terminal"), ("save", "terminal")],
        "the state the recording replaced and the state it wrote: {versions:?}"
    );
    assert_eq!(
        protocol.arc(&["history", "show", &versions[0].0]).stdout,
        MANIFEST.as_bytes(),
        "the checkpoint is the Protocol as it was"
    );
}

// --------------------------------------------------------------------- run

#[test]
fn arc_run_runs_the_recorded_step_and_keeps_the_rows_the_condition_holds_for() {
    let protocol = Protocol::new();
    ok(
        &protocol.record_filter("amount > 100"),
        "arc operation record",
    );
    ok(&protocol.arc(&["run"]), "arc run");

    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let ids = |sql: &str| -> Vec<i32> {
        let mut statement = db.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(ids("SELECT id FROM orders ORDER BY id"), [1, 2, 3, 4]);
    assert_eq!(
        ids("SELECT id FROM big_orders ORDER BY id"),
        [2, 3],
        "big_orders holds the rows of orders whose amount is over 100, and no other"
    );
}

#[test]
fn record_sort_writes_the_ordered_model_and_appends_one_step() {
    let protocol = Protocol::new();
    let before = protocol.files();

    let out = protocol.record_sort("amount desc");
    ok(&out, "arc operation record sort-rows");

    assert_eq!(protocol.read("models/02_by_amount.sql"), BY_AMOUNT_MODEL);
    assert_eq!(
        protocol.read("models/02_by_amount.sql").lines().next(),
        Some("-- generated: sort-rows on orders"),
        "the first line names the operation and the table and nothing else"
    );
    assert_eq!(
        protocol.read("arcform.yaml"),
        format!("{MANIFEST}{APPENDED_SORT_STEP}"),
        "the step is appended and every other byte of arcform.yaml is kept"
    );

    // Recording runs nothing: the files the directory gained are the model and the
    // folder's log, and
    // every file it held is as it was, arcform.yaml apart.
    let mut after = protocol.files();
    let model = after
        .remove(Path::new("models/02_by_amount.sql"))
        .expect("the model was written");
    assert_eq!(model, BY_AMOUNT_MODEL.as_bytes());
    after.remove(Path::new("arcform.yaml"));
    after
        .remove(Path::new(LOG))
        .expect("the log names the versions recorded");
    let mut untouched = before;
    untouched.remove(Path::new("arcform.yaml"));
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        untouched.keys().collect::<Vec<_>>(),
        "recording added or removed a file other than the model"
    );
    assert_eq!(after, untouched, "recording changed a file it did not own");
}

#[test]
fn arc_run_puts_the_rows_in_the_order_the_sort_stored() {
    let protocol = Protocol::new();
    ok(
        &protocol.record_sort("amount desc"),
        "arc operation record sort-rows",
    );
    ok(&protocol.arc(&["run"]), "arc run");

    // `orders` holds amounts 50, 150, 300, 100 at ids 1, 2, 3, 4, so descending
    // amount is ids 3, 2, 4, 1. Read with no ORDER BY and `preserve_insertion_order`
    // at its default, so what comes back is the order the step stored.
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let ids: Vec<i32> = db
        .prepare("SELECT id FROM by_amount")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        ids,
        [3, 2, 4, 1],
        "by_amount holds every row of orders once, in descending order of amount"
    );
}

/// The name of each column of `table` in the database `arc run` made, in the
/// order the table holds them.
fn columns(protocol: &Protocol, table: &str) -> Vec<String> {
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    db.prepare(
        "SELECT column_name FROM information_schema.columns \
         WHERE table_name = ? ORDER BY ordinal_position",
    )
    .unwrap()
    .query_map([table], |row| row.get(0))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

#[test]
fn record_hide_writes_the_model_and_arc_run_drops_the_column() {
    let protocol = Protocol::new();
    ok(
        &protocol.record_on("hide-column", "orders", "no_note", "column=note"),
        "arc operation record hide-column",
    );
    assert_eq!(
        protocol.read("models/02_no_note.sql"),
        "-- generated: hide-column on orders\n-- operation: {\"arguments\":{\"column\":\"note\"},\"on\":\"orders\",\"operation\":\"hide-column\"}\nCREATE OR REPLACE TABLE \"no_note\" AS\nSELECT * EXCLUDE (note)\nFROM orders;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        columns(&protocol, "no_note"),
        ["id", "amount"],
        "no_note holds every column of orders but note"
    );
    assert_eq!(
        protocol.ids("no_note"),
        [1, 2, 3, 4],
        "no_note holds every row of orders"
    );
}

#[test]
fn a_column_named_with_a_reserved_word_is_hidden_written_in_quotes_and_runs() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("models/01_orders.sql"),
        ORDERS_SQL.replacen("note)", "\"order\")", 1),
    )
    .unwrap();
    ok(
        &protocol.record_on("hide-column", "orders", "no_order", "column=order"),
        "arc operation record hide-column",
    );
    assert_eq!(
        protocol.read("models/02_no_order.sql"),
        "-- generated: hide-column on orders\n-- operation: {\"arguments\":{\"column\":\"order\"},\"on\":\"orders\",\"operation\":\"hide-column\"}\nCREATE OR REPLACE TABLE \"no_order\" AS\nSELECT * EXCLUDE (\"order\")\nFROM orders;\n",
        "the column is written in quotes, as DuckDB reads it"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(columns(&protocol, "orders"), ["id", "amount", "order"]);
    assert_eq!(columns(&protocol, "no_order"), ["id", "amount"]);
}

#[test]
fn an_empty_or_blank_column_to_hide_is_refused_with_the_directory_untouched() {
    let protocol = Protocol::new();
    let before = protocol.files();
    for arg in ["column=", "column= "] {
        refused(
            &protocol.record_on("hide-column", "orders", "no_note", arg),
            &["the column `column` of `hide-column` is empty or blank"],
        );
        assert_eq!(protocol.files(), before, "a refusal changed the directory");
    }
}

#[test]
fn record_rename_writes_the_model_and_arc_run_renames_the_column_in_place() {
    let protocol = Protocol::new();
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "rename-column",
            "--on",
            "orders",
            "--name",
            "relabelled",
            "--arg",
            "column=note",
            "--arg",
            "to=label",
        ]),
        "arc operation record rename-column",
    );
    assert_eq!(
        protocol.read("models/02_relabelled.sql"),
        "-- generated: rename-column on orders\n-- operation: {\"arguments\":{\"column\":\"note\",\"to\":\"label\"},\"on\":\"orders\",\"operation\":\"rename-column\"}\nBEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"relabelled\" AS\nSELECT *\nFROM orders;\nALTER TABLE \"relabelled\" RENAME COLUMN note TO label;\nCOMMIT;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        columns(&protocol, "relabelled"),
        ["id", "amount", "label"],
        "relabelled holds the columns of orders, note as label"
    );
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let labels: Vec<String> = db
        .prepare("SELECT label FROM relabelled ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(labels, ["a;b", "abc", "xyz", "a"], "the values were kept");
}

#[test]
fn a_rename_of_a_column_the_table_lacks_or_onto_one_it_has_records_and_fails_the_run() {
    for (args, message) in [
        (
            ["column=nte", "to=label"],
            "does not have a column with name \"nte\"",
        ),
        (
            ["column=note", "to=id"],
            "Column with name \"id\" already exists",
        ),
    ] {
        let protocol = Protocol::new();
        ok(
            &protocol.arc(&[
                "operation",
                "record",
                "rename-column",
                "--on",
                "orders",
                "--name",
                "relabelled",
                "--arg",
                args[0],
                "--arg",
                args[1],
            ]),
            "arc operation record rename-column",
        );
        let out = protocol.arc(&["run"]);
        assert!(!out.status.success(), "arc run of {args:?} exited 0");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(message),
            "the failed run does not say {message}:\n{stderr}"
        );
        assert!(
            !table_exists(&protocol, "relabelled"),
            "the failed run of {args:?} left relabelled made"
        );
    }
}

/// Whether the Protocol's database holds a table called `table`.
fn table_exists(protocol: &Protocol, table: &str) -> bool {
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    db.query_row(
        "SELECT count(*) FROM information_schema.tables WHERE table_name = ?",
        [table],
        |row| row.get::<_, i64>(0),
    )
    .unwrap()
        > 0
}

/// `arc operation record derive-column` on `orders` as `doubled_orders`, with
/// `column` and `expression` as given.
fn record_derive(protocol: &Protocol, column: &str, expression: &str) -> Output {
    protocol.arc(&[
        "operation",
        "record",
        "derive-column",
        "--on",
        "orders",
        "--name",
        "doubled_orders",
        "--arg",
        &format!("column={column}"),
        "--arg",
        &format!("expression={expression}"),
    ])
}

#[test]
fn record_derive_writes_the_model_and_arc_run_adds_the_computed_column() {
    let protocol = Protocol::new();
    ok(
        &record_derive(&protocol, "doubled", "amount * 2"),
        "arc operation record derive-column",
    );
    assert_eq!(
        protocol.read("models/02_doubled_orders.sql"),
        "-- generated: derive-column on orders\n-- operation: {\"arguments\":{\"column\":\"doubled\",\"expression\":\"amount * 2\"},\"on\":\"orders\",\"operation\":\"derive-column\"}\nBEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"doubled_orders\" AS\nSELECT *, amount * 2 AS __arc_derived\nFROM orders;\nSELECT CASE WHEN count(*) > 0 THEN error('derive-column: the table made has a second column called ' || min(own.column_name) || ', a name this step uses for itself; rename that column of the table read, or the value it is named from, first') END\nFROM duckdb_columns() AS own\nJOIN duckdb_columns() AS added\n  ON added.table_oid = own.table_oid\n  AND added.database_oid = own.database_oid\n  AND added.column_index > own.column_index\n  AND regexp_replace(lower(added.column_name), '_[0-9]+$', '') = lower(own.column_name)\nWHERE own.database_name = current_database()\n  AND own.schema_name = current_schema()\n  AND lower(own.table_name) = lower('doubled_orders')\n  AND lower(own.column_name) IN ('__arc_derived');\nALTER TABLE \"doubled_orders\" RENAME COLUMN __arc_derived TO doubled;\nCOMMIT;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        columns(&protocol, "doubled_orders"),
        ["id", "amount", "note", "doubled"],
        "doubled_orders holds every column of orders and the new one last"
    );
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let doubled: Vec<i64> = db
        .prepare("SELECT doubled FROM doubled_orders ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        doubled,
        [100, 300, 600, 200],
        "each row holds its amount doubled"
    );
}

#[test]
fn a_derive_onto_a_column_the_table_has_records_and_fails_the_run() {
    let protocol = Protocol::new();
    ok(
        &record_derive(&protocol, "amount", "amount * 2"),
        "arc operation record derive-column",
    );
    let out = protocol.arc(&["run"]);
    assert!(
        !out.status.success(),
        "arc run of a clashing derive exited 0"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Column with name \"amount\" already exists"),
        "the failed run does not say amount already exists:\n{stderr}"
    );
    assert!(
        !table_exists(&protocol, "doubled_orders"),
        "the failed run left doubled_orders made"
    );
}

#[test]
fn an_expression_that_is_not_one_is_refused_with_the_directory_untouched() {
    let protocol = Protocol::new();
    let before = protocol.files();
    for (expression, reason) in [
        ("1 FROM orders", "is not one SQL expression"),
        ("amount, note", "is not one SQL expression"),
        ("amount * 2 -- double", "is not one SQL expression"),
        ("* EXCLUDE (amount)", "expands to several columns"),
        ("unnest([1, 2])", "changes the number of rows"),
    ] {
        refused(
            &record_derive(&protocol, "doubled", expression),
            &[&format!(
                "the expression `expression` of `derive-column` {reason}"
            )],
        );
        assert_eq!(protocol.files(), before, "a refusal changed the directory");
    }
}

/// `arc operation record cast-column` on `orders` as `typed_orders`, with
/// `column` and `type` as given.
fn record_cast(protocol: &Protocol, column: &str, type_name: &str) -> Output {
    protocol.arc(&[
        "operation",
        "record",
        "cast-column",
        "--on",
        "orders",
        "--name",
        "typed_orders",
        "--arg",
        &format!("column={column}"),
        "--arg",
        &format!("type={type_name}"),
    ])
}

#[test]
fn record_cast_writes_the_model_and_arc_run_converts_the_column() {
    let protocol = Protocol::new();
    ok(
        &record_cast(&protocol, "amount", "VARCHAR"),
        "arc operation record cast-column",
    );
    assert_eq!(
        protocol.read("models/02_typed_orders.sql"),
        "-- generated: cast-column on orders\n-- operation: {\"arguments\":{\"column\":\"amount\",\"type\":\"VARCHAR\"},\"on\":\"orders\",\"operation\":\"cast-column\"}\nCREATE OR REPLACE TABLE \"typed_orders\" AS\nSELECT * REPLACE (CAST(amount AS VARCHAR) AS amount)\nFROM orders;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        columns(&protocol, "typed_orders"),
        ["id", "amount", "note"],
        "typed_orders holds every column of orders in its place"
    );
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let kind: String = db
        .query_row("SELECT typeof(amount) FROM typed_orders LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(kind, "VARCHAR");
    let amounts: Vec<String> = db
        .prepare("SELECT amount FROM typed_orders ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(amounts, ["50", "150", "300", "100"]);
}

#[test]
fn a_cast_of_a_column_the_table_lacks_records_and_fails_the_run() {
    let protocol = Protocol::new();
    ok(
        &record_cast(&protocol, "nope", "VARCHAR"),
        "arc operation record cast-column",
    );
    let out = protocol.arc(&["run"]);
    assert!(!out.status.success(), "arc run of a misspelt cast exited 0");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Column \"nope\" in REPLACE list not found"),
        "the failed run does not say nope is not in the table:\n{stderr}"
    );
}

#[test]
fn a_value_the_cast_cannot_convert_fails_the_run() {
    // The step casts with `CAST`, not `TRY_CAST`, so a note such as 'abc' that
    // is no integer fails the run rather than becoming a `NULL`.
    let protocol = Protocol::new();
    ok(
        &record_cast(&protocol, "note", "INTEGER"),
        "arc operation record cast-column",
    );
    let out = protocol.arc(&["run"]);
    assert!(
        !out.status.success(),
        "arc run of a cast that cannot convert exited 0"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Could not convert string"),
        "the failed run does not give DuckDB's conversion error:\n{stderr}"
    );
}

#[test]
fn a_type_that_is_not_one_is_refused_with_the_directory_untouched() {
    let protocol = Protocol::new();
    let before = protocol.files();
    for type_name in [
        "INTEGER) AS x, (1",
        "INTEGER; DROP TABLE orders",
        "INTEGER)::DECIMAL(10,2",
        "",
    ] {
        refused(
            &record_cast(&protocol, "amount", type_name),
            &["the type `type`"],
        );
        assert_eq!(protocol.files(), before, "a refusal changed the directory");
    }
}

/// `arc operation record summarise-rows` on `orders` as `order_counts`, with
/// `aggregates` and, when given, `group_by`.
fn record_summary(protocol: &Protocol, aggregates: &str, group_by: Option<&str>) -> Output {
    let aggregates = format!("aggregates={aggregates}");
    let group_by = group_by.map(|g| format!("group_by={g}"));
    let mut args = vec![
        "operation",
        "record",
        "summarise-rows",
        "--on",
        "orders",
        "--name",
        "order_counts",
    ];
    if let Some(group_by) = &group_by {
        args.extend(["--arg", group_by]);
    }
    args.extend(["--arg", &aggregates]);
    protocol.arc(&args)
}

#[test]
fn record_summary_writes_the_grouped_model_and_arc_run_gives_one_row_for_each_group() {
    let protocol = Protocol::new();
    ok(
        &record_summary(&protocol, "count(*) AS n", Some("amount > 100 AS big")),
        "arc operation record summarise-rows",
    );
    assert_eq!(
        protocol.read("models/02_order_counts.sql"),
        "-- generated: summarise-rows on orders\n-- operation: {\"arguments\":{\"aggregates\":\"count(*) AS n\",\"group_by\":\"amount > 100 AS big\"},\"on\":\"orders\",\"operation\":\"summarise-rows\"}\nCREATE OR REPLACE TABLE \"order_counts\" AS\nSELECT amount > 100 AS big, count(*) AS n\nFROM orders\nGROUP BY 1;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let groups: Vec<(bool, i64)> = db
        .prepare("SELECT big, n FROM order_counts ORDER BY big")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(groups, [(false, 2), (true, 2)]);
}

#[test]
fn record_summary_without_a_group_by_gives_one_row_for_the_whole_table() {
    let protocol = Protocol::new();
    ok(
        &record_summary(&protocol, "count(*) AS n", None),
        "arc operation record summarise-rows",
    );
    assert_eq!(
        protocol.read("models/02_order_counts.sql"),
        "-- generated: summarise-rows on orders\n-- operation: {\"arguments\":{\"aggregates\":\"count(*) AS n\"},\"on\":\"orders\",\"operation\":\"summarise-rows\"}\nCREATE OR REPLACE TABLE \"order_counts\" AS\nSELECT count(*) AS n\nFROM orders\nGROUP BY ();\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let rows: Vec<i64> = db
        .prepare("SELECT n FROM order_counts ORDER BY n")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows, [4]);
}

#[test]
fn a_group_by_of_two_items_is_grouped_by_both_places() {
    let protocol = Protocol::new();
    ok(
        &record_summary(
            &protocol,
            "count(*) AS n",
            Some("amount > 100 AS big, note"),
        ),
        "arc operation record summarise-rows",
    );
    assert!(
        protocol
            .read("models/02_order_counts.sql")
            .contains("\nGROUP BY 1, 2;\n"),
        "the model does not group by both places"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let rows: i64 = db
        .query_row("SELECT count(*) FROM order_counts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 4, "each (big, note) pair of orders is its own group");
}

#[test]
fn a_column_in_the_aggregates_that_is_not_grouped_records_and_fails_the_run() {
    let protocol = Protocol::new();
    ok(
        &record_summary(
            &protocol,
            "count(*) AS n, note",
            Some("amount > 100 AS big"),
        ),
        "arc operation record summarise-rows",
    );
    let out = protocol.arc(&["run"]);
    assert!(
        !out.status.success(),
        "arc run of an ungrouped column exited 0"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GROUP BY"),
        "the failed run does not say note is not in the GROUP BY:\n{stderr}"
    );
}

#[test]
fn an_aggregate_in_the_group_by_records_and_fails_the_run() {
    let protocol = Protocol::new();
    ok(
        &record_summary(&protocol, "count(*) AS n", Some("count(*) AS c")),
        "arc operation record summarise-rows",
    );
    let out = protocol.arc(&["run"]);
    assert!(
        !out.status.success(),
        "arc run of an aggregate in the grouping exited 0"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GROUP BY clause cannot contain aggregates"),
        "the failed run does not say the GROUP BY cannot hold an aggregate:\n{stderr}"
    );
}

#[test]
fn a_bare_column_summarised_over_the_whole_table_fails_the_run() {
    let protocol = Protocol::new();
    ok(
        &record_summary(&protocol, "note", None),
        "arc operation record summarise-rows",
    );
    let out = protocol.arc(&["run"]);
    assert!(!out.status.success(), "arc run of a bare column exited 0");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GROUP BY"),
        "the failed run does not say note is not grouped:\n{stderr}"
    );
}

#[test]
fn a_window_summarised_over_the_whole_table_gives_one_row() {
    let protocol = Protocol::new();
    ok(
        &record_summary(&protocol, "count(*) OVER () AS n", None),
        "arc operation record summarise-rows",
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let rows: i64 = db
        .query_row("SELECT count(*) FROM order_counts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        rows, 1,
        "a window over the whole table gave a row for each row"
    );
}

#[test]
fn a_constant_in_the_group_by_is_refused_with_the_directory_untouched() {
    // Grouped by its place, a number or a string is the same value for every
    // row, so it groups nothing; alone, it would make the whole table one group.
    for group_by in ["2", "'note'"] {
        let protocol = Protocol::new();
        let before = protocol.files();
        let out = record_summary(&protocol, "count(*) AS n", Some(group_by));
        refused(&out, &["`group_by`", "holds a constant", group_by]);
        assert_eq!(
            protocol.files(),
            before,
            "{group_by:?}: the directory changed"
        );
    }
}

#[test]
fn a_select_list_that_is_not_one_is_refused_with_the_directory_untouched() {
    let protocol = Protocol::new();
    let before = protocol.files();
    for aggregates in [
        "count(*) FROM other",
        "a UNION SELECT b",
        "count(*); DROP TABLE orders",
        "count(*) AS n -- all",
    ] {
        refused(
            &record_summary(&protocol, aggregates, None),
            &["the select list `aggregates`"],
        );
        assert_eq!(protocol.files(), before, "a refusal changed the directory");
    }
    refused(
        &record_summary(&protocol, "count(*) AS n", Some("big -- by size")),
        &["the select list `group_by` of `summarise-rows`"],
    );
    assert_eq!(protocol.files(), before, "a refusal changed the directory");
}

/// `arc operation record dedupe-rows` on `orders` as `unique_orders`, with each
/// of `args` as an `--arg`.
fn record_dedupe(protocol: &Protocol, args: &[&str]) -> Output {
    let mut command = vec![
        "operation",
        "record",
        "dedupe-rows",
        "--on",
        "orders",
        "--name",
        "unique_orders",
    ];
    for arg in args {
        command.extend(["--arg", arg]);
    }
    protocol.arc(&command)
}

/// A Protocol whose `orders` holds `rows`, a SQL `VALUES` list of
/// `(id, amount, note)`, in place of the fixture's own.
fn holding(rows: &str) -> Protocol {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("models/01_orders.sql"),
        format!(
            "CREATE OR REPLACE TABLE orders AS\nSELECT * FROM (VALUES {rows})\n    AS t(id, amount, note);\n"
        ),
    )
    .unwrap();
    protocol
}

/// The rows of `unique_orders` after `arc run`, in the order of `id` and `amount`.
fn unique_orders(protocol: &Protocol) -> Vec<(i32, i32, String)> {
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    db.prepare("SELECT id, amount, note FROM unique_orders ORDER BY id, amount")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn record_dedupe_without_arguments_keeps_one_of_each_set_of_identical_rows() {
    let protocol = holding("(1, 50, 'a'), (1, 50, 'a'), (2, 150, 'b')");
    ok(
        &record_dedupe(&protocol, &[]),
        "arc operation record dedupe-rows",
    );
    assert_eq!(
        protocol.read("models/02_unique_orders.sql"),
        "-- generated: dedupe-rows on orders\n-- operation: {\"arguments\":{},\"on\":\"orders\",\"operation\":\"dedupe-rows\"}\nCREATE OR REPLACE TABLE \"unique_orders\" AS\nSELECT DISTINCT *\nFROM orders;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        unique_orders(&protocol),
        [(1, 50, "a".to_string()), (2, 150, "b".to_string())]
    );
}

#[test]
fn record_dedupe_with_a_key_and_an_order_keeps_the_first_row_of_each_key() {
    let protocol = holding("(1, 50, 'a'), (2, 150, 'a'), (3, 300, 'b'), (4, 100, 'b')");
    ok(
        &record_dedupe(&protocol, &["key=note", "order_by=amount desc"]),
        "arc operation record dedupe-rows",
    );
    assert_eq!(
        protocol.read("models/02_unique_orders.sql"),
        "-- generated: dedupe-rows on orders\n-- operation: {\"arguments\":{\"key\":\"note\",\"order_by\":\"amount desc\"},\"on\":\"orders\",\"operation\":\"dedupe-rows\"}\nCREATE OR REPLACE TABLE \"unique_orders\" AS\nSELECT *\nFROM orders\nQUALIFY row_number() OVER (PARTITION BY note ORDER BY amount desc\n) = 1;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        unique_orders(&protocol),
        [(2, 150, "a".to_string()), (3, 300, "b".to_string())],
        "the highest amount of each note was not the row kept"
    );
}

#[test]
fn a_dedupe_key_or_order_that_is_not_one_window_is_refused_with_the_directory_untouched() {
    let protocol = Protocol::new();
    let before = protocol.files();
    for (args, named) in [
        (
            &["key=note"][..],
            &["`key` of `dedupe-rows` needs `order_by` as well"][..],
        ),
        (
            &["order_by=amount"][..],
            &["`order_by` of `dedupe-rows` needs `key` as well"][..],
        ),
        (
            &["key=note AS n", "order_by=amount"][..],
            &["`key`", "`order_by`"][..],
        ),
        (
            &["key=*", "order_by=amount"][..],
            &["the partition key `key`"][..],
        ),
        (
            &["key=note", "order_by=amount LIMIT 1"][..],
            &["`key`", "`order_by`"][..],
        ),
        (
            &["key=note", "order_by=2 desc"][..],
            &["the order `order_by`", "holds a constant"][..],
        ),
    ] {
        refused(&record_dedupe(&protocol, args), named);
        assert_eq!(protocol.files(), before, "a refusal changed the directory");
    }
}

/// `arc operation record limit-rows` on `orders` as `top_orders`, with each of
/// `args` as an `--arg`.
fn record_limit(protocol: &Protocol, args: &[&str]) -> Output {
    let mut command = vec![
        "operation",
        "record",
        "limit-rows",
        "--on",
        "orders",
        "--name",
        "top_orders",
    ];
    for arg in args {
        command.extend(["--arg", arg]);
    }
    protocol.arc(&command)
}

/// The model `limit-rows` writes for `count=2` and `order_by=amount desc`.
const TOP_ORDERS_MODEL: &str = "-- generated: limit-rows on orders\n-- operation: {\"arguments\":{\"count\":2,\"order_by\":\"amount desc\"},\"on\":\"orders\",\"operation\":\"limit-rows\"}\nCREATE OR REPLACE TABLE \"top_orders\" AS\nSELECT *\nFROM orders\nORDER BY amount desc\nLIMIT 2;\n";

#[test]
fn record_limit_keeps_the_first_rows_in_the_order_given() {
    let protocol = Protocol::new();
    ok(
        &record_limit(&protocol, &["count=2", "order_by=amount desc"]),
        "arc operation record limit-rows",
    );
    assert_eq!(protocol.read("models/02_top_orders.sql"), TOP_ORDERS_MODEL);
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(protocol.ids("top_orders"), [3, 2]);
}

#[test]
fn record_limit_with_offset_and_skip_only_runs_on_duckdb() {
    let protocol = Protocol::new();
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "limit-rows",
            "--on",
            "orders",
            "--name",
            "second_order",
            "--arg",
            "count=1",
            "--arg",
            "offset=1",
            "--arg",
            "order_by=amount desc",
        ]),
        "arc operation record limit-rows with offset",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "limit-rows",
            "--on",
            "orders",
            "--name",
            "after_first",
            "--arg",
            "offset=1",
            "--arg",
            "order_by=amount desc",
        ]),
        "arc operation record limit-rows skip only",
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(protocol.ids("second_order"), [2]);
    assert_eq!(protocol.ids("after_first"), [2, 4, 1]);
}

#[test]
fn record_sample_rows_runs_repeatable_stratified_and_split_on_duckdb() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("models/01_orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT i AS id, CASE WHEN i <= 5 THEN 'east' ELSE 'west' END AS region, i * 10 AS amount FROM range(1, 11) r(i);\n",
    )
    .unwrap();
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "sample-rows",
            "--on",
            "orders",
            "--name",
            "draw_a",
            "--arg",
            "count=4",
            "--arg",
            "seed=42",
        ]),
        "sample draw_a",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "sample-rows",
            "--on",
            "orders",
            "--name",
            "draw_b",
            "--arg",
            "count=4",
            "--arg",
            "seed=42",
        ]),
        "sample draw_b",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "sample-rows",
            "--on",
            "orders",
            "--name",
            "strat_two",
            "--arg",
            "count=2",
            "--arg",
            "stratify_by=region",
            "--arg",
            "seed=7",
        ]),
        "sample stratified",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "sample-rows",
            "--on",
            "orders",
            "--name",
            "split_orders",
            "--arg",
            "split_column=split",
            "--arg",
            "percent=60",
            "--arg",
            "validation_percent=20",
            "--arg",
            "stratify_by=region",
            "--arg",
            "seed=42",
        ]),
        "sample split",
    );
    ok(&protocol.arc(&["run"]), "arc run");

    let mut a = protocol.ids("draw_a");
    let mut b = protocol.ids("draw_b");
    a.sort();
    b.sort();
    assert_eq!(a.len(), 4);
    assert_eq!(a, b, "same seed must reproduce the same sample");

    let con = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let strat_counts: Vec<(String, i64)> = {
        let mut stmt = con
            .prepare("SELECT region, count(*) FROM strat_two GROUP BY region ORDER BY region")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        strat_counts,
        vec![("east".to_string(), 2), ("west".to_string(), 2)]
    );

    let split_counts: Vec<(String, i64)> = {
        let mut stmt = con
            .prepare("SELECT split, count(*) FROM split_orders GROUP BY split ORDER BY split")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        split_counts,
        vec![
            ("test".to_string(), 2),
            ("train".to_string(), 6),
            ("validation".to_string(), 2),
        ]
    );
    drop(con);

    let read_out = protocol.arc(&["operation", "read", "split_orders"]);
    ok(&read_out, "arc operation read split_orders");
    let read_json: serde_json::Value = serde_json::from_slice(&read_out.stdout).unwrap();
    assert_eq!(read_json["operation"], "sample-rows");
    assert_eq!(read_json["as_recorded"], true);

    // Verify DuckDB 2.0.1 accepts system sampling with discrete row count and 64-bit seeds
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "sample-rows",
            "--on",
            "orders",
            "--name",
            "sys_rows",
            "--arg",
            "count=3",
            "--arg",
            "method=system",
            "--arg",
            "seed=3000000000",
        ]),
        "sample system count + seed > i32::MAX",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "sample-rows",
            "--on",
            "orders",
            "--name",
            "max_seed",
            "--arg",
            "count=3",
            "--arg",
            "seed=9223372036854775807",
        ]),
        "sample reservoir i64::MAX seed",
    );
    ok(&protocol.arc(&["run"]), "arc run system + large seeds");
    assert_eq!(protocol.ids("max_seed").len(), 3);
}

#[test]
fn record_number_rows_runs_all_kinds_and_refuses_clash_at_run() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("models/01_orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 'east', 100), (2, 'east', 200), (3, 'east', 200), (4, 'west', 50)) t(id, region, amount);\n",
    )
    .unwrap();
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "number-rows",
            "--on",
            "orders",
            "--name",
            "with_rn",
            "--arg",
            "column=rn",
            "--arg",
            "order_by=id",
            "--arg",
            "start=0",
        ]),
        "number row_number",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "number-rows",
            "--on",
            "with_rn",
            "--name",
            "with_rank",
            "--arg",
            "column=rk",
            "--arg",
            "kind=dense_rank",
            "--arg",
            "partition_by=region",
            "--arg",
            "order_by=amount desc",
        ]),
        "number dense_rank",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "number-rows",
            "--on",
            "with_rank",
            "--name",
            "with_tile",
            "--arg",
            "column=bucket",
            "--arg",
            "kind=ntile",
            "--arg",
            "buckets=2",
            "--arg",
            "order_by=id",
        ]),
        "number ntile",
    );
    ok(&protocol.arc(&["run"]), "arc run");

    let con = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let rows: Vec<(i32, i64, i64, i64)> = {
        let mut stmt = con
            .prepare("SELECT id, rn, rk, bucket FROM with_tile ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        rows,
        vec![(1, 0, 2, 1), (2, 1, 1, 1), (3, 2, 1, 2), (4, 3, 1, 2)]
    );

    // Column clash fails cleanly at run time without leaving a table
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "number-rows",
            "--on",
            "orders",
            "--name",
            "clashing",
            "--arg",
            "column=amount",
        ]),
        "number clashing",
    );
    assert!(
        !protocol.arc(&["run"]).status.success(),
        "clashing new column name must fail the run"
    );
}

#[test]
fn record_fill_rows_runs_down_up_and_blank_down_on_duckdb() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("models/01_orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 'east', 'a'), (2, NULL, 'a'), (3, NULL, 'b'), (4, 'west', 'b'), (5, NULL, 'b')) t(id, region, grp);\n",
    )
    .unwrap();
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "fill-rows",
            "--on",
            "orders",
            "--name",
            "filled_down",
            "--arg",
            "columns=region",
            "--arg",
            "order_by=id",
        ]),
        "fill down",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "fill-rows",
            "--on",
            "orders",
            "--name",
            "filled_up",
            "--arg",
            "columns=region",
            "--arg",
            "direction=up",
            "--arg",
            "order_by=id",
        ]),
        "fill up",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "fill-rows",
            "--on",
            "filled_down",
            "--name",
            "blanked",
            "--arg",
            "columns=region",
            "--arg",
            "direction=blank_down",
            "--arg",
            "order_by=id",
        ]),
        "blank down",
    );
    ok(&protocol.arc(&["run"]), "arc run");

    let con = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let fetch = |tbl: &str| -> Vec<Option<String>> {
        let mut stmt = con
            .prepare(&format!("SELECT region FROM {tbl} ORDER BY id"))
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let s = |v: &str| Some(v.to_string());
    assert_eq!(
        fetch("filled_down"),
        vec![s("east"), s("east"), s("east"), s("west"), s("west")]
    );
    assert_eq!(
        fetch("filled_up"),
        vec![s("east"), s("west"), s("west"), s("west"), None]
    );
    assert_eq!(
        fetch("blanked"),
        vec![s("east"), None, None, s("west"), None]
    );
}

#[test]
fn record_expand_rows_runs_list_split_and_range_modes_on_duckdb() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("models/01_orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, ['x', 'y'], 'a|b', 2), (2, [], NULL, 0), (3, ['z'], 'c', 1)) t(id, items, tags, copies);\n",
    )
    .unwrap();
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "expand-rows",
            "--on",
            "orders",
            "--name",
            "unnested",
            "--arg",
            "column=items",
            "--arg",
            "keep_empty=true",
        ]),
        "expand list keep_empty",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "expand-rows",
            "--on",
            "orders",
            "--name",
            "split_tags",
            "--arg",
            "column=tags",
            "--arg",
            "separator=|",
            "--arg",
            "into=tag",
        ]),
        "expand split into",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "expand-rows",
            "--on",
            "orders",
            "--name",
            "repeated",
            "--arg",
            "range_start=1",
            "--arg",
            "range_stop=copies",
            "--arg",
            "into=copy_num",
        ]),
        "expand range",
    );
    ok(&protocol.arc(&["run"]), "arc run");

    let con = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let unnested: Vec<(i32, Option<String>)> = {
        let mut stmt = con
            .prepare("SELECT id, items FROM unnested ORDER BY id, items NULLS LAST")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        unnested,
        vec![
            (1, Some("x".to_string())),
            (1, Some("y".to_string())),
            (2, None),
            (3, Some("z".to_string())),
        ]
    );
    let split_tags: Vec<(i32, String)> = {
        let mut stmt = con
            .prepare("SELECT id, tag FROM split_tags ORDER BY id, tag")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        split_tags,
        vec![
            (1, "a".to_string()),
            (1, "b".to_string()),
            (3, "c".to_string()),
        ]
    );
    let repeated: Vec<(i32, i64)> = {
        let mut stmt = con
            .prepare("SELECT id, copy_num FROM repeated ORDER BY id, copy_num")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(repeated, vec![(1, 1), (1, 2), (3, 1)]);
}

#[test]
fn record_patch_rows_runs_simple_and_action_patches_on_duckdb() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("arcform.yaml"),
        "name: shop\nengine: duckdb\ndb: shop.duckdb\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n  - name: load_edits\n    sql: models/02_edits.sql\n",
    )
    .unwrap();
    std::fs::write(
        protocol.dir.join("models/01_orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 50, 'east'), (2, 150, 'west'), (3, 300, 'north')) t(id, amount, region);\n",
    )
    .unwrap();
    std::fs::write(
        protocol.dir.join("models/02_edits.sql"),
        "CREATE OR REPLACE TABLE edits AS SELECT * FROM (VALUES (1, 75, NULL, 'update'), (2, NULL, NULL, 'delete'), (3, NULL, 'south', 'replace'), (4, 99, 'central', 'insert')) p(id, amount, region, _action);\n",
    )
    .unwrap();
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "patch-rows",
            "--on",
            "orders",
            "--read",
            "patch=edits",
            "--name",
            "patched",
            "--arg",
            "keys=id",
            "--arg",
            "columns=amount,region",
            "--arg",
            "action_column=_action",
        ]),
        "patch-rows with actions",
    );
    ok(&protocol.arc(&["run"]), "arc run");

    let con = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let rows: Vec<(i32, Option<i32>, Option<String>)> = {
        let mut stmt = con
            .prepare("SELECT id, amount, region FROM patched ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        rows,
        vec![
            (1, Some(75), Some("east".to_string())),
            (3, None, Some("south".to_string())),
            (4, Some(99), Some("central".to_string())),
        ]
    );

    let read_out = protocol.arc(&["operation", "read", "patched"]);
    ok(&read_out, "arc operation read patched");
    let read_json: serde_json::Value = serde_json::from_slice(&read_out.stdout).unwrap();
    assert_eq!(read_json["operation"], "patch-rows");
    assert_eq!(read_json["reads"]["patch"], "edits");
    assert_eq!(read_json["as_recorded"], true);
}

#[test]
fn record_patch_rows_fails_run_on_duplicate_keys_unknown_action_and_uncolumned_replace() {
    let make_proto = |patch_sql: &str, extra_args: &[&str]| {
        let protocol = Protocol::new();
        std::fs::write(
            protocol.dir.join("arcform.yaml"),
            "name: shop\nengine: duckdb\ndb: shop.duckdb\nsteps:\n  - name: load_orders\n    sql: models/01_orders.sql\n  - name: load_edits\n    sql: models/02_edits.sql\n",
        )
        .unwrap();
        std::fs::write(
            protocol.dir.join("models/01_orders.sql"),
            "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES (1, 50), (2, 150)) t(id, amount);\n",
        )
        .unwrap();
        std::fs::write(protocol.dir.join("models/02_edits.sql"), patch_sql).unwrap();
        let mut cmd = vec![
            "operation",
            "record",
            "patch-rows",
            "--on",
            "orders",
            "--read",
            "patch=edits",
            "--name",
            "patched",
            "--arg",
            "keys=id",
        ];
        cmd.extend_from_slice(extra_args);
        ok(&protocol.arc(&cmd), "record patch-rows");
        protocol
    };

    // 1. Duplicate keys in simple patch fail cleanly
    let dup = make_proto(
        "CREATE OR REPLACE TABLE edits AS SELECT * FROM (VALUES (1, 75), (1, 80)) p(id, amount);\n",
        &["--arg", "columns=amount"],
    );
    let out = dup.arc(&["run"]);
    assert!(!out.status.success(), "duplicate patch keys must fail run");

    // 2. Unknown action value ('DELETE') fails cleanly
    let bad_act = make_proto(
        "CREATE OR REPLACE TABLE edits AS SELECT * FROM (VALUES (1, 75, 'DELETE')) p(id, amount, _action);\n",
        &["--arg", "columns=amount", "--arg", "action_column=_action"],
    );
    let out = bad_act.arc(&["run"]);
    assert!(!out.status.success(), "unknown action value must fail run");

    // 3. 'replace' row without `columns` fails cleanly instead of silently doing nothing
    let no_cols = make_proto(
        "CREATE OR REPLACE TABLE edits AS SELECT * FROM (VALUES (1, 75, 'replace')) p(id, amount, _action);\n",
        &["--arg", "action_column=_action"],
    );
    let out = no_cols.arc(&["run"]);
    assert!(
        !out.status.success(),
        "replace row without columns must fail run"
    );
}

#[test]
fn a_limit_count_that_is_not_a_whole_number_from_zero_or_an_order_the_limit_cannot_follow_is_refused_with_the_directory_untouched()
 {
    let protocol = Protocol::new();
    let before = protocol.files();
    for (args, named) in [
        (
            &["count=ten"][..],
            &["the argument `count` of `limit-rows` is an integer"][..],
        ),
        (
            &["count=-1"][..],
            &["the argument `count` of `limit-rows` has a minimum of 0"][..],
        ),
        (
            &["count=9223372036854775808"][..],
            &["the argument `count` of `limit-rows` has a maximum of 9223372036854775807"][..],
        ),
        (
            &["count=100000000000000000000"][..],
            &["the argument `count` of `limit-rows` has a maximum of 9223372036854775807"][..],
        ),
        (
            &["order_by=amount"][..],
            &["`limit-rows` needs `count`, `offset`, or both"][..],
        ),
        (
            &["offset=-1"][..],
            &["the argument `offset` of `limit-rows` has a minimum of 0"][..],
        ),
        (
            &["count=2", "order_by=amount LIMIT 1"][..],
            &["the order `order_by` of `limit-rows`"][..],
        ),
        (
            &["count=2", "order_by=amount OFFSET 2"][..],
            &["the order `order_by` of `limit-rows`"][..],
        ),
    ] {
        refused(&record_limit(&protocol, args), named);
        assert_eq!(protocol.files(), before, "a refusal changed the directory");
    }
}

/// `arc operation record fill-nulls` on `orders` as `filled_orders`, with
/// `column` and `value` as given.
fn record_fill(protocol: &Protocol, column: &str, value: &str) -> Output {
    protocol.arc(&[
        "operation",
        "record",
        "fill-nulls",
        "--on",
        "orders",
        "--name",
        "filled_orders",
        "--arg",
        &format!("column={column}"),
        "--arg",
        &format!("value={value}"),
    ])
}

#[test]
fn record_fill_writes_the_model_and_arc_run_fills_the_missing_values_alone() {
    let protocol = holding("(1, 50, 'a'), (2, NULL, 'b'), (3, 300, 'c')");
    ok(
        &record_fill(&protocol, "amount", "0"),
        "arc operation record fill-nulls",
    );
    assert_eq!(
        protocol.read("models/02_filled_orders.sql"),
        "-- generated: fill-nulls on orders\n-- operation: {\"arguments\":{\"column\":\"amount\",\"value\":\"0\"},\"on\":\"orders\",\"operation\":\"fill-nulls\"}\nCREATE OR REPLACE TABLE \"filled_orders\" AS\nSELECT * REPLACE (coalesce(amount, 0) AS amount)\nFROM orders;\n"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        columns(&protocol, "filled_orders"),
        ["id", "amount", "note"],
        "filled_orders holds every column of orders in its place"
    );
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let amounts: Vec<i32> = db
        .prepare("SELECT amount FROM filled_orders ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(amounts, [50, 0, 300]);
}

#[test]
fn a_fill_of_a_column_the_table_lacks_records_and_fails_the_run() {
    let protocol = Protocol::new();
    ok(
        &record_fill(&protocol, "nope", "0"),
        "arc operation record fill-nulls",
    );
    let out = protocol.arc(&["run"]);
    assert!(!out.status.success(), "arc run of a misspelt fill exited 0");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("in REPLACE list not found"),
        "the failed run does not say nope is not in the table:\n{stderr}"
    );
}

#[test]
fn a_fill_value_that_is_not_one_expression_is_refused_with_the_directory_untouched() {
    let protocol = Protocol::new();
    let before = protocol.files();
    for value in ["0 --", "0) , (1", "0; DROP TABLE orders", "*"] {
        refused(
            &record_fill(&protocol, "amount", value),
            &["the expression `value`"],
        );
        assert_eq!(protocol.files(), before, "a refusal changed the directory");
    }
}

// ------------------------------------------------- the directory `--dir` names

#[test]
fn an_operation_recorded_with_dir_from_another_directory_leaves_the_bytes_it_leaves_run_inside_it()
{
    // `elsewhere` is a Protocol of its own, so a verb that reads the working
    // directory in place of `--dir` records there and exits 0.
    for (operation, name, arg) in [
        ("filter-rows", "big_orders", "where=amount > 100"),
        ("sort-rows", "by_amount", "order_by=amount desc"),
    ] {
        let inside = Protocol::new();
        let named = Protocol::new();
        let elsewhere = Protocol::new();
        let elsewhere_before = elsewhere.files();
        ok(
            &inside.record_on(operation, "orders", name, arg),
            "arc operation record",
        );

        let out = named.arc_from(
            &elsewhere.dir,
            &[
                "operation",
                "record",
                operation,
                "--on",
                "orders",
                "--name",
                name,
                "--arg",
                arg,
                "--dir",
                named.dir.to_str().unwrap(),
            ],
        );
        ok(&out, "arc operation record --dir");

        assert_eq!(
            named.files(),
            inside.files(),
            "{operation}: the Protocol --dir names differs from the one the same \
             operation recorded inside it leaves"
        );
        assert_eq!(
            elsewhere.files(),
            elsewhere_before,
            "{operation}: the directory arc was run from changed"
        );
    }
}

// ------------------------------------------------- a table DuckDB does not read bare

#[test]
fn a_filter_recorded_on_a_table_named_with_a_reserved_word_is_written_with_the_name_in_quotes_and_runs()
 {
    let protocol = Protocol::making("order");
    ok(
        &protocol.record_on("filter-rows", "order", "big_order", "where=amount > 100"),
        "arc operation record filter-rows",
    );
    assert_eq!(
        protocol.read("models/02_big_order.sql"),
        "\
-- generated: filter-rows on order
-- operation: {\"arguments\":{\"where\":\"amount > 100\"},\"on\":\"order\",\"operation\":\"filter-rows\"}
CREATE OR REPLACE TABLE \"big_order\" AS
SELECT *
FROM \"order\"
WHERE amount > 100;
",
        "the table is written in quotes, as DuckDB reads it"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let mut kept = protocol.ids("big_order");
    kept.sort();
    assert_eq!(protocol.ids("order"), [1, 2, 3, 4]);
    assert_eq!(
        kept,
        [2, 3],
        "big_order holds the rows of order whose amount is over 100, and no other"
    );
}

#[test]
fn a_sort_recorded_on_a_table_named_with_a_reserved_word_is_written_with_the_name_in_quotes_and_runs()
 {
    let protocol = Protocol::making("order");
    ok(
        &protocol.record_on("sort-rows", "order", "by_amount", "order_by=amount DESC"),
        "arc operation record sort-rows",
    );
    assert_eq!(
        protocol.read("models/02_by_amount.sql"),
        "\
-- generated: sort-rows on order
-- operation: {\"arguments\":{\"order_by\":\"amount DESC\"},\"on\":\"order\",\"operation\":\"sort-rows\"}
CREATE OR REPLACE TABLE \"by_amount\" AS
SELECT *
FROM \"order\"
ORDER BY amount DESC;
",
        "the table is written in quotes, as DuckDB reads it"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        protocol.ids("by_amount"),
        [3, 2, 4, 1],
        "by_amount holds each row of order, in descending order of amount"
    );
}

#[test]
fn a_table_named_with_a_reserved_word_in_capitals_is_quoted_as_it_was_asked_for() {
    // `--on ORDER` finds the table `order` as `--on order` does, and the step
    // writes the name as given, in quotes, which DuckDB reads case-blind.
    let protocol = Protocol::making("order");
    ok(
        &protocol.record_on("filter-rows", "ORDER", "big_order", "where=amount > 100"),
        "arc operation record filter-rows --on ORDER",
    );
    assert!(
        protocol
            .read("models/02_big_order.sql")
            .contains("\nFROM \"ORDER\"\n"),
        "the model is:\n{}",
        protocol.read("models/02_big_order.sql")
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let mut kept = protocol.ids("big_order");
    kept.sort();
    assert_eq!(kept, [2, 3]);
}

// `café` is not plain, since `é` is not an ASCII letter, yet DuckDB reads it bare as
// a table of that name. It is what tells the plain-name test apart from DuckDB's
// answer alone: a name that is not plain is quoted without DuckDB being asked.

#[test]
fn a_filter_recorded_on_a_table_whose_name_is_not_plain_is_written_with_the_name_in_quotes_and_runs()
 {
    let protocol = Protocol::making("café");
    ok(
        &protocol.record_on("filter-rows", "café", "big_orders", "where=amount > 100"),
        "arc operation record filter-rows",
    );
    assert_eq!(
        protocol.read("models/02_big_orders.sql"),
        "\
-- generated: filter-rows on café
-- operation: {\"arguments\":{\"where\":\"amount > 100\"},\"on\":\"café\",\"operation\":\"filter-rows\"}
CREATE OR REPLACE TABLE \"big_orders\" AS
SELECT *
FROM \"café\"
WHERE amount > 100;
",
        "the table café is written in quotes, since its name is not plain"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let mut kept = protocol.ids("big_orders");
    kept.sort();
    assert_eq!(
        kept,
        [2, 3],
        "big_orders holds the rows of café whose amount is over 100, and no other"
    );
}

#[test]
fn a_sort_recorded_on_a_table_whose_name_is_not_plain_is_written_with_the_name_in_quotes_and_runs()
{
    let protocol = Protocol::making("café");
    ok(
        &protocol.record_on("sort-rows", "café", "by_amount", "order_by=amount DESC"),
        "arc operation record sort-rows",
    );
    assert_eq!(
        protocol.read("models/02_by_amount.sql"),
        "\
-- generated: sort-rows on café
-- operation: {\"arguments\":{\"order_by\":\"amount DESC\"},\"on\":\"café\",\"operation\":\"sort-rows\"}
CREATE OR REPLACE TABLE \"by_amount\" AS
SELECT *
FROM \"café\"
ORDER BY amount DESC;
",
        "the table café is written in quotes, since its name is not plain"
    );
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        protocol.ids("by_amount"),
        [3, 2, 4, 1],
        "by_amount holds each row of café, in descending order of amount"
    );
}

#[test]
fn a_table_duckdb_reads_bare_is_written_bare() {
    // `data` is a word DuckDB lists as a keyword and reads as a table bare, so the
    // step is written as it is for any ordinary table, with no quotes.
    let protocol = Protocol::making("data");
    ok(
        &protocol.record_on("filter-rows", "data", "big_data", "where=amount > 100"),
        "arc operation record filter-rows",
    );
    assert_eq!(
        protocol.read("models/02_big_data.sql"),
        "\
-- generated: filter-rows on data
-- operation: {\"arguments\":{\"where\":\"amount > 100\"},\"on\":\"data\",\"operation\":\"filter-rows\"}
CREATE OR REPLACE TABLE \"big_data\" AS
SELECT *
FROM data
WHERE amount > 100;
"
    );
    ok(
        &protocol.record_on("sort-rows", "data", "by_amount", "order_by=amount DESC"),
        "arc operation record sort-rows",
    );
    assert!(
        protocol
            .read("models/03_by_amount.sql")
            .contains("\nFROM data\n"),
        "the sort's model is:\n{}",
        protocol.read("models/03_by_amount.sql")
    );
    ok(&protocol.arc(&["run"]), "arc run");
    let mut kept = protocol.ids("big_data");
    kept.sort();
    assert_eq!(kept, [2, 3]);
}

#[test]
fn a_multi_column_order_is_recorded_as_written() {
    let protocol = Protocol::new();
    ok(
        &protocol.record_sort("region, amount desc"),
        "arc operation record sort-rows",
    );
    let model = protocol.read("models/02_by_amount.sql");
    assert_eq!(
        model.lines().last(),
        Some("ORDER BY region, amount desc;"),
        "the order is recorded as written:\n{model}"
    );
}

/// Why the record-time check refuses a condition DuckDB cannot parse whole,
/// rather than admitting it as round two did: `arc run` hands a step's file to
/// the `duckdb` CLI's `-f`, which runs each statement it can read before it
/// reaches the one it cannot. So a step whose recorded file held a runnable,
/// `;`-terminated prefix and an unparseable tail — the shape of
/// `where = amount > 100; DROP TABLE orders; zzz` — would run the prefix,
/// dropping a table, and only then fail. This characterises `arc run`; it is not
/// a guard on an arc line, so `a_probe_duckdb_cannot_parse_at_all_is_refused`
/// and the record-time tests below hold the fix. Here a step arc cannot fully
/// parse is run opaque, its file handed to DuckDB whole.
#[test]
fn arc_run_runs_a_valid_prefix_before_an_unparseable_tail() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("models/02_incremental.sql"),
        // Makes `victim`, drops it, records that the drop ran, then meets `zzz`.
        "CREATE OR REPLACE TABLE victim AS SELECT 1;\n\
         DROP TABLE victim;\n\
         CREATE OR REPLACE TABLE the_drop_ran AS SELECT 1;\n\
         zzz\n",
    )
    .unwrap();
    let manifest = protocol.read("arcform.yaml");
    std::fs::write(
        protocol.dir.join("arcform.yaml"),
        format!("{manifest}  - name: incremental\n    sql: models/02_incremental.sql\n"),
    )
    .unwrap();

    let out = protocol.arc(&["run"]);
    assert!(
        !out.status.success(),
        "the run should fail on the unparseable tail:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).expect("open shop.duckdb");
    let tables: Vec<String> = db
        .prepare("SELECT table_name FROM information_schema.tables")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    // The statement after the DROP ran, so the DROP ran, and `victim` is gone:
    // the CLI executed the whole prefix before the tail errored — the hazard the
    // record-time check now blocks by refusing the condition that writes it.
    assert!(
        tables.iter().any(|t| t == "the_drop_ran"),
        "the statement after the DROP did not run; tables: {tables:?}"
    );
    assert!(
        !tables.iter().any(|t| t == "victim"),
        "the DROP did not run before the tail errored; tables: {tables:?}"
    );
}

// ----------------------------------------------------------------- refuse

#[test]
fn a_request_the_operation_does_not_admit_is_refused_with_the_directory_untouched() {
    let cases: [(&str, &[&str], &[&str]); 4] = [
        (
            "no where",
            &["filter-rows", "--on", "orders", "--name", "big_orders"],
            &["`where`", "`filter-rows`"],
        ),
        (
            "an argument filter-rows does not take",
            &[
                "filter-rows",
                "--on",
                "orders",
                "--name",
                "big_orders",
                "--arg",
                "where=amount > 100",
                "--arg",
                "limit=5",
            ],
            &["`limit`", "`where`"],
        ),
        (
            "an operation arc does not hold",
            &[
                "no-such-operation",
                "--on",
                "orders",
                "--name",
                "big_orders",
                "--arg",
                "where=amount > 100",
            ],
            &["`no-such-operation`", "filter-rows"],
        ),
        (
            "a table no step makes",
            &[
                "filter-rows",
                "--on",
                "customers",
                "--name",
                "big_orders",
                "--arg",
                "where=amount > 100",
            ],
            &["`customers`"],
        ),
    ];
    for (case, args, named) in cases {
        let protocol = Protocol::new();
        let before = protocol.files();
        let mut argv = vec!["operation", "record"];
        argv.extend_from_slice(args);
        let out = protocol.arc(&argv);
        refused(&out, named);
        assert_eq!(protocol.files(), before, "{case}: the directory changed");
    }
}

#[test]
fn the_terminal_refuses_an_argument_it_cannot_read_with_the_directory_untouched() {
    let cases: [(&[&str], &str); 2] = [
        (&["--arg", "where"], "`--arg where` must be KEY=VALUE"),
        (
            &["--arg", "where=amount > 100", "--arg", "where=amount > 200"],
            "`--arg where` is given more than once",
        ),
    ];
    for (args, named) in cases {
        let protocol = Protocol::new();
        let before = protocol.files();
        let mut argv = vec![
            "operation",
            "record",
            "filter-rows",
            "--on",
            "orders",
            "--name",
            "big_orders",
        ];
        argv.extend_from_slice(args);
        refused(&protocol.arc(&argv), &[named]);
        assert_eq!(protocol.files(), before, "{args:?}: the directory changed");
    }
}

#[test]
fn a_condition_holding_a_terminator_is_refused_with_the_directory_untouched() {
    // The plain terminator, and the two forms round one admitted because its
    // hand-written splitter read an `E'...'` backslash escape and a `--` comment
    // ended by a carriage return differently from DuckDB. Each carries a
    // top-level `;` DuckDB acts on, so `arc run` would drop `orders`; each is
    // refused instead, the directory untouched, and the message names the
    // condition. The lower-case `e'...'` is the same string literal.
    for condition in [
        "amount > 100; DROP TABLE orders",
        r"note = E'\'' ; DROP TABLE orders ; --'",
        r"note = e'\'' ; DROP TABLE orders ; --'",
        "amount > 100 --\r; DROP TABLE orders",
    ] {
        let protocol = Protocol::new();
        let before = protocol.files();
        let out = protocol.record_filter(condition);
        refused(&out, &["`where`", "`;`", condition]);
        assert_eq!(
            protocol.files(),
            before,
            "{condition:?}: the directory changed"
        );
    }
}

#[test]
fn a_condition_duckdb_cannot_parse_whole_is_refused_with_the_directory_untouched() {
    // A runnable, `;`-terminated prefix followed by an unparseable tail: a bare
    // word, and a `.` dot-command. DuckDB parses neither probe as a whole, so
    // the record-time check counts each `0`. But `arc run` hands the step's file
    // to the `duckdb` CLI, which runs the DROP before it reaches the tail it
    // cannot read (see `arc_run_runs_a_valid_prefix_before_an_unparseable_tail`),
    // so each is refused at record time instead, the directory untouched, and
    // the message names the argument. Round two recorded both.
    for condition in [
        "amount > 100; DROP TABLE orders; zzz",
        "amount > 100; DROP TABLE orders;\n.print done",
    ] {
        let protocol = Protocol::new();
        let before = protocol.files();
        let out = protocol.record_filter(condition);
        refused(&out, &["`where`", condition]);
        assert_eq!(
            protocol.files(),
            before,
            "{condition:?}: the directory changed"
        );
    }
}

#[test]
fn any_other_condition_is_recorded_as_written() {
    for condition in [
        "note = 'a;b'",                    // a `;` inside a string
        "amount > 100 and note like 'a%'", // a compound condition
        "amount > 100 /* ; */",            // a `;` inside a block comment
        "amount > 100;",                   // a bare trailing `;`: one statement, nothing after
    ] {
        let protocol = Protocol::new();
        ok(&protocol.record_filter(condition), condition);
        let model = protocol.read("models/02_big_orders.sql");
        assert_eq!(
            model.lines().last(),
            Some(format!("WHERE {condition};").as_str()),
            "the condition is recorded as written:\n{model}"
        );
    }
}

#[test]
fn an_order_that_is_not_one_statement_is_refused_with_the_directory_untouched() {
    // A real terminator, a runnable prefix with an unparseable tail (a bare word,
    // and a `.` dot-command), and the two forms a hand-written splitter missed —
    // an `E'...'` escape and a `--` comment ended by a carriage return — each
    // carries a top-level `;` DuckDB acts on under the `ORDER BY` probe, so
    // `arc run` would drop `orders`; each is refused, the directory untouched, and
    // the message names `order_by`. The lower-case `e'...'` is the same literal.
    for order in [
        "amount desc; DROP TABLE orders",
        "amount desc; DROP TABLE orders; zzz",
        "amount desc; DROP TABLE orders;\n.print done",
        r"note = E'\'' ; DROP TABLE orders ; --'",
        r"note = e'\'' ; DROP TABLE orders ; --'",
        "amount desc --\r; DROP TABLE orders",
    ] {
        let protocol = Protocol::new();
        let before = protocol.files();
        let out = protocol.record_sort(order);
        refused(&out, &["`order_by`"]);
        assert_eq!(protocol.files(), before, "{order:?}: the directory changed");
    }
}

#[test]
fn a_sort_missing_its_order_or_given_a_where_is_refused_with_the_directory_untouched() {
    // No `order_by` names the missing required argument; a `where` names the
    // argument sort-rows does not take. Each is refused, the directory untouched.
    let cases: [(&[&str], &str); 2] = [
        (
            &["sort-rows", "--on", "orders", "--name", "by_amount"],
            "`order_by`",
        ),
        (
            &[
                "sort-rows",
                "--on",
                "orders",
                "--name",
                "by_amount",
                "--arg",
                "where=amount > 100",
            ],
            "`where`",
        ),
    ];
    for (args, named) in cases {
        let protocol = Protocol::new();
        let before = protocol.files();
        let mut argv = vec!["operation", "record"];
        argv.extend_from_slice(args);
        refused(&protocol.arc(&argv), &[named]);
        assert_eq!(protocol.files(), before, "{args:?}: the directory changed");
    }
}

/// Builds a Protocol containing the given `(step_name, sql)` pairs so multi-table
/// join catalogue operations can be recorded, read and run end-to-end on DuckDB.
fn protocol_with_tables(tables: &[(&str, &str)]) -> Protocol {
    let protocol = Protocol::new();
    let mut manifest = String::from("name: shop\nengine: duckdb\ndb: shop.duckdb\nsteps:\n");
    std::fs::remove_file(protocol.dir.join("models/01_orders.sql")).unwrap();
    for (idx, (name, sql)) in tables.iter().enumerate() {
        let filename = format!("models/{:02}_{name}.sql", idx + 1);
        std::fs::write(protocol.dir.join(&filename), sql).unwrap();
        manifest.push_str(&format!("  - name: {name}\n    sql: {filename}\n"));
    }
    std::fs::write(protocol.dir.join("arcform.yaml"), manifest).unwrap();
    protocol
}

/// Asserts that `arc protocol read --json` parses every statement of `step_name`
/// with DuckDB (`read_by == "duckdb"`) and records the expected `reads` and `creates`.
fn assert_step_lineage(protocol: &Protocol, step_name: &str, expected_reads: &[&str]) {
    let out = protocol.arc(&["protocol", "read", "--json"]);
    ok(&out, "arc protocol read --json");
    let stdout = String::from_utf8(out.stdout).expect("protocol read utf8");
    let reading: serde_json::Value = serde_json::from_str(&stdout).expect("protocol read json");
    let step = reading["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == step_name)
        .unwrap_or_else(|| panic!("step `{step_name}` missing in protocol read:\n{reading}"));
    for stmt in step["statements"].as_array().unwrap() {
        assert_eq!(
            stmt["read_by"], "duckdb",
            "step `{step_name}` had statement not read by duckdb:\n{stmt}"
        );
    }
    let mut actual_reads: Vec<&str> = step["reads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    actual_reads.sort_unstable();
    let mut want_reads: Vec<&str> = expected_reads.to_vec();
    want_reads.sort_unstable();
    assert_eq!(
        actual_reads, want_reads,
        "step `{step_name}` reads mismatch:\n{step}"
    );
    let creates: Vec<&str> = step["creates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(
        creates.contains(&step_name),
        "step `{step_name}` does not create itself:\n{step}"
    );
}

#[test]
fn record_join_positional_runs_aligned_with_and_without_order() {
    let protocol = protocol_with_tables(&[
        (
            "left_tbl",
            "CREATE OR REPLACE TABLE left_tbl AS SELECT * FROM (VALUES (2, 'b'), (1, 'a')) t(id, label);\n",
        ),
        (
            "right_tbl",
            "CREATE OR REPLACE TABLE right_tbl AS SELECT * FROM (VALUES (20, 'second'), (10, 'first')) t(score, tag);\n",
        ),
    ]);
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "join-positional",
            "--on",
            "left_tbl",
            "--read",
            "other=right_tbl",
            "--name",
            "aligned",
            "--arg",
            "order_by=id asc",
            "--arg",
            "other_order_by=score asc",
            "--arg",
            "prefix=r_",
        ]),
        "record join-positional",
    );
    assert_step_lineage(&protocol, "aligned", &["left_tbl", "right_tbl"]);
    ok(&protocol.arc(&["run"]), "arc run");
    assert_eq!(
        columns(&protocol, "aligned"),
        ["id", "label", "r_score", "r_tag"]
    );
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let rows: Vec<(i32, String, i32, String)> = db
        .prepare("SELECT id, label, r_score, r_tag FROM aligned ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            (1, "a".to_string(), 10, "first".to_string()),
            (2, "b".to_string(), 20, "second".to_string()),
        ]
    );
}

#[test]
fn record_set_operation_runs_intersect_and_except_with_and_without_all() {
    let protocol = protocol_with_tables(&[
        (
            "a",
            "CREATE OR REPLACE TABLE a AS SELECT * FROM (VALUES (1, 'x'), (1, 'x'), (2, 'y'), (NULL, 'z'), (NULL, 'z'), (3, 'w')) t(k, v);\n",
        ),
        (
            "b",
            "CREATE OR REPLACE TABLE b AS SELECT * FROM (VALUES (1, 'x'), (1, 'x'), (1, 'x'), (NULL, 'z'), (2, 'y'), (4, 'u')) t(k, v);\n",
        ),
    ]);
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "set-operation",
            "--on",
            "a",
            "--read",
            "other=b",
            "--name",
            "inter_set",
            "--arg",
            "kind=intersect",
        ]),
        "record intersect",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "set-operation",
            "--on",
            "a",
            "--read",
            "other=b",
            "--name",
            "inter_all",
            "--arg",
            "kind=intersect",
            "--arg",
            "all=true",
        ]),
        "record intersect all",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "set-operation",
            "--on",
            "a",
            "--read",
            "other=b",
            "--name",
            "exc_all",
            "--arg",
            "kind=except",
            "--arg",
            "all=true",
            "--arg",
            "columns=k,v",
        ]),
        "record except all",
    );
    assert_step_lineage(&protocol, "inter_set", &["a", "b"]);
    assert_step_lineage(&protocol, "exc_all", &["a", "b"]);
    ok(&protocol.arc(&["run"]), "arc run");
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let query_kv = |tbl: &str| -> Vec<(Option<i32>, String)> {
        db.prepare(&format!("SELECT k, v FROM {tbl} ORDER BY k NULLS LAST, v"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        query_kv("inter_set"),
        vec![
            (Some(1), "x".to_string()),
            (Some(2), "y".to_string()),
            (None, "z".to_string()),
        ]
    );
    assert_eq!(
        query_kv("inter_all"),
        vec![
            (Some(1), "x".to_string()),
            (Some(1), "x".to_string()),
            (Some(2), "y".to_string()),
            (None, "z".to_string()),
        ]
    );
    assert_eq!(
        query_kv("exc_all"),
        vec![(Some(3), "w".to_string()), (None, "z".to_string())]
    );
}

#[test]
fn record_compare_tables_runs_rows_cells_and_summary_and_guards_bad_keys() {
    let protocol = protocol_with_tables(&[
        (
            "v1",
            "CREATE OR REPLACE TABLE v1 AS SELECT * FROM (VALUES (1, 'ann', 10), (2, 'bob', NULL), (3, 'cy', 7), (4, 'di', 1)) t(id, name, qty);\n",
        ),
        (
            "v2",
            "CREATE OR REPLACE TABLE v2 AS SELECT * FROM (VALUES (1, 'ann', 12), (2, 'bob', 5), (3, 'cy', 7), (5, 'ed', 2)) t(id, name, qty);\n",
        ),
        (
            "v1_copy",
            "CREATE OR REPLACE TABLE v1_copy AS SELECT * FROM (VALUES (4, 'di', 1), (1, 'ann', 10), (3, 'cy', 7), (2, 'bob', NULL)) t(id, name, qty);\n",
        ),
    ]);
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "compare-tables",
            "--on",
            "v1",
            "--read",
            "other=v2",
            "--name",
            "diff_rows",
            "--arg",
            "keys=id",
            "--arg",
            "columns=name,qty",
        ]),
        "record compare-tables rows",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "compare-tables",
            "--on",
            "v1",
            "--read",
            "other=v2",
            "--name",
            "diff_cells",
            "--arg",
            "mode=cells",
            "--arg",
            "keys=id",
            "--arg",
            "columns=name,qty",
        ]),
        "record compare-tables cells",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "compare-tables",
            "--on",
            "v1",
            "--read",
            "other=v2",
            "--name",
            "diff_summary",
            "--arg",
            "mode=summary",
            "--arg",
            "keys=id",
        ]),
        "record compare-tables keyed summary",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "compare-tables",
            "--on",
            "v1",
            "--read",
            "other=v1_copy",
            "--name",
            "same_multiset",
            "--arg",
            "mode=summary",
        ]),
        "record compare-tables keyless summary",
    );
    assert_step_lineage(&protocol, "diff_rows", &["v1", "v2"]);
    assert_step_lineage(&protocol, "diff_cells", &["v1", "v2"]);
    assert_step_lineage(&protocol, "diff_summary", &["v1", "v2"]);
    assert_step_lineage(&protocol, "same_multiset", &["v1", "v1_copy"]);
    ok(&protocol.arc(&["run"]), "arc run");

    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let row_statuses: Vec<(i32, String)> = db
        .prepare("SELECT id, status FROM diff_rows ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        row_statuses,
        vec![
            (1, "changed".to_string()),
            (2, "changed".to_string()),
            (4, "removed".to_string()),
            (5, "added".to_string()),
        ]
    );

    let cells: Vec<(i32, String, Option<String>, Option<String>)> = db
        .prepare(
            "SELECT id, column_name, old_value, new_value FROM diff_cells ORDER BY id, column_name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        cells,
        vec![
            (
                1,
                "qty".to_string(),
                Some("10".to_string()),
                Some("12".to_string())
            ),
            (2, "qty".to_string(), None, Some("5".to_string())),
        ]
    );

    let summary: (i64, i64, i64, i64, i64, i64, i64, bool) = db
        .query_row(
            "SELECT rows_left, rows_right, matched, changed, same, removed, added, identical FROM diff_summary",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(summary, (4, 4, 3, 2, 1, 1, 1, false));

    let same_ms: (i64, i64, bool) = db
        .query_row(
            "SELECT only_in_left, only_in_right, identical FROM same_multiset",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(same_ms, (0, 0, true));

    // Null key in keyed compare fails run cleanly.
    let null_key_proto = protocol_with_tables(&[
        (
            "a",
            "CREATE OR REPLACE TABLE a AS SELECT * FROM (VALUES (1, 'x'), (NULL, 'y')) t(id, v);\n",
        ),
        (
            "b",
            "CREATE OR REPLACE TABLE b AS SELECT * FROM (VALUES (1, 'x'), (NULL, 'y')) t(id, v);\n",
        ),
    ]);
    ok(
        &null_key_proto.arc(&[
            "operation",
            "record",
            "compare-tables",
            "--on",
            "a",
            "--read",
            "other=b",
            "--name",
            "bad_null",
            "--arg",
            "mode=summary",
            "--arg",
            "keys=id",
        ]),
        "record compare-tables with null key",
    );
    let out = null_key_proto.arc(&["run"]);
    assert!(
        !out.status.success(),
        "null key in keyed compare must fail run"
    );

    // Duplicate key in keyed compare fails run cleanly.
    let dup_key_proto = protocol_with_tables(&[
        (
            "a",
            "CREATE OR REPLACE TABLE a AS SELECT * FROM (VALUES (1, 'x'), (1, 'z')) t(id, v);\n",
        ),
        (
            "b",
            "CREATE OR REPLACE TABLE b AS SELECT * FROM (VALUES (1, 'x')) t(id, v);\n",
        ),
    ]);
    ok(
        &dup_key_proto.arc(&[
            "operation",
            "record",
            "compare-tables",
            "--on",
            "a",
            "--read",
            "other=b",
            "--name",
            "bad_dup",
            "--arg",
            "keys=id",
        ]),
        "record compare-tables with duplicate key",
    );
    let out = dup_key_proto.arc(&["run"]);
    assert!(
        !out.status.success(),
        "duplicate key in keyed compare must fail run"
    );
}

#[test]
fn record_join_range_runs_asof_nearest_tolerance_between_and_overlap() {
    let protocol = protocol_with_tables(&[
        (
            "orders",
            "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES \
             (1, 'a', DATE '2026-01-05'), (2, 'a', DATE '2026-01-09'), \
             (3, 'a', DATE '2026-01-20'), (4, 'b', DATE '2026-01-10')) t(order_id, product, order_date);\n",
        ),
        (
            "prices",
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM (VALUES \
             ('a', DATE '2026-01-01', 10), ('a', DATE '2026-01-10', 12)) t(product, valid_from, unit_price);\n",
        ),
        (
            "events",
            "CREATE OR REPLACE TABLE events AS SELECT * FROM (VALUES (1, 3), (2, 10), (3, 25)) t(e, v);\n",
        ),
        (
            "bands",
            "CREATE OR REPLACE TABLE bands AS SELECT * FROM (VALUES ('low', 0, 10), ('mid', 10, 20)) t(band, lo, hi);\n",
        ),
        (
            "spans_a",
            "CREATE OR REPLACE TABLE spans_a AS SELECT * FROM (VALUES (1, 1, 5), (2, 5, 8)) t(id, s, f);\n",
        ),
        (
            "spans_b",
            "CREATE OR REPLACE TABLE spans_b AS SELECT * FROM (VALUES (10, 4, 6), (20, 8, 10)) t(bid, rs, rf);\n",
        ),
    ]);
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "join-range",
            "--on",
            "orders",
            "--read",
            "other=prices",
            "--name",
            "asof_back",
            "--arg",
            "on=order_date",
            "--arg",
            "other_on=valid_from",
            "--arg",
            "by=product",
        ]),
        "record asof backward",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "join-range",
            "--on",
            "orders",
            "--read",
            "other=prices",
            "--name",
            "asof_nearest",
            "--arg",
            "on=order_date",
            "--arg",
            "other_on=valid_from",
            "--arg",
            "by=product",
            "--arg",
            "direction=nearest",
            "--arg",
            "tolerance=3",
        ]),
        "record asof nearest with tolerance",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "join-range",
            "--on",
            "events",
            "--read",
            "other=bands",
            "--name",
            "in_band",
            "--arg",
            "mode=between",
            "--arg",
            "kind=inner",
            "--arg",
            "on=v",
            "--arg",
            "range_start=lo",
            "--arg",
            "range_end=hi",
            "--arg",
            "bounds=half_open",
        ]),
        "record between half_open",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "join-range",
            "--on",
            "spans_a",
            "--read",
            "other=spans_b",
            "--name",
            "overlapped",
            "--arg",
            "mode=overlap",
            "--arg",
            "kind=inner",
            "--arg",
            "on=s",
            "--arg",
            "end_column=f",
            "--arg",
            "range_start=rs",
            "--arg",
            "range_end=rf",
            "--arg",
            "bounds=half_open",
        ]),
        "record overlap half_open",
    );
    assert_step_lineage(&protocol, "asof_back", &["orders", "prices"]);
    assert_step_lineage(&protocol, "asof_nearest", &["orders", "prices"]);
    assert_step_lineage(&protocol, "in_band", &["events", "bands"]);
    assert_step_lineage(&protocol, "overlapped", &["spans_a", "spans_b"]);
    ok(&protocol.arc(&["run"]), "arc run");

    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let back: Vec<(i32, Option<i32>)> = db
        .prepare("SELECT order_id, prices_unit_price FROM asof_back ORDER BY order_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        back,
        vec![(1, Some(10)), (2, Some(10)), (3, Some(12)), (4, None)]
    );

    let nearest: Vec<(i32, Option<i32>)> = db
        .prepare("SELECT order_id, prices_unit_price FROM asof_nearest ORDER BY order_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        nearest,
        vec![(1, None), (2, Some(12)), (3, None), (4, None)]
    );

    let bands: Vec<(i32, String)> = db
        .prepare("SELECT e, bands_band FROM in_band ORDER BY e, bands_band")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(bands, vec![(1, "low".to_string()), (2, "mid".to_string())]);

    let overlaps: Vec<(i32, i32)> = db
        .prepare("SELECT id, spans_b_bid FROM overlapped ORDER BY id, spans_b_bid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(overlaps, vec![(1, 10), (2, 10)]);
}

#[test]
fn record_join_fuzzy_runs_normalised_best_only_scored_and_catches_collision() {
    let protocol = protocol_with_tables(&[
        (
            "raw_names",
            "CREATE OR REPLACE TABLE raw_names AS SELECT * FROM (VALUES \
             (1, 'Bob  Okafor', 'uk'), (2, 'Carla Díaz', 'uk'), (3, 'Stranger', 'uk'), (4, NULL, 'uk')) t(id, customer, region);\n",
        ),
        (
            "canon",
            "CREATE OR REPLACE TABLE canon AS SELECT * FROM (VALUES \
             (10, 'Bob Okafor', 'uk'), (11, 'Bob Okaforr', 'uk'), (12, 'Carla Diaz', 'uk'), (13, 'Bob Okafor', 'us')) t(cid, name, region);\n",
        ),
    ]);
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "join-fuzzy",
            "--on",
            "raw_names",
            "--read",
            "other=canon",
            "--name",
            "matched",
            "--arg",
            "left_column=customer",
            "--arg",
            "right_column=name",
            "--arg",
            "metric=jaro_winkler",
            "--arg",
            "threshold=0.9",
            "--arg",
            "kind=left",
            "--arg",
            "block_by=region",
            "--arg",
            "best_only=true",
            "--arg",
            "score_column=sim",
            "--arg",
            "prefix=c_",
        ]),
        "record join-fuzzy",
    );
    assert_step_lineage(&protocol, "matched", &["raw_names", "canon"]);
    ok(&protocol.arc(&["run"]), "arc run");

    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let rows: Vec<(i32, Option<i32>, Option<f64>)> = db
        .prepare("SELECT id, c_cid, sim FROM matched ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].0, 1);
    assert_eq!(rows[0].1, Some(10));
    assert!(rows[0].2.unwrap() > 0.95);
    assert_eq!(rows[1].0, 2);
    assert_eq!(rows[1].1, Some(12));
    assert!((rows[1].2.unwrap() - 1.0).abs() < 1e-9);
    assert_eq!(rows[2], (3, None, None));
    assert_eq!(rows[3], (4, None, None));

    // Score column colliding with existing column fails run via transaction ALTER RENAME.
    let collide = protocol_with_tables(&[
        (
            "a",
            "CREATE OR REPLACE TABLE a AS SELECT 1 AS id, 'alice' AS name;\n",
        ),
        (
            "b",
            "CREATE OR REPLACE TABLE b AS SELECT 1 AS id, 'alice' AS name;\n",
        ),
    ]);
    ok(
        &collide.arc(&[
            "operation",
            "record",
            "join-fuzzy",
            "--on",
            "a",
            "--read",
            "other=b",
            "--name",
            "bad_score",
            "--arg",
            "left_column=name",
            "--arg",
            "threshold=0.9",
            "--arg",
            "score_column=id",
        ]),
        "record join-fuzzy colliding score_column",
    );
    let out = collide.arc(&["run"]);
    assert!(
        !out.status.success(),
        "colliding score_column must fail run"
    );
}

#[test]
fn record_group_matches_runs_connected_components_with_cycles_and_optional_nodes() {
    let protocol = protocol_with_tables(&[
        (
            "pairs",
            "CREATE OR REPLACE TABLE pairs AS SELECT * FROM (VALUES (1, 2), (2, 3), (3, 1), (4, 5), (NULL, 9)) t(a, b);\n",
        ),
        (
            "all_nodes",
            "CREATE OR REPLACE TABLE all_nodes AS SELECT * FROM (VALUES (1), (2), (3), (4), (5), (6), (NULL)) t(rec_id);\n",
        ),
    ]);
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "group-matches",
            "--on",
            "pairs",
            "--name",
            "pairs_only",
            "--arg",
            "left_column=a",
            "--arg",
            "right_column=b",
        ]),
        "record group-matches pairs only",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "group-matches",
            "--on",
            "pairs",
            "--read",
            "nodes=all_nodes",
            "--name",
            "with_singletons",
            "--arg",
            "left_column=a",
            "--arg",
            "right_column=b",
            "--arg",
            "node_column=rec_id",
            "--arg",
            "id_column=record_id",
            "--arg",
            "group_column=cluster_id",
        ]),
        "record group-matches with nodes",
    );
    assert_step_lineage(&protocol, "pairs_only", &["pairs"]);
    assert_step_lineage(&protocol, "with_singletons", &["pairs", "all_nodes"]);
    ok(&protocol.arc(&["run"]), "arc run");

    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let pairs_only: Vec<(i32, i32)> = db
        .prepare("SELECT id, group_id FROM pairs_only ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(pairs_only, vec![(1, 1), (2, 1), (3, 1), (4, 4), (5, 4)]);

    let with_singletons: Vec<(i32, i32)> = db
        .prepare("SELECT record_id, cluster_id FROM with_singletons ORDER BY record_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        with_singletons,
        vec![(1, 1), (2, 1), (3, 1), (4, 4), (5, 4), (6, 6)]
    );

    // 5,000-node chain runs in O(V) state via USING KEY and collapses into group 1.
    let chain = protocol_with_tables(&[(
        "chain_pairs",
        "CREATE OR REPLACE TABLE chain_pairs AS SELECT i AS a, i + 1 AS b FROM range(1, 5000) t(i);\n",
    )]);
    ok(
        &chain.arc(&[
            "operation",
            "record",
            "group-matches",
            "--on",
            "chain_pairs",
            "--name",
            "chain_groups",
            "--arg",
            "left_column=a",
            "--arg",
            "right_column=b",
        ]),
        "record group-matches 5000-node chain",
    );
    assert_step_lineage(&chain, "chain_groups", &["chain_pairs"]);
    ok(&chain.arc(&["run"]), "arc run 5000-node chain");
    let cdb = duckdb::Connection::open(chain.dir.join("shop.duckdb")).unwrap();
    let stats: (i64, i64, i64) = cdb
        .query_row(
            "SELECT count(*), min(group_id), max(group_id) FROM chain_groups",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(stats, (5000, 1, 1));
}

#[test]
fn record_merge_tables_runs_all_six_modes_and_guards_errors() {
    let protocol = protocol_with_tables(&[
        (
            "target",
            "CREATE OR REPLACE TABLE target AS SELECT * FROM (VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)) t(id, name, qty);\n",
        ),
        (
            "inc",
            "CREATE OR REPLACE TABLE inc AS SELECT * FROM (VALUES (2, 'B', 25), (4, 'd', 40), (NULL, 'nk', 0)) t(id, name, qty);\n",
        ),
        (
            "flagged",
            "CREATE OR REPLACE TABLE flagged AS SELECT * FROM (VALUES (1, 'U', 'A', 11), (2, 'D', NULL, NULL), (5, 'I', 'e', 50)) t(id, flag, name, qty);\n",
        ),
        (
            "sales",
            "CREATE OR REPLACE TABLE sales AS SELECT * FROM (VALUES \
             (1, 'north', DATE '2026-01-03', 10), (2, 'north', DATE '2026-01-20', 20), \
             (3, 'south', DATE '2026-01-05', 30), (4, NULL, DATE '2026-01-06', 40), \
             (9, 'south', DATE '2026-01-10', 90)) t(order_id, region, order_date, amount);\n",
        ),
        (
            "fresh",
            "CREATE OR REPLACE TABLE fresh AS SELECT * FROM (VALUES \
             (2, 'north', DATE '2026-01-20', 21), (7, 'north', DATE '2026-01-25', 70), \
             (8, NULL, DATE '2026-01-07', 80)) t(order_id, region, order_date, amount);\n",
        ),
        (
            "dim",
            "CREATE OR REPLACE TABLE dim AS SELECT * FROM (VALUES \
             (1, 'Leeds', 'alice', DATE '2025-01-01', NULL::DATE), (2, 'York', 'bob', DATE '2025-01-01', NULL), \
             (3, NULL, 'carol', DATE '2025-01-01', NULL), (5, 'Hull', 'eve', DATE '2025-01-01', NULL), \
             (2, 'Ely', 'bob_old', DATE '2024-01-01', DATE '2025-01-01')) t(id, city, owner, valid_from, valid_to);\n",
        ),
        (
            "dim_inc",
            "CREATE OR REPLACE TABLE dim_inc AS SELECT * FROM (VALUES (1, 'Bath', 'alice2'), (2, 'York', 'bob'), (3, 'Wells', 'carol2'), (4, 'Rye', 'dave'), (NULL, 'x', 'z')) t(id, city, owner);\n",
        ),
    ]);

    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "target",
            "--read",
            "other=inc",
            "--name",
            "m_upsert",
            "--arg",
            "keys=id",
        ]),
        "record upsert",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "target",
            "--read",
            "other=inc",
            "--name",
            "m_update",
            "--arg",
            "mode=update_only",
            "--arg",
            "keys=id",
            "--arg",
            "columns=qty",
        ]),
        "record update_only",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "target",
            "--read",
            "other=inc",
            "--name",
            "m_insert",
            "--arg",
            "mode=insert_new",
            "--arg",
            "keys=id",
        ]),
        "record insert_new",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "target",
            "--read",
            "other=flagged",
            "--name",
            "m_sync",
            "--arg",
            "mode=sync_flag",
            "--arg",
            "keys=id",
            "--arg",
            "flag_column=flag",
        ]),
        "record sync_flag",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "target",
            "--read",
            "other=flagged",
            "--name",
            "m_sync_cols",
            "--arg",
            "mode=sync_flag",
            "--arg",
            "keys=id",
            "--arg",
            "columns=qty",
            "--arg",
            "flag_column=flag",
        ]),
        "record sync_flag columns",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "sales",
            "--read",
            "other=fresh",
            "--name",
            "m_slice_part",
            "--arg",
            "mode=replace_slice",
            "--arg",
            "slice_by=region",
        ]),
        "record replace_slice partition",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "sales",
            "--read",
            "other=fresh",
            "--name",
            "m_slice_range",
            "--arg",
            "mode=replace_slice",
            "--arg",
            "range_column=order_date",
        ]),
        "record replace_slice range",
    );
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "dim",
            "--read",
            "other=dim_inc",
            "--name",
            "m_history",
            "--arg",
            "mode=history",
            "--arg",
            "keys=id",
            "--arg",
            "columns=city",
            "--arg",
            "effective_at=DATE '2026-03-01'",
        ]),
        "record history",
    );
    assert_step_lineage(&protocol, "m_upsert", &["target", "inc"]);
    assert_step_lineage(&protocol, "m_sync", &["target", "flagged"]);
    assert_step_lineage(&protocol, "m_slice_part", &["sales", "fresh"]);
    assert_step_lineage(&protocol, "m_history", &["dim", "dim_inc", "m_history"]);
    ok(&protocol.arc(&["run"]), "arc run");

    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let read_triples = |tbl: &str| -> Vec<(i32, String, i32)> {
        db.prepare(&format!("SELECT id, name, qty FROM {tbl} ORDER BY id"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    // Baseline `target` stays untouched.
    assert_eq!(
        read_triples("target"),
        vec![
            (1, "a".to_string(), 10),
            (2, "b".to_string(), 20),
            (3, "c".to_string(), 30),
        ]
    );
    assert_eq!(
        read_triples("m_upsert"),
        vec![
            (1, "a".to_string(), 10),
            (2, "B".to_string(), 25),
            (3, "c".to_string(), 30),
            (4, "d".to_string(), 40),
        ]
    );
    assert_eq!(
        read_triples("m_update"),
        vec![
            (1, "a".to_string(), 10),
            (2, "b".to_string(), 25),
            (3, "c".to_string(), 30),
        ]
    );
    assert_eq!(
        read_triples("m_insert"),
        vec![
            (1, "a".to_string(), 10),
            (2, "b".to_string(), 20),
            (3, "c".to_string(), 30),
            (4, "d".to_string(), 40),
        ]
    );
    assert_eq!(
        read_triples("m_sync"),
        vec![
            (1, "A".to_string(), 11),
            (3, "c".to_string(), 30),
            (5, "e".to_string(), 50),
        ]
    );
    assert_eq!(
        read_triples("m_sync_cols"),
        vec![
            (1, "a".to_string(), 11),
            (3, "c".to_string(), 30),
            (5, "e".to_string(), 50),
        ]
    );
    let part_ids: Vec<i32> = db
        .prepare("SELECT order_id FROM m_slice_part ORDER BY order_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(part_ids, vec![2, 3, 7, 8, 9]);

    let range_ids: Vec<i32> = db
        .prepare("SELECT order_id FROM m_slice_range ORDER BY order_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(range_ids, vec![1, 2, 3, 4, 7, 8]);

    let hist_count: i64 = db
        .query_row("SELECT count(*) FROM m_history", [], |r| r.get(0))
        .unwrap();
    let hist_open: Vec<(i32, String, String)> = db
        .prepare("SELECT id, city, owner FROM m_history WHERE valid_to IS NULL ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(hist_count, 8);
    assert_eq!(
        hist_open,
        vec![
            (1, "Bath".to_string(), "alice2".to_string()),
            (2, "York".to_string(), "bob".to_string()),
            (3, "Wells".to_string(), "carol2".to_string()),
            (4, "Rye".to_string(), "dave".to_string()),
            (5, "Hull".to_string(), "eve".to_string()),
        ]
    );

    // Duplicate key in incoming fails cleanly.
    let bad_dup = protocol_with_tables(&[
        (
            "t",
            "CREATE OR REPLACE TABLE t AS SELECT 1 AS id, 'a' AS v;\n",
        ),
        (
            "s",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM (VALUES (1, 'x'), (1, 'y')) p(id, v);\n",
        ),
    ]);
    ok(
        &bad_dup.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "t",
            "--read",
            "other=s",
            "--name",
            "out",
            "--arg",
            "keys=id",
        ]),
        "record merge dup",
    );
    assert!(!bad_dup.arc(&["run"]).status.success());

    // Unknown sync flag fails cleanly.
    let bad_flag = protocol_with_tables(&[
        (
            "t",
            "CREATE OR REPLACE TABLE t AS SELECT 1 AS id, 'a' AS v;\n",
        ),
        (
            "s",
            "CREATE OR REPLACE TABLE s AS SELECT 1 AS id, 'X' AS flag, 'b' AS v;\n",
        ),
    ]);
    ok(
        &bad_flag.arc(&[
            "operation",
            "record",
            "merge-tables",
            "--on",
            "t",
            "--read",
            "other=s",
            "--name",
            "out",
            "--arg",
            "mode=sync_flag",
            "--arg",
            "keys=id",
            "--arg",
            "flag_column=flag",
        ]),
        "record merge bad flag",
    );
    assert!(!bad_flag.arc(&["run"]).status.success());
}

#[test]
fn record_pick_survivor_runs_per_field_rules_and_filter_nulls() {
    let protocol = protocol_with_tables(&[(
        "recs",
        "CREATE OR REPLACE TABLE recs AS SELECT * FROM (VALUES \
         (1, 'Bob Okafor', NULL, DATE '2026-01-01', 'vip'), \
         (1, 'Bob  Okafor', 'bob@example.org', DATE '2025-06-01', 'beta'), \
         (1, 'B. Okafor', 'bob.old@example.org', DATE '2024-01-01', 'vip'), \
         (4, 'Carla Diaz', NULL, DATE '2026-02-01', NULL)) t(group_id, name, email, updated, tag);\n",
    )]);
    ok(
        &protocol.arc(&[
            "operation",
            "record",
            "pick-survivor",
            "--on",
            "recs",
            "--name",
            "survivors",
            "--arg",
            "group_by=group_id",
            "--arg",
            "default_order_by=updated",
            "--arg",
            r#"rules=[{"column":"name","strategy":"latest","as":"name_latest","ignore_nulls":false},{"column":"email","strategy":"latest","as":"email_latest_known"},{"column":"email","strategy":"latest","as":"email_latest_raw","ignore_nulls":false},{"column":"updated","strategy":"max"},{"column":"tag","strategy":"concat","separator":"|","as":"tags"}]"#,
            "--arg",
            "count_column=merged",
        ]),
        "record pick-survivor",
    );
    assert_step_lineage(&protocol, "survivors", &["recs"]);
    ok(&protocol.arc(&["run"]), "arc run");

    type SurvivorRow = (
        i32,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    );
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let rows: Vec<SurvivorRow> = db
        .prepare(
            "SELECT group_id, name_latest, email_latest_known, email_latest_raw, tags, merged FROM survivors ORDER BY group_id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                1,
                "Bob Okafor".to_string(),
                Some("bob@example.org".to_string()),
                None,
                Some("beta|vip".to_string()),
                3,
            ),
            (4, "Carla Diaz".to_string(), None, None, None, 1),
        ]
    );
}

// --------------------------------------------------------------------- mcp

#[cfg(feature = "mcp")]
mod mcp {
    use std::io::Write;
    use std::process::Stdio;

    use serde_json::{Value, json};

    use super::*;

    /// Start `arc mcp` in `cwd`, send one `tools/call` of `operation_record` with
    /// `arguments`, and return the call's result.
    fn call_operation_record(cwd: &Path, history: &Path, arguments: Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(cwd)
            .env("ARCFORM_HISTORY_DIR", history)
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
                "params": { "name": "operation_record", "arguments": arguments },
            });
            writeln!(stdin, "{request}").expect("write the request");
        }
        let out = child.wait_with_output().expect("wait for arc mcp");
        assert!(
            out.status.success(),
            "arc mcp failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("stdout is UTF-8");
        let response: Value = serde_json::from_str(stdout.lines().next().expect("a response"))
            .expect("the response is JSON");
        response["result"].clone()
    }

    /// The tools `arc mcp` lists, from one `tools/list` request.
    fn list_tools() -> Vec<Value> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn arc mcp");
        {
            let mut stdin = child.stdin.take().expect("stdin is piped");
            let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
            writeln!(stdin, "{request}").expect("write the request");
        }
        let out = child.wait_with_output().expect("wait for arc mcp");
        let stdout = String::from_utf8(out.stdout).expect("stdout is UTF-8");
        let response: Value = serde_json::from_str(stdout.lines().next().expect("a response"))
            .expect("the response is JSON");
        response["result"]["tools"]
            .as_array()
            .expect("tools/list returns a list of tools")
            .clone()
    }

    /// The text of a tool result.
    fn text(result: &Value) -> &str {
        result["content"][0]["text"].as_str().unwrap_or_default()
    }

    #[test]
    fn the_tool_writes_the_bytes_the_terminal_writes() {
        let terminal = Protocol::new();
        let agent = Protocol::new();
        ok(
            &terminal.record_filter("amount > 100"),
            "arc operation record",
        );

        // Started in the Protocol's directory with no `dir`, as `protocol_run` is.
        let result = call_operation_record(
            &agent.dir,
            &agent.history,
            json!({
                "operation": "filter-rows",
                "on": "orders",
                "name": "big_orders",
                "arguments": { "where": "amount > 100" },
            }),
        );
        assert_ne!(
            result["isError"],
            true,
            "the call failed: {}",
            text(&result)
        );
        assert_eq!(result["structuredContent"]["step"], "big_orders");
        assert_eq!(
            result["structuredContent"]["model"],
            "models/02_big_orders.sql"
        );

        // No file under either Protocol's directory names a way, in its name
        // or in its bytes, but the folder's log: the way is kept in the history
        // and the log, and never in the spec or the model.
        let (mut by_agent, mut by_terminal) = (agent.files(), terminal.files());
        let agent_log = by_agent.remove(Path::new(LOG)).expect("the agent's log");
        let terminal_log = by_terminal
            .remove(Path::new(LOG))
            .expect("the terminal's log");
        assert_eq!(ways_in_log(&agent.dir), ["mcp", "mcp"]);
        assert_eq!(ways_in_log(&terminal.dir), ["terminal", "terminal"]);
        for (files, name) in [(&by_terminal, "terminal"), (&by_agent, "agent")] {
            for (path, bytes) in files {
                let text = String::from_utf8_lossy(bytes);
                for way in ["terminal", "mcp"] {
                    assert!(
                        !path.to_string_lossy().contains(way) && !text.contains(way),
                        "{name}'s {} names the way `{way}`:\n{text}",
                        path.display()
                    );
                }
            }
        }
        assert_eq!(
            by_agent, by_terminal,
            "the Protocol the agent recorded into differs from the one the terminal did"
        );
        assert_eq!(
            agent_log, terminal_log,
            "the two logs differ in more than the way"
        );
        assert_eq!(agent.read("models/02_big_orders.sql"), BIG_ORDERS_MODEL);

        // The way differs in the history as in the log: the same versions, the same
        // bytes in each, and a different way beside them.
        let (by_terminal, by_agent) = (terminal.versions(), agent.versions());
        let kinds_and_ways = |versions: &[(String, String, String)]| -> Vec<(String, String)> {
            versions
                .iter()
                .map(|(_, kind, way)| (kind.clone(), way.clone()))
                .collect()
        };
        assert_eq!(
            kinds_and_ways(&by_terminal),
            [
                ("checkpoint".to_string(), "terminal".to_string()),
                ("save".to_string(), "terminal".to_string())
            ]
        );
        assert_eq!(
            kinds_and_ways(&by_agent),
            [
                ("checkpoint".to_string(), "mcp".to_string()),
                ("save".to_string(), "mcp".to_string())
            ]
        );
        for ((terminal_id, ..), (agent_id, ..)) in by_terminal.iter().zip(&by_agent) {
            assert_eq!(
                agent.arc(&["history", "show", agent_id]).stdout,
                terminal.arc(&["history", "show", terminal_id]).stdout,
                "the version {agent_id} holds other bytes than {terminal_id}"
            );
        }
    }

    #[test]
    fn the_tool_records_on_beside_empty_reads_as_on_alone_and_says_it_has_no_notes() {
        let terminal = Protocol::new();
        let agent = Protocol::new();
        ok(
            &terminal.record_filter("amount > 100"),
            "arc operation record",
        );
        let result = call_operation_record(
            &agent.dir,
            &agent.history,
            json!({
                "operation": "filter-rows",
                "on": "orders",
                "reads": {},
                "name": "big_orders",
                "arguments": { "where": "amount > 100" },
            }),
        );
        assert_ne!(
            result["isError"],
            true,
            "the call failed: {}",
            text(&result)
        );
        assert_eq!(
            result["structuredContent"],
            json!({ "step": "big_orders", "model": "models/02_big_orders.sql", "notes": [] })
        );
        let (mut by_agent, mut by_terminal) = (agent.files(), terminal.files());
        by_agent.remove(Path::new(LOG));
        by_terminal.remove(Path::new(LOG));
        assert_eq!(
            by_agent, by_terminal,
            "`on` beside an empty `reads` left other bytes than `on` from the terminal"
        );

        let cli_json = Protocol::new();
        let json_out = cli_json.arc(&[
            "operation",
            "record",
            "filter-rows",
            "--on",
            "orders",
            "--name",
            "big_orders",
            "--arg",
            "where=amount > 100",
            "--json",
        ]);
        ok(&json_out, "arc operation record --json");
        let parsed: Value = serde_json::from_slice(&json_out.stdout)
            .expect("arc operation record --json emits valid JSON");
        assert_eq!(parsed, result["structuredContent"]);
    }

    #[test]
    fn the_tool_writes_the_description_the_terminal_writes() {
        // Carry a plain sentence, a leading hyphen (pins allow_hyphen_values on
        // `--description`) and surrounding spaces (catches trimming on one side)
        // through both ways in.
        for description in [
            WORTH_CHASING,
            "- drop rows below threshold",
            " padded on both sides ",
        ] {
            let terminal = Protocol::new();
            let agent = Protocol::new();
            ok(
                &terminal.record_filter_described("amount > 100", description),
                &format!("arc operation record --description {description:?}"),
            );

            let result = call_operation_record(
                &agent.dir,
                &agent.history,
                json!({
                    "operation": "filter-rows",
                    "on": "orders",
                    "name": "big_orders",
                    "arguments": { "where": "amount > 100" },
                    "description": description,
                }),
            );
            assert_ne!(
                result["isError"],
                true,
                "the call failed for {description:?}: {}",
                text(&result)
            );
            assert_eq!(
                agent.files(),
                terminal.files(),
                "{description:?}: the Protocol the agent recorded into differs from the one the terminal did"
            );
            let manifest =
                arcform::spec::Manifest::load(&agent.dir).expect("the recorded Protocol loads");
            assert_eq!(
                manifest
                    .top_level_steps()
                    .last()
                    .unwrap()
                    .description
                    .as_deref(),
                Some(description),
                "{description:?}: did not read back verbatim"
            );
            if description == WORTH_CHASING {
                assert_eq!(
                    agent.read("arcform.yaml"),
                    format!("{MANIFEST}{APPENDED_DESCRIBED_STEP}")
                );
            }
            assert_eq!(agent.read("models/02_big_orders.sql"), BIG_ORDERS_MODEL);
        }
    }

    #[test]
    fn the_tool_says_what_a_description_is_and_does_not_require_one() {
        let tools = list_tools();
        let tool = tools
            .iter()
            .find(|t| t["name"] == "operation_record")
            .expect("operation_record is listed");
        let schema = &tool["inputSchema"];
        let description = &schema["properties"]["description"];
        assert_eq!(description["type"], "string", "schema: {schema}");
        let says = description["description"].as_str().unwrap_or_default();
        assert!(
            says.ends_with('.') && says.matches(". ").count() == 0 && says.len() > 20,
            "the field's description is not one sentence: {says:?}"
        );
        assert!(
            says.contains("what the step does") && says.contains("why"),
            "the field's description does not say what to put there: {says:?}"
        );
        let required: Vec<&str> = schema["required"]
            .as_array()
            .expect("the schema lists what it requires")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            required,
            ["operation", "name"],
            "a description is never required, and `on` may be given as `reads.table`"
        );
    }

    #[test]
    fn the_tool_refuses_a_description_the_terminal_refuses_with_the_directory_untouched() {
        for (description, named) in [
            (json!(""), vec!["description", "is empty"]),
            (
                json!("Keep the orders\nworth chasing"),
                vec!["description", "spans lines"],
            ),
            (json!(5), vec!["`description`", "string"]),
        ] {
            let protocol = Protocol::new();
            let before = protocol.files();
            let result = call_operation_record(
                protocol.history.parent().unwrap(),
                &protocol.history,
                json!({
                    "operation": "filter-rows",
                    "on": "orders",
                    "name": "big_orders",
                    "arguments": { "where": "amount > 100" },
                    "description": description,
                    "dir": protocol.dir.to_str().unwrap(),
                }),
            );
            assert_eq!(result["isError"], true, "{description} was not refused");
            for name in &named {
                assert!(
                    text(&result).contains(name),
                    "the refusal of {description} does not name {name}: {}",
                    text(&result)
                );
            }
            assert_eq!(
                protocol.files(),
                before,
                "{description}: the directory changed"
            );
        }
    }

    #[test]
    fn the_tool_records_a_sort_as_the_terminal_does() {
        let terminal = Protocol::new();
        let agent = Protocol::new();
        ok(
            &terminal.record_sort("amount desc"),
            "arc operation record sort-rows",
        );

        let result = call_operation_record(
            &agent.dir,
            &agent.history,
            json!({
                "operation": "sort-rows",
                "on": "orders",
                "name": "by_amount",
                "arguments": { "order_by": "amount desc" },
            }),
        );
        assert_ne!(
            result["isError"],
            true,
            "the call failed: {}",
            text(&result)
        );
        assert_eq!(result["structuredContent"]["step"], "by_amount");
        assert_eq!(
            result["structuredContent"]["model"],
            "models/02_by_amount.sql"
        );

        assert_eq!(
            agent.files(),
            terminal.files(),
            "the Protocol the agent recorded into differs from the one the terminal did"
        );
        assert_eq!(agent.read("models/02_by_amount.sql"), BY_AMOUNT_MODEL);
    }

    #[test]
    fn the_tool_records_a_limit_as_the_terminal_does() {
        let terminal = Protocol::new();
        let agent = Protocol::new();
        ok(
            &record_limit(&terminal, &["count=2", "order_by=amount desc"]),
            "arc operation record limit-rows",
        );

        let result = call_operation_record(
            &agent.dir,
            &agent.history,
            json!({
                "operation": "limit-rows",
                "on": "orders",
                "name": "top_orders",
                "arguments": { "count": 2, "order_by": "amount desc" },
            }),
        );
        assert_ne!(
            result["isError"],
            true,
            "the call failed: {}",
            text(&result)
        );
        assert_eq!(result["structuredContent"]["step"], "top_orders");
        assert_eq!(
            result["structuredContent"]["model"],
            "models/02_top_orders.sql"
        );

        assert_eq!(
            agent.files(),
            terminal.files(),
            "the Protocol the agent recorded into differs from the one the terminal did"
        );
        assert_eq!(agent.read("models/02_top_orders.sql"), TOP_ORDERS_MODEL);
    }

    #[test]
    fn the_tool_records_number_and_boolean_arguments_as_the_terminal_does() {
        let terminal = Protocol::new();
        let agent = Protocol::new();

        ok(
            &terminal.arc(&[
                "operation",
                "record",
                "sample-rows",
                "--on",
                "orders",
                "--name",
                "sampled",
                "--arg",
                "percent=25.5",
                "--arg",
                "seed=42",
            ]),
            "terminal sample-rows",
        );
        let result = call_operation_record(
            agent.history.parent().unwrap(),
            &agent.history,
            json!({
                "dir": agent.dir.to_str().unwrap(),
                "operation": "sample-rows",
                "on": "orders",
                "name": "sampled",
                "arguments": { "percent": 25.5, "seed": 42 },
            }),
        );
        assert_eq!(result["isError"], false, "sample-rows mcp: {result}");

        ok(
            &terminal.arc(&[
                "operation",
                "record",
                "expand-rows",
                "--on",
                "orders",
                "--name",
                "expanded",
                "--arg",
                "column=note",
                "--arg",
                "separator=;",
                "--arg",
                "keep_empty=true",
            ]),
            "terminal expand-rows",
        );
        let result = call_operation_record(
            agent.history.parent().unwrap(),
            &agent.history,
            json!({
                "dir": agent.dir.to_str().unwrap(),
                "operation": "expand-rows",
                "on": "orders",
                "name": "expanded",
                "arguments": { "column": "note", "separator": ";", "keep_empty": true },
            }),
        );
        assert_eq!(result["isError"], false, "expand-rows mcp: {result}");

        assert_eq!(
            agent.files(),
            terminal.files(),
            "MCP and CLI wrote different bytes for number/boolean arguments"
        );
    }

    #[test]
    fn mcp_and_cli_record_pick_survivor_object_array_identically() {
        let terminal = Protocol::new();
        let agent = Protocol::new();
        ok(
            &terminal.arc(&[
                "operation",
                "record",
                "pick-survivor",
                "--on",
                "orders",
                "--name",
                "golden",
                "--arg",
                "group_by=id",
                "--arg",
                r#"rules=[{"column":"amount","strategy":"max","as":"best_amount"}]"#,
            ]),
            "terminal pick-survivor",
        );
        let result = call_operation_record(
            agent.history.parent().unwrap(),
            &agent.history,
            json!({
                "dir": agent.dir.to_str().unwrap(),
                "operation": "pick-survivor",
                "on": "orders",
                "name": "golden",
                "arguments": {
                    "group_by": ["id"],
                    "rules": [{ "column": "amount", "strategy": "max", "as": "best_amount" }],
                },
            }),
        );
        assert_eq!(result["isError"], false, "pick-survivor mcp: {result}");
        assert_eq!(
            agent.files(),
            terminal.files(),
            "MCP and CLI wrote different bytes for array-of-object arguments"
        );
    }

    #[test]
    fn the_tool_refuses_an_order_the_terminal_refuses_with_the_directory_untouched() {
        for order in [
            "amount desc; DROP TABLE orders",
            "amount desc; DROP TABLE orders; zzz",
            "amount desc; DROP TABLE orders;\n.print done",
            r"note = E'\'' ; DROP TABLE orders ; --'",
            r"note = e'\'' ; DROP TABLE orders ; --'",
            "amount desc --\r; DROP TABLE orders",
        ] {
            let protocol = Protocol::new();
            let before = protocol.files();
            let mut arguments = json!({
                "operation": "sort-rows", "on": "orders", "name": "by_amount",
                "arguments": { "order_by": order },
            });
            arguments["dir"] = json!(protocol.dir.to_str().unwrap());
            let result = call_operation_record(
                protocol.history.parent().unwrap(),
                &protocol.history,
                arguments.clone(),
            );
            assert_eq!(result["isError"], true, "{order:?} was not refused");
            assert!(
                text(&result).contains("`order_by`"),
                "the refusal of {order:?} does not name order_by: {}",
                text(&result)
            );
            assert_eq!(protocol.files(), before, "{order:?}: the directory changed");
        }
    }

    #[test]
    fn the_tool_refuses_what_the_terminal_refuses_with_the_directory_untouched() {
        let cases = [
            (
                json!({ "operation": "filter-rows", "on": "orders", "name": "big_orders" }),
                vec!["`where`"],
            ),
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": "amount > 100", "limit": 5 },
                }),
                vec!["`limit`"],
            ),
            (
                json!({
                    "operation": "no-such-operation", "on": "orders", "name": "big_orders",
                    "arguments": { "where": "amount > 100" },
                }),
                vec!["`no-such-operation`"],
            ),
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": "amount > 100; DROP TABLE orders" },
                }),
                vec!["`;`"],
            ),
            // The two forms round one admitted, refused over MCP as well as from
            // the terminal: an `E'...'` backslash escape and a `--` comment ended
            // by a carriage return. An MCP-only agent is the one operation_record
            // most guards, since it is the tool that writes a Protocol.
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": r"note = E'\'' ; DROP TABLE orders ; --'" },
                }),
                vec!["`;`"],
            ),
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": r"note = e'\'' ; DROP TABLE orders ; --'" },
                }),
                vec!["`;`"],
            ),
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": "amount > 100 --\r; DROP TABLE orders" },
                }),
                vec!["`;`"],
            ),
            // A runnable, `;`-terminated prefix with an unparseable tail: a bare
            // word, and a `.` dot-command. DuckDB parses neither probe whole, so
            // the check counts each 0; `arc run` would still run the DROP. Both
            // are refused over MCP as from the terminal; round two recorded both.
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": "amount > 100; DROP TABLE orders; zzz" },
                }),
                vec!["`where`"],
            ),
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": "amount > 100; DROP TABLE orders;\n.print done" },
                }),
                vec!["`where`"],
            ),
            (
                json!({
                    "operation": "filter-rows", "on": "customers", "name": "big_orders",
                    "arguments": { "where": "amount > 100" },
                }),
                vec!["`customers`"],
            ),
            (
                json!({
                    "operation": "filter-rows", "on": "orders", "name": "big_orders",
                    "arguments": { "where": 100 },
                }),
                vec!["`where`", "string"],
            ),
        ];
        for (mut arguments, named) in cases {
            let protocol = Protocol::new();
            let before = protocol.files();
            // Named by `dir`, from a server started elsewhere.
            arguments["dir"] = json!(protocol.dir.to_str().unwrap());
            let result = call_operation_record(
                protocol.history.parent().unwrap(),
                &protocol.history,
                arguments.clone(),
            );
            assert_eq!(result["isError"], true, "{arguments} was not refused");
            for name in &named {
                assert!(
                    text(&result).contains(name),
                    "the refusal of {arguments} does not name {name}: {}",
                    text(&result)
                );
            }
            assert_eq!(
                protocol.files(),
                before,
                "{arguments}: the directory changed"
            );
        }
    }
}

/// Record `operation` as the step `out` on `on`, with `other` read when given and
/// each of `args` as `--arg`.
fn record_out(protocol: &Protocol, operation: &str, on: &str, other: Option<&str>, args: &[&str]) {
    let read = other.map(|table| format!("other={table}"));
    let mut line = vec![
        "operation",
        "record",
        operation,
        "--on",
        on,
        "--name",
        "out",
    ];
    if let Some(read) = &read {
        line.extend(["--read", read.as_str()]);
    }
    for arg in args {
        line.extend(["--arg", *arg]);
    }
    ok(
        &protocol.arc(&line),
        &format!("record {operation} {args:?}"),
    );
}

/// Everything a run that must fail printed, once it is known the step's table `out`
/// was not left behind.
fn failed_run(protocol: &Protocol, case: &str) -> String {
    let run = protocol.arc(&["run"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(!run.status.success(), "{case} must fail the run:\n{said}");
    let db = duckdb::Connection::open(protocol.dir.join("shop.duckdb")).unwrap();
    let left: i64 = db
        .query_row(
            "SELECT count(*) FROM duckdb_tables() WHERE table_name = 'out'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0, "{case} left a table behind");
    said
}

/// One value of the finished run's database.
fn answer<T: duckdb::types::FromSql>(protocol: &Protocol, sql: &str) -> T {
    duckdb::Connection::open(protocol.dir.join("shop.duckdb"))
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

#[test]
fn a_column_named_as_a_step_names_its_own_fails_the_run_and_can_be_renamed() {
    // The operation, its arguments and the name it adds a column under.
    let cases: &[(&str, &[&str], &str)] = &[
        ("number-rows", &["column=n"], "__arc_numbered"),
        ("number-rows", &["column=n"], "__ARC_Numbered"),
        (
            "derive-column",
            &["column=n", "expression=1"],
            "__arc_derived",
        ),
        (
            "window-column",
            &["column=n", "expression=sum(id)"],
            "__arc_derived",
        ),
        (
            "expand-rows",
            &["column=tags", "separator=,", "into=tag"],
            "__arc_expanded",
        ),
        (
            "sample-rows",
            &["percent=50", "split_column=part"],
            "__arc_split",
        ),
        (
            "cluster-values",
            &["column=tags", "into=grouped"],
            "__arc_clustered",
        ),
        (
            "encode-column",
            &["column=tags", "method=label", "into=code"],
            "__arc_encoded",
        ),
        (
            "encode-column",
            &["column=tags", "method=one_hot", "categories=a,b"],
            "__arc_enc_2",
        ),
        (
            "encode-column",
            &["column=tags", "method=one_hot", "include_null=true"],
            "__arc_null",
        ),
        (
            "encode-column",
            &["column=tags", "method=one_hot", "include_null=true"],
            "__arc_null_flag",
        ),
        (
            "encode-column",
            &["column=tags", "method=one_hot"],
            "__arc_key",
        ),
        ("unpivot-table", &["columns=tags"], "__arc_unpivot_name"),
        (
            "map-schema",
            &[
                "mapping=[{\"to\":\"label\",\"from\":\"tags\"}]",
                "keep_unmapped=true",
            ],
            "__arc_map_0",
        ),
        (
            "split-column",
            &["column=tags", "delimiter=,", "into=x,y"],
            "__arc_split_1",
        ),
    ];
    for (operation, args, internal) in cases {
        let protocol = protocol_with_tables(&[(
            "src",
            &format!(
                "CREATE OR REPLACE TABLE src AS SELECT * FROM (VALUES (1, 'a,b', 'kept'), (2, 'b', 'too')) t(id, tags, {internal});\n"
            ),
        )]);
        record_out(&protocol, operation, "src", None, args);
        assert_step_lineage(&protocol, "out", &["src"]);
        let said = failed_run(&protocol, &format!("{operation} on {internal}"));
        assert!(
            said.contains(&format!("column called {internal},")),
            "{operation} on {internal} does not name the column:\n{said}"
        );
    }

    // `rename-column` is how the clash is put right, so it takes such a column, even
    // beside the name DuckDB would suffix it to.
    let protocol = protocol_with_tables(&[(
        "src",
        "CREATE OR REPLACE TABLE src AS SELECT 'kept' AS __arc_numbered, 2 AS __arc_numbered_1;\n",
    )]);
    record_out(
        &protocol,
        "rename-column",
        "src",
        None,
        &["column=__arc_numbered", "to=note"],
    );
    ok(&protocol.arc(&["run"]), "arc run rename");
    assert_eq!(answer::<String>(&protocol, "SELECT note FROM out"), "kept");

    // A new name that holds a line break is checked as any other is.
    let broken = protocol_with_tables(&[(
        "src",
        "CREATE OR REPLACE TABLE src AS SELECT 'kept' AS __arc_numbered;\n",
    )]);
    record_out(&broken, "number-rows", "src", None, &["column=row\nnumber"]);
    let said = failed_run(&broken, "a new name holding a line break");
    assert!(said.contains("column called __arc_numbered,"), "{said}");

    // The suffixed name alone is no clash; before the plain one it still is.
    let numbered = |columns: &str| {
        let protocol = protocol_with_tables(&[(
            "src",
            &format!("CREATE OR REPLACE TABLE src AS SELECT {columns};\n"),
        )]);
        record_out(&protocol, "number-rows", "src", None, &["column=n"]);
        protocol
    };
    let suffixed = numbered("7 AS __arc_numbered_1");
    ok(&suffixed.arc(&["run"]), "arc run beside a suffixed name");
    assert_eq!(answer::<i64>(&suffixed, "SELECT n FROM out"), 1);
    failed_run(
        &numbered("7 AS __arc_numbered_1, 8 AS __arc_numbered"),
        "both names, the suffixed one first",
    );
}

#[test]
fn a_table_holding_a_column_a_step_adds_and_drops_fails_the_run_and_names_it() {
    // The operation, the table it is on, the other it reads, its arguments and the
    // working columns that no table named before the `:` may hold.
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "sample-rows",
            "",
            &["percent=50", "split_column=part"],
            &["src:__arc_rand", "src:__arc_rn", "src:__ARC_N"],
        ),
        (
            "sample-rows",
            "",
            &["percent=50", "split_column=part", "seed=1"],
            &["src:__arc_src", "src:__arc_rn", "src:__arc_n"],
        ),
        (
            "sample-rows",
            "",
            &["count=1", "stratify_by=tags"],
            &["src:__arc_rand"],
        ),
        (
            "sample-rows",
            "",
            &["count=1", "stratify_by=tags", "seed=1"],
            &["src:__arc_src"],
        ),
        (
            "find-outliers",
            "",
            &["column=id"],
            &["src:__arc_q1", "src:__arc_q3"],
        ),
        (
            "find-outliers",
            "",
            &["column=id", "method=zscore", "action=drop_outliers"],
            &["src:__arc_mu", "src:__arc_sd"],
        ),
        (
            "find-outliers",
            "",
            &[
                "column=id",
                "method=modified_zscore",
                "action=keep_outliers",
            ],
            &["src:__arc_med", "src:__arc_mad"],
        ),
        (
            "build-features",
            "",
            &["mode=bin", "column=id", "bin_strategy=width", "buckets=2"],
            &["src:__arc_min", "src:__arc_max"],
        ),
        (
            "build-features",
            "",
            &["mode=bin", "column=id", "buckets=2"],
            &["src:__arc_rn"],
        ),
        (
            "classify-neighbours",
            "train=second",
            &["features=id", "label_column=tags", "k=1"],
            &["src:__arc_rn"],
        ),
        (
            "cluster-rows",
            "",
            &["features=id", "clusters=2"],
            &["src:__arc_rn"],
        ),
        (
            "encode-column",
            "",
            &["column=tags", "method=one_hot", "include_null=true"],
            &[
                "src:__arc_row_id",
                "src:__arc_key",
                "src:__arc_present",
                "src:__arc_null_flag",
            ],
        ),
        ("promote-headers", "", &["mode=promote"], &["src:__arc_rn"]),
        (
            "transpose-table",
            "",
            &["value_type=VARCHAR"],
            &["src:__arc_header"],
        ),
        (
            "tokenise-text",
            "",
            &["column=tags", "mode=tokens", "tokenizer=whitespace"],
            &["src:__arc_tokens"],
        ),
        (
            "tokenise-text",
            "",
            &["column=tags", "mode=ngrams", "tokenizer=whitespace"],
            &["src:__arc_raw_tokens", "src:__arc_tokens"],
        ),
        (
            "join-range",
            "other=second",
            &["mode=asof", "on=id", "direction=nearest"],
            &["src:__arc_win_rid", "second:__arc_rid"],
        ),
        (
            "join-range",
            "other=second",
            &["mode=asof", "on=id", "tolerance=1"],
            &["src:__arc_win_rid", "second:__arc_rid"],
        ),
        (
            "join-fuzzy",
            "other=second",
            &["left_column=tags", "threshold=0.5", "best_only=true"],
            &["src:__arc_lid", "second:__arc_rid"],
        ),
        (
            "join-fuzzy",
            "other=second",
            &[
                "left_column=tags",
                "threshold=0.5",
                "best_only=true",
                "score_column=score",
            ],
            &["src:__arc_lid", "second:__arc_rid"],
        ),
        (
            "compare-tables",
            "other=second",
            &["keys=id"],
            &["src:__arc_src", "second:__arc_src"],
        ),
        (
            "compare-tables",
            "other=second",
            &["keys=id", "mode=summary"],
            &["second:__arc_src"],
        ),
        (
            "compare-tables",
            "other=second",
            &["keys=id", "columns=__arc_present"],
            &["src:__arc_present"],
        ),
    ];
    let made = |table: &str, holder: &str, column: &str| {
        let extra = if table == holder { column } else { "note" };
        format!(
            "CREATE OR REPLACE TABLE {table} AS SELECT * FROM (VALUES (1, 'a b', 'kept'), (2, 'b', 'too')) t(id, tags, {extra});\n"
        )
    };
    for (operation, read, args, clashes) in cases {
        // With no such column the step runs, so it is the clash that fails it below.
        for clash in std::iter::once(&"").chain(*clashes) {
            let (holder, column) = clash.split_once(':').unwrap_or_default();
            let (src, second) = (made("src", holder, column), made("second", holder, column));
            let mut tables = vec![("src", src.as_str())];
            if !read.is_empty() {
                tables.push(("second", second.as_str()));
            }
            let protocol = protocol_with_tables(&tables);
            let mut line = vec![
                "operation",
                "record",
                operation,
                "--on",
                "src",
                "--name",
                "out",
            ];
            if !read.is_empty() {
                line.extend(["--read", read]);
            }
            for arg in *args {
                line.extend(["--arg", arg]);
            }
            let case = format!("{operation} {args:?} on {clash:?}");
            ok(&protocol.arc(&line), &format!("record {case}"));
            if clash.is_empty() {
                ok(&protocol.arc(&["run"]), &format!("run {case}"));
                continue;
            }
            let said = failed_run(&protocol, &case);
            assert!(
                said.contains(&format!(
                    "the table {holder} already has a column called {column},"
                )),
                "{case} does not name the column:\n{said}"
            );
        }
    }
}

#[test]
fn a_working_column_only_the_other_table_would_clash_on_is_kept() {
    let table = |name: &str, column: &str| {
        format!("CREATE OR REPLACE TABLE {name} AS SELECT 1 AS id, 'kept' AS {column};\n")
    };
    let protocol = protocol_with_tables(&[
        ("src", &table("src", "__arc_rid")),
        ("second", &table("second", "note")),
    ]);
    record_out(
        &protocol,
        "join-range",
        "src",
        Some("second"),
        &["mode=asof", "on=id", "direction=nearest"],
    );
    assert_step_lineage(&protocol, "out", &["src", "second"]);
    ok(&protocol.arc(&["run"]), "arc run join-range");
    assert_eq!(
        answer::<String>(
            &protocol,
            "SELECT concat_ws(' ', id, __arc_rid, second_note) FROM out"
        ),
        "1 kept kept"
    );
}

#[test]
fn compare_tables_reads_its_own_columns_where_both_tables_have_ones_of_those_names() {
    let table = |name: &str, rows: &str| {
        format!(
            "CREATE OR REPLACE TABLE {name} AS SELECT *, NULL::INTEGER AS __arc_present, NULL::INTEGER AS __arc_row FROM (VALUES {rows}) t(id, v);\n"
        )
    };
    let protocol = protocol_with_tables(&[
        ("src", &table("src", "(1, 'a'), (2, 'b'), (3, 'c')")),
        ("second", &table("second", "(1, 'a'), (2, 'x'), (4, 'd')")),
    ]);
    record_out(
        &protocol,
        "compare-tables",
        "src",
        Some("second"),
        &["keys=id", "include_same=true"],
    );
    ok(&protocol.arc(&["run"]), "arc run compare-tables");
    assert_eq!(
        answer::<String>(
            &protocol,
            "SELECT string_agg(id || ' ' || status, '; ' ORDER BY id) FROM out"
        ),
        "1 same; 2 changed; 3 removed; 4 added"
    );
}

#[test]
fn merge_history_refuses_a_null_effective_date_for_a_row_it_would_write() {
    let dim = (
        "dim",
        "CREATE OR REPLACE TABLE dim AS SELECT * FROM (VALUES (1, 'Leeds', DATE '2025-01-01', NULL::DATE), (2, 'York', DATE '2025-01-01', NULL)) t(id, city, valid_from, valid_to);\n",
    );
    let args = [
        "mode=history",
        "keys=id",
        "columns=city",
        "effective_at=(SELECT max(day) FROM days WHERE days.id = __arc_source.id)",
    ];
    let inc = (
        "inc",
        "CREATE OR REPLACE TABLE inc AS SELECT * FROM (VALUES (1, 'Bath'), (2, 'York'), (NULL, 'Ely')) t(id, city);\n",
    );
    let days = |id: i32| {
        format!("CREATE OR REPLACE TABLE days AS SELECT {id} AS id, DATE '2026-03-01' AS day;\n")
    };

    // The changed row, 1, has no date.
    let undated = protocol_with_tables(&[dim, inc, ("days", &days(2))]);
    record_out(&undated, "merge-tables", "dim", Some("inc"), &args);
    let said = failed_run(&undated, "a NULL effective date");
    assert!(said.contains("effective_at is NULL"), "{said}");

    // The unchanged row, 2, and the row with no key have none, and neither is written.
    let dated = protocol_with_tables(&[dim, inc, ("days", &days(1))]);
    record_out(&dated, "merge-tables", "dim", Some("inc"), &args);
    ok(&dated.arc(&["run"]), "arc run dated history");
    assert_eq!(
        answer::<String>(
            &dated,
            "SELECT string_agg(concat_ws(' ', id, city, valid_from, valid_to), '; ' ORDER BY id, valid_from) FROM out"
        ),
        "1 Leeds 2025-01-01 2026-03-01; 1 Bath 2026-03-01; 2 York 2025-01-01"
    );
}

#[test]
fn merge_sync_flag_ignores_the_flag_of_a_row_with_no_key() {
    let protocol = protocol_with_tables(&[
        (
            "t",
            "CREATE OR REPLACE TABLE t AS SELECT 1 AS id, 'a' AS v;\n",
        ),
        (
            "s",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM (VALUES (1, 'U', 'b'), (NULL, NULL, 'x'), (NULL, 'Z', 'y')) p(id, flag, v);\n",
        ),
    ]);
    record_out(
        &protocol,
        "merge-tables",
        "t",
        Some("s"),
        &["mode=sync_flag", "keys=id", "flag_column=flag"],
    );
    ok(&protocol.arc(&["run"]), "arc run sync_flag");
    assert_eq!(
        answer::<String>(&protocol, "SELECT string_agg(id || v, ';') FROM out"),
        "1b"
    );

    // A keyed row with no flag is still refused.
    let unflagged = protocol_with_tables(&[
        (
            "t",
            "CREATE OR REPLACE TABLE t AS SELECT 1 AS id, 'a' AS v;\n",
        ),
        (
            "s",
            "CREATE OR REPLACE TABLE s AS SELECT 1 AS id, NULL::VARCHAR AS flag, 'b' AS v;\n",
        ),
    ]);
    record_out(
        &unflagged,
        "merge-tables",
        "t",
        Some("s"),
        &["mode=sync_flag", "keys=id", "flag_column=flag"],
    );
    let said = failed_run(&unflagged, "a keyed row with no flag");
    assert!(said.contains("unknown sync flag value"), "{said}");
}

#[test]
fn an_empty_half_open_interval_overlaps_nothing_on_either_side() {
    let protocol = protocol_with_tables(&[
        (
            "a",
            "CREATE OR REPLACE TABLE a AS SELECT * FROM (VALUES (1, 5, 5), (2, 4, 6)) t(id, s, e);\n",
        ),
        (
            "b",
            "CREATE OR REPLACE TABLE b AS SELECT * FROM (VALUES (10, 1, 10), (20, 5, 5)) t(id, rs, re);\n",
        ),
    ]);
    record_out(
        &protocol,
        "join-range",
        "a",
        Some("b"),
        &[
            "mode=overlap",
            "on=s",
            "end_column=e",
            "range_start=rs",
            "range_end=re",
            "bounds=half_open",
            "kind=left",
        ],
    );
    ok(&protocol.arc(&["run"]), "arc run overlap");
    assert_eq!(
        answer::<String>(
            &protocol,
            "SELECT string_agg(id || ':' || coalesce(b_id::VARCHAR, 'none'), ' ' ORDER BY id, b_id) FROM out"
        ),
        "1:none 2:10"
    );
}

#[test]
fn join_positional_runs_orders_that_end_in_a_comment() {
    let protocol = protocol_with_tables(&[
        (
            "a",
            "CREATE OR REPLACE TABLE a AS SELECT * FROM (VALUES (2), (1)) t(id);\n",
        ),
        (
            "b",
            "CREATE OR REPLACE TABLE b AS SELECT * FROM (VALUES ('x'), ('y')) t(v);\n",
        ),
    ]);
    record_out(
        &protocol,
        "join-positional",
        "a",
        Some("b"),
        &[
            "order_by=id -- oldest first",
            "other_order_by=v DESC -- newest first",
        ],
    );
    ok(&protocol.arc(&["run"]), "arc run positional");
    assert_eq!(
        answer::<String>(
            &protocol,
            "SELECT string_agg(id || b_v, ' ' ORDER BY id) FROM out"
        ),
        "1y 2x"
    );
}
