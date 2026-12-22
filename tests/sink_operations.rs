//! The four file-writing operations, `write-file`, `write-delimited`, `write-json`
//! and `write-columnar`, through the real `arc` binary: each is recorded, run, and
//! what it wrote is read back and compared with the table it was written from.
//!
//! The tests of the formats DuckDB carries itself need a DuckDB 2.x CLI on PATH, as
//! any `arc run` does. Those of the formats an extension writes carry `#[ignore]`,
//! need DuckDB 2.0.1 and the network to install the extensions, and run in ci.yml's
//! DuckDB 2.0.1 step.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use arcform::spec::{OperationRequest, OutputKind, operation_model};
use serde_json::{Value, json};

mod common;
use common::{arc_run, arc_run_raw, step_outcome, strip_ansi};

/// Text that needs quoting, a missing value, and a date, a timestamp and a boolean.
/// Every type here is one that every format below writes.
const ORDERS: &str = "CREATE OR REPLACE TABLE orders AS\n\
    SELECT * FROM (VALUES\n\
    (1::BIGINT, 'north, \"far\"', 1.5::DOUBLE, DATE '2026-01-02', TIMESTAMP '2026-01-02 03:04:05', true),\n\
    (2, NULL, NULL, NULL, NULL, NULL),\n\
    (3, 'café''s', 175.25, DATE '2026-02-03', TIMESTAMP '2026-02-03 00:00:00', false))\n\
    AS t(id, region, amount, day, seen, paid);\n";

struct Protocol {
    root: tempfile::TempDir,
}

