//! End-to-end integration tests for the four local acquisition and DDL
//! catalogue operations:
//!
//!   1. `read-delimited` (`acquire.file.delimited`)
//!   2. `list-files` (`acquire.filesystem`)
//!   3. `generate-rows` (`acquire.generate`)
//!   4. `manage-ddl` (`control.ddl`)
//!
//! Each operation is recorded through the real `arc` binary, verified with
//! `arc operation read` (`as_recorded: true`), executed against DuckDB via
//! `arc run`, and inspected for exact schema, rows, indexes, notes and
//! refusals.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

const EMPTY_MANIFEST: &str = "\
name: acquire_ddl
engine: duckdb
db: work.duckdb

steps: []
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("work");
        let history = root.path().join("history");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("arcform.yaml"), EMPTY_MANIFEST).unwrap();
        Protocol {
            _root: root,
            dir,
            history,
        }
    }

    fn write_file(&self, rel: &str, bytes: &[u8]) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn arc(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args)
            .output()
            .expect("spawn arc")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(
            out.status.success(),
            "arc {args:?} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("stdout is UTF-8")
    }

    fn refuse(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(
            !out.status.success(),
            "arc {args:?} unexpectedly succeeded:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stderr).expect("stderr is UTF-8")
    }

    fn read_op(&self, step: &str) -> Value {
        let stdout = self.ok(&["operation", "read", step]);
        serde_json::from_str(&stdout).expect("operation read json")
    }

    fn db(&self) -> duckdb::Connection {
        duckdb::Connection::open(self.dir.join("work.duckdb")).expect("open work.duckdb")
    }

    fn columns_with_types(&self, table: &str) -> Vec<(String, String)> {
        let db = self.db();
        db.prepare(
            "SELECT column_name, data_type FROM information_schema.columns \
             WHERE table_name = ? ORDER BY ordinal_position",
        )
        .unwrap()
        .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }
}

// ------------------------------------------------------------ read-delimited

#[test]
fn read_delimited_handles_explicit_delimiter_skip_nulls_and_columns() {
    let p = Protocol::new();
    p.write_file(
        "data/raw.txt",
        b"# preamble line 1\n# preamble line 2\nid;code;amount\n1;007;120.50\n2;012;NA\n3;099;-\n",
    );

    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "orders_typed",
        "--arg",
        "path=data/raw.txt",
        "--arg",
        "delimiter=;",
        "--arg",
        "header=true",
        "--arg",
        "skip=2",
        "--arg",
        "null_values=NA,-",
        "--arg",
        r#"columns=[{"name":"id","type":"INTEGER"},{"name":"code","type":"VARCHAR"},{"name":"amount","type":"DECIMAL(8, 2)"}]"#,
    ]);

    let read = p.read_op("orders_typed");
    assert_eq!(read["as_recorded"], true);
    assert_eq!(read["operation"], "read-delimited");
    assert_eq!(read["arguments"]["skip"], 2);

    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "orders_text",
        "--arg",
        "path=data/raw.txt",
        "--arg",
        "delimiter=;",
        "--arg",
        "header=true",
        "--arg",
        "skip=2",
        "--arg",
        "all_varchar=true",
    ]);

    p.ok(&["run"]);

    assert_eq!(
        p.columns_with_types("orders_typed"),
        vec![
            ("id".to_string(), "INTEGER".to_string()),
            ("code".to_string(), "VARCHAR".to_string()),
            ("amount".to_string(), "DECIMAL(8,2)".to_string()),
        ]
    );
    let db = p.db();
    let rows: Vec<(i32, String, Option<f64>)> = db
        .prepare("SELECT id, code, amount::DOUBLE FROM orders_typed ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            (1, "007".to_string(), Some(120.5)),
            (2, "012".to_string(), None),
            (3, "099".to_string(), None),
        ]
    );

    let text_types = p.columns_with_types("orders_text");
    assert!(text_types.iter().all(|(_, ty)| ty == "VARCHAR"));
}

#[test]
fn read_delimited_handles_fixed_width_with_skip_crlf_and_empty_file() {
    let p = Protocol::new();
    p.write_file(
        "data/fixed.txt",
        b"HEADER LINE TO SKIP\r\n001Alice Ng     120.50\r\n   \t  \r\n002Bob Okafor         \r\n     \r\n",
    );
    p.write_file("data/empty.txt", b"");
    p.write_file("data/newline_only.txt", b"\n");

    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "fixed_orders",
        "--arg",
        "path=data/fixed.txt",
        "--arg",
        "mode=fixed_width",
        "--arg",
        "skip=1",
        "--arg",
        r#"fields=[{"name":"id","start":1,"width":3,"type":"INTEGER"},{"name":"customer","start":4,"width":12},{"name":"raw_tag","start":4,"width":5,"trim":false},{"name":"amount","start":16,"width":7,"type":"DECIMAL(8, 2)"},{"name":"amount_untrimmed","start":16,"width":7,"type":"DECIMAL(8, 2)","trim":false},{"name":"padded_code","start":4,"width":12,"type":"VARCHAR","trim":false}]"#,
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "fixed_empty",
        "--arg",
        "path=data/empty.txt",
        "--arg",
        "mode=fixed_width",
        "--arg",
        r#"fields=[{"name":"id","start":1,"width":3,"type":"INTEGER"}]"#,
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "fixed_newline_only",
        "--arg",
        "path=data/newline_only.txt",
        "--arg",
        "mode=fixed_width",
        "--arg",
        r#"fields=[{"name":"id","start":1,"width":3,"type":"INTEGER"}]"#,
    ]);

    p.ok(&["run"]);

    #[derive(Debug, PartialEq)]
    struct FixedRow {
        id: i32,
        customer: String,
        raw_tag: String,
        amount: Option<f64>,
        amount_untrimmed: Option<f64>,
        padded_code: String,
    }
    let db = p.db();
    let rows: Vec<FixedRow> = db
        .prepare(
            "SELECT id, customer, raw_tag, amount::DOUBLE, amount_untrimmed::DOUBLE, padded_code \
             FROM fixed_orders ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok(FixedRow {
                id: r.get(0)?,
                customer: r.get(1)?,
                raw_tag: r.get(2)?,
                amount: r.get(3)?,
                amount_untrimmed: r.get(4)?,
                padded_code: r.get(5)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            FixedRow {
                id: 1,
                customer: "Alice Ng".to_string(),
                raw_tag: "Alice".to_string(),
                amount: Some(120.5),
                amount_untrimmed: Some(120.5),
                padded_code: "Alice Ng    ".to_string(),
            },
            FixedRow {
                id: 2,
                customer: "Bob Okafor".to_string(),
                raw_tag: "Bob O".to_string(),
                amount: None,
                amount_untrimmed: None,
                padded_code: "Bob Okafor  ".to_string(),
            },
        ]
    );
    let empty_count: i64 = db
        .query_row("SELECT count(*) FROM fixed_empty", [], |r| r.get(0))
        .unwrap();
    assert_eq!(empty_count, 0);
    let newline_count: i64 = db
        .query_row("SELECT count(*) FROM fixed_newline_only", [], |r| r.get(0))
        .unwrap();
    assert_eq!(newline_count, 0);
}

