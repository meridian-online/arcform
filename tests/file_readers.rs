//! The readers of files DuckDB does not open by itself, each run through the real `arc`
//! binary on a fixture in `tests/fixtures/readers/`: the operators `statistics_read`,
//! `pdf_read` and `evtx_read`, and the operations `read-log`, `read-yaml`, `read-ods`,
//! `read-xml`, `read-html-table` and `read-google-sheet`.
//!
//! Each needs a DuckDB 2.x CLI on PATH, as any `arc run` does. The operations over an
//! extension carry `#[ignore]`, need DuckDB 2.0.1 and the network to install the
//! extensions, and run in ci.yml's DuckDB 2.0.1 step.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[allow(dead_code)]
use crate::common;
use common::strip_ansi;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/readers")
}

struct Protocol {
    root: tempfile::TempDir,
}

impl Protocol {
    /// A Protocol whose `steps:` hold `steps`, with every fixture under `raw/`.
    fn new(steps: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        for folder in ["models", "raw"] {
            std::fs::create_dir(root.path().join(folder)).unwrap();
        }
        for entry in std::fs::read_dir(fixtures()).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(
                entry.path(),
                root.path().join("raw").join(entry.file_name()),
            )
            .unwrap();
        }
        std::fs::write(root.path().join("models/first.sql"), "SELECT 1;\n").unwrap();
        std::fs::write(
            root.path().join("arcform.yaml"),
            format!(
                "name: readers\nengine: duckdb\ndb: readers.duckdb\nsteps:\n  - name: first\n    sql: models/first.sql\n{steps}"
            ),
        )
        .unwrap();
        Protocol { root }
    }

    /// One step of the operator `op`, named `load`.
    fn operator(op: &str, with: &Value) -> Self {
        Self::new(&format!(
            "  - name: load\n    op: {op}@1\n    with: {with}\n"
        ))
    }

    fn dir(&self) -> &Path {
        self.root.path()
    }

    fn arc(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("spawn arc")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
        command
            .current_dir(self.dir())
            .env("ARCFORM_HISTORY_DIR", self.dir().join(".history"))
            .env("SHEET_TOKEN", "a-test-token")
            // A time zone that is not UTC, so a time converted by mistake shows.
            .env("TZ", "Australia/Sydney")
            .args(args);
        command
    }

    fn try_record(&self, operation: &str, step: &str, arguments: &Value) -> Output {
        let mut args = vec![
            "operation".to_string(),
            "record".into(),
            operation.into(),
            "--name".into(),
            step.into(),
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

    fn record(&self, operation: &str, step: &str, arguments: Value) {
        let out = self.try_record(operation, step, &arguments);
        assert!(
            out.status.success(),
            "{operation} {arguments}: {}",
            said(&out)
        );
    }

    fn refusal(&self, operation: &str, arguments: Value) -> String {
        let out = self.try_record(operation, "refused", &arguments);
        assert!(
            !out.status.success(),
            "{operation} {arguments} was recorded"
        );
        said(&out)
    }

    fn run(&self) -> String {
        let out = self.arc(&["run"]);
        let said = said(&out);
        assert!(out.status.success(), "the run failed: {said}");
        said
    }

    fn failing_run(&self) -> String {
        let out = self.arc(&["run"]);
        let said = said(&out);
        assert!(!out.status.success(), "the run succeeded: {said}");
        said
    }

    /// Rows of `sql` over the Protocol's database as CSV, a missing value as `NULL`.
    fn query(&self, sql: &str) -> Vec<String> {
        let out = Command::new("duckdb")
            .current_dir(self.dir())
            .args(["-no-init", "-csv", "-noheader", "-nullvalue", "NULL"])
            .args([
                "readers.duckdb",
                "-c",
                &format!("SET TimeZone = 'UTC'; {sql}"),
            ])
            .output()
            .expect("spawn duckdb");
        assert!(out.status.success(), "{sql}\n{}", said(&out));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The columns of `table` and their types, as `name TYPE`.
    fn columns(&self, table: &str) -> Vec<String> {
        self.query(&format!(
            "SELECT column_name || ' ' || data_type FROM duckdb_columns() \
             WHERE table_name = '{table}' ORDER BY column_index"
        ))
    }
}

/// Everything a command printed, on one line and unstyled.
fn said(out: &Output) -> String {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    strip_ansi(&text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- statistics_read

#[test]
fn statistics_read_gives_the_same_rows_from_each_format() {
    for file in [
        "survey.sav",
        "survey.zsav",
        "survey.dta",
        "survey.xpt",
        "survey.por",
    ] {
        let protocol = Protocol::operator(
            "statistics_read",
            &json!({"path": format!("raw/{file}"), "output": "survey", "variables": "about"}),
        );
        let said = protocol.run();
        assert_eq!(
            said.contains("missing values declared in a .por file are not read"),
            file == "survey.por",
            "{file}: {said}"
        );
        // Transport and portable files hold names in upper case.
        assert_eq!(
            protocol.query(
                "SELECT id::INT, name, region::INT, score, seen::DATE FROM survey ORDER BY id"
            ),
            [
                "1,Ada,1,1.5,2026-01-02",
                "2,Bo,2,NULL,2025-12-31",
                "3,NULL,NULL,-3.25,NULL",
            ],
            "{file}"
        );
        assert_eq!(
            protocol.query("SELECT position, lower(column_name), label FROM about ORDER BY 1"),
            [
                "1,id,Respondent",
                "2,name,Given name",
                "3,region,Home region",
                "4,score,Test score",
                "5,seen,Interview date",
            ],
            "{file}"
        );
        let labels = protocol.query("SELECT value_labels FROM about WHERE position = 3");
        if matches!(file, "survey.xpt" | "survey.por") {
            assert_eq!(labels, ["NULL"], "{file}");
        } else {
            assert_eq!(
                labels,
                ["\"{\"\"1\"\":\"\"North\"\",\"\"2\"\":\"\"South\"\"}\""],
                "{file}"
            );
        }
    }
}

#[test]
fn statistics_read_loads_labels_in_place_of_codes_when_asked() {
    for file in ["survey.sav", "survey.dta"] {
        let protocol = Protocol::operator(
            "statistics_read",
            &json!({"path": format!("raw/{file}"), "output": "survey", "values": "labels"}),
        );
        protocol.run();
        assert_eq!(
            protocol.query("SELECT id::INT, region FROM survey ORDER BY id"),
            ["1,North", "2,South", "3,NULL"],
            "{file}"
        );
    }
    let said = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/survey.xpt", "output": "survey", "values": "labels"}),
    )
    .failing_run();
    assert!(
        said.contains("`values: labels` needs value labels"),
        "{said}"
    );
}

#[test]
fn statistics_read_dates_each_stata_format_by_what_it_counts() {
    let protocol = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/periods.dta", "output": "periods"}),
    );
    protocol.run();
    assert_eq!(
        protocol.columns("periods"),
        [
            "id DOUBLE",
            "day DATE",
            "week DATE",
            "month DATE",
            "quarter DATE",
            "half DATE",
            "year DOUBLE",
            "at TIMESTAMP",
            "at_custom TIMESTAMP",
            "at_leap DOUBLE"
        ]
    );
    assert_eq!(
        protocol
            .query("SELECT * EXCLUDE (id, at_leap), at_leap::BIGINT FROM periods ORDER BY rowid"),
        [
            "2026-01-02,2026-01-01,2026-01-01,2026-01-01,2026-01-01,2026.0,2026-01-02 03:04:05,2026-01-02 03:04:05,2082942272000",
            "NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL",
            "NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL",
        ]
    );
}

#[test]
fn statistics_read_keeps_the_columns_of_a_stata_file_of_no_rows() {
    let protocol = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/no_rows.dta", "output": "empty", "variables": "described"}),
    );
    protocol.run();
    assert_eq!(protocol.columns("empty"), ["id DOUBLE", "month DATE"]);
    assert_eq!(protocol.query("SELECT count(*) FROM empty"), ["0"]);
    assert_eq!(protocol.query("SELECT count(*) FROM described"), ["2"]);
}

#[test]
fn statistics_read_loads_only_real_labels_and_no_missing_value_as_text() {
    let protocol = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/labels.dta", "output": "graded", "values": "labels"}),
    );
    protocol.run();
    assert_eq!(protocol.columns("graded"), ["grade VARCHAR", "month DATE"]);
    assert_eq!(
        protocol.query("SELECT * FROM graded ORDER BY rowid"),
        ["Low,2026-01-01", "NULL,NULL", "NULL,NULL", "2,NULL"]
    );
}

