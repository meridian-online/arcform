//! `arc table profile` and `arc table validate`, and the `arc mcp` tools
//! `table_profile` and `table_validate`, asked of the real `arc` binary:
//!
//!   1. **profile** — a table's columns come back with the types FineType gives
//!      the same rows as a CSV; the `json-schema` format is a schema that can be
//!      written into the Protocol and used; an empty table says so; a missing
//!      table is refused with the tables there are;
//!   2. **validate** — a table checked against a schema in DuckDB with FineType's
//!      extension: its own profile passes, a schema it breaks names the column
//!      and the rejects, a schema outside the Protocol is refused, validating
//!      works with `FINETYPE_DUCKDB_EXT` unset via DuckDB's community extension,
//!      and a missing or unloadable extension says what to do.
//!
//! The profile tests need `finetype` at its version floor on PATH, and the
//! validate tests need FineType's DuckDB extension (via `FINETYPE_DUCKDB_EXT` or
//! DuckDB's local extension cache); each skips with a printed reason when its
//! tool is not there, unless `ARCFORM_REQUIRE_FINETYPE_CLI` or
//! `ARCFORM_REQUIRE_FINETYPE_EXT` promised it, when it fails instead.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
#[cfg(feature = "mcp")]
use serde_json::json;

#[allow(dead_code)]
use crate::common;

/// Whether the DuckDB extension is available locally (via `FINETYPE_DUCKDB_EXT` or
/// DuckDB's local extension cache); prints why when it is not.
fn extension_present() -> bool {
    let env_val = std::env::var("FINETYPE_DUCKDB_EXT");
    if let Ok(ref path) = env_val
        && Path::new(path).exists()
    {
        return true;
    }
    if let Ok(conn) = duckdb::Connection::open_in_memory()
        && conn.execute_batch("LOAD finetype;").is_ok()
    {
        return true;
    }
    assert!(
        std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
        "ARCFORM_REQUIRE_FINETYPE_EXT is set, so this run promised a finetype \
         extension, but FINETYPE_DUCKDB_EXT is {env_val:?} and DuckDB's local \
         extension cache does not hold finetype"
    );
    eprintln!("skipping: no local finetype DuckDB extension found");
    false
}

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

const CONTACTS: &str = "CREATE TABLE contacts (joined VARCHAR, email VARCHAR, status VARCHAR);
    INSERT INTO contacts SELECT
        strftime(DATE '2024-01-01' + CAST(range AS INTEGER), '%Y-%m-%d'),
        'person' || range || '@example.com',
        CASE WHEN range % 2 = 0 THEN 'open' ELSE 'closed' END
      FROM range(40);";

impl Protocol {
    /// A Protocol whose database holds the SQL's tables.
    fn new(sql: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let protocol = Protocol {
            dir: root.path().join("rates"),
            history: root.path().join("history"),
            _root: root,
        };
        let out = protocol.run(protocol._root.path(), &["create-protocol", "rates"], None);
        assert!(out.status.success(), "create-protocol: {}", stderr(&out));
        let manifest = protocol.dir.join("arcform.yaml");
        let mut text = std::fs::read_to_string(&manifest).unwrap();
        text = format!("{text}\ndb: data.duckdb\n");
        std::fs::write(&manifest, text).unwrap();
        let conn = duckdb::Connection::open(protocol.dir.join("data.duckdb")).unwrap();
        conn.execute_batch(sql).unwrap();
        drop(conn);
        protocol
    }