#[test]
fn read_delimited_emits_notes_and_refuses_invalid_arguments() {
    let p = Protocol::new();
    let out = p.arc(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "outside_csv",
        "--arg",
        "path=../elsewhere/data.csv",
    ]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("outside the Protocol's folder"),
        "expected outside-folder note, got:\n{stderr}"
    );

    assert!(
        p.refuse(&[
            "operation",
            "record",
            "read-delimited",
            "--name",
            "bad1",
            "--arg",
            "path=a.csv",
            "--arg",
            "delimiter=",
        ])
        .contains("cannot be empty")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "read-delimited",
            "--name",
            "bad2",
            "--arg",
            "path=a.csv",
            "--arg",
            "quote=\"\"",
        ])
        .contains("single-byte")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "read-delimited",
            "--name",
            "bad3",
            "--arg",
            "path=a.csv",
            "--arg",
            "all_varchar=true",
            "--arg",
            r#"columns=[{"name":"id","type":"INTEGER"}]"#,
        ])
        .contains("all_varchar")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "read-delimited",
            "--name",
            "bad4",
            "--arg",
            "path=a.txt",
            "--arg",
            "mode=fixed_width",
        ])
        .contains("`fields`")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "read-delimited",
            "--name",
            "bad5",
            "--arg",
            "path=a.txt",
            "--arg",
            "mode=fixed_width",
            "--arg",
            "delimiter=,",
            "--arg",
            r#"fields=[{"name":"id","start":1,"width":3}]"#,
        ])
        .contains("takes no `delimiter`")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "read-delimited",
            "--name",
            "bad6",
            "--on",
            "some_table",
            "--arg",
            "path=a.csv",
        ])
        .contains("reads no table")
    );
}

// ------------------------------------------------------------ list-files

#[test]
fn list_files_returns_metadata_filters_by_size_and_includes_content() {
    let p = Protocol::new();
    p.write_file("inbox/a.csv", b"1,2\n"); // 4 bytes
    p.write_file("inbox/b.csv", b"1,2,3,4,5,6,7,8\n"); // 16 bytes
    p.write_file("inbox/sub/c.csv", b"hello world\n"); // 12 bytes
    p.write_file("inbox/ignore.txt", b"not csv\n");

    p.ok(&[
        "operation",
        "record",
        "list-files",
        "--name",
        "all_csvs",
        "--arg",
        "path=inbox/**/*.csv",
    ]);
    p.ok(&[
        "operation",
        "record",
        "list-files",
        "--name",
        "medium_csvs",
        "--arg",
        "path=inbox/**/*.csv",
        "--arg",
        "min_size=10",
        "--arg",
        "max_size=14",
        "--arg",
        "include_content=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "list-files",
        "--name",
        "no_matches",
        "--arg",
        "path=inbox/*.parquet",
    ]);

    let read = p.read_op("all_csvs");
    assert_eq!(read["as_recorded"], true);
    assert_eq!(read["operation"], "list-files");

    p.ok(&["run"]);

    let db = p.db();
    let rows: Vec<(String, i64)> = db
        .prepare("SELECT filename, size FROM all_csvs ORDER BY filename")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            ("inbox/a.csv".to_string(), 4),
            ("inbox/b.csv".to_string(), 16),
            ("inbox/sub/c.csv".to_string(), 12),
        ]
    );
    let cols = p.columns_with_types("all_csvs");
    assert_eq!(cols[0].0, "filename");
    assert_eq!(cols[1].0, "size");
    assert_eq!(cols[2].0, "last_modified");

    let filtered: Vec<(String, Vec<u8>)> = db
        .prepare("SELECT filename, content FROM medium_csvs")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        filtered,
        vec![("inbox/sub/c.csv".to_string(), b"hello world\n".to_vec())]
    );

    let empty_count: i64 = db
        .query_row("SELECT count(*) FROM no_matches", [], |r| r.get(0))
        .unwrap();
    assert_eq!(empty_count, 0);

    assert!(
        p.refuse(&[
            "operation",
            "record",
            "list-files",
            "--name",
            "bad_bounds",
            "--arg",
            "path=inbox/*.csv",
            "--arg",
            "min_size=100",
            "--arg",
            "max_size=50",
        ])
        .contains("cannot be greater than")
    );
}

// ------------------------------------------------------------ generate-rows