/// A Stata file (format 114) of a `%td` variable whose first value is no date and 999
/// others, long enough that its readers have batches waiting when the first one fails.
fn a_long_file_with_a_bad_date() -> Vec<u8> {
    let columns: u16 = 1000;
    let threads = std::thread::available_parallelism().map_or(8, usize::from);
    let rows = 1000 * (4 * threads + 4);
    let padded = |text: &str, width: usize| {
        let mut bytes = text.as_bytes().to_vec();
        bytes.resize(width, 0);
        bytes
    };
    let mut file = vec![114, 2, 1, 0];
    file.extend(columns.to_le_bytes());
    file.extend(u32::try_from(rows).unwrap().to_le_bytes());
    file.extend(padded("", 81 + 18));
    // A double, then bytes.
    file.push(0xff);
    file.extend(vec![0xfb; 999]);
    for i in 0..columns {
        file.extend(padded(&format!("v{i}"), 33));
    }
    file.extend(padded("", 2 * 1001));
    for i in 0..columns {
        file.extend(padded(if i == 0 { "%td" } else { "%8.0g" }, 49));
    }
    // Label sets, variable labels, and the end of the expansion fields.
    file.extend(padded("", 1000 * (33 + 81) + 5));
    for row in 0..rows {
        let day: f64 = if row == 0 { 2e12 } else { 24108.0 };
        file.extend(day.to_le_bytes());
        file.extend([1; 999]);
    }
    file
}

#[test]
fn statistics_read_fails_at_once_on_a_bad_value_early_in_a_long_file() {
    let protocol = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/long.dta", "output": "long"}),
    );
    std::fs::write(
        protocol.dir().join("raw/long.dta"),
        a_long_file_with_a_bad_date(),
    )
    .unwrap();
    let log = protocol.dir().join("said.txt");
    let out = std::fs::File::create(&log).unwrap();
    let mut arc = protocol
        .command(&["run"])
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .expect("spawn arc");
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = arc.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            arc.kill().unwrap();
            arc.wait().unwrap();
            panic!("the run is still waiting after two minutes");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let said = std::fs::read_to_string(&log).unwrap();
    assert!(!status.success(), "{said}");
    assert!(said.contains("too far off to be a date"), "{said}");
}

#[test]
fn statistics_read_keeps_a_time_past_a_day_or_below_zero() {
    for file in ["elapsed.sav", "elapsed.xpt"] {
        let protocol = Protocol::operator(
            "statistics_read",
            &json!({"path": format!("raw/{file}"), "output": "elapsed"}),
        );
        protocol.run();
        assert_eq!(
            protocol.query("SELECT id::INT, took FROM elapsed ORDER BY id"),
            ["1,08:15:00", "2,30:00:00", "3,-01:00:00", "4,NULL"],
            "{file}"
        );
    }
}

#[test]
fn statistics_read_loads_a_sas_dataset() {
    let protocol = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/airline.sas7bdat", "output": "sas.airline"}),
    );
    protocol.run();
    assert_eq!(
        protocol.columns("airline"),
        [
            "YEAR DOUBLE",
            "Y DOUBLE",
            "W DOUBLE",
            "R DOUBLE",
            "L DOUBLE",
            "K DOUBLE"
        ]
    );
    assert_eq!(
        protocol.query("SELECT count(*), min(YEAR)::INT, max(YEAR)::INT FROM sas.airline"),
        ["32,1948,1979"]
    );
}

/// Build a two-page `.sas7bdat` from `airline.sas7bdat` (1024-byte header, 4096-byte page,
/// 32 rows of 44 bytes on page 0 at offset 184): page 0 holds metadata (and 32 rows when
/// `mix_first_page` is true), and page 1 is a DATA page of 32 rows.
fn two_page_airline(mix_first_page: bool) -> Vec<u8> {
    const HEADER: usize = 1024;
    const PAGE: usize = 4096;
    const ROW_BYTES: usize = 32 * 44;
    const MIX_ROWS_AT: usize = HEADER + 184;
    const PAGE_COUNT_AT: usize = 204;
    const ROW_SIZE_AT: usize = HEADER + 3616;

    let mut file = std::fs::read(fixtures().join("airline.sas7bdat")).unwrap();
    assert_eq!(file.len(), HEADER + PAGE);
    let rows = file[MIX_ROWS_AT..MIX_ROWS_AT + ROW_BYTES].to_vec();

    file[PAGE_COUNT_AT..PAGE_COUNT_AT + 4].copy_from_slice(&2u32.to_le_bytes());
    if mix_first_page {
        file[ROW_SIZE_AT + 24..ROW_SIZE_AT + 28].copy_from_slice(&64u32.to_le_bytes());
    } else {
        // Turn page 0 from MIX into pure META; page 1 holds all 32 rows.
        file[HEADER + 16..HEADER + 18].copy_from_slice(&0x0000u16.to_le_bytes());
        file[ROW_SIZE_AT + 60..ROW_SIZE_AT + 64].copy_from_slice(&0u32.to_le_bytes());
    }

    let mut data_page = vec![0u8; PAGE];
    data_page[16..18].copy_from_slice(&0x0100u16.to_le_bytes()); // DATA page
    data_page[18..20].copy_from_slice(&32u16.to_le_bytes()); // block_count
    data_page[24..24 + ROW_BYTES].copy_from_slice(&rows);
    file.extend_from_slice(&data_page);
    file
}