    fn run(&self, cwd: &Path, args: &[&str], stdin: Option<&str>) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(cwd)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn arc");
        {
            let mut pipe = child.stdin.take().expect("stdin is piped");
            if let Some(text) = stdin {
                pipe.write_all(text.as_bytes()).unwrap();
            }
        }
        child.wait_with_output().expect("wait for arc")
    }

    fn arc(&self, args: &[&str]) -> Output {
        self.run(&self.dir, args, None)
    }

    fn write_schema(&self, path: &str, content: &str) {
        let out = self.run(&self.dir, &["protocol", "write-file", path], Some(content));
        assert!(out.status.success(), "write-file: {}", stderr(&out));
    }

    /// Every path under the Protocol's folder, so a refusal can be shown to
    /// have left it as it was.
    fn tree(&self) -> Vec<String> {
        fn walk(dir: &Path, base: &Path, into: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                into.push(path.strip_prefix(base).unwrap().display().to_string());
                if path.is_dir() && !path.is_symlink() {
                    walk(&path, base, into);
                }
            }
        }
        let mut all = Vec::new();
        walk(&self.dir, &self.dir, &mut all);
        all.sort();
        all
    }

    /// One `tools/call` to a fresh `arc mcp` started in the Protocol's directory.
    #[cfg(feature = "mcp")]
    fn call(&self, tool: &str, arguments: Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn arc mcp");
        {
            let mut stdin = child.stdin.take().expect("stdin is piped");
            let request = json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": tool, "arguments": arguments },
            });
            writeln!(stdin, "{request}").unwrap();
        }
        let out = child.wait_with_output().expect("wait for arc mcp");
        assert!(out.status.success(), "arc mcp failed: {}", stderr(&out));
        let stdout = String::from_utf8(out.stdout).unwrap();
        let response: Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
        response["result"].clone()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout_json(out: &Output) -> Value {
    assert!(out.status.success(), "failed: {}", stderr(out));
    serde_json::from_slice(&out.stdout).expect("stdout is JSON")
}

/// `column -> type` of a FineType profile.
fn types(profile: &Value) -> Vec<(String, String)> {
    profile["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .map(|c| {
            (
                c["column"].as_str().unwrap().to_string(),
                c["type"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn profiles_table_columns() {
    if !common::finetype_cli_present() {
        return;
    }
    let protocol = Protocol::new(CONTACTS);
    let got = stdout_json(&protocol.arc(&["table", "profile", "contacts"]));
    assert_eq!(got["table"], "contacts");
    assert_eq!(got["rows_profiled"], 40);

    // The same rows as a CSV, handed to finetype directly.
    let csv = protocol._root.path().join("contacts.csv");
    let conn = duckdb::Connection::open(protocol.dir.join("data.duckdb")).unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT * FROM contacts) TO '{}' (HEADER)",
        csv.display()
    ))
    .unwrap();
    drop(conn);
    let direct = Command::new(common::finetype_bin())
        .args(["profile", "-o", "json", "-f"])
        .arg(&csv)
        .output()
        .unwrap();
    let direct: Value = serde_json::from_slice(&direct.stdout).unwrap();
    assert_eq!(types(&got), types(&direct));
    let named: Vec<String> = types(&got).into_iter().map(|(c, _)| c).collect();
    assert_eq!(named, ["joined", "email", "status"]);
    assert!(
        types(&got).iter().any(|(_, t)| t.contains("email")),
        "{got}"
    );
    assert!(types(&got).iter().any(|(_, t)| t.contains("date")), "{got}");
}

#[test]
fn json_schema_format_saves_through_write_file() {
    if !common::finetype_cli_present() {
        return;
    }
    let protocol = Protocol::new(CONTACTS);
    let out = protocol.arc(&["table", "profile", "contacts", "--format", "json-schema"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let schema = String::from_utf8(out.stdout).unwrap();
    // A clean JSON Schema: FineType's own, with an `$id` naming the table.
    let parsed: Value = serde_json::from_str(&schema).unwrap();
    assert_eq!(parsed["$id"], "finetype://contacts", "{schema}");
    assert!(parsed.get("rows_profiled").is_none(), "{schema}");
    assert!(parsed.get("table").is_none(), "{schema}");
    protocol.write_schema("schemas/contacts.json", &schema);

    let csv = protocol._root.path().join("contacts.csv");
    let conn = duckdb::Connection::open(protocol.dir.join("data.duckdb")).unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT * FROM contacts) TO '{}' (HEADER)",
        csv.display()
    ))
    .unwrap();
    drop(conn);
    let checked = Command::new(common::finetype_bin())
        .arg("validate")
        .arg(&csv)
        .arg(protocol.dir.join("schemas/contacts.json"))
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "finetype validate: {}{}",
        String::from_utf8_lossy(&checked.stdout),
        String::from_utf8_lossy(&checked.stderr)
    );
}