#[test]
fn generate_rows_supports_series_dates_repeat_and_values() {
    let p = Protocol::new();

    // 1. series (inclusive and exclusive)
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "seq_up",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=10",
        "--arg",
        "step=3",
        "--arg",
        "column=n",
    ]);
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "seq_excl",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=10",
        "--arg",
        "step=3",
        "--arg",
        "inclusive=false",
    ]);

    // 2. dates (DATE spine and TIMESTAMP hourly spine)
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "day_spine",
        "--arg",
        "mode=dates",
        "--arg",
        "start_date=2026-01-01",
        "--arg",
        "end_date=2026-01-04",
        "--arg",
        "interval=1 day",
        "--arg",
        "column=day",
    ]);
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "hour_spine",
        "--arg",
        "mode=dates",
        "--arg",
        "start_date=2026-01-01 22:00:00",
        "--arg",
        "end_date=2026-01-02 01:00:00",
        "--arg",
        "interval=1 hour",
        "--arg",
        "column=ts",
    ]);

    // 3. repeat (seeded random + expressions spanning >1 DuckDB row group, plus zero rows)
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "sim_a",
        "--arg",
        "mode=repeat",
        "--arg",
        "count=150000",
        "--arg",
        "seed=0.42",
        "--arg",
        r#"columns=[{"name":"id","expression":"row_number","type":"INTEGER"},{"name":"u","expression":"random()"},{"name":"note","type":"VARCHAR"}]"#,
    ]);
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "sim_b",
        "--arg",
        "mode=repeat",
        "--arg",
        "count=150000",
        "--arg",
        "seed=0.42",
        "--arg",
        r#"columns=[{"name":"id","expression":"row_number","type":"INTEGER"},{"name":"u","expression":"random()"},{"name":"note","type":"VARCHAR"}]"#,
    ]);
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "repeat_zero",
        "--arg",
        "mode=repeat",
        "--arg",
        "count=0",
    ]);

    // 4. values (inline typed rows and empty typed table)
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "typed_rows",
        "--arg",
        "mode=values",
        "--arg",
        r#"columns=[{"name":"id","type":"INTEGER"},{"name":"name","type":"VARCHAR"},{"name":"zip","type":"VARCHAR"},{"name":"joined","type":"DATE"},{"name":"score","type":"DECIMAL(5, 2)"},{"name":"note"}]"#,
        "--arg",
        r#"rows=[{"id":1,"name":"Ann","zip":2000,"joined":"2026-01-05","score":9.5},{"id":2,"name":"Bo","zip":"007"},{"id":3,"name":"Cy","zip":"SW1A","joined":"2026-03-09","score":7.25}]"#,
    ]);
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "empty_typed",
        "--arg",
        "mode=values",
        "--arg",
        r#"columns=[{"name":"id","type":"INTEGER"},{"name":"label"}]"#,
    ]);

    let read = p.read_op("typed_rows");
    assert_eq!(read["as_recorded"], true);
    assert_eq!(read["operation"], "generate-rows");

    p.ok(&["run"]);

    let db = p.db();
    let up: Vec<i64> = db
        .prepare("SELECT n FROM seq_up ORDER BY n")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(up, vec![1, 4, 7, 10]);

    let excl: Vec<i64> = db
        .prepare("SELECT value FROM seq_excl ORDER BY value")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(excl, vec![1, 4, 7]);

    assert_eq!(
        p.columns_with_types("day_spine"),
        vec![("day".to_string(), "DATE".to_string())]
    );
    let days: Vec<String> = db
        .prepare("SELECT day::VARCHAR FROM day_spine ORDER BY day")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        days,
        vec!["2026-01-01", "2026-01-02", "2026-01-03", "2026-01-04"]
    );

    assert_eq!(
        p.columns_with_types("hour_spine"),
        vec![("ts".to_string(), "TIMESTAMP".to_string())]
    );
    let hour_count: i64 = db
        .query_row("SELECT count(*) FROM hour_spine", [], |r| r.get(0))
        .unwrap();
    assert_eq!(hour_count, 4);

    let matching_seeded: i64 = db
        .query_row(
            "SELECT count(*) FROM sim_a a JOIN sim_b b USING (id) WHERE a.u = b.u AND a.note IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(matching_seeded, 150_000);

    let zero_count: i64 = db
        .query_row("SELECT count(*) FROM repeat_zero", [], |r| r.get(0))
        .unwrap();
    assert_eq!(zero_count, 0);

    assert_eq!(
        p.columns_with_types("typed_rows"),
        vec![
            ("id".to_string(), "INTEGER".to_string()),
            ("name".to_string(), "VARCHAR".to_string()),
            ("zip".to_string(), "VARCHAR".to_string()),
            ("joined".to_string(), "DATE".to_string()),
            ("score".to_string(), "DECIMAL(5,2)".to_string()),
            ("note".to_string(), "VARCHAR".to_string()),
        ]
    );
    let zips: Vec<String> = db
        .prepare("SELECT zip FROM typed_rows ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(zips, vec!["2000", "007", "SW1A"]);
    let (row_count, score_sum): (i64, f64) = db
        .query_row(
            "SELECT count(*), sum(score)::DOUBLE FROM typed_rows",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row_count, 3);
    assert!((score_sum - 16.75).abs() < 1e-9);

    assert_eq!(
        p.columns_with_types("empty_typed"),
        vec![
            ("id".to_string(), "INTEGER".to_string()),
            ("label".to_string(), "VARCHAR".to_string()),
        ]
    );
    let empty_typed_count: i64 = db
        .query_row("SELECT count(*) FROM empty_typed", [], |r| r.get(0))
        .unwrap();
    assert_eq!(empty_typed_count, 0);
}

#[test]
fn generate_rows_refuses_bad_arguments_and_injections() {
    let p = Protocol::new();
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "generate-rows",
            "--name",
            "bad_step",
            "--arg",
            "mode=series",
            "--arg",
            "start=1",
            "--arg",
            "stop=5",
            "--arg",
            "step=0",
        ])
        .contains("cannot be 0")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "generate-rows",
            "--name",
            "bad_date",
            "--arg",
            "mode=dates",
            "--arg",
            "start_date=2026-02-30",
            "--arg",
            "end_date=2026-03-01",
        ])
        .contains("not a valid calendar date")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "generate-rows",
            "--name",
            "bad_interval",
            "--arg",
            "mode=dates",
            "--arg",
            "start_date=2026-01-01",
            "--arg",
            "end_date=2026-01-05",
            "--arg",
            "interval=0 days",
        ])
        .contains("cannot be zero")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "generate-rows",
            "--name",
            "unknown_row_key",
            "--arg",
            "mode=values",
            "--arg",
            r#"columns=[{"name":"id","type":"INTEGER"}]"#,
            "--arg",
            r#"rows=[{"id":1,"bogus":"x"}]"#,
        ])
        .contains("unknown column `bogus`")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "generate-rows",
            "--name",
            "nested_row_val",
            "--arg",
            "mode=values",
            "--arg",
            r#"columns=[{"name":"id","type":"INTEGER"}]"#,
            "--arg",
            r#"rows=[{"id":[1,2]}]"#,
        ])
        .contains("scalar value")
    );
}