#[test]
fn statistics_read_fails_on_a_cut_off_sas_file_and_keeps_the_table() {
    // 1. Pure metadata page followed by a DATA page: cut right after the metadata page
    // and mid-DATA page.
    let meta_and_data = two_page_airline(false);
    let protocol = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/two_page.sas7bdat", "output": "sas.airline"}),
    );
    let target = protocol.dir().join("raw/two_page.sas7bdat");
    std::fs::write(&target, &meta_and_data).unwrap();
    protocol.run();
    assert_eq!(
        protocol.query("SELECT count(*), min(YEAR)::INT, max(YEAR)::INT FROM sas.airline"),
        ["32,1948,1979"]
    );
    for cut in [5120, 5620] {
        std::fs::write(&target, &meta_and_data[..cut]).unwrap();
        let said = protocol.failing_run();
        assert!(
            said.contains("statistics_read") && said.contains("cut off at"),
            "cut {cut}: {said}"
        );
        assert_eq!(
            protocol.query("SELECT count(*), min(YEAR)::INT, max(YEAR)::INT FROM sas.airline"),
            ["32,1948,1979"],
            "cut {cut}"
        );
    }

    // 2. MIX page + DATA page (64 rows): cut after page 0 so 32 rows remain readable.
    let mix_and_data = two_page_airline(true);
    std::fs::write(&target, &mix_and_data).unwrap();
    protocol.run();
    assert_eq!(protocol.query("SELECT count(*) FROM sas.airline"), ["64"]);
    std::fs::write(&target, &mix_and_data[..5120]).unwrap();
    let said = protocol.failing_run();
    assert!(
        said.contains("statistics_read") && said.contains("cut off at"),
        "{said}"
    );
    assert_eq!(protocol.query("SELECT count(*) FROM sas.airline"), ["64"]);

    // 3. File length matches header (1 page), but metadata claims 64 rows while page 0
    // holds only 32.
    let mut short_rows = std::fs::read(fixtures().join("airline.sas7bdat")).unwrap();
    short_rows[1024 + 3616 + 24..1024 + 3616 + 28].copy_from_slice(&64u32.to_le_bytes());
    std::fs::write(&target, &short_rows).unwrap();
    let said = protocol.failing_run();
    assert!(
        said.contains("statistics_read") && said.contains("32 of the 64 rows"),
        "{said}"
    );
    assert_eq!(protocol.query("SELECT count(*) FROM sas.airline"), ["64"]);

    // 4. SAS transport (.xpt): cut mid-record (1550, 1475) and on an 80-byte boundary
    // mid-row (1520).
    let xpt = std::fs::read(fixtures().join("survey.xpt")).unwrap();
    let xpt_protocol = Protocol::operator(
        "statistics_read",
        &json!({"path": "raw/survey.xpt", "output": "survey"}),
    );
    xpt_protocol.run();
    assert_eq!(xpt_protocol.query("SELECT count(*) FROM survey"), ["3"]);
    for (cut, why) in [
        (1550, "cut off mid-record"),
        (1475, "cut off mid-record"),
        (1520, "partial row"),
    ] {
        std::fs::write(xpt_protocol.dir().join("raw/survey.xpt"), &xpt[..cut]).unwrap();
        let said = xpt_protocol.failing_run();
        assert!(
            said.contains("statistics_read") && said.contains(why),
            "xpt cut {cut}: {said}"
        );
        assert_eq!(
            xpt_protocol.query("SELECT count(*) FROM survey"),
            ["3"],
            "xpt cut {cut}"
        );
    }
}

#[test]
fn a_file_that_is_not_what_its_name_says_fails_and_keeps_the_table() {
    for (op, good, output) in [
        ("statistics_read", "survey.sav", "survey"),
        ("statistics_read", "survey.dta", "survey"),
        ("statistics_read", "survey.xpt", "survey"),
        ("statistics_read", "survey.por", "survey"),
        ("statistics_read", "airline.sas7bdat", "airline"),
        ("pdf_read", "report.pdf", "pages"),
        ("evtx_read", "new-user-security.evtx", "events"),
    ] {
        let protocol = Protocol::operator(
            op,
            &json!({"path": format!("raw/{good}"), "output": output}),
        );
        protocol.run();
        let count = protocol.query(&format!("SELECT count(*) FROM {output}"));
        std::fs::copy(
            fixtures().join("books.xml"),
            protocol.dir().join("raw").join(good),
        )
        .unwrap();
        let said = protocol.failing_run();
        assert!(said.contains(op) && said.contains(good), "{good}: {said}");
        assert_eq!(
            protocol.query(&format!("SELECT count(*) FROM {output}")),
            count,
            "{good}"
        );
    }
}

// ---------------------------------------------------------------- pdf_read

#[test]
fn pdf_read_gives_a_row_for_each_page_with_the_metadata() {
    let protocol = Protocol::operator(
        "pdf_read",
        &json!({"path": "raw/report.pdf", "output": "pages"}),
    );
    protocol.run();
    assert_eq!(
        protocol.query("SELECT page, text = '', page_count FROM pages ORDER BY page"),
        ["1,false,3", "2,true,3", "3,false,3"]
    );
    assert_eq!(
        protocol.query("SELECT page FROM pages WHERE text LIKE 'Rainfall report%'"),
        ["1"]
    );
    assert_eq!(
        protocol.query("SELECT page FROM pages WHERE text LIKE 'Closing notes%'"),
        ["3"]
    );
    assert_eq!(
        protocol
            .query("SELECT DISTINCT title, author, subject, created_at, modified_at FROM pages"),
        ["Rainfall 2026,\"Åsa\",NULL,2026-01-01 17:04:05,2026-01-01 00:00:00"]
    );
}

/// A page whose font is not a font stops the reader, and costs that page alone when asked.
#[test]
fn pdf_read_fails_on_a_damaged_page_or_leaves_its_text_null() {
    let mut report = std::fs::read(fixtures().join("report.pdf")).unwrap();
    let font = b"/F1 3 0 R";
    let last = report.windows(font.len()).rposition(|w| w == font).unwrap();
    report[last..last + font.len()].copy_from_slice(b"/F1 1 0 R");
    let run = |on_error: &str| {
        let protocol = Protocol::operator(
            "pdf_read",
            &json!({
                "path": "raw/report.pdf",
                "output": "pages",
                "words": "words",
                "lines": "lines",
                "on_error": on_error
            }),
        );
        std::fs::write(protocol.dir().join("raw/report.pdf"), &report).unwrap();
        protocol
    };
    let said = run("fail").failing_run();
    assert!(said.contains("page 3 of"), "{said}");
    assert!(!said.contains("step ''"), "{said}");
    let protocol = run("skip");
    let said = protocol.run();
    assert!(said.contains("the text of page(s) 3 of"), "{said}");
    assert_eq!(
        protocol.query("SELECT page FROM pages WHERE text IS NULL"),
        ["3"]
    );
    assert_eq!(
        protocol.query("SELECT DISTINCT page FROM words ORDER BY page"),
        ["1"]
    );
    assert_eq!(
        protocol.query("SELECT page, line, text FROM lines ORDER BY page, line"),
        ["1,1,Rainfall report"]
    );
}

