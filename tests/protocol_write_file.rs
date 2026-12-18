//! `arc protocol write-file` and the `arc mcp` tool `protocol_write_file`: a
//! Protocol's schema, chart, dashboard, check query and README files written
//! through arc, each recorded in the file's own history, asked of the real
//! `arc` binary.
//!
//!   1. **write** — a schema, a chart, a dashboard, a check query and a README
//!      land where they belong and each is a version of its file;
//!   2. **refuse** — a path outside the Protocol, a place arc does not write,
//!      content that does not parse, `report.md` and a folder with no spec are
//!      each refused with the folder untouched;
//!   3. **mcp** — `protocol_write_file` writes the bytes the command writes.
//!
//! Each run points `ARCFORM_HISTORY_DIR` at a directory of its own.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
#[cfg(feature = "mcp")]
use serde_json::json;

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let protocol = Protocol {
            dir: root.path().join("rates"),
            history: root.path().join("history"),
            _root: root,
        };
        let out = protocol.run(protocol._root.path(), &["create-protocol", "rates"], None);
        assert!(out.status.success(), "create-protocol: {}", stderr(&out));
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

    fn write(&self, path: &str, content: &str) -> Output {
        self.run(&self.dir, &["protocol", "write-file", path], Some(content))
    }

    fn history_lines(&self, file: &str) -> usize {
        let out = self.run(&self.dir, &["history", "list", "--file", file], None);
        assert!(out.status.success(), "history list: {}", stderr(&out));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.contains(" bytes  "))
            .count()
    }

    /// Every path under the Protocol's folder, sorted, so a refusal can be
    /// shown to have left the folder as it was.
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
        let mut paths = Vec::new();
        walk(&self.dir, &self.dir, &mut paths);
        paths.sort();
        paths
    }

    #[cfg(feature = "mcp")]
    fn call(&self, arguments: Value) -> Value {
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
                "params": { "name": "protocol_write_file", "arguments": arguments },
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

const SCHEMA: &str = r#"{"fields": [{"name": "rate", "type": "number"}]}"#;
const PANEL: &str = "plot:\n  mark: line\n";
const CHECK_SQL: &str = "SELECT id, amount FROM sales WHERE amount < 0;\n";

#[test]
fn writes_schema_and_records_history() {
    let protocol = Protocol::new();
    let out = protocol.write("schemas/rates.json", SCHEMA);
    assert!(out.status.success(), "write failed: {}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("schemas/rates.json")).unwrap(),
        SCHEMA
    );
    assert_eq!(protocol.history_lines("schemas/rates.json"), 1);
}

#[test]
fn writes_chart_under_charts() {
    let protocol = Protocol::new();
    let out = protocol.write("charts/trend.yaml", PANEL);
    assert!(out.status.success(), "write failed: {}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("charts/trend.yaml")).unwrap(),
        PANEL
    );
    assert_eq!(protocol.history_lines("charts/trend.yaml"), 1);

    let readme = protocol.write("README.md", "# Rates\n");
    assert!(readme.status.success(), "readme: {}", stderr(&readme));
    assert_eq!(protocol.history_lines("README.md"), 1);
}

#[test]
fn writes_a_linked_view_dashboard_with_a_top_level_vconcat() {
    let protocol = Protocol::new();
    let dashboard = "vconcat:\n  - plot:\n      - mark: line\n  - chart: trend\n";
    let out = protocol.write("dashboards/linked.yaml", dashboard);
    assert!(out.status.success(), "write failed: {}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("dashboards/linked.yaml")).unwrap(),
        dashboard
    );
    assert_eq!(protocol.history_lines("dashboards/linked.yaml"), 1);
}

#[test]
fn a_dashboard_that_only_names_charts_is_written() {
    let protocol = Protocol::new();
    let out = protocol.write(
        "dashboards/two.yaml",
        "hconcat:\n  - chart: a\n  - chart: b\n",
    );
    assert!(out.status.success(), "write failed: {}", stderr(&out));
}

#[test]
fn refuses_path_outside_protocol() {
    let protocol = Protocol::new();
    let before = protocol.tree();
    let outside = protocol._root.path().join("x.json");
    let absolute = outside.display().to_string();
    for path in ["../x.json", absolute.as_str()] {
        let out = protocol.write(path, SCHEMA);
        assert!(!out.status.success(), "{path} was written");
        assert_eq!(protocol.tree(), before, "{path} changed the folder");
    }
    assert!(!outside.exists());
}

#[cfg(unix)]
#[test]
fn refuses_a_link_that_leaves_the_protocol() {
    let protocol = Protocol::new();
    let elsewhere = protocol._root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, protocol.dir.join("charts")).unwrap();
    let before = protocol.tree();
    let out = protocol.write("charts/trend.yaml", PANEL);
    assert!(!out.status.success());
    assert_eq!(protocol.tree(), before);
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn refuses_a_file_that_is_a_link_to_outside_and_replaces_a_dangling_one() {
    let protocol = Protocol::new();
    let charts = protocol.dir.join("charts");
    std::fs::create_dir(&charts).unwrap();
    let target = protocol._root.path().join("outside.yaml");
    std::fs::write(&target, "plot: {}\n").unwrap();
    std::os::unix::fs::symlink(&target, charts.join("trend.yaml")).unwrap();
    let before = protocol.tree();
    let out = protocol.write("charts/trend.yaml", PANEL);
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "plot: {}\n");
    assert_eq!(protocol.tree(), before);

    // A dangling link inside the folder is replaced, and nothing lands outside.
    std::fs::remove_file(charts.join("trend.yaml")).unwrap();
    let gone = protocol._root.path().join("gone.yaml");
    std::os::unix::fs::symlink(&gone, charts.join("old.yaml")).unwrap();
    let out = protocol.write("charts/old.yaml", PANEL);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(charts.join("old.yaml")).unwrap(),
        PANEL
    );
    assert!(!gone.exists());
}