// ------------------------------------------------------------ manage-ddl

#[test]
fn manage_ddl_executes_table_view_alter_index_truncate_and_drop_lifecycle() {
    let p = Protocol::new();

    // 1. create_table
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "people",
        "--arg",
        "action=create_table",
        "--arg",
        r#"columns=[{"name":"id","type":"INTEGER","not_null":true},{"name":"email","type":"VARCHAR","unique":true},{"name":"city","type":"VARCHAR","default":"'London'"}]"#,
        "--arg",
        "primary_key=id",
    ]);

    // 2. alter_table: add_column, set_not_null, drop_not_null, alter_column_type, rename_column, drop_column
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "add_score",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=people",
        "--arg",
        "alter_action=add_column",
        "--arg",
        "column=score",
        "--arg",
        "column_type=DOUBLE",
        "--arg",
        "default=0.0",
        "--arg",
        "if_not_exists=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "retype_score",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=people",
        "--arg",
        "alter_action=alter_column_type",
        "--arg",
        "column=score",
        "--arg",
        "column_type=DECIMAL(8, 2)",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "rename_score",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=people",
        "--arg",
        "alter_action=rename_column",
        "--arg",
        "column=score",
        "--arg",
        "new_name=rating",
    ]);

    // 3. create_view
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "london_people",
        "--arg",
        "action=create_view",
        "--arg",
        "source=people",
        "--arg",
        "select=id,email,rating",
        "--arg",
        "where=city = 'London'",
    ]);

    // 4. create_index
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "idx_people_city",
        "--arg",
        "action=create_index",
        "--arg",
        "target=people",
        "--arg",
        "index_name=idx_city",
        "--arg",
        "index_columns=city",
        "--arg",
        "if_not_exists=true",
    ]);

    let read = p.read_op("people");
    assert_eq!(read["as_recorded"], true);
    assert_eq!(read["operation"], "manage-ddl");

    p.ok(&["run"]);

    assert_eq!(
        p.columns_with_types("people"),
        vec![
            ("id".to_string(), "INTEGER".to_string()),
            ("email".to_string(), "VARCHAR".to_string()),
            ("city".to_string(), "VARCHAR".to_string()),
            ("rating".to_string(), "DECIMAL(8,2)".to_string()),
        ]
    );
    let db = p.db();
    let indexes: Vec<String> = db
        .prepare("SELECT index_name FROM duckdb_indexes() ORDER BY index_name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(indexes, vec!["idx_city"]);

    let view_cols: Vec<String> = db
        .prepare(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'london_people' ORDER BY ordinal_position",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(view_cols, vec!["id", "email", "rating"]);
    drop(db);

    // 5. Seed a second table, truncate it, drop index, drop view, drop table
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "scratch",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=3",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "empty_scratch",
        "--arg",
        "action=truncate_table",
        "--arg",
        "target=scratch",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_city_idx",
        "--arg",
        "action=drop_index",
        "--arg",
        "index_name=idx_city",
        "--arg",
        "if_exists=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_london_view",
        "--arg",
        "action=drop_view",
        "--arg",
        "target=london_people",
        "--arg",
        "if_exists=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_people_table",
        "--arg",
        "action=drop_table",
        "--arg",
        "target=people",
        "--arg",
        "if_exists=true",
        "--arg",
        "cascade=true",
    ]);

    p.ok(&["run"]);

    let db = p.db();
    let scratch_rows: i64 = db
        .query_row("SELECT count(*) FROM scratch", [], |r| r.get(0))
        .unwrap();
    assert_eq!(scratch_rows, 0);
    let remaining_indexes: i64 = db
        .query_row("SELECT count(*) FROM duckdb_indexes()", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining_indexes, 0);
    let people_exists: i64 = db
        .query_row(
            "SELECT count(*) FROM duckdb_tables() WHERE table_name = 'people'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(people_exists, 0);
    let view_exists: i64 = db
        .query_row(
            "SELECT count(*) FROM duckdb_views() WHERE view_name = 'london_people'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(view_exists, 0);
}

#[test]
fn manage_ddl_covers_remaining_alter_actions_unique_index_and_custom_target() {
    let p = Protocol::new();

    // Custom target + if_not_exists on create_table
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "setup_items",
        "--arg",
        "action=create_table",
        "--arg",
        "target=items",
        "--arg",
        "if_not_exists=true",
        "--arg",
        r#"columns=[{"name":"id","type":"INTEGER"},{"name":"sku","type":"VARCHAR"},{"name":"qty","type":"INTEGER"}]"#,
    ]);
    // add_primary_key, set_not_null, drop_not_null, set_default, drop_default, drop_column, unique index, rename_table
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "pk_items",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=add_primary_key",
        "--arg",
        "primary_key=id",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "nn_sku",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=set_not_null",
        "--arg",
        "column=sku",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_nn_sku",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=drop_not_null",
        "--arg",
        "column=sku",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "def_qty",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=set_default",
        "--arg",
        "column=qty",
        "--arg",
        "default=1",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_def_qty",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=drop_default",
        "--arg",
        "column=qty",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_qty",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=drop_column",
        "--arg",
        "column=qty",
        "--arg",
        "if_exists=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "ux_items_sku",
        "--arg",
        "action=create_index",
        "--arg",
        "target=items",
        "--arg",
        "index_name=ux_sku",
        "--arg",
        "index_columns=sku",
        "--arg",
        "unique=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_ux_items_sku",
        "--arg",
        "action=drop_index",
        "--arg",
        "target=items",
        "--arg",
        "index_name=ux_sku",
        "--arg",
        "if_exists=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "rename_items",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=rename_table",
        "--arg",
        "new_name=catalogue_items",
    ]);
    // Downstream steps can immediately target the renamed table at record time.
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "empty_catalogue_items",
        "--arg",
        "action=truncate_table",
        "--arg",
        "target=catalogue_items",
    ]);
    p.ok(&[
        "operation",
        "record",
        "filter-rows",
        "--on",
        "catalogue_items",
        "--name",
        "active_catalogue_items",
        "--arg",
        "where=id > 0",
    ]);

    let run_out = p.arc(&["run"]);
    assert!(
        run_out.status.success(),
        "arc run failed:\n{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        !stderr.contains("warning:"),
        "expected no unread-statement warnings during DDL run, got:\n{stderr}"
    );
    assert_eq!(
        p.columns_with_types("catalogue_items"),
        vec![
            ("id".to_string(), "INTEGER".to_string()),
            ("sku".to_string(), "VARCHAR".to_string()),
        ]
    );
    assert_eq!(
        p.columns_with_types("active_catalogue_items"),
        vec![
            ("id".to_string(), "INTEGER".to_string()),
            ("sku".to_string(), "VARCHAR".to_string()),
        ]
    );

    // Re-running with --force exercises transactional DROP IF EXISTS + RENAME TO idempotency.
    let rerun_out = p.arc(&["run", "--force"]);
    assert!(
        rerun_out.status.success(),
        "second arc run --force failed:\n{}",
        String::from_utf8_lossy(&rerun_out.stderr)
    );
    assert_eq!(
        p.columns_with_types("catalogue_items"),
        vec![
            ("id".to_string(), "INTEGER".to_string()),
            ("sku".to_string(), "VARCHAR".to_string()),
        ]
    );
}