#[test]
fn empty_table_says_so() {
    let protocol = Protocol::new("CREATE TABLE nothing (a VARCHAR, b INTEGER);");
    let got = stdout_json(&protocol.arc(&["table", "profile", "nothing"]));
    assert_eq!(got["rows_profiled"], 0);
    assert_eq!(got["table"], "nothing");
    assert!(
        got["message"].as_str().unwrap().contains("no rows"),
        "{got}"
    );

    // No schema can come from no rows, and nothing is written.
    let before = protocol.tree();
    let out = protocol.arc(&["table", "profile", "nothing", "--format", "json-schema"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("no rows to infer a schema from"),
        "{}",
        stderr(&out)
    );
    assert!(out.stdout.is_empty());
    assert_eq!(protocol.tree(), before);
}

#[test]
fn refuses_missing_table() {
    let protocol = Protocol::new(CONTACTS);
    let before = protocol.tree();
    let out = protocol.arc(&["table", "profile", "nope"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("no table or view named nope"), "{err}");
    assert!(err.contains("contacts"), "{err}");
    assert_eq!(protocol.tree(), before);
}

#[test]
#[cfg(feature = "mcp")]
fn mcp_table_profile_matches_the_command() {
    if !common::finetype_cli_present() {
        return;
    }
    let protocol = Protocol::new(CONTACTS);
    let cli = stdout_json(&protocol.arc(&["table", "profile", "contacts", "--sample-size", "10"]));
    let result = protocol.call(
        "table_profile",
        json!({ "table": "contacts", "sample_size": 10 }),
    );
    assert_ne!(result["isError"], true, "{result}");
    let mcp: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp["rows_profiled"], 10);
    assert_eq!(types(&mcp), types(&cli));
}

#[test]
fn validate_table_passes_its_own_schema() {
    if !common::finetype_cli_present() || !extension_present() {
        return;
    }
    let protocol = Protocol::new(CONTACTS);
    let out = protocol.arc(&["table", "profile", "contacts", "--format", "json-schema"]);
    assert!(out.status.success(), "{}", stderr(&out));
    protocol.write_schema(
        "schemas/contacts.json",
        &String::from_utf8(out.stdout).unwrap(),
    );

    let out = protocol.arc(&[
        "table",
        "validate",
        "contacts",
        "--schema",
        "schemas/contacts.json",
    ]);
    let got = stdout_json(&out);
    assert_eq!(got["valid"], true, "{got}");
    assert_eq!(got["table"], "contacts");
    assert_eq!(got["schema"], "schemas/contacts.json");
    assert!(got["columns"].as_array().unwrap().len() >= 3, "{got}");

    #[cfg(feature = "mcp")]
    {
        let result = protocol.call(
            "table_validate",
            json!({ "table": "contacts", "schema": "schemas/contacts.json" }),
        );
        assert_ne!(result["isError"], true, "{result}");
        assert_eq!(result["structuredContent"]["valid"], true, "{result}");
    }
}

#[test]
fn validate_table_reports_rejects() {
    if !extension_present() {
        return;
    }
    let protocol = Protocol::new(CONTACTS);
    protocol.write_schema(
        "schemas/strict.json",
        r#"{"type":"object","properties":{"status":{"type":"string","enum":["open"]}}}"#,
    );
    let out = protocol.arc(&[
        "table",
        "validate",
        "contacts",
        "--schema",
        "schemas/strict.json",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let got: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(got["valid"], false, "{got}");
    let status = got["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column_name"] == "status")
        .unwrap_or_else(|| panic!("no status column in {got}"));
    assert_eq!(status["rejects"], 20, "{got}");
    assert_eq!(status["total"], 40, "{got}");
    assert!(!status["sample_message"].as_str().unwrap().is_empty());
}

#[test]
fn validate_refuses_schema_outside_protocol() {
    let protocol = Protocol::new(CONTACTS);
    let outside = protocol._root.path().join("outside.json");
    std::fs::write(&outside, "{}").unwrap();
    let before = protocol.tree();
    for schema in ["../outside.json", outside.to_str().unwrap()] {
        let out = protocol.arc(&["table", "validate", "contacts", "--schema", schema]);
        assert!(!out.status.success(), "{schema}");
        let err = stderr(&out);
        assert!(err.contains("outside the Protocol folder"), "{err}");
    }
    #[cfg(feature = "mcp")]
    {
        let result = protocol.call(
            "table_validate",
            json!({ "table": "contacts", "schema": "../outside.json" }),
        );
        assert_eq!(result["isError"], true, "{result}");
    }
    assert_eq!(protocol.tree(), before);
}

/// Whether DuckDB's local extension cache holds `finetype`, for tests that unset
/// `FINETYPE_DUCKDB_EXT` and rely on the community fallback without requiring network.
fn community_extension_cached() -> bool {
    if let Ok(conn) = duckdb::Connection::open_in_memory()
        && conn.execute_batch("LOAD finetype;").is_ok()
    {
        return true;
    }
    assert!(
        std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
        "ARCFORM_REQUIRE_FINETYPE_EXT is set, so this run promised the community finetype \
         extension in DuckDB's local cache, but `LOAD finetype` failed"
    );
    eprintln!("skipping: finetype is not in DuckDB's local extension cache");
    false
}

#[test]
#[ignore = "reads the community finetype build from DuckDB's cache; release.yml runs it against the live registry"]
fn validate_table_works_without_env_var() {
    if !community_extension_cached() {
        return;
    }
    let protocol = Protocol::new(CONTACTS);
    protocol.write_schema(
        "schemas/status.json",
        r#"{"type":"object","properties":{"status":{"type":"string","enum":["open","closed"]}}}"#,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&protocol.dir)
        .env("ARCFORM_HISTORY_DIR", &protocol.history)
        .env_remove("FINETYPE_DUCKDB_EXT")
        .args([
            "table",
            "validate",
            "contacts",
            "--schema",
            "schemas/status.json",
        ])
        .output()
        .unwrap();
    let got = stdout_json(&out);
    assert_eq!(got["valid"], true, "{got}");
}

#[test]
fn validate_missing_extension_says_what_to_do() {
    let protocol = Protocol::new(CONTACTS);
    protocol.write_schema("schemas/any.json", "{}");

    // 1. An explicit FINETYPE_DUCKDB_EXT pointing at nothing fails closed and names it.
    let missing = protocol._root.path().join("no-such.duckdb_extension");
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&protocol.dir)
        .env("ARCFORM_HISTORY_DIR", &protocol.history)
        .env("FINETYPE_DUCKDB_EXT", &missing)
        .args([
            "table",
            "validate",
            "contacts",
            "--schema",
            "schemas/any.json",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("FINETYPE_DUCKDB_EXT"), "{err}");
    assert!(err.contains(&missing.display().to_string()), "{err}");

    // 2. With FINETYPE_DUCKDB_EXT unset and DuckDB unable to load/install the community
    // extension, the error tells the user what to do.
    let bad_home = protocol._root.path().join("not-a-dir");
    std::fs::write(&bad_home, b"not a directory").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(&protocol.dir)
        .env("ARCFORM_HISTORY_DIR", &protocol.history)
        .env("HOME", &bad_home)
        .env_remove("FINETYPE_DUCKDB_EXT")
        .args([
            "table",
            "validate",
            "contacts",
            "--schema",
            "schemas/any.json",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("INSTALL finetype FROM community"), "{err}");
    assert!(err.contains("FINETYPE_DUCKDB_EXT"), "{err}");
}

#[test]
fn refuses_a_sample_size_of_nothing() {
    let protocol = Protocol::new(CONTACTS);
    let before = protocol.tree();
    let out = protocol.arc(&["table", "profile", "contacts", "--sample-size", "0"]);
    assert!(!out.status.success());
    #[cfg(feature = "mcp")]
    {
        let result = protocol.call(
            "table_profile",
            json!({ "table": "contacts", "sample_size": 0 }),
        );
        assert_eq!(result["isError"], true, "{result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("at least 1"),
            "{result}"
        );
    }
    assert_eq!(protocol.tree(), before);
}

#[test]
fn validate_table_handles_numeric_and_boolean_json_schema_types() {
    if !extension_present() {
        return;
    }
    let protocol = Protocol::new(
        "CREATE TABLE trips (
            vendor_id BIGINT,
            passenger_count DOUBLE,
            fare_amount DOUBLE,
            mta_tax DECIMAL(10, 2),
            is_airport BOOLEAN,
            zone_code VARCHAR
        );
        INSERT INTO trips VALUES
            (1, 2.0, 18.50, 0.50, true, '132'),
            (2, NULL, 0.00, 0.50, false, '138'),
            (1, 1.0, 42.25, 0.50, true, '');",
    );
    protocol.write_schema(
        "schemas/trips_ok.json",
        r#"{
            "type": "object",
            "properties": {
                "vendor_id": {"type": "integer", "minimum": 1, "maximum": 6, "enum": [1, 2]},
                "passenger_count": {"type": ["integer", "null"], "minimum": 1},
                "fare_amount": {"type": "number", "minimum": 0, "maximum": 500},
                "mta_tax": {"type": "number", "const": 0.5},
                "is_airport": {"type": "boolean"},
                "zone_code": {"type": "integer", "minimum": 1, "maximum": 265}
            }
        }"#,
    );
    let out = protocol.arc(&[
        "table",
        "validate",
        "trips",
        "--schema",
        "schemas/trips_ok.json",
    ]);
    let got = stdout_json(&out);
    assert_eq!(got["valid"], true, "{got}");

    #[cfg(feature = "mcp")]
    {
        let result = protocol.call(
            "table_validate",
            json!({ "table": "trips", "schema": "schemas/trips_ok.json" }),
        );
        assert_ne!(result["isError"], true, "{result}");
        assert_eq!(result["structuredContent"]["valid"], true, "{result}");
    }

    // Tighten bounds so rows genuinely reject (pairing with the passing schema above).
    protocol.write_schema(
        "schemas/trips_strict.json",
        r#"{
            "type": "object",
            "properties": {
                "vendor_id": {"type": "integer", "enum": [1]},
                "fare_amount": {"type": "number", "exclusiveMinimum": 0},
                "is_airport": {"type": "boolean", "const": true}
            }
        }"#,
    );
    let fail = protocol.arc(&[
        "table",
        "validate",
        "trips",
        "--schema",
        "schemas/trips_strict.json",
    ]);
    assert_eq!(fail.status.code(), Some(1), "{}", stderr(&fail));
    let report: Value = serde_json::from_slice(&fail.stdout).expect("stdout is JSON");
    assert_eq!(report["valid"], false, "{report}");
    for col_name in ["vendor_id", "fare_amount", "is_airport"] {
        let col = report["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["column_name"] == col_name)
            .unwrap_or_else(|| panic!("missing {col_name} in {report}"));
        assert_eq!(col["rejects"], 1, "{col_name}: {report}");
        assert!(!col["sample_message"].as_str().unwrap().is_empty());
    }
}

#[test]
fn validate_table_enforces_checksum_label_via_extension_fallback() {
    if !extension_present() {
        return;
    }
    let protocol = Protocol::new(
        "CREATE TABLE books (isbn VARCHAR);
         INSERT INTO books VALUES ('0306406152'), ('0306406152'), ('0306406153');",
    );
    protocol.write_schema(
        "schemas/books.json",
        r#"{
            "type": "object",
            "properties": {
                "isbn": {
                    "type": "string",
                    "pattern": "^[0-9]{9}[0-9X]$",
                    "x-finetype-label": "identity.commerce.isbn"
                }
            }
        }"#,
    );
    let out = protocol.arc(&[
        "table",
        "validate",
        "books",
        "--schema",
        "schemas/books.json",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let got: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(got["valid"], false, "{got}");
    let isbn = got["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column_name"] == "isbn")
        .unwrap();
    assert_eq!(isbn["total"], 3, "{got}");
    assert_eq!(isbn["rejects"], 1, "{got}");
    assert!(
        isbn["sample_message"]
            .as_str()
            .unwrap()
            .contains("check digit"),
        "{got}"
    );

    // A BIGINT numeric column with `type: integer`, `minimum`, and a check-digit
    // `x-finetype-label` validates natively first and checks the digit as text
    // without rejecting valid integers on `[type]`.
    let numeric_books = Protocol::new(
        "CREATE TABLE ean_books (ean13 BIGINT, ref_id BIGINT);
         INSERT INTO ean_books VALUES (9780306406157, 10), (9780306406158, 20), (0, 30);",
    );
    numeric_books.write_schema(
        "schemas/ean_books.json",
        r#"{
            "type": "object",
            "properties": {
                "ean13": {
                    "type": "integer",
                    "minimum": 1,
                    "x-finetype-label": "identity.commerce.isbn"
                },
                "ref_id": {
                    "type": "integer",
                    "format": "int64",
                    "minimum": 1
                }
            }
        }"#,
    );
    let out = numeric_books.arc(&[
        "table",
        "validate",
        "ean_books",
        "--schema",
        "schemas/ean_books.json",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let got: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(got["valid"], false, "{got}");
    let ref_col = got["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column_name"] == "ref_id")
        .unwrap();
    assert_eq!(ref_col["rejects"], 0, "format: int64 must pass: {got}");
    let ean_col = got["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column_name"] == "ean13")
        .unwrap();
    // Row 1 (9780306406157) passes both minimum and ISBN-13 check digit;
    // Row 2 (9780306406158) fails check digit; Row 3 (0) fails minimum: 1.
    assert_eq!(ean_col["total"], 3, "{got}");
    assert_eq!(ean_col["rejects"], 2, "{got}");

    // When all rows pass the native check, only the bad check digit fails and
    // its message surfaces from the extension branch.
    let ean_pass_native = Protocol::new(
        "CREATE TABLE ean_only (ean13 BIGINT);
         INSERT INTO ean_only VALUES (9780306406157), (9780306406158);",
    );
    ean_pass_native.write_schema(
        "schemas/ean_only.json",
        r#"{
            "type": "object",
            "properties": {
                "ean13": {
                    "type": "integer",
                    "minimum": 1,
                    "x-finetype-label": "identity.commerce.isbn"
                }
            }
        }"#,
    );
    let out = ean_pass_native.arc(&[
        "table",
        "validate",
        "ean_only",
        "--schema",
        "schemas/ean_only.json",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let got: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let col = &got["columns"][0];
    assert_eq!(col["total"], 2, "{got}");
    assert_eq!(col["rejects"], 1, "{got}");
    assert!(
        col["sample_message"]
            .as_str()
            .unwrap()
            .contains("check digit"),
        "{got}"
    );

    // DOUBLE and DECIMAL columns holding integral ISBN-13 values under
    // `type: integer` must strip trailing `.0`/`.00` before check-digit
    // verification so valid identifiers pass and bad check digits fail.
    let float_dec_clean = Protocol::new(
        "CREATE TABLE ean_float_dec (ean_dbl DOUBLE, ean_dec DECIMAL(15, 2));
         INSERT INTO ean_float_dec VALUES (9780306406157.0, 9780306406157.00), (NULL, NULL);",
    );
    float_dec_clean.write_schema(
        "schemas/ean_fd.json",
        r#"{
            "type": "object",
            "properties": {
                "ean_dbl": {"type": "integer", "x-finetype-label": "identity.commerce.isbn"},
                "ean_dec": {"type": "integer", "x-finetype-label": "identity.commerce.isbn"}
            }
        }"#,
    );
    let ok = stdout_json(&float_dec_clean.arc(&[
        "table",
        "validate",
        "ean_float_dec",
        "--schema",
        "schemas/ean_fd.json",
    ]));
    assert_eq!(ok["valid"], true, "{ok}");

    let float_dec_bad = Protocol::new(
        "CREATE TABLE ean_float_dec (ean_dbl DOUBLE, ean_dec DECIMAL(15, 2));
         INSERT INTO ean_float_dec VALUES
            (9780306406157.0, 9780306406157.00),
            (9780306406158.0, 9780306406158.00);",
    );
    float_dec_bad.write_schema(
        "schemas/ean_fd.json",
        r#"{
            "type": "object",
            "properties": {
                "ean_dbl": {"type": "integer", "x-finetype-label": "identity.commerce.isbn"},
                "ean_dec": {"type": "integer", "x-finetype-label": "identity.commerce.isbn"}
            }
        }"#,
    );
    let fail = float_dec_bad.arc(&[
        "table",
        "validate",
        "ean_float_dec",
        "--schema",
        "schemas/ean_fd.json",
    ]);
    assert_eq!(fail.status.code(), Some(1), "{}", stderr(&fail));
    let got: Value = serde_json::from_slice(&fail.stdout).expect("stdout is JSON");
    assert_eq!(got["valid"], false, "{got}");
    for col_name in ["ean_dbl", "ean_dec"] {
        let c = got["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["column_name"] == col_name)
            .unwrap();
        assert_eq!(c["total"], 2, "{col_name}: {got}");
        assert_eq!(c["rejects"], 1, "{col_name}: {got}");
        assert!(
            c["sample_message"]
                .as_str()
                .unwrap()
                .contains("check digit"),
            "{col_name}: {got}"
        );
    }

    // Untyped label-only schema on a DOUBLE column strips trailing `.0` too.
    float_dec_clean.write_schema(
        "schemas/ean_label_only.json",
        r#"{
            "type": "object",
            "properties": {
                "ean_dbl": {"x-finetype-label": "identity.commerce.isbn"}
            }
        }"#,
    );
    let ok = stdout_json(&float_dec_clean.arc(&[
        "table",
        "validate",
        "ean_float_dec",
        "--schema",
        "schemas/ean_label_only.json",
    ]));
    assert_eq!(ok["valid"], true, "{ok}");

    float_dec_bad.write_schema(
        "schemas/ean_label_only.json",
        r#"{
            "type": "object",
            "properties": {
                "ean_dbl": {"x-finetype-label": "identity.commerce.isbn"}
            }
        }"#,
    );
    let fail = float_dec_bad.arc(&[
        "table",
        "validate",
        "ean_float_dec",
        "--schema",
        "schemas/ean_label_only.json",
    ]);
    assert_eq!(fail.status.code(), Some(1), "{}", stderr(&fail));
    let got: Value = serde_json::from_slice(&fail.stdout).expect("stdout is JSON");
    let ean_dbl = got["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column_name"] == "ean_dbl")
        .unwrap();
    assert_eq!(ean_dbl["rejects"], 1, "{got}");
    assert!(
        ean_dbl["sample_message"]
            .as_str()
            .unwrap()
            .contains("check digit"),
        "{got}"
    );
}