#[test]
fn keeps_what_it_replaces_and_both_quick_writes() {
    let protocol = Protocol::new();
    std::fs::write(protocol.dir.join("README.md"), "by hand\n").unwrap();
    assert!(protocol.write("README.md", "first\n").status.success());
    assert!(protocol.write("README.md", "second\n").status.success());
    assert_eq!(protocol.history_lines("README.md"), 3);

    let list = protocol.run(
        &protocol.dir,
        &["history", "list", "--file", "README.md", "--json"],
        None,
    );
    let entries: Value = serde_json::from_slice(&list.stdout).unwrap();
    let mut texts = Vec::new();
    for entry in entries.as_array().unwrap() {
        let id = entry["id"].as_str().unwrap();
        let shown = protocol.run(
            &protocol.dir,
            &["history", "show", id, "--file", "README.md"],
            None,
        );
        texts.push(String::from_utf8(shown.stdout).unwrap());
    }
    for kept in ["by hand\n", "first\n", "second\n"] {
        assert!(
            texts.iter().any(|t| t == kept),
            "{kept:?} missing: {texts:?}"
        );
    }
}

#[test]
fn refuses_unlisted_path() {
    let protocol = Protocol::new();
    let before = protocol.tree();
    let out = protocol.write("models/x.sql", "select 1");
    assert!(!out.status.success());
    let message = stderr(&out);
    for place in [
        "schemas/<name>.json",
        "charts/<name>.yaml",
        "dashboards/<name>.yaml",
        "checks/<name>.sql",
        "README.md",
        "report.md",
    ] {
        assert!(message.contains(place), "{place} missing from: {message}");
    }
    assert_eq!(protocol.tree(), before);
}

#[test]
fn refuses_invalid_schema_json() {
    let protocol = Protocol::new();
    let before = protocol.tree();
    let out = protocol.write("schemas/rates.json", "{not json");
    assert!(!out.status.success());
    assert!(stderr(&out).contains("JSON"), "{}", stderr(&out));
    assert_eq!(protocol.tree(), before);

    for place in ["charts/trend.yaml", "dashboards/trend.yaml"] {
        let out = protocol.write(place, "title: no plot\n");
        assert!(!out.status.success(), "{place} was written");
        assert!(stderr(&out).contains("plot"), "{}", stderr(&out));
        assert_eq!(protocol.tree(), before);
    }
}

#[test]
fn refuses_report_and_names_report_write() {
    let protocol = Protocol::new();
    let before = protocol.tree();
    let out = protocol.write("report.md", "# Findings\n");
    assert!(!out.status.success());
    assert!(stderr(&out).contains("report_write"), "{}", stderr(&out));
    assert!(
        !stderr(&out).contains("invalid manifest"),
        "{}",
        stderr(&out)
    );
    assert_eq!(protocol.tree(), before);
}