#[test]
fn manage_ddl_steps_rerun_when_upstream_table_rebuilds() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "scratch",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=3",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "add_note",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=scratch",
        "--arg",
        "alter_action=add_column",
        "--arg",
        "column=note",
        "--arg",
        "column_type=VARCHAR",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "idx_scratch",
        "--arg",
        "action=create_index",
        "--arg",
        "target=scratch",
        "--arg",
        "index_name=idx_scratch_val",
        "--arg",
        "index_columns=value",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "idx_scratch_drop_me",
        "--arg",
        "action=create_index",
        "--arg",
        "target=scratch",
        "--arg",
        "index_name=idx_temp",
        "--arg",
        "index_columns=note",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_idx_temp",
        "--arg",
        "action=drop_index",
        "--arg",
        "target=scratch",
        "--arg",
        "index_name=idx_temp",
        "--arg",
        "if_exists=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "empty_scratch",
        "--arg",
        "action=truncate_table",
        "--arg",
        "target=scratch",
    ]);

    p.ok(&["run"]);

    // Edit the upstream generate-rows SQL so `scratch` becomes stale and rebuilds with 5 rows.
    let scratch_sql = p.dir.join("models/01_scratch.sql");
    let updated = std::fs::read_to_string(&scratch_sql)
        .unwrap()
        .replace("generate_series(1, 3, 1)", "generate_series(1, 5, 1)");
    std::fs::write(&scratch_sql, updated).unwrap();

    // Run without --force: alter_table, create_index, drop_index and truncate_table must all re-run.
    p.ok(&["run"]);

    assert_eq!(
        p.columns_with_types("scratch"),
        vec![
            ("value".to_string(), "BIGINT".to_string()),
            ("note".to_string(), "VARCHAR".to_string()),
        ]
    );
    let db = p.db();
    let count: i64 = db
        .query_row("SELECT count(*) FROM scratch", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        count, 0,
        "truncate_table must re-run after scratch rebuilds"
    );
    let indexes: Vec<String> = db
        .prepare("SELECT index_name FROM duckdb_indexes() ORDER BY index_name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        indexes,
        vec!["idx_scratch_val"],
        "create_index must re-run after scratch rebuilds"
    );
}