#[test]
#[cfg(feature = "mcp")]
fn validate_table_handles_large_table_within_mcp_timeout() {
    if !extension_present() {
        return;
    }
    let protocol = Protocol::new(
        "CREATE TABLE large_trips AS SELECT
            (range % 6 + 1)::BIGINT AS vendor_id,
            CASE WHEN range = 299999 THEN -10.0 ELSE (range % 1000) / 10.0 END AS fare_amount,
            CASE WHEN range % 2 = 0 THEN 'Y' ELSE 'N' END AS flag,
            strftime(TIMESTAMP '2024-01-01 00:00:00' + INTERVAL (range) SECOND, '%Y-%m-%d %H:%M:%S') AS pickup_ts
         FROM range(300000);",
    );
    protocol.write_schema(
        "schemas/large_trips.json",
        r#"{
            "type": "object",
            "properties": {
                "vendor_id": {"type": "integer", "minimum": 1, "maximum": 6},
                "fare_amount": {"type": "number", "minimum": 0, "maximum": 500},
                "flag": {"type": "string", "enum": ["Y", "N"]},
                "pickup_ts": {"type": "string", "pattern": "^\\d{4}-\\d{2}-\\d{2} \\d{2}:\\d{2}:\\d{2}$"}
            }
        }"#,
    );
    let start = std::time::Instant::now();
    let result = protocol.call(
        "table_validate",
        json!({ "table": "large_trips", "schema": "schemas/large_trips.json" }),
    );
    let elapsed = start.elapsed();
    assert_ne!(result["isError"], true, "{result}");
    let sc = &result["structuredContent"];
    assert_eq!(sc["valid"], false, "{sc}");
    let fare = sc["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["column_name"] == "fare_amount")
        .unwrap();
    assert_eq!(fare["total"], 300_000, "{sc}");
    assert_eq!(fare["rejects"], 1, "{sc}");
    assert!(
        elapsed.as_secs() < 15,
        "300k-row MCP table_validate took {:?}, risking MCP's 60s timeout",
        elapsed
    );
}