#[test]
fn refuses_without_arcform_yaml() {
    let root = tempfile::tempdir().unwrap();
    let history = root.path().join("history");
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(root.path())
        .env("ARCFORM_HISTORY_DIR", &history)
        .args(["protocol", "write-file", "README.md"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("arcform.yaml"), "{}", stderr(&out));
    assert!(!root.path().join("README.md").exists());
}

#[test]
#[cfg(feature = "mcp")]
fn mcp_writes_the_bytes_the_command_writes() {
    let protocol = Protocol::new();
    let result = protocol.call(json!({ "path": "schemas/rates.json", "content": SCHEMA }));
    assert_ne!(result["isError"], true, "{result}");
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["kind"], "schema");
    assert_eq!(body["warnings"], json!([]));
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("schemas/rates.json")).unwrap(),
        SCHEMA
    );
    assert_eq!(protocol.history_lines("schemas/rates.json"), 1);

    let before = protocol.tree();
    let result = protocol.call(json!({ "path": "report.md", "content": "x" }));
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("report_write"),
        "{result}"
    );
    assert_eq!(protocol.tree(), before);
}

#[cfg(unix)]
#[test]
fn a_failed_write_leaves_no_checkpoint_line_in_the_log() {
    use std::os::unix::fs::PermissionsExt;
    let protocol = Protocol::new();
    std::fs::write(protocol.dir.join("README.md"), "by hand\n").unwrap();
    let log = || std::fs::read(protocol.dir.join("protocol-versions.jsonl")).unwrap_or_default();
    let before = log();
    // A folder that cannot take a new file makes the atomic write fail.
    let locked = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(&protocol.dir, locked).unwrap();
    let out = protocol.write("README.md", "new\n");
    std::fs::set_permissions(&protocol.dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    if out.status.success() {
        return; // running with rights that ignore the mode: nothing to show
    }
    assert_eq!(log(), before);
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("README.md")).unwrap(),
        "by hand\n"
    );
}

#[test]
fn writes_check_records_history_and_restores() {
    let protocol = Protocol::new();
    let out = protocol.write("checks/no_negatives.sql", CHECK_SQL);
    assert!(out.status.success(), "write failed: {}", stderr(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("wrote checks/no_negatives.sql as a check"),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("checks/no_negatives.sql")).unwrap(),
        CHECK_SQL
    );
    assert_eq!(protocol.history_lines("checks/no_negatives.sql"), 1);

    let updated = "WITH bad AS (SELECT id FROM sales WHERE amount <= 0) SELECT * FROM bad;\n";
    let out2 = protocol.write("checks/no_negatives.sql", updated);
    assert!(out2.status.success(), "overwrite failed: {}", stderr(&out2));
    assert_eq!(protocol.history_lines("checks/no_negatives.sql"), 2);

    let list = protocol.run(
        &protocol.dir,
        &[
            "history",
            "list",
            "--file",
            "checks/no_negatives.sql",
            "--json",
        ],
        None,
    );
    assert!(list.status.success(), "history list: {}", stderr(&list));
    let entries: Value = serde_json::from_slice(&list.stdout).unwrap();
    let first_id = entries.as_array().unwrap()[0]["id"].as_str().unwrap();
    let restore = protocol.run(
        &protocol.dir,
        &[
            "history",
            "restore",
            first_id,
            "--file",
            "checks/no_negatives.sql",
        ],
        None,
    );
    assert!(restore.status.success(), "restore: {}", stderr(&restore));
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("checks/no_negatives.sql")).unwrap(),
        CHECK_SQL
    );
}

#[test]
fn refuses_invalid_check_sql_and_paths() {
    let protocol = Protocol::new();
    let before = protocol.tree();

    for (sql, needle) in [
        ("", "no SQL statement"),
        ("-- only a comment\n", "no SQL statement"),
        ("SELECT FROM WHERE", "not valid SQL"),
        ("SELECT 1; SELECT 2;", "2 statements"),
        ("CREATE TABLE t AS SELECT 1;", "not a query"),
        ("DROP TABLE sales;", "not a query"),
    ] {
        let out = protocol.write("checks/bad.sql", sql);
        assert!(!out.status.success(), "{sql:?} should be refused");
        let err = stderr(&out);
        assert!(err.contains(needle), "{sql:?} gave: {err}");
        assert_eq!(protocol.tree(), before, "{sql:?} changed the folder");
    }

    for bad_path in ["checks/.sql", "checks/nested/bad.sql", "checks/bad.txt"] {
        let out = protocol.write(bad_path, CHECK_SQL);
        assert!(!out.status.success(), "{bad_path} should be refused");
        assert_eq!(protocol.tree(), before, "{bad_path} changed the folder");
    }
}