#[test]
fn earlier_in_place_update_does_not_rerun_later_non_idempotent_alter() {
    let p = Protocol::new();
    p.write_file("data/rates.csv", b"mult\n2\n");

    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "orders",
        "--arg",
        "mode=values",
        "--arg",
        r#"columns=[{"name":"id","type":"INTEGER"},{"name":"amount","type":"DOUBLE"}]"#,
        "--arg",
        r#"rows=[{"id":1,"amount":10.0}]"#,
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "rates",
        "--arg",
        "path=data/rates.csv",
        "--arg",
        "header=true",
    ]);
    // Add an in-place UPDATE step on `orders` reading `rates`.
    p.write_file(
        "models/03_reprice.sql",
        b"UPDATE orders SET amount = amount * (SELECT mult FROM rates LIMIT 1);\n",
    );
    let manifest_path = p.dir.join("arcform.yaml");
    let mut yaml = std::fs::read_to_string(&manifest_path).unwrap();
    yaml.push_str("  - name: reprice\n    sql: models/03_reprice.sql\n");
    std::fs::write(&manifest_path, yaml).unwrap();

    // Non-idempotent ADD COLUMN (no `if_not_exists`), CREATE INDEX (no `if_not_exists`),
    // and target-linked DROP INDEX (no `if_exists`): all three would fail if re-run when
    // `orders` was only updated in place rather than rebuilt.
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "add_flag",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=orders",
        "--arg",
        "alter_action=add_column",
        "--arg",
        "column=flag",
        "--arg",
        "column_type=VARCHAR",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "idx_orders",
        "--arg",
        "action=create_index",
        "--arg",
        "target=orders",
        "--arg",
        "index_name=idx_orders_id",
        "--arg",
        "index_columns=id",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "drop_idx_orders",
        "--arg",
        "action=drop_index",
        "--arg",
        "target=orders",
        "--arg",
        "index_name=idx_orders_id",
    ]);

    p.ok(&["run"]);

    // Update the rates file: `rates` and `reprice` re-run, while `orders`, `add_flag`,
    // `idx_orders` and `drop_idx_orders` all stay skipped.
    p.write_file("data/rates.csv", b"mult\n3\n");
    let out = p.ok(&["run"]);
    for skipped in ["add_flag", "idx_orders", "drop_idx_orders"] {
        assert!(
            out.lines()
                .any(|l| l.contains("Skipped") && l.contains(skipped)),
            "expected {skipped} to stay skipped when only an in-place UPDATE re-ran:\n{out}"
        );
    }
    let db = p.db();
    let amount: f64 = db
        .query_row("SELECT amount FROM orders WHERE id = 1", [], |r| r.get(0))
        .unwrap();
    assert!((amount - 60.0).abs() < 1e-9);
}

#[test]
fn manage_ddl_rename_table_refuses_to_drop_untracked_existing_table() {
    let p = Protocol::new();
    // Seed work.duckdb with an untracked table that no SQL step produces.
    {
        let db = p.db();
        db.execute_batch("CREATE TABLE archive AS SELECT 999 AS kept;")
            .unwrap();
    }
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "items",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=2",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "rename_items",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=rename_table",
        "--arg",
        "new_name=archive",
    ]);

    let err = p.refuse(&["run"]);
    assert!(
        err.contains("archive") && err.contains("already exists"),
        "expected refusal protecting untracked archive table:\n{err}"
    );

    let db = p.db();
    let kept: i64 = db
        .query_row("SELECT kept FROM archive", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 999, "untracked archive table must remain intact");
    let items_count: i64 = db
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        items_count, 2,
        "source table must remain intact on rollback"
    );
}