#[test]
fn validate_refuses_malformed_schema_file() {
    if !extension_present() {
        return;
    }
    let protocol = Protocol::new(CONTACTS);
    std::fs::create_dir_all(protocol.dir.join("schemas")).unwrap();
    // 1. Invalid JSON must fail closed rather than returning an empty (passing) report.
    std::fs::write(protocol.dir.join("schemas/corrupt.json"), "{not valid json").unwrap();
    let out = protocol.arc(&[
        "table",
        "validate",
        "contacts",
        "--schema",
        "schemas/corrupt.json",
    ]);
    assert!(!out.status.success(), "corrupt JSON schema must be refused");
    assert!(
        stderr(&out).contains("parse schema"),
        "expected schema parse error; got: {}",
        stderr(&out)
    );
    assert!(out.stdout.is_empty(), "refusal must not emit a JSON report");

    // 2. Non-object `properties` must also fail closed.
    std::fs::write(
        protocol.dir.join("schemas/bad_props.json"),
        r#"{"type":"object","properties":"nope"}"#,
    )
    .unwrap();
    let out = protocol.arc(&[
        "table",
        "validate",
        "contacts",
        "--schema",
        "schemas/bad_props.json",
    ]);
    assert!(
        !out.status.success(),
        "non-object properties must be refused"
    );
    assert!(
        stderr(&out).contains("properties"),
        "expected properties error; got: {}",
        stderr(&out)
    );
}