#[test]
fn pdf_read_writes_positioned_words_and_printed_lines_tables() {
    let protocol = Protocol::operator(
        "pdf_read",
        &json!({
            "path": "raw/report.pdf",
            "output": "pages",
            "words": "words",
            "lines": "lines"
        }),
    );
    protocol.run();
    assert_eq!(
        protocol.columns("words"),
        [
            "page INTEGER",
            "line INTEGER",
            "word INTEGER",
            "text VARCHAR",
            "x0 DOUBLE",
            "x1 DOUBLE",
            "top DOUBLE",
            "bottom DOUBLE",
            "font_size DOUBLE",
            "page_width DOUBLE",
            "page_height DOUBLE",
        ]
    );
    assert_eq!(
        protocol.columns("lines"),
        [
            "page INTEGER",
            "line INTEGER",
            "text VARCHAR",
            "x0 DOUBLE",
            "x1 DOUBLE",
            "top DOUBLE",
            "bottom DOUBLE",
            "word_count INTEGER",
            "page_width DOUBLE",
            "page_height DOUBLE",
        ]
    );
    assert_eq!(
        protocol.query("SELECT page, line, word, text FROM words ORDER BY page, line, word"),
        [
            "1,1,1,Rainfall",
            "1,1,2,report",
            "3,1,1,Closing",
            "3,1,2,notes",
        ]
    );
    assert_eq!(
        protocol.query("SELECT page, line, word_count, text FROM lines ORDER BY page, line"),
        ["1,1,2,Rainfall report", "3,1,2,Closing notes"]
    );
    assert_eq!(
        protocol.query(
            "SELECT count(*) FROM words \
             WHERE x0 < x1 AND top < bottom AND font_size > 0 \
               AND page_width > 0 AND page_height > 0"
        ),
        ["4"]
    );
    // Words joined by line match the lines table exactly.
    assert_eq!(
        protocol.query(
            "SELECT page, line, string_agg(text, ' ' ORDER BY word) AS text FROM words GROUP BY page, line \
             EXCEPT SELECT page, line, text FROM lines"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn pdf_read_extracts_columnar_layout_for_sql_parsing() {
    // Minimal 1-page PDF with three columns ("OLD" at x=50, "NEW" at x=150, "UNIT" at x=280),
    // drawn out of column order and with a 1.5pt baseline offset on row 1's unit cell.
    let stream = "\
BT
/F1 10 Tf
1 0 0 1 50 750 Tm
(OLD) Tj
1 0 0 1 150 750 Tm
(NEW) Tj
1 0 0 1 280 750 Tm
(UNIT) Tj
1 0 0 1 280 731.5 Tm
(KG) Tj
1 0 0 1 50 730 Tm
(1001) Tj
1 0 0 1 150 715 Tm
(2002) Tj
1 0 0 1 280 715 Tm
(NO) Tj
ET
";
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = vec![0usize];
    let mut push_obj = |body: &str| {
        offsets.push(pdf.len());
        pdf.extend_from_slice(body.as_bytes());
    };
    push_obj("1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    push_obj("2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    push_obj(
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 800] \
         /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
    );
    push_obj("4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
    push_obj(&format!(
        "5 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
        stream.len()
    ));
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for off in &offsets[1..] {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );

    let protocol = Protocol::operator(
        "pdf_read",
        &json!({
            "path": "raw/table.pdf",
            "output": "pages",
            "words": "words",
            "lines": "lines",
            "line_tolerance": 2.0
        }),
    );
    std::fs::write(protocol.dir().join("raw/table.pdf"), &pdf).unwrap();
    protocol.run();

    // Reconstruct columns purely in SQL using header x0 anchors.
    assert_eq!(
        protocol.query(
            "WITH anchors AS (\
               SELECT \
                 min(x0) FILTER (WHERE text = 'OLD') AS old_x, \
                 min(x0) FILTER (WHERE text = 'NEW') AS new_x, \
                 min(x0) FILTER (WHERE text = 'UNIT') AS unit_x \
               FROM words WHERE line = 1\
             ) \
             SELECT \
               w.line, \
               max(w.text) FILTER (WHERE w.x0 < a.unit_x - 20 AND abs(w.x0 - a.old_x) < abs(w.x0 - a.new_x)) AS old_code, \
               max(w.text) FILTER (WHERE w.x0 < a.unit_x - 20 AND abs(w.x0 - a.new_x) < abs(w.x0 - a.old_x)) AS new_code, \
               max(w.text) FILTER (WHERE w.x0 >= a.unit_x - 20) AS unit \
             FROM words w CROSS JOIN anchors a \
             WHERE w.line > 1 \
             GROUP BY w.line ORDER BY w.line"
        ),
        ["2,1001,NULL,KG", "3,NULL,2002,NO"]
    );
    assert_eq!(
        protocol.query("SELECT line, text FROM lines ORDER BY line"),
        ["1,OLD NEW UNIT", "2,1001 KG", "3,2002 NO"]
    );

    // Asking for `words` alone (without `lines`) still extracts the words table.
    let words_only = Protocol::operator(
        "pdf_read",
        &json!({
            "path": "raw/table.pdf",
            "output": "pages",
            "words": "words"
        }),
    );
    std::fs::write(words_only.dir().join("raw/table.pdf"), &pdf).unwrap();
    words_only.run();
    assert_eq!(words_only.query("SELECT count(*) FROM words"), ["7"]);
}

#[test]
fn pdf_read_keeps_earlier_words_and_lines_tables_when_a_later_run_fails() {
    let protocol = Protocol::operator(
        "pdf_read",
        &json!({
            "path": "raw/report.pdf",
            "output": "pages",
            "words": "words",
            "lines": "lines"
        }),
    );
    protocol.run();
    assert_eq!(protocol.query("SELECT count(*) FROM pages"), ["3"]);
    assert_eq!(protocol.query("SELECT count(*) FROM words"), ["4"]);
    assert_eq!(protocol.query("SELECT count(*) FROM lines"), ["2"]);

    // 1. Failure during page extraction leaves all three tables unchanged.
    let mut damaged = std::fs::read(fixtures().join("report.pdf")).unwrap();
    let font = b"/F1 3 0 R";
    let last = damaged
        .windows(font.len())
        .rposition(|w| w == font)
        .unwrap();
    damaged[last..last + font.len()].copy_from_slice(b"/F1 1 0 R");
    std::fs::write(protocol.dir().join("raw/report.pdf"), &damaged).unwrap();

    let said = protocol.failing_run();
    assert!(said.contains("page 3 of"), "{said}");
    assert_eq!(protocol.query("SELECT count(*) FROM pages"), ["3"]);
    assert_eq!(protocol.query("SELECT count(*) FROM words"), ["4"]);
    assert_eq!(protocol.query("SELECT count(*) FROM lines"), ["2"]);

    // 2. Failure after `pages` and `words` have been replaced inside the transaction
    // (`lines` collides with an existing VIEW) rolls back both earlier replacements too.
    let stream = "BT /F1 10 Tf 1 0 0 1 10 100 Tm (NEW) Tj ET\n";
    let mut single_page = Vec::new();
    single_page.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = vec![0usize];
    let mut push_obj = |body: &str| {
        offsets.push(single_page.len());
        single_page.extend_from_slice(body.as_bytes());
    };
    push_obj("1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    push_obj("2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    push_obj(
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] \
         /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
    );
    push_obj("4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
    push_obj(&format!(
        "5 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
        stream.len()
    ));
    let xref_pos = single_page.len();
    single_page
        .extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for off in &offsets[1..] {
        single_page.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    single_page.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    std::fs::write(protocol.dir().join("raw/report.pdf"), &single_page).unwrap();
    let conn = duckdb::Connection::open(protocol.dir().join("readers.duckdb")).unwrap();
    conn.execute_batch("DROP TABLE lines; CREATE VIEW lines AS SELECT 1 AS v;")
        .unwrap();
    drop(conn);

    let said = protocol.failing_run();
    assert!(said.contains("pdf_read: write table 'lines'"), "{said}");
    assert_eq!(protocol.query("SELECT count(*) FROM pages"), ["3"]);
    assert_eq!(
        protocol.query("SELECT page, text FROM words ORDER BY page, line, word"),
        ["1,Rainfall", "1,report", "3,Closing", "3,notes"]
    );

    // 3. Colliding `words` or `pages` with a VIEW also fails the step cleanly.
    let conn = duckdb::Connection::open(protocol.dir().join("readers.duckdb")).unwrap();
    conn.execute_batch("DROP VIEW lines; DROP TABLE words; CREATE VIEW words AS SELECT 1 AS v;")
        .unwrap();
    drop(conn);
    let said = protocol.failing_run();
    assert!(said.contains("pdf_read: write table 'words'"), "{said}");
    assert_eq!(protocol.query("SELECT count(*) FROM pages"), ["3"]);

    let conn = duckdb::Connection::open(protocol.dir().join("readers.duckdb")).unwrap();
    conn.execute_batch("DROP VIEW words; DROP TABLE pages; CREATE VIEW pages AS SELECT 1 AS v;")
        .unwrap();
    drop(conn);
    let said = protocol.failing_run();
    assert!(said.contains("pdf_read: write table 'pages'"), "{said}");
}

// ---------------------------------------------------------------- evtx_read

#[test]
fn evtx_read_gives_a_row_for_each_event() {
    let protocol = Protocol::operator(
        "evtx_read",
        &json!({"path": "raw/new-user-security.evtx", "output": "events"}),
    );
    protocol.run();
    assert_eq!(
        protocol.columns("events"),
        [
            "record_id BIGINT",
            "logged_at TIMESTAMP",
            "event_id BIGINT",
            "level BIGINT",
            "provider VARCHAR",
            "channel VARCHAR",
            "computer VARCHAR",
            "event JSON"
        ]
    );
    assert_eq!(
        protocol.query(
            "SELECT count(*), count(DISTINCT record_id), count(event_id), \
             count(*) FILTER (json_valid(event)) = count(*) FROM events"
        ),
        ["4,4,4,true"]
    );
    assert_eq!(
        protocol.query(
            "SELECT DISTINCT channel, provider = event->>'$.Event.System.Provider_attributes.Name', \
             event_id::VARCHAR = event->>'$.Event.System.EventID', computer IS NOT NULL FROM events"
        ),
        ["Security,true,true,true"]
    );
}

/// Damage to the fixture log, each kind of which arc must report, not follow for ever, and
/// under `skip` read around. Its one chunk holds four events, the last at byte 5528.
#[test]
fn evtx_read_refuses_a_damaged_log_and_skips_the_part_when_asked() {
    const CHUNK: usize = 4096;
    const LAST: usize = CHUNK + 5528;
    let log = std::fs::read(fixtures().join("new-user-security.evtx")).unwrap();
    let with = |at: usize, bytes: &[u8]| {
        let mut log = log.clone();
        log[at..at + bytes.len()].copy_from_slice(bytes);
        log
    };
    let first_name = (CHUNK + 128..CHUNK + 384)
        .step_by(4)
        .map(|at| <[u8; 4]>::try_from(&log[at..at + 4]).unwrap())
        .find(|name| *name != [0; 4])
        .expect("the chunk has names");
    for (damage, damaged, why, left) in [
        (
            "cut",
            log[..log.len() - 1000].to_vec(),
            "cut off inside a chunk",
            "0",
        ),
        (
            "cut in unused space",
            [&log[..], &[0; 1000]].concat(),
            "cut off inside a chunk",
            "4",
        ),
        (
            "a chunk missing",
            with(42, &[2, 0]),
            "ends after 1 of its 2 chunks",
            "4",
        ),
        (
            "first size",
            with(CHUNK + 512 + 4, &[0; 4]),
            "gives its size as 0 bytes",
            "0",
        ),
        (
            "last size",
            with(LAST + 4, &[0; 4]),
            "gives its size as 0 bytes",
            "3",
        ),
        (
            "a looping name",
            with(CHUNK + u32::from_le_bytes(first_name) as usize, &first_name),
            "names or templates loops",
            "0",
        ),
        // The chunk's last event number, set to that of its first event.
        (
            "last number",
            with(CHUNK + 32, &log[CHUNK + 512 + 8..][..8]),
            "does not match its checksum",
            "4",
        ),
        // The time of the last event, which reads as another time.
        (
            "a value",
            with(LAST + 16, &[0xff]),
            "does not match its checksum",
            "4",
        ),
    ] {
        let protocol = Protocol::operator(
            "evtx_read",
            &json!({"path": "raw/log.evtx", "output": "events"}),
        );
        std::fs::write(protocol.dir().join("raw/log.evtx"), &damaged).unwrap();
        let said = protocol.failing_run();
        assert!(said.contains(why), "{damage}: {said}");
        let protocol = Protocol::operator(
            "evtx_read",
            &json!({"path": "raw/log.evtx", "output": "events", "on_error": "skip"}),
        );
        std::fs::write(protocol.dir().join("raw/log.evtx"), &damaged).unwrap();
        protocol.run();
        assert_eq!(
            protocol.query("SELECT count(*) FROM events"),
            [left],
            "{damage}"
        );
    }
}

/// Windows sets space aside in a log for events it has not yet written, which is no damage.
#[test]
fn evtx_read_passes_over_space_set_aside_for_later_events() {
    let mut log = std::fs::read(fixtures().join("new-user-security.evtx")).unwrap();
    log.extend([0; 65_536]);
    let protocol = Protocol::operator(
        "evtx_read",
        &json!({"path": "raw/log.evtx", "output": "events", "on_error": "fail"}),
    );
    std::fs::write(protocol.dir().join("raw/log.evtx"), &log).unwrap();
    protocol.run();
    assert_eq!(protocol.query("SELECT count(*) FROM events"), ["4"]);
}

/// Windows leaves a template out of the chunk's table when it stops without closing the log.
#[test]
fn evtx_read_finds_a_template_its_chunk_does_not_list() {
    let rows = |listed: bool| {
        let mut log = std::fs::read(fixtures().join("new-user-security.evtx")).unwrap();
        if !listed {
            log[4096 + 384..4096 + 512].fill(0);
        }
        let protocol = Protocol::operator(
            "evtx_read",
            &json!({"path": "raw/log.evtx", "output": "events", "on_error": "skip"}),
        );
        std::fs::write(protocol.dir().join("raw/log.evtx"), &log).unwrap();
        protocol.run();
        protocol.query("SELECT event FROM events ORDER BY record_id")
    };
    let listed = rows(true);
    assert_eq!(listed.len(), 4);
    assert_eq!(rows(false), listed);
}

/// The crate panics on a binary value longer than the chunk, which loses that event alone.
#[test]
fn evtx_read_leaves_out_only_the_event_that_stops_the_reader() {
    let mut log = std::fs::read(fixtures().join("new-user-security.evtx")).unwrap();
    // The third event's first value: its size, then its type, here binary.
    log[4096 + 5064 + 42..][..3].copy_from_slice(&[0xff, 0xff, 0x0e]);
    let protocol = Protocol::operator(
        "evtx_read",
        &json!({"path": "raw/log.evtx", "output": "events", "on_error": "skip"}),
    );
    std::fs::write(protocol.dir().join("raw/log.evtx"), &log).unwrap();
    protocol.run();
    assert_eq!(protocol.query("SELECT count(*) FROM events"), ["3"]);
}

// ---------------------------------------------------------------- read-log

#[test]
fn read_log_parses_each_access_line_and_keeps_the_one_it_cannot() {
    let protocol = Protocol::new("");
    protocol.record(
        "read-log",
        "requests",
        json!({"path": "raw/access.log", "format": "access", "filename": true}),
    );
    protocol.record(
        "read-log",
        "plain",
        json!({"path": "raw/common.log", "format": "access"}),
    );
    protocol.run();
    assert_eq!(
        protocol.query(
            "SELECT filename, line_number, host, remote_user, requested_at, method, url, \
             protocol, status, bytes, referrer, user_agent, parsed FROM requests"
        ),
        [
            "raw/access.log,1,203.0.113.7,NULL,2026-10-10 03:55:36+00,GET,/index.html,HTTP/1.1,200,2326,https://example.com/start,Mozilla/5.0 (X11; Linux),true",
            "raw/access.log,2,198.51.100.4,ada,2026-10-10 03:55:40+00,POST,/orders,HTTP/1.1,500,NULL,NULL,curl/8.4.0,true",
            "raw/access.log,3,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,false",
        ]
    );
    assert_eq!(
        protocol.query("SELECT line FROM requests WHERE NOT parsed"),
        ["this line is not a request"]
    );
    assert_eq!(
        protocol.query("SELECT status, bytes, user_agent, parsed FROM plain"),
        ["200,2326,NULL,true"]
    );
    assert!(protocol.columns("plain")[0].starts_with("line_number"));
}

#[test]
fn read_log_parses_both_forms_of_syslog() {
    let protocol = Protocol::new("");
    protocol.record(
        "read-log",
        "messages",
        json!({"path": "raw/syslog.log", "format": "syslog"}),
    );
    protocol.run();
    assert_eq!(
        protocol.query(
            "SELECT line_number, facility, severity, logged_at, host, app, process_id, message, \
             parsed FROM messages"
        ),
        [
            "1,4,2,2026-10-11 22:14:15.003+00,web1,su,842,\"'su root' failed on /dev/pts/8\",true",
            "2,20,5,2026-10-11 22:14:16+00,web2,app,NULL,started,true",
            "3,NULL,NULL,NULL,web1,sshd,2211,Accepted publickey for ada,true",
            "5,1,5,NULL,web1,cron,NULL,job done,true",
            "6,NULL,NULL,2026-10-11 22:00:00.12+00,web3,systemd,1,Started backup.service,true",
            "7,NULL,NULL,NULL,NULL,NULL,NULL,NULL,false",
        ]
    );
    assert_eq!(
        protocol.query(
            "SELECT logged_text, message_id, structured_data FROM messages \
             WHERE line_number IN (2, 3)"
        ),
        [
            "2026-10-11T22:14:16Z,NULL,\"[ex@32473 iut=\"\"3\"\" src=\"\"a]b\"\"]\"",
            "Oct  1 22:14:15,NULL,NULL",
        ]
    );
}

// ---------------------------------------------------------------- refusals

#[test]
fn what_a_reader_cannot_read_as_asked_is_refused_when_recorded() {
    let protocol = Protocol::new("");
    for (operation, arguments, why) in [
        (
            "read-log",
            json!({"path": "raw/access.log", "format": "iis"}),
            "format",
        ),
        (
            "read-yaml",
            json!({"path": "raw/stores.yaml", "records": " "}),
            "records",
        ),
        (
            "read-ods",
            json!({"path": "raw/stock.ods", "range": "all of it"}),
            "range",
        ),
        (
            "read-ods",
            json!({"path": "raw/stock.ods", "range": "A2:E1:F9"}),
            "range",
        ),
        (
            "read-xml",
            json!({"path": "raw/books.xml", "all_varchar": true,
                   "columns": [{"name": "title", "type": "VARCHAR"}]}),
            "all_varchar",
        ),
        (
            "read-xml",
            json!({"path": "raw/books.xml",
                   "columns": [{"name": "title", "type": "VARCHAR"}, {"name": "Title", "type": "DATE"}]}),
            "columns",
        ),
        (
            "read-html-table",
            json!({"path": "raw/tables.html", "table_number": 0}),
            "table_number",
        ),
        (
            "read-google-sheet",
            json!({"sheet": "https://example.com/spreadsheets/d/1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgvE2upms"}),
            "neither a Google Sheets address",
        ),
    ] {
        let said = protocol.refusal(operation, arguments);
        assert!(said.contains(why), "{operation}: {said}");
    }
}

// ---------------------------------------------------------------- over an extension

/// Install the extensions the tests below load, once, before they run together.
fn ensure_extensions() {
    static READY: OnceLock<()> = OnceLock::new();
    READY.get_or_init(|| {
        let mut args = vec!["extensions", "ensure"];
        for name in ["yaml", "rusty_sheet", "webbed", "httpfs"] {
            args.extend(["--ext", name]);
        }
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .args(&args)
            .output()
            .expect("spawn arc");
        assert!(out.status.success(), "{}", said(&out));
    });
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the network to install yaml"]
fn read_yaml_gives_a_row_for_each_item_or_document() {
    ensure_extensions();
    let protocol = Protocol::new("");
    protocol.record(
        "read-yaml",
        "stores",
        json!({"path": "raw/stores.yaml",
        "columns": [{"name": "id", "type": "BIGINT"}, {"name": "name", "type": "VARCHAR"},
                    {"name": "opened", "type": "DATE"}]}),
    );
    protocol.record("read-yaml", "config", json!({"path": "raw/config.yaml"}));
    std::fs::write(
        protocol.dir().join("raw/services.yaml"),
        "spec:\n  services:\n    - {name: web, port: 80}\n    - {name: db, port: 5432}\n",
    )
    .unwrap();
    protocol.record(
        "read-yaml",
        "services",
        json!({"path": "raw/services.yaml", "records": "spec.services"}),
    );
    protocol.run();
    assert_eq!(
        protocol.query("SELECT name, port FROM services ORDER BY port"),
        ["web,80", "db,5432"]
    );
    assert_eq!(
        protocol.query("SELECT id, name, opened FROM stores ORDER BY id"),
        ["1,\"Ada's Books\",2021-03-04", "2,Bay Cycles,2022-11-30"]
    );
    assert_eq!(
        protocol.query("SELECT server, port, limits.retries FROM config ORDER BY port"),
        ["production,8080,3", "staging,9090,1"]
    );
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the network to install rusty_sheet"]
fn read_ods_reads_the_sheet_named() {
    ensure_extensions();
    let protocol = Protocol::new("");
    protocol.record("read-ods", "stock", json!({"path": "raw/stock.ods"}));
    protocol.record(
        "read-ods",
        "sites",
        json!({"path": "raw/stock.ods", "sheet": "Sites",
        "columns": [{"name": "code", "type": "VARCHAR"}]}),
    );
    protocol.record(
        "read-ods",
        "corner",
        json!({"path": "raw/stock.ods", "range": "A2:B3", "header": false}),
    );
    protocol.run();
    assert_eq!(
        protocol.query("SELECT item, qty, price FROM stock ORDER BY item"),
        ["lamp,4,12.5", "rug,2,80.25"]
    );
    assert_eq!(protocol.query("FROM sites"), ["Hobart,007", "Perth,012"]);
    assert_eq!(
        protocol.query("SELECT A, B FROM corner"),
        ["lamp,4", "rug,2"]
    );

    let protocol = Protocol::new("");
    protocol.record(
        "read-ods",
        "none",
        json!({"path": "raw/stock.ods", "sheet": "Nowhere"}),
    );
    protocol.failing_run();
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the network to install webbed"]
fn read_xml_gives_a_row_for_each_record() {
    ensure_extensions();
    let protocol = Protocol::new("");
    protocol.record(
        "read-xml",
        "books",
        json!({"path": "raw/books.xml", "record": "book",
        "columns": [{"name": "id", "type": "VARCHAR"}, {"name": "title", "type": "VARCHAR"},
                    {"name": "price", "type": "DECIMAL(6, 2)"}]}),
    );
    protocol.record(
        "read-xml",
        "detected",
        json!({"path": "raw/books.xml", "record": "book", "filename": true}),
    );
    protocol.run();
    assert_eq!(
        protocol.query("SELECT id, title, price FROM books ORDER BY id"),
        ["b1,Tides & Time,12.50", "b2,Salt,8.00"]
    );
    assert_eq!(
        protocol.query("SELECT count(*), any_value(filename) FROM detected"),
        ["2,raw/books.xml"]
    );
}

/// An XML file of `rows` records, the last of them alone with a `late` element.
fn rows_with_a_late_field(rows: usize) -> String {
    let padding = "x".repeat(100);
    let mut xml = String::from("<rows>\n");
    for id in 1..=rows {
        let late = if id == rows { "<late>here</late>" } else { "" };
        xml.push_str(&format!(
            "<row><id>{id}</id><name>{padding}</name>{late}</row>\n"
        ));
    }
    xml.push_str("</rows>\n");
    xml
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the network to install webbed"]
fn read_xml_keeps_a_field_that_first_appears_late() {
    ensure_extensions();
    let protocol = Protocol::new("");
    // Over 16 MiB, webbed by default finds the columns from the first 10,240 records.
    let rows = 130_000;
    let xml = rows_with_a_late_field(rows);
    assert!(xml.len() > 16 * 1024 * 1024, "{} bytes", xml.len());
    std::fs::write(protocol.dir().join("raw/large.xml"), xml).unwrap();
    // Over several files, webbed by default finds the columns from the first eight.
    std::fs::create_dir(protocol.dir().join("raw/many")).unwrap();
    for n in 1..=9 {
        let xml = if n == 9 {
            rows_with_a_late_field(1)
        } else {
            "<rows><row><id>0</id><name>x</name></row></rows>".to_string()
        };
        std::fs::write(protocol.dir().join(format!("raw/many/{n}.xml")), xml).unwrap();
    }
    for (step, arguments) in [
        ("large", json!({"path": "raw/large.xml"})),
        ("named", json!({"path": "raw/large.xml", "record": "row"})),
        (
            "by_path",
            json!({"path": "raw/large.xml", "record": "/rows/row"}),
        ),
        ("many", json!({"path": "raw/many/*.xml", "record": "row"})),
        (
            "many_by_xpath",
            json!({"path": "raw/many/*.xml", "record": "//row[id]"}),
        ),
        (
            "chosen",
            json!({"path": "raw/large.xml", "record": "row",
                   "columns": [{"name": "id", "type": "VARCHAR"}]}),
        ),
    ] {
        protocol.record("read-xml", step, arguments);
    }
    protocol.run();
    for (table, count) in [
        ("large", rows),
        ("named", rows),
        ("by_path", rows),
        ("many", 9),
        ("many_by_xpath", 9),
    ] {
        assert_eq!(
            protocol.query(&format!(
                "SELECT string_agg(column_name, ' ' ORDER BY column_index) \
                 FROM duckdb_columns() WHERE table_name = '{table}'"
            )),
            ["id name late"],
            "{table}"
        );
        assert_eq!(
            protocol.query(&format!("SELECT count(*), count(late) FROM {table}")),
            [format!("{count},1")],
            "{table}"
        );
    }
    assert_eq!(protocol.columns("chosen"), ["id VARCHAR"]);
    assert_eq!(
        protocol.query("SELECT count(*), count(id) FROM chosen"),
        [format!("{rows},{rows}")]
    );

    // An XPath needs the file whole, so one over the limit stops the step.
    protocol.record(
        "read-xml",
        "large_by_xpath",
        json!({"path": "raw/large.xml", "record": "//row[id]"}),
    );
    let said = protocol.failing_run();
    assert!(said.contains("exceeds maximum size limit"), "{said}");
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the network to install webbed"]
fn read_html_table_reads_the_table_numbered() {
    ensure_extensions();
    let protocol = Protocol::new("");
    protocol.record(
        "read-html-table",
        "sites",
        json!({"path": "raw/tables.html"}),
    );
    protocol.record(
        "read-html-table",
        "items",
        json!({"path": "raw/tables.html", "table_number": 2}),
    );
    protocol.record(
        "read-html-table",
        "named_by_row",
        json!({"path": "raw/tables.html", "table_number": 2, "header_row": true}),
    );
    std::fs::write(
        protocol.dir().join("raw/totals.html"),
        "<table><tr><th>Total</th><th>Total_2</th><th>Total</th><th>total</th></tr>\
         <tr><td>1</td><td>2</td><td>3</td><td>4</td></tr></table>",
    )
    .unwrap();
    protocol.record(
        "read-html-table",
        "totals",
        json!({"path": "raw/totals.html"}),
    );
    let said = protocol.run();
    assert!(!said.contains("Warning"), "{said}");
    assert_eq!(protocol.query("FROM sites"), ["Hobart,yes"]);
    assert_eq!(
        protocol.columns("totals"),
        [
            "Total VARCHAR",
            "Total_2 VARCHAR",
            "Total_3 VARCHAR",
            "total_4 VARCHAR"
        ]
    );
    assert_eq!(protocol.query("FROM totals"), ["1,2,3,4"]);
    assert_eq!(
        protocol.columns("items"),
        ["Item VARCHAR", "Count VARCHAR", "column_3 VARCHAR"]
    );
    assert_eq!(
        protocol.query("FROM items"),
        ["Lamp & shade,4,a", "Rug,NULL,b", "Chair,12,NULL"]
    );
    assert_eq!(
        protocol.query("FROM named_by_row"),
        ["Rug,NULL,b", "Chair,12,NULL"]
    );

    let protocol = Protocol::new("");
    protocol.record(
        "read-html-table",
        "ninth",
        json!({"path": "raw/tables.html", "table_number": 9}),
    );
    let said = protocol.failing_run();
    assert!(said.contains("the page has no table 9"), "{said}");

    let protocol = Protocol::new("");
    std::fs::write(
        protocol.dir().join("raw/headings.html"),
        "<table><tr><th>Site</th><th>Open</th></tr></table>",
    )
    .unwrap();
    protocol.record(
        "read-html-table",
        "headings",
        json!({"path": "raw/headings.html", "header_row": true}),
    );
    let said = protocol.failing_run();
    assert!(said.contains("table 1 of the page has no row"), "{said}");

    let protocol = Protocol::new("");
    // Only one of the two pages has the table asked for.
    std::fs::copy(
        fixtures().join("tables.html"),
        protocol.dir().join("raw/site-north.html"),
    )
    .unwrap();
    std::fs::write(protocol.dir().join("raw/site-south.html"), "<p>Closed</p>").unwrap();
    protocol.record(
        "read-html-table",
        "both",
        json!({"path": "raw/site-*.html"}),
    );
    let said = protocol.failing_run();
    assert!(said.contains("names more than one page"), "{said}");

    let protocol = Protocol::new("");
    protocol.record(
        "read-html-table",
        "none",
        json!({"path": "raw/none-*.html"}),
    );
    let said = protocol.failing_run();
    assert!(said.contains("names no page"), "{said}");
}

/// A server that answers every request with `body` and keeps each request's path and
/// headers.
fn serve(body: &'static [u8], kind: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let kept = kept.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut request = String::new();
                    loop {
                        let before = request.len();
                        match reader.read_line(&mut request) {
                            Ok(0) | Err(_) => return,
                            Ok(_) if request[before..].trim().is_empty() => break,
                            Ok(_) => {}
                        }
                    }
                    let head = request.starts_with("HEAD");
                    kept.lock().unwrap().push(request);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    if !head {
                        let _ = stream.write_all(body);
                    }
                }
            });
        }
    });
    (port, seen)
}

/// The step as recorded, with only Google's address replaced by the local server's.
fn read_sheet_from(port: u16, secret: &str) -> Protocol {
    let protocol = Protocol::new("");
    protocol.record(
        "read-google-sheet",
        "budget",
        json!({"sheet": "https://docs.google.com/spreadsheets/d/1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgvE2upms/edit#gid=42"}),
    );
    let spec = protocol.dir().join("arcform.yaml");
    let manifest = std::fs::read_to_string(&spec).unwrap();
    let model = manifest
        .lines()
        .filter_map(|l| l.trim().strip_prefix("sql: "))
        .find(|m| m.contains("budget"))
        .unwrap();
    let path = protocol.dir().join(model);
    let sql = std::fs::read_to_string(&path).unwrap();
    assert!(sql.contains("/export?format=csv&gid=42'"), "{sql}");
    let local = format!("http://127.0.0.1:{port}");
    std::fs::write(&path, sql.replace("https://docs.google.com", &local)).unwrap();
    if !secret.is_empty() {
        let step = "  - name: budget\n";
        assert!(manifest.contains(step), "{manifest}");
        std::fs::write(
            &spec,
            format!(
                "{}\nsecrets:\n  {secret}:\n    type: bearer\n    scope: {local}/\n    env:\n      token: SHEET_TOKEN\n",
                manifest.trim_end().replace(step, &format!("{step}    secrets: [{secret}]\n"))
            ),
        )
        .unwrap();
    }
    protocol
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the network to install httpfs"]
fn read_google_sheet_loads_the_export_with_the_steps_credential() {
    ensure_extensions();
    let sheet: &'static [u8] = include_bytes!("fixtures/readers/sheet.csv");
    let (port, seen) = serve(sheet, "text/csv");
    let protocol = read_sheet_from(port, "google_sheets");
    protocol.run();
    assert_eq!(
        protocol.query("SELECT item, amount FROM budget ORDER BY amount"),
        ["Paper,12.5", "\"Ink, black\",40.0"]
    );
    let seen = seen.lock().unwrap();
    // arc also asks whether the sheet has changed since the last run. That request never
    // carries a credential, and Google's answer to it leaves the step to run again.
    let read: Vec<String> = seen
        .iter()
        .map(|request| request.to_lowercase())
        .filter(|request| request.contains("user-agent: duckdb/"))
        .collect();
    assert!(!read.is_empty(), "{seen:?}");
    for request in read {
        assert!(
            request.contains("authorization: bearer a-test-token"),
            "a read went without the step's credential: {request}"
        );
    }
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the network to install httpfs"]
fn read_google_sheet_refuses_a_sign_in_page() {
    ensure_extensions();
    let page =
        b"<!DOCTYPE html><html><head><title>Sign in</title></head><body>Sign in</body></html>";
    let (port, _) = serve(page, "text/html");
    let protocol = read_sheet_from(port, "");
    let said = protocol.failing_run();
    assert!(said.contains("Google returned a web page"), "{said}");
}