#[test]
fn manage_ddl_rename_table_preserves_comments_and_reruns_with_user_comment() {
    let p = Protocol::new();
    p.write_file("data/items.csv", b"id,label\n1,alpha\n2,beta\n");
    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "items",
        "--arg",
        "path=data/items.csv",
        "--arg",
        "header=true",
    ]);
    // Set an upstream table comment on `items` before renaming.
    p.write_file(
        "models/02_comment_items.sql",
        b"COMMENT ON TABLE items IS 'Source items table';\n",
    );
    let manifest_path = p.dir.join("arcform.yaml");
    let mut yaml = std::fs::read_to_string(&manifest_path).unwrap();
    yaml.push_str("  - name: comment_items\n    sql: models/02_comment_items.sql\n");
    std::fs::write(&manifest_path, yaml).unwrap();

    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "rename_items",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=rename_table",
        "--arg",
        "new_name=catalogue_items",
    ]);

    p.ok(&["run"]);

    // First run preserves the upstream comment on the renamed table.
    {
        let db = p.db();
        let comment: Option<String> = db
            .query_row(
                "SELECT comment FROM duckdb_tables() WHERE table_name = 'catalogue_items'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(comment.as_deref(), Some("Source items table"));
        // Overwrite with a user-set comment on the renamed table.
        db.execute_batch("COMMENT ON TABLE catalogue_items IS 'Published catalogue';")
            .unwrap();
    }

    // Simulate an intervening failed attempt of `rename_items` while `items` is already
    // renamed away: `compute_staleness` pulls `items` (the creator of `target`) into
    // `stale` so the next `arc run` automatically rebuilds `items` and recovers via
    // `last_success_sql_hash` even though `catalogue_items` carries a user-set comment.
    {
        let db = p.db();
        db.execute_batch(
            "UPDATE _arcform_state SET status = 'failed' WHERE step_name = 'rename_items';",
        )
        .unwrap();
    }
    p.ok(&["run"]);
    {
        let db = p.db();
        let recovered: i64 = db
            .query_row("SELECT count(*) FROM catalogue_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(recovered, 2);
    }

    // Editing `rename_items` to a new destination (`catalogue_v2`) while `items` is
    // already renamed away must also rebuild `items` automatically instead of failing
    // with missing `items`.
    let rename_meta = p.read_op("rename_items");
    let rename_sql_path = p.dir.join(rename_meta["model"].as_str().unwrap());
    let rename_sql = std::fs::read_to_string(&rename_sql_path).unwrap();
    let updated_sql = rename_sql.replace("catalogue_items", "catalogue_v2");
    std::fs::write(&rename_sql_path, updated_sql).unwrap();
    p.ok(&["run"]);
    {
        let db = p.db();
        let count: i64 = db
            .query_row("SELECT count(*) FROM catalogue_v2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    // Rebuilding `items` via new source data re-runs `rename_items` onto `catalogue_v2`.
    p.write_file("data/items.csv", b"id,label\n1,alpha\n2,beta\n3,gamma\n");
    p.ok(&["run"]);

    let db = p.db();
    let count: i64 = db
        .query_row("SELECT count(*) FROM catalogue_v2", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 3);
}

#[test]
fn manage_ddl_rename_table_rebuilds_propagated_creator_after_edit() {
    let p = Protocol::new();
    // Step 1: a command step with no preconditions that runs on every run and
    // rewrites identical bytes to `data/fetched.csv`.
    let manifest_path = p.dir.join("arcform.yaml");
    std::fs::write(
        &manifest_path,
        "\
name: acquire_ddl
engine: duckdb
db: work.duckdb

steps:
  - name: fetch_items
    command: mkdir -p data && printf 'id,label\\n1,alpha\\n2,beta\\n' > data/fetched.csv
    produces:
      - data/fetched.csv
",
    )
    .unwrap();
    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "items",
        "--arg",
        "path=data/fetched.csv",
        "--arg",
        "header=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "rename_items",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=rename_table",
        "--arg",
        "new_name=catalogue_items",
    ]);

    p.ok(&["run"]);

    // With no edits, `fetch_items` runs again and writes identical bytes; both
    // `items` and `rename_items` must stay skipped via `upstream_unchanged`
    // (Phase 2b must not pull `items` for a provisionally stale rename step).
    let second = p.ok(&["run"]);
    for skipped in ["items", "rename_items"] {
        assert!(
            second
                .lines()
                .any(|l| l.contains("Skipped") && l.contains(skipped)),
            "expected {skipped} to stay skipped when fetched bytes are unchanged:\n{second}"
        );
    }

    // Edit `new_name` to `catalogue_v2`: `fetch_items` writes identical bytes, so
    // `items` would otherwise be skipped via `upstream_unchanged` (propagated only).
    // Because `rename_items` is now directly stale, Phase 2b must force `items` to
    // rebuild so `rename_items` succeeds.
    let rename_meta = p.read_op("rename_items");
    let rename_sql_path = p.dir.join(rename_meta["model"].as_str().unwrap());
    let rename_sql = std::fs::read_to_string(&rename_sql_path).unwrap();
    std::fs::write(
        &rename_sql_path,
        rename_sql.replace("catalogue_items", "catalogue_v2"),
    )
    .unwrap();

    p.ok(&["run"]);

    let db = p.db();
    let count: i64 = db
        .query_row("SELECT count(*) FROM catalogue_v2", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn manage_ddl_rename_table_first_run_does_not_rebuild_existing_if_not_exists_creator() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "items",
        "--arg",
        "action=create_table",
        "--arg",
        r#"columns=[{"name":"id","type":"INTEGER"}]"#,
        "--arg",
        "if_not_exists=true",
    ]);
    p.write_file(
        "models/02_seed_items.sql",
        b"INSERT INTO items VALUES (1), (2);\n",
    );
    let manifest_path = p.dir.join("arcform.yaml");
    let mut yaml = std::fs::read_to_string(&manifest_path).unwrap();
    yaml.push_str("  - name: seed_items\n    sql: models/02_seed_items.sql\n");
    std::fs::write(&manifest_path, yaml).unwrap();

    p.ok(&["run"]);

    // Now append a brand-new `rename_table` step that has never succeeded:
    // Phase 2b must NOT pull `items` into `stale` (which would re-run `seed_items`
    // and duplicate rows into the still-existing `items` table).
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "rename_items",
        "--arg",
        "action=alter_table",
        "--arg",
        "target=items",
        "--arg",
        "alter_action=rename_table",
        "--arg",
        "new_name=catalogue_items",
    ]);

    let out = p.ok(&["run"]);
    for skipped in ["items", "seed_items"] {
        assert!(
            out.lines()
                .any(|l| l.contains("Skipped") && l.contains(skipped)),
            "expected {skipped} to stay skipped on first run of a newly added rename step:\n{out}"
        );
    }

    let db = p.db();
    let count: i64 = db
        .query_row("SELECT count(*) FROM catalogue_items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2, "rows must not be duplicated when adding a rename");
}