#[cfg(unix)]
#[test]
fn refuses_a_check_link_that_leaves_the_protocol() {
    let protocol = Protocol::new();
    let elsewhere = protocol._root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, protocol.dir.join("checks")).unwrap();
    let before = protocol.tree();
    let out = protocol.write("checks/no_negatives.sql", CHECK_SQL);
    assert!(!out.status.success());
    assert_eq!(protocol.tree(), before);
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
#[cfg(feature = "mcp")]
fn mcp_writes_and_refuses_check_sql() {
    let protocol = Protocol::new();
    let result = protocol.call(json!({
        "path": "checks/no_negatives.sql",
        "content": CHECK_SQL,
    }));
    assert_ne!(result["isError"], true, "{result}");
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["path"], "checks/no_negatives.sql");
    assert_eq!(body["kind"], "check");
    assert_eq!(body["warnings"], json!([]));
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("checks/no_negatives.sql")).unwrap(),
        CHECK_SQL
    );
    assert_eq!(protocol.history_lines("checks/no_negatives.sql"), 1);

    let before = protocol.tree();
    for (sql, needle) in [
        ("CREATE TABLE t AS SELECT 1;", "not a query"),
        ("SELECT 1; SELECT 2;", "2 statements"),
        ("SELECT FROM WHERE", "not valid SQL"),
    ] {
        let result = protocol.call(json!({
            "path": "checks/rejected.sql",
            "content": sql,
        }));
        assert_eq!(result["isError"], true, "{sql:?}: {result}");
        let msg = result["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains(needle), "{sql:?}: {msg}");
        assert_eq!(protocol.tree(), before, "{sql:?} changed the folder");
    }
}

#[test]
fn check_written_via_write_file_runs_as_check_step() {
    let protocol = Protocol::new();
    let rec = protocol.run(
        &protocol.dir,
        &[
            "sql",
            "record",
            "SELECT 1 AS id, 10 AS amount UNION ALL SELECT 2 AS id, -5 AS amount",
            "--name",
            "sales",
        ],
        None,
    );
    assert!(rec.status.success(), "sql record: {}", stderr(&rec));

    let write = protocol.write("checks/no_negatives.sql", CHECK_SQL);
    assert!(write.status.success(), "write-file: {}", stderr(&write));

    let edit = protocol.run(
        &protocol.dir,
        &[
            "edit-protocol",
            "append",
            "steps",
            "  - name: no_negatives\n    check: checks/no_negatives.sql\n    risk: negative amounts distort totals\n    severity: warn",
        ],
        None,
    );
    assert!(edit.status.success(), "edit-protocol: {}", stderr(&edit));

    let run = protocol.run(&protocol.dir, &["run"], None);
    assert!(run.status.success(), "arc run: {}", stderr(&run));

    let checks = protocol.run(&protocol.dir, &["runs", "show", "--checks", "--json"], None);
    assert!(checks.status.success(), "runs show: {}", stderr(&checks));
    let report: Value = serde_json::from_slice(&checks.stdout).unwrap();
    let check = &report["checks"][0];
    assert_eq!(check["name"], "no_negatives");
    assert_eq!(check["severity"], "warn");
    assert_eq!(check["success"], false);
    assert_eq!(check["rows_returned"], 1);
}

#[test]
fn writes_check_in_declared_connection_dialect_and_refuses_non_queries() {
    let protocol = Protocol::new();
    std::fs::write(
        protocol.dir.join("arcform.yaml"),
        "name: bq\nconnections:\n  wh:\n    type: bigquery\n    database: my-proj\nsteps: []\n",
    )
    .unwrap();

    let bq_query = "SELECT ARRAY<INT64>[1, 2] FROM `my-proj.analytics.orders`;\n";
    let ok = protocol.write("checks/bq_negatives.sql", bq_query);
    assert!(
        ok.status.success(),
        "bigquery check failed: {}",
        stderr(&ok)
    );
    assert_eq!(
        std::fs::read_to_string(protocol.dir.join("checks/bq_negatives.sql")).unwrap(),
        bq_query
    );

    let before = protocol.tree();
    let bad = protocol.write(
        "checks/bq_drop.sql",
        "DROP TABLE `my-proj.analytics.orders`;\n",
    );
    assert!(!bad.status.success(), "bigquery DROP should be refused");
    assert_eq!(protocol.tree(), before);
}