impl Protocol {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("models")).unwrap();
        std::fs::write(
            root.path().join("arcform.yaml"),
            "name: sinks\nengine: duckdb\ndb: sinks.duckdb\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n",
        )
        .unwrap();
        let protocol = Protocol { root };
        protocol.write("models/01_orders.sql", ORDERS);
        protocol
    }

    fn dir(&self) -> &Path {
        self.root.path()
    }

    fn write(&self, rel: &str, text: &str) {
        std::fs::write(self.dir().join(rel), text).unwrap();
    }

    fn text(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    fn arc(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(self.dir())
            .env("ARCFORM_HISTORY_DIR", self.dir().join(".history"))
            .args(args)
            .output()
            .expect("spawn arc")
    }

    fn try_record(&self, operation: &str, step: &str, arguments: &Value) -> Output {
        let mut args = vec![
            "operation".to_string(),
            "record".into(),
            operation.into(),
            "--on".into(),
            "orders".into(),
            "--name".into(),
            step.into(),
            "--json".into(),
        ];
        for (key, value) in arguments.as_object().unwrap() {
            args.push("--arg".into());
            args.push(match value {
                Value::String(text) => format!("{key}={text}"),
                other => format!("{key}={other}"),
            });
        }
        self.arc(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    /// Record the step and return what `arc operation record --json` prints.
    fn record(&self, operation: &str, step: &str, arguments: Value) -> Value {
        let out = self.try_record(operation, step, &arguments);
        assert!(
            out.status.success(),
            "{operation} {arguments}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("record --json prints JSON")
    }

    fn refusal(&self, operation: &str, arguments: Value) -> String {
        let out = self.try_record(operation, "refused", &arguments);
        assert!(
            !out.status.success(),
            "{operation} {arguments} was recorded"
        );
        strip_ansi(&String::from_utf8_lossy(&out.stderr))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn run(&self) -> String {
        arc_run(self.dir())
    }

    /// Run and return everything printed by a run that must fail.
    fn failing_run(&self) -> String {
        let (code, stdout, stderr) = arc_run_raw(self.dir());
        assert_ne!(code, Some(0), "the run succeeded");
        strip_ansi(&format!("{stdout}{stderr}"))
    }

    /// Rows of `sql`, as DuckDB prints them in CSV with no header.
    fn query(&self, sql: &str) -> String {
        let out = Command::new("duckdb")
            .current_dir(self.dir())
            .args(["-no-init", "-csv", "-noheader", ":memory:", "-c", sql])
            .output()
            .expect("spawn duckdb");
        assert!(
            out.status.success(),
            "{sql}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Assert that `reader` gives back every row of `orders`, column for column,
    /// under `names`.
    fn assert_reads_back(&self, load: &str, reader: &str, names: &str) {
        let table = ORDERS
            .trim_start_matches("CREATE OR REPLACE TABLE orders AS\n")
            .trim_end()
            .trim_end_matches(';');
        let differing = self.query(&format!(
            "{load} WITH wrote AS ({table}), back AS (SELECT {names} FROM {reader}) \
             SELECT (SELECT count(*) FROM back), \
             (SELECT count(*) FROM (FROM wrote EXCEPT ALL FROM back)), \
             (SELECT count(*) FROM (FROM back EXCEPT ALL FROM wrote))"
        ));
        assert_eq!(differing, "3,0,0", "{reader} does not give the table back");
    }
}

const NAMES: &str = "id, region, amount, day, seen, paid";

#[test]
fn write_file_writes_the_format_its_ending_names() {
    let protocol = Protocol::new();
    let csv = |delim: &str| format!("header = true, delim = '{delim}'");
    let cases = [
        ("out/a.csv", format!("read_csv('out/a.csv', {})", csv(","))),
        (
            "out/a.tsv",
            format!("read_csv('out/a.tsv', {})", csv("\\t")),
        ),
        (
            "out/A.CSV.GZ",
            format!(
                "read_csv('out/A.CSV.GZ', compression = 'gzip', {})",
                csv(",")
            ),
        ),
        (
            "out/a.json",
            "read_json('out/a.json', format = 'array')".to_string(),
        ),
        (
            "out/a.ndjson",
            "read_json('out/a.ndjson', format = 'newline_delimited')".to_string(),
        ),
        (
            "out/a.jsonl.zst",
            "read_json('out/a.jsonl.zst', format = 'newline_delimited')".to_string(),
        ),
        ("out/a.parquet", "read_parquet('out/a.parquet')".to_string()),
    ];
    for (i, (path, _)) in cases.iter().enumerate() {
        let recorded = protocol.record("write-file", &format!("w{i}"), json!({ "path": path }));
        assert_eq!(recorded["notes"], json!([]), "{path}");
    }
    let first = protocol.run();
    let again = protocol.run();
    for (i, (_, reader)) in cases.iter().enumerate() {
        assert_eq!(step_outcome(&first, &format!("w{i}")), "ran");
        assert_eq!(step_outcome(&again, &format!("w{i}")), "skip: hash_clean");
        protocol.assert_reads_back("", reader, NAMES);
    }
    assert!(protocol.text("out/a.tsv").starts_with("id\tregion\t"));
    assert!(protocol.text("out/a.json").starts_with('['));
}

/// DuckDB writes comma-separated text to each of these by name alone.
#[test]
fn write_file_refuses_an_ending_it_does_not_know() {
    let protocol = Protocol::new();
    for path in [
        "a.orc",
        "a.arrow",
        "a.avro",
        "a.parquet.gz",
        "a",
        "a.b/c",
        ".gz",
    ] {
        let why = protocol.refusal("write-file", json!({ "path": path }));
        assert!(
            why.contains("picks the format from the file's ending"),
            "{path}: {why}"
        );
    }
}

#[test]
fn write_delimited_writes_each_option_and_reads_back() {
    let protocol = Protocol::new();
    protocol.record(
        "write-delimited",
        "piped",
        json!({
            "path": "out/it's piped.txt", "delimiter": "|", "quote": "'", "null_text": "NA",
            "quote_all": true, "date_format": "%d/%m/%Y", "timestamp_format": "%Y%m%dT%H%M%S",
        }),
    );
    protocol.record(
        "write-delimited",
        "bare",
        json!({ "path": "out/bare.tsv", "header": false }),
    );
    protocol.record(
        "write-delimited",
        "zipped",
        json!({ "path": "out/z.csv", "compression": "gzip" }),
    );
    protocol.run();
    assert_eq!(
        protocol.text("out/it's piped.txt"),
        "'id'|'region'|'amount'|'day'|'seen'|'paid'\n\
         '1'|'north, \"far\"'|'1.5'|'02/01/2026'|'20260102T030405'|'true'\n\
         '2'|NA|NA|NA|NA|NA\n\
         '3'|'café''s'|'175.25'|'03/02/2026'|'20260203T000000'|'false'\n"
    );
    assert!(protocol.text("out/bare.tsv").starts_with("1\t"));
    protocol.assert_reads_back(
        "",
        "read_csv('out/z.csv', compression = 'gzip', header = true)",
        NAMES,
    );
}

#[test]
fn write_delimited_pads_a_fixed_width_file_and_fails_on_a_value_too_long() {
    let protocol = Protocol::new();
    let fields = |width: u32| {
        json!([
            { "column": "id", "width": 4, "align": "right" },
            { "column": "region", "width": width },
            { "column": "paid", "width": 5 },
        ])
    };
    protocol.record(
        "write-delimited",
        "wide",
        json!({ "path": "out/w.txt", "mode": "fixed_width", "fields": fields(13) }),
    );
    protocol.run();
    assert_eq!(
        protocol.text("out/w.txt"),
        "   1north, \"far\" true \n   2                  \n   3café's       false\n"
    );

    protocol.record(
        "write-delimited",
        "narrow",
        json!({ "path": "out/n.txt", "mode": "fixed_width", "fields": fields(5) }),
    );
    let printed = protocol.failing_run();
    assert!(printed.contains("longer than its width of 5"), "{printed}");

    protocol.write(
        "models/01_orders.sql",
        &ORDERS.replace("'café''s'", "E'a\\nb'"),
    );
    let printed = protocol.failing_run();
    assert!(printed.contains("holds a line break"), "{printed}");
}

#[test]
fn write_json_writes_each_layout() {
    let protocol = Protocol::new();
    protocol.record("write-json", "listed", json!({ "path": "out/a.json" }));
    protocol.record(
        "write-json",
        "lined",
        json!({ "path": "out/b.json", "layout": "lines" }),
    );
    protocol.record("write-json", "by_ending", json!({ "path": "out/c.ndjson" }));
    protocol.record(
        "write-json",
        "dated",
        json!({ "path": "out/d.json", "date_format": "%Y" }),
    );
    protocol.run();
    let array: Value = serde_json::from_str(&protocol.text("out/a.json")).expect("one JSON array");
    assert_eq!(array.as_array().unwrap().len(), 3);
    assert_eq!(array[1]["region"], Value::Null);
    for path in ["out/b.json", "out/c.ndjson"] {
        assert_eq!(protocol.text(path).lines().count(), 3, "{path}");
        protocol.assert_reads_back(
            "",
            &format!("read_json('{path}', format = 'newline_delimited')"),
            NAMES,
        );
    }
    assert!(protocol.text("out/d.json").contains("\"day\":\"2026\""));
}

/// Each argument that could not be written as asked is refused when it is recorded.
#[test]
fn what_cannot_be_written_as_asked_is_refused() {
    let protocol = Protocol::new();
    for (operation, arguments, why) in [
        (
            "write-delimited",
            json!({ "path": "a.csv", "delimiter": "" }),
            "one to four bytes",
        ),
        (
            "write-delimited",
            json!({ "path": "a.csv", "delimiter": "|", "quote": "|" }),
            "part of the `delimiter`",
        ),
        (
            "write-delimited",
            json!({ "path": "a.csv", "delimiter": "\"" }),
            "part of the `delimiter`",
        ),
        (
            "write-delimited",
            json!({ "path": "a.csv", "quote": "" }),
            "one single-byte character",
        ),
        (
            "write-delimited",
            json!({ "path": "a.csv", "fields": [{ "column": "id", "width": 2 }] }),
            "takes no `fields`",
        ),
        (
            "write-delimited",
            json!({ "path": "a.txt", "mode": "fixed_width" }),
            "needs the argument `fields`",
        ),
        (
            "write-delimited",
            json!({ "path": "a", "partition_by": ["id", "ID"] }),
            "twice",
        ),
        (
            "write-json",
            json!({ "path": "s3://b/parts", "partition_by": ["id"] }),
            "to a local folder",
        ),
        (
            "write-columnar",
            json!({ "path": "s3://b/t", "format": "iceberg" }),
            "to a local folder",
        ),
        (
            "write-columnar",
            json!({ "path": "s3://b/t", "format": "delta" }),
            "to a local folder",
        ),
        (
            "write-columnar",
            json!({ "path": "https://x/t.orc", "format": "orc" }),
            "writes a local file",
        ),
        (
            "write-columnar",
            json!({ "path": "~/t", "format": "delta" }),
            "does not read `~`",
        ),
        (
            "write-columnar",
            json!({ "path": "t", "format": "iceberg", "partition_by": ["id"] }),
            "takes no `partition_by`",
        ),
        (
            "write-columnar",
            json!({ "path": "t.parquet", "format": "parquet" }),
            "avro",
        ),
    ] {
        let printed = protocol.refusal(operation, arguments.clone());
        assert!(printed.contains(why), "{operation} {arguments}: {printed}");
    }
}

fn partition_names(protocol: &Protocol, folder: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(protocol.dir().join(folder))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A partitioned export runs again when its table changes, leaving no partition
/// behind, and a failed run leaves the last good export in place.
#[test]
fn a_partitioned_export_is_replaced_when_its_table_changes() {
    let protocol = Protocol::new();
    protocol.record(
        "write-delimited",
        "parts",
        json!({ "path": "out/parts", "partition_by": ["id"] }),
    );
    protocol.record(
        "write-json",
        "jparts",
        json!({ "path": "out/jparts/", "partition_by": ["paid", "id"] }),
    );
    let first = protocol.run();
    assert!(!first.contains("Deprecated"), "{first}");
    assert_eq!(
        partition_names(&protocol, "out/parts"),
        ["id=1", "id=2", "id=3"]
    );
    let again = protocol.run();
    assert_eq!(step_outcome(&again, "parts"), "skip: hash_clean");
    assert_eq!(step_outcome(&again, "jparts"), "skip: hash_clean");

    protocol.write(
        "models/01_orders.sql",
        &ORDERS.replace("(3, 'café'", "(4, 'café'"),
    );
    let changed = protocol.run();
    assert_eq!(step_outcome(&changed, "parts"), "ran");
    assert_eq!(
        partition_names(&protocol, "out/parts"),
        ["id=1", "id=2", "id=4"]
    );
    assert_eq!(partition_names(&protocol, "out"), ["jparts", "parts"]);

    protocol.write(
        "models/01_orders.sql",
        "CREATE OR REPLACE TABLE orders AS SELECT 1 AS other, true AS paid;\n",
    );
    protocol.failing_run();
    assert_eq!(
        partition_names(&protocol, "out/parts"),
        ["id=1", "id=2", "id=4"]
    );
    protocol.write("models/01_orders.sql", ORDERS);
    protocol.run();
    assert_eq!(
        partition_names(&protocol, "out/parts"),
        ["id=1", "id=2", "id=3"]
    );
}

#[test]
fn a_folder_holding_other_files_is_left_alone() {
    let protocol = Protocol::new();
    protocol.record(
        "write-delimited",
        "parts",
        json!({ "path": "out/parts", "partition_by": ["id"] }),
    );
    protocol.run();
    protocol.write("out/parts/mine.txt", "keep");
    let printed = protocol.failing_run();
    let printed = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        printed.contains("has changed since step 'parts' wrote it"),
        "{printed}"
    );
    assert_eq!(protocol.text("out/parts/mine.txt"), "keep");
    assert!(protocol.dir().join("out/parts/id=1").is_dir());
    std::fs::remove_dir_all(protocol.dir().join("out/parts")).unwrap();
    assert_eq!(step_outcome(&protocol.run(), "parts"), "ran");
}

/// A copy of the Protocol does not carry `build/`, where arc records which folders its
/// steps wrote, so it must not carry those folders either.
#[test]
fn a_protocol_whose_export_has_been_written_still_runs_in_a_copy() {
    let root = tempfile::tempdir().unwrap();
    let protocol = Protocol::new();
    protocol.record(
        "write-delimited",
        "parts",
        json!({ "path": "out/parts", "partition_by": ["id"] }),
    );
    protocol.record("write-file", "whole", json!({ "path": "build/whole.csv" }));
    let manifest = protocol.text("arcform.yaml");
    protocol.write(
        "arcform.yaml",
        &format!("{}\noutputs:\n  - build/whole.csv\n", manifest.trim_end()),
    );
    protocol.run();

    protocol.write(
        "tests.yaml",
        "- name: three orders\n  risk: an order is lost\n  checks:\n    - SELECT 1 FROM orders HAVING count(*) <> 3\n",
    );
    let tested = protocol.arc(&["test"]);
    let printed = strip_ansi(&String::from_utf8_lossy(
        &[tested.stdout, tested.stderr].concat(),
    ));
    assert!(tested.status.success(), "{printed}");
    assert!(printed.contains("Passed three orders"), "{printed}");

    let parent = root.path();
    std::fs::write(
        parent.join("arcform.yaml"),
        format!(
            "name: parent\nengine: duckdb\nsteps:\n  - name: child\n    op: run_protocol@1\n    with:\n      protocol: ../{}\n      outputs:\n        build/whole.csv: build/child.csv\n",
            protocol.dir().file_name().unwrap().display()
        ),
    )
    .unwrap();
    assert_eq!(step_outcome(&arc_run(parent), "child"), "ran");
    assert!(parent.join("build/child.csv").is_file());

    // Writing the export again when the child is run by itself changes no authored file.
    std::fs::remove_dir_all(protocol.dir().join("out/parts")).unwrap();
    assert_eq!(step_outcome(&arc_run(parent), "child"), "skip: hash_clean");
    protocol.run();
    assert_eq!(step_outcome(&arc_run(parent), "child"), "skip: hash_clean");
    assert_eq!(
        partition_names(&protocol, "out/parts"),
        ["id=1", "id=2", "id=3"]
    );
}

/// With its step gone, nothing in a copy would write the folder again, so the copy
/// carries it for the step that still reads it.
#[test]
fn an_export_whose_step_was_removed_is_still_copied() {
    let protocol = Protocol::new();
    protocol.record(
        "write-delimited",
        "parts",
        json!({ "path": "out/parts", "partition_by": ["id"] }),
    );
    protocol.run();
    protocol.write(
        "arcform.yaml",
        "name: sinks\nengine: duckdb\ndb: sinks.duckdb\nsteps:\n  - name: reread\n    sql: models/reread.sql\n",
    );
    protocol.write(
        "models/reread.sql",
        "CREATE OR REPLACE TABLE reread AS SELECT * FROM read_csv('out/parts/**/*.csv');\n",
    );
    protocol.write(
        "tests.yaml",
        "- name: rereads\n  risk: an order is lost\n  checks:\n    - SELECT 1 FROM reread HAVING count(*) <> 3\n",
    );
    let tested = protocol.arc(&["test"]);
    let printed = strip_ansi(&String::from_utf8_lossy(
        &[tested.stdout, tested.stderr].concat(),
    ));
    assert!(printed.contains("Passed rereads"), "{printed}");
}

/// What each operation declares it writes, and that its preview gives the rows it
/// writes and touches no disk.
#[test]
fn each_operation_declares_its_output_and_previews_its_rows() {
    let protocol = Protocol::new();
    let model = |operation: &str, arguments: Value| {
        operation_model(&OperationRequest {
            long_name: operation,
            on: Some("orders"),
            reads: &serde_json::Map::new(),
            name: "out",
            arguments: arguments.as_object().unwrap(),
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
        })
        .unwrap_or_else(|e| panic!("{operation} {arguments}: {e}"))
    };
    for (operation, arguments, kind) in [
        ("write-file", json!({ "path": "p.csv" }), OutputKind::File),
        (
            "write-file",
            json!({ "path": "s3://b/p.parquet" }),
            OutputKind::Url,
        ),
        (
            "write-delimited",
            json!({ "path": "p.txt" }),
            OutputKind::File,
        ),
        (
            "write-delimited",
            json!({ "path": "https://x/p.csv" }),
            OutputKind::Url,
        ),
        (
            "write-delimited",
            json!({ "path": "p", "partition_by": ["id"] }),
            OutputKind::Directory,
        ),
        ("write-json", json!({ "path": "p.json" }), OutputKind::File),
        (
            "write-json",
            json!({ "path": "p", "partition_by": ["id"] }),
            OutputKind::Directory,
        ),
        (
            "write-columnar",
            json!({ "path": "p.avro", "format": "avro" }),
            OutputKind::File,
        ),
        (
            "write-columnar",
            json!({ "path": "s3://b/p.avro", "format": "avro" }),
            OutputKind::Url,
        ),
        (
            "write-columnar",
            json!({ "path": "p.orc", "format": "orc" }),
            OutputKind::File,
        ),
        (
            "write-columnar",
            json!({ "path": "p", "format": "iceberg" }),
            OutputKind::Directory,
        ),
        (
            "write-columnar",
            json!({ "path": "p", "format": "delta" }),
            OutputKind::Directory,
        ),
    ] {
        let model = model(operation, arguments.clone());
        assert_eq!(model.outputs.len(), 1, "{operation} {arguments}");
        assert_eq!(model.outputs[0].path, arguments["path"].as_str().unwrap());
        assert_eq!(model.outputs[0].kind, kind, "{operation} {arguments}");
        let preview = model.preview_sql.expect("a preview query");
        let rows = protocol.query(&format!(
            "{ORDERS} SELECT count(*), any_value(id) IS NOT NULL FROM ({preview})"
        ));
        assert_eq!(rows, "3,true", "{operation} {arguments}: {preview}");
    }
    let fixed = model(
        "write-delimited",
        json!({
            "path": "p.txt", "mode": "fixed_width",
            "fields": [{ "column": "id", "width": 3, "align": "right" }, { "column": "paid", "width": 5 }],
        }),
    );
    let lines = protocol.query(&format!(
        "{ORDERS} SELECT replace(line, ' ', '.') FROM ({})",
        fixed.preview_sql.expect("a preview query")
    ));
    assert_eq!(lines, "..1true.\n..2.....\n..3false");
    let mut left: Vec<_> = std::fs::read_dir(protocol.dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["arcform.yaml", "models"],
        "a preview wrote something"
    );
}

fn ensure_extensions() {
    static READY: OnceLock<()> = OnceLock::new();
    READY.get_or_init(|| {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .args([
                "extensions",
                "ensure",
                "--ext",
                "avro",
                "--ext",
                "orc",
                "--ext",
                "iceberg",
                "--ext",
                "delta",
            ])
            .output()
            .expect("spawn arc extensions ensure");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    });
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's build job runs it"]
fn live_write_columnar_writes_avro_and_orc_files_that_read_back() {
    ensure_extensions();
    let protocol = Protocol::new();
    let avro = protocol.record(
        "write-columnar",
        "a",
        json!({ "path": "out/a.avro", "format": "avro" }),
    );
    assert_eq!(avro["extensions"], json!(["avro"]));
    assert_eq!(avro["notes"], json!([]));
    let orc = protocol.record(
        "write-columnar",
        "o",
        json!({ "path": "out/a.orc", "format": "orc" }),
    );
    assert_eq!(orc["extensions"], json!(["orc"]));
    assert!(
        orc["notes"][0].as_str().unwrap().contains("column_0"),
        "{orc}"
    );
    protocol.run();
    protocol.assert_reads_back("LOAD avro;", "read_avro('out/a.avro')", NAMES);
    // The values survive in order; the names do not. When this fails because the
    // extension has begun to keep names, drop the operation's note and description.
    let described = protocol.query(
        "LOAD orc; SELECT string_agg(column_name, ',') FROM (DESCRIBE FROM read_orc('out/a.orc'))",
    );
    assert_eq!(
        described,
        "\"column_0,column_1,column_2,column_3,column_4,column_5\""
    );
    protocol.assert_reads_back(
        "LOAD orc;",
        "read_orc('out/a.orc')",
        "column_0, column_1, column_2, column_3, column_4::TIMESTAMP, column_5",
    );
    assert_eq!(step_outcome(&protocol.run(), "o"), "skip: hash_clean");
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's build job runs it"]
fn live_write_columnar_replaces_its_iceberg_and_delta_tables() {
    ensure_extensions();
    let protocol = Protocol::new();
    protocol.record(
        "write-columnar",
        "ice",
        json!({ "path": "out/ice", "format": "iceberg" }),
    );
    protocol.record(
        "write-columnar",
        "del",
        json!({ "path": "out/del", "format": "delta" }),
    );
    protocol.record(
        "write-columnar",
        "dparts",
        json!({ "path": "out/dparts", "format": "delta", "partition_by": ["id"] }),
    );
    let tables: [(&str, &str, PathBuf); 3] = [
        ("ice", "LOAD iceberg;", "iceberg_scan('out/ice')".into()),
        ("del", "LOAD delta;", "delta_scan('out/del')".into()),
        ("dparts", "LOAD delta;", "delta_scan('out/dparts')".into()),
    ];
    protocol.run();
    let again = protocol.run();
    for (step, load, reader) in &tables {
        assert_eq!(step_outcome(&again, step), "skip: hash_clean");
        // Delta and Iceberg keep a timestamp as an instant or in microseconds; the
        // value is what is compared.
        protocol.assert_reads_back(load, reader.to_str().unwrap(), NAMES);
    }

    protocol.write(
        "models/01_orders.sql",
        &ORDERS.replace("(2, NULL, NULL, NULL, NULL, NULL),\n", ""),
    );
    let changed = protocol.run();
    for (step, load, reader) in &tables {
        assert_eq!(step_outcome(&changed, step), "ran");
        let count = protocol.query(&format!("{load} SELECT count(*) FROM {}", reader.display()));
        assert_eq!(count, "2", "{step} holds the new rows alone");
    }
}