#[test]
fn read_delimited_supports_unquoted_ragged_and_ignore_errors_options() {
    let p = Protocol::new();
    p.write_file("data/ragged.psv", b"a|b\n1|2|3\n");
    p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "ragged",
        "--arg",
        "path=data/ragged.psv",
        "--arg",
        "delimiter=|",
        "--arg",
        "header=false",
        "--arg",
        "quote=",
        "--arg",
        "escape=",
        "--arg",
        "null_padding=true",
        "--arg",
        "ignore_errors=true",
    ]);
    p.ok(&["run"]);

    let db = p.db();
    let count: i64 = db
        .query_row("SELECT count(*) FROM ragged", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn generate_rows_supports_descending_series_and_dates() {
    let p = Protocol::new();
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "seq_down",
        "--arg",
        "mode=series",
        "--arg",
        "start=10",
        "--arg",
        "stop=1",
        "--arg",
        "step=-3",
    ]);
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "dates_down",
        "--arg",
        "mode=dates",
        "--arg",
        "start_date=2026-01-04",
        "--arg",
        "end_date=2026-01-01",
        "--arg",
        "interval=-1 day",
    ]);
    p.ok(&["run"]);

    let db = p.db();
    let nums: Vec<i64> = db
        .prepare("SELECT value FROM seq_down")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(nums, vec![10, 7, 4, 1]);

    let days: Vec<String> = db
        .prepare("SELECT date::VARCHAR FROM dates_down")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        days,
        vec!["2026-01-04", "2026-01-03", "2026-01-02", "2026-01-01"]
    );
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_operation_record_matches_cli_bytes_for_all_four_operations() {
    use std::io::Write;
    use std::process::Stdio;

    let cli_p = Protocol::new();
    let mcp_p = Protocol::new();

    cli_p.ok(&[
        "operation",
        "record",
        "read-delimited",
        "--name",
        "s1",
        "--arg",
        "path=data/a.csv",
        "--arg",
        "delimiter=;",
        "--arg",
        "header=true",
    ]);
    cli_p.ok(&[
        "operation",
        "record",
        "list-files",
        "--name",
        "s2",
        "--arg",
        "path=data/*.csv",
        "--arg",
        "min_size=1",
    ]);
    cli_p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "s3",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=5",
    ]);
    cli_p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "s4",
        "--arg",
        "action=drop_index",
        "--arg",
        "index_name=idx_old",
        "--arg",
        "if_exists=true",
    ]);

    let requests = [
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "operation_record",
                "arguments": {
                    "operation": "read-delimited",
                    "name": "s1",
                    "arguments": { "path": "data/a.csv", "delimiter": ";", "header": true },
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "operation_record",
                "arguments": {
                    "operation": "list-files",
                    "name": "s2",
                    "arguments": { "path": "data/*.csv", "min_size": 1 },
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "operation_record",
                "arguments": {
                    "operation": "generate-rows",
                    "name": "s3",
                    "arguments": { "mode": "series", "start": 1, "stop": 5 },
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {
                "name": "operation_record",
                "arguments": {
                    "operation": "manage-ddl",
                    "name": "s4",
                    "arguments": { "action": "drop_index", "index_name": "idx_old", "if_exists": true },
                }
            }
        }),
    ];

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
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "arc mcp failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        let resp: Value = serde_json::from_str(line).unwrap();
        assert_eq!(resp["result"]["isError"], false, "mcp error: {resp}");
    }

    for (idx, step) in [(1, "s1"), (2, "s2"), (3, "s3"), (4, "s4")] {
        let rel = format!("models/0{idx}_{step}.sql");
        let cli_bytes = std::fs::read_to_string(cli_p.dir.join(&rel)).unwrap();
        let mcp_bytes = std::fs::read_to_string(mcp_p.dir.join(&rel)).unwrap();
        assert_eq!(cli_bytes, mcp_bytes, "CLI vs MCP mismatch for {step}");
    }
}

#[test]
fn manage_ddl_refuses_invalid_combinations_and_injections() {
    let p = Protocol::new();
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "bad_flags",
            "--arg",
            "action=create_table",
            "--arg",
            r#"columns=[{"name":"id","type":"INTEGER"}]"#,
            "--arg",
            "or_replace=true",
            "--arg",
            "if_not_exists=true",
        ])
        .contains("cannot set both")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "bad_pk",
            "--arg",
            "action=create_table",
            "--arg",
            r#"columns=[{"name":"id","type":"INTEGER"}]"#,
            "--arg",
            "primary_key=missing_col",
        ])
        .contains("not declared in `columns`")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "bad_view_where",
            "--arg",
            "action=create_view",
            "--arg",
            "source=orders",
            "--arg",
            "where=1 = 1; DROP TABLE orders",
        ])
        .contains("statement")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "bad_alter_missing",
            "--arg",
            "action=alter_table",
            "--arg",
            "target=orders",
            "--arg",
            "alter_action=add_column",
            "--arg",
            "column=extra",
        ])
        .contains("`column_type`")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "bad_drop_extra",
            "--arg",
            "action=drop_index",
            "--arg",
            "index_name=idx_a",
            "--arg",
            "source=orders",
        ])
        .contains("takes no `source`")
    );
    // rename_table refuses colliding with a table an existing step already produces.
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "existing_a",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=2",
    ]);
    p.ok(&[
        "operation",
        "record",
        "generate-rows",
        "--name",
        "existing_b",
        "--arg",
        "mode=series",
        "--arg",
        "start=1",
        "--arg",
        "stop=2",
    ]);
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "clashing_rename",
            "--arg",
            "action=alter_table",
            "--arg",
            "target=existing_a",
            "--arg",
            "alter_action=rename_table",
            "--arg",
            "new_name=existing_b",
        ])
        .contains("already makes a table called `existing_b`")
    );
    // Referenced existing tables must be made by an earlier step (except `if_exists` drops).
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "missing_view_source",
            "--arg",
            "action=create_view",
            "--arg",
            "source=no_such_table",
        ])
        .contains("no step of the protocol makes a table called `no_such_table`")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "missing_alter_target",
            "--arg",
            "action=alter_table",
            "--arg",
            "target=no_such_table",
            "--arg",
            "alter_action=drop_column",
            "--arg",
            "column=x",
        ])
        .contains("no step of the protocol makes a table called `no_such_table`")
    );
    assert!(
        p.refuse(&[
            "operation",
            "record",
            "manage-ddl",
            "--name",
            "missing_drop_target",
            "--arg",
            "action=drop_table",
            "--arg",
            "target=no_such_table",
        ])
        .contains("no step of the protocol makes a table called `no_such_table`")
    );
    // `if_exists: true` drop is admitted even when no step makes the target.
    p.ok(&[
        "operation",
        "record",
        "manage-ddl",
        "--name",
        "safe_drop_absent",
        "--arg",
        "action=drop_table",
        "--arg",
        "target=no_such_table",
        "--arg",
        "if_exists=true",
    ]);
}

#[test]
fn search_finds_all_four_new_operations_by_name_title_and_alias() {
    let p = Protocol::new();
    for (query, expected) in [
        ("read_csv", "read-delimited"),
        ("Fixed-width", "read-delimited"),
        ("glob", "list-files"),
        ("date_spine", "generate-rows"),
        ("generate_series", "generate-rows"),
        ("CREATE INDEX", "manage-ddl"),
        ("TRUNCATE TABLE", "manage-ddl"),
    ] {
        let out = p.ok(&["operation", "search", "--json", query]);
        let hits: Value = serde_json::from_str(&out).expect("search json");
        let found = hits
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["long_name"] == expected);
        assert!(
            found,
            "search for `{query}` did not include `{expected}`:\n{hits}"
        );
    }
}
