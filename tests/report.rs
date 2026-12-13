//! `arc report write`, `arc report check`, and the `arc mcp` tools
//! `report_write` / `report_check`: Protocol-bound Markdown reports validated
//! before writing, checked on demand, and kept in local history.
//!
//!   1. **write** — pure bound Markdown written verbatim to `report.md` (or
//!      `arcform.yaml`'s `report:` path), accepting `--file`, `--prose`, and
//!      stdin, with no static sections appended, and keeping replaced versions
//!      in history;
//!   2. **refuse vs warn** — syntax, binding, chart, missing-run, empty, and
//!      containment errors refuse with line-numbered diagnostics and leave files
//!      and parent directories untouched; failing `severity: warn` guards write
//!      the file and surface the warning;
//!   3. **check** — `arc report check` exits 0 on valid reports and non-zero on
//!      failed guards or validation errors, printing concise summaries;
//!   4. **mcp** — `report_write` and `report_check` round-trip via `arc mcp`
//!      JSON-RPC dispatch.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[cfg(feature = "mcp")]
use serde_json::{Value, json};

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    fn new() -> Self {
        Self::with_manifest(None, "SELECT id FROM top WHERE id < 0;\n")
    }

    fn with_report_path(report: &str) -> Self {
        Self::with_manifest(Some(report), "SELECT id FROM top WHERE id < 0;\n")
    }

    fn with_warn_check_sql(check_sql: &str) -> Self {
        Self::with_manifest(None, check_sql)
    }

    fn with_manifest(report_path: Option<&str>, check_sql: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("rates");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("measures")).unwrap();
        std::fs::create_dir_all(dir.join("checks")).unwrap();
        std::fs::create_dir_all(dir.join("charts")).unwrap();

        std::fs::write(
            dir.join("models/base.sql"),
            "CREATE OR REPLACE TABLE base AS SELECT * FROM range(7) t(id);\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/top.sql"),
            "CREATE OR REPLACE TABLE top AS SELECT id, CASE WHEN id = 0 THEN 'first' ELSE 'other' END AS kind, 12.5::DOUBLE AS score FROM base WHERE id < 3;\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("measures/summary.sql"),
            "SELECT 3::DOUBLE AS top_count;\n",
        )
        .unwrap();
        std::fs::write(dir.join("checks/warn_positive.sql"), check_sql).unwrap();
        std::fs::write(
            dir.join("charts/top.yaml"),
            "title: Top IDs\nplot:\n  - mark: barY\n    data: { from: top }\n    x: id\n    y: score\n",
        )
        .unwrap();

        let report_line = report_path
            .map(|p| format!("report: {p}\n"))
            .unwrap_or_default();
        let manifest = format!(
            "name: rates\n\
             engine: duckdb\n\
             db: data.duckdb\n\
             {report_line}\
             steps:\n\
             \x20 - name: base\n\
             \x20   sql: models/base.sql\n\
             \x20   description: Seven ids to start from\n\
             \x20 - name: top\n\
             \x20   sql: models/top.sql\n\
             \x20 - name: summary\n\
             \x20   measure: measures/summary.sql\n\
             \x20 - name: warn_positive\n\
             \x20   check: checks/warn_positive.sql\n\
             \x20   risk: negative ids present in top\n\
             \x20   severity: warn\n\
             assets: {{}}\n"
        );
        std::fs::write(dir.join("arcform.yaml"), manifest).unwrap();

        Protocol {
            dir,
            history: root.path().join("history"),
            _root: root,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
        command
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .env("ARCFORM_DB_DIR", self._root.path().join("db"));
        command
    }

    fn run(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut child = self
            .command()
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

    fn arc_run(&self) {
        let out = self.run(&["run"], None);
        assert!(out.status.success(), "arc run: {}", stderr(&out));
    }

    fn write(&self, markdown: &str) -> Output {
        self.run(&["report", "write"], Some(markdown))
    }

    fn check(&self) -> Output {
        self.run(&["report", "check"], None)
    }

    fn report(&self) -> String {
        std::fs::read_to_string(self.dir.join("report.md")).expect("report.md")
    }

    fn history_lines(&self, file: &str) -> usize {
        let out = self.run(&["history", "list", "--file", file], None);
        assert!(out.status.success(), "history list: {}", stderr(&out));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.contains(" bytes  "))
            .count()
    }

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
    fn mcp_session(&self, requests: &[Value]) -> Vec<Value> {
        let mut child = self
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn arc mcp");
        {
            let mut stdin = child.stdin.take().expect("stdin is piped");
            for req in requests {
                writeln!(stdin, "{req}").unwrap();
            }
        }
        let out = child.wait_with_output().expect("wait for arc mcp");
        assert!(out.status.success(), "arc mcp failed: {}", stderr(&out));
        let stdout = String::from_utf8(out.stdout).unwrap();
        stdout
            .lines()
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|e| panic!("not JSON-RPC ({e}): {line}"))
            })
            .collect()
    }

    #[cfg(feature = "mcp")]
    fn call(&self, tool: &str, arguments: Value) -> Value {
        let replies = self.mcp_session(&[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        })]);
        assert_eq!(replies.len(), 1, "{replies:?}");
        replies[0]["result"].clone()
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const VALID_BOUND_MD: &str = "\
---
title: Top IDs brief
---

# Summary

<!-- guard: warn_positive -->
Top contains {{ measures.summary.top_count | int }} rows; first label is {{ tables.top[id=0].kind }}.
<!-- /guard -->

![Top IDs](charts/top.yaml)
";

#[test]
fn report_write_writes_pure_bound_markdown_with_history() {
    let protocol = Protocol::new();
    protocol.arc_run();

    // Pre-existing hand-written report is kept in history before replacement.
    std::fs::write(protocol.dir.join("report.md"), "Written by hand.\n").unwrap();

    // 1. Stdin input writes pure bound markdown verbatim (no appended static sections).
    let out = protocol.write(VALID_BOUND_MD);
    assert!(out.status.success(), "stdin write: {}", stderr(&out));
    assert!(stdout(&out).contains("report.md"), "{}", stdout(&out));
    let written = protocol.report();
    assert_eq!(written, VALID_BOUND_MD);
    for legacy in ["## How this was derived", "## Charts", "## Run"] {
        assert!(
            !written.contains(legacy),
            "bound report must not append `{legacy}`:\n{written}"
        );
    }
    assert_eq!(protocol.history_lines("report.md"), 2);

    // 2. --prose writes inline markdown and records a new history version.
    let via_prose = "Inline count is {{ measures.summary.top_count | int }}.\n";
    let out = protocol.run(
        &[
            "report",
            "write",
            "--dir",
            protocol.dir.to_str().unwrap(),
            "--prose",
            via_prose,
        ],
        None,
    );
    assert!(out.status.success(), "--prose write: {}", stderr(&out));
    assert_eq!(protocol.report(), via_prose);
    assert_eq!(protocol.history_lines("report.md"), 3);

    // 3. --file reads markdown from a file.
    let draft_path = protocol._root.path().join("draft.md");
    let via_file = "From file: {{ tables.top[0].kind }} on {{ run.outcome }}.\n";
    std::fs::write(&draft_path, via_file).unwrap();
    let out = protocol.run(
        &[
            "report",
            "write",
            "--dir",
            protocol.dir.to_str().unwrap(),
            "--file",
            draft_path.to_str().unwrap(),
        ],
        None,
    );
    assert!(out.status.success(), "--file write: {}", stderr(&out));
    assert_eq!(protocol.report(), via_file);
    assert_eq!(protocol.history_lines("report.md"), 4);

    // 4. --file and --prose conflict cleanly.
    let conflict = protocol.run(
        &[
            "report",
            "write",
            "--file",
            draft_path.to_str().unwrap(),
            "--prose",
            "nope",
        ],
        None,
    );
    assert!(!conflict.status.success());

    // 5. Custom `report: reports/brief.md` creates parent dir only on valid write and keeps history.
    let custom = Protocol::with_report_path("reports/brief.md");
    custom.arc_run();
    assert!(!custom.dir.join("reports").exists());
    let out = custom.write(VALID_BOUND_MD);
    assert!(
        out.status.success(),
        "custom report write: {}",
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("reports/brief.md"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        std::fs::read_to_string(custom.dir.join("reports/brief.md")).unwrap(),
        VALID_BOUND_MD
    );
    assert!(!custom.dir.join("report.md").exists());
    assert_eq!(custom.history_lines("reports/brief.md"), 1);

    let custom_v2 = "Updated brief: {{ measures.summary.top_count | int }}.\n";
    let out = custom.run(&["report", "write", "--prose", custom_v2], None);
    assert!(out.status.success(), "custom rewrite: {}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(custom.dir.join("reports/brief.md")).unwrap(),
        custom_v2
    );
    assert_eq!(custom.history_lines("reports/brief.md"), 2);
}

#[test]
fn report_write_refuses_syntax_and_binding_errors_but_allows_failed_guard_with_warning() {
    // 1. Unrun protocol refuses and leaves the directory tree untouched.
    let unrun = Protocol::new();
    let before_unrun = unrun.tree();
    let out = unrun.write("Count: {{ measures.summary.top_count }}.\n");
    assert!(!out.status.success());
    let msg = stderr(&out);
    assert!(
        msg.contains("arc run") && msg.contains("protocol_run"),
        "{msg}"
    );
    assert_eq!(unrun.tree(), before_unrun);

    // 2. Missing arcform.yaml and empty markdown each refuse with nothing written.
    let empty_dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(empty_dir.path())
        .args(["report", "write", "--prose", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("arcform.yaml"), "{}", stderr(&out));
    assert!(!empty_dir.path().join("report.md").exists());

    // 3. Bad binding refuses with line-numbered diagnostics and leaves existing report.md untouched.
    let protocol = Protocol::new();
    protocol.arc_run();
    assert!(protocol.write(VALID_BOUND_MD).status.success());

    let empty_out = protocol.write("   \n\t\n");
    assert!(!empty_out.status.success());
    assert_eq!(protocol.report(), VALID_BOUND_MD);

    let bad_binding = "Line one.\nLine two: {{ tables.missing.col }}.\n";
    let out = protocol.run(&["report", "write", "--prose", bad_binding], None);
    assert!(!out.status.success(), "bad binding must fail");
    let err = stderr(&out);
    assert!(
        err.contains("line 2") && err.contains("missing"),
        "expected line-numbered binding error:\n{err}"
    );
    assert_eq!(protocol.report(), VALID_BOUND_MD);

    // 4. Syntax error refuses with line-numbered diagnostic and leaves report.md untouched.
    let bad_syntax = "ok\n{{ unclosed\n";
    let out = protocol.run(&["report", "write", "--prose", bad_syntax], None);
    assert!(!out.status.success(), "syntax error must fail");
    let err = stderr(&out);
    assert!(
        err.contains("line 2"),
        "expected line-numbered syntax error:\n{err}"
    );
    assert_eq!(protocol.report(), VALID_BOUND_MD);

    // 5. Refusal on custom report path does not create parent folder.
    let custom = Protocol::with_report_path("reports/brief.md");
    custom.arc_run();
    let out = custom.write("Bad: {{ tables.missing.col }}\n");
    assert!(!out.status.success());
    assert!(!custom.dir.join("reports").exists());

    // 6. Symlink escaping protocol dir for default report.md is refused.
    #[cfg(unix)]
    {
        let sym_proto = Protocol::new();
        sym_proto.arc_run();
        let outside = sym_proto._root.path().join("outside.md");
        std::fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, sym_proto.dir.join("report.md")).unwrap();
        let out = sym_proto.write(VALID_BOUND_MD);
        assert!(!out.status.success(), "symlink escape must be refused");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");
    }

    // 7. Failing `severity: warn` guard writes the file verbatim and reports the guard warning.
    let warned = Protocol::with_warn_check_sql("SELECT id FROM top WHERE id >= 0;\n");
    warned.arc_run();
    let out = warned.write(VALID_BOUND_MD);
    assert!(
        out.status.success(),
        "severity: warn guard should allow writing report:\nstdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert_eq!(warned.report(), VALID_BOUND_MD);
    let combined = format!("{}\n{}", stdout(&out), stderr(&out));
    assert!(
        combined.contains("warn_positive") && combined.contains("negative ids present in top"),
        "expected guard warning in output:\n{combined}"
    );
}

#[test]
fn report_check_cli_exits_zero_on_valid_and_nonzero_on_failed_guard_or_error() {
    // 1. Valid report exits 0 with concise checked counts.
    let protocol = Protocol::new();
    protocol.arc_run();
    assert!(protocol.write(VALID_BOUND_MD).status.success());

    let out = protocol.check();
    assert!(
        out.status.success(),
        "valid report check must exit 0:\nstdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    let out_text = stdout(&out);
    assert!(
        out_text.contains("2 binding")
            && out_text.contains("1 chart")
            && out_text.contains("1 guard"),
        "expected checked counts in summary:\n{out_text}"
    );

    // 2. Failing `severity: warn` guard exits non-zero and reports guard failure.
    let warned = Protocol::with_warn_check_sql("SELECT id FROM top WHERE id >= 0;\n");
    warned.arc_run();
    assert!(warned.write(VALID_BOUND_MD).status.success());

    let out = warned.check();
    assert!(
        !out.status.success(),
        "failed guard must make `arc report check` exit non-zero"
    );
    let combined = format!("{}\n{}", stdout(&out), stderr(&out));
    assert!(
        combined.contains("warn_positive") && combined.contains("negative ids present in top"),
        "expected failed guard summary:\n{combined}"
    );

    // 3. Hand-edited report with broken binding exits non-zero with line-numbered diagnostic.
    std::fs::write(
        protocol.dir.join("report.md"),
        "Good line.\nBroken: {{ tables.top.no_such_col }}.\n",
    )
    .unwrap();
    let out = protocol.check();
    assert!(
        !out.status.success(),
        "broken binding must make `arc report check` exit non-zero"
    );
    let combined = format!("{}\n{}", stdout(&out), stderr(&out));
    assert!(
        combined.contains("line 2") && combined.contains("no_such_col"),
        "expected line-numbered diagnostic:\n{combined}"
    );

    // 4. Custom `report: reports/brief.md` is discovered by `arc report check --dir <dir>`.
    let custom = Protocol::with_report_path("reports/brief.md");
    custom.arc_run();
    assert!(custom.write(VALID_BOUND_MD).status.success());
    let out = custom.run(
        &["report", "check", "--dir", custom.dir.to_str().unwrap()],
        None,
    );
    assert!(
        out.status.success(),
        "custom report path check must exit 0:\n{}",
        stderr(&out)
    );

    // 5. Unknown frontmatter key warns without failing `arc report write` or `arc report check`.
    let fm_warn =
        "---\ntitle: Brief\nextra_meta: 1\n---\n\nValue: {{ measures.summary.top_count | int }}.\n";
    let write_fm = protocol.run(&["report", "write", "--prose", fm_warn], None);
    assert!(write_fm.status.success(), "{}", stderr(&write_fm));
    assert!(
        stdout(&write_fm).contains("extra_meta"),
        "{}",
        stdout(&write_fm)
    );
    let check_fm = protocol.check();
    assert!(
        check_fm.status.success(),
        "non-guard warning must exit 0:\n{}{}",
        stdout(&check_fm),
        stderr(&check_fm)
    );
    assert!(
        stdout(&check_fm).contains("extra_meta"),
        "{}",
        stdout(&check_fm)
    );
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_report_write_and_report_check_roundtrip() {
    let protocol = Protocol::new();
    protocol.arc_run();

    // 1. Verify tools/list schemas: report_write drops `run`, report_check is registered.
    let list_replies = protocol.mcp_session(&[json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
    })]);
    let tools = list_replies[0]["result"]["tools"].as_array().unwrap();
    let write_tool = tools
        .iter()
        .find(|t| t["name"] == "report_write")
        .expect("report_write in tools/list");
    assert!(
        write_tool["inputSchema"]["properties"].get("run").is_none(),
        "report_write schema must drop `run`: {write_tool}"
    );
    assert_eq!(write_tool["inputSchema"]["required"], json!(["prose"]));
    assert!(
        write_tool["inputSchema"]["properties"]
            .get("target")
            .is_some(),
        "report_write schema keeps `target`: {write_tool}"
    );
    let check_tool = tools
        .iter()
        .find(|t| t["name"] == "report_check")
        .expect("report_check in tools/list");
    assert!(check_tool["inputSchema"]["properties"].get("dir").is_some());
    assert!(
        check_tool["inputSchema"]["properties"]
            .get("target")
            .is_some()
    );

    // 2. report_write writes valid bound markdown verbatim and returns check counts.
    let res = protocol.call(
        "report_write",
        json!({ "dir": protocol.dir, "prose": VALID_BOUND_MD }),
    );
    assert_ne!(res["isError"], true, "{res}");
    let sc = &res["structuredContent"];
    assert_eq!(sc["path"], "report.md");
    assert_eq!(sc["bindings_checked"], 2);
    assert_eq!(sc["charts_checked"], 1);
    assert_eq!(sc["guards_checked"], 1);
    assert_eq!(sc["warnings"], json!([]));
    assert_eq!(sc["failed_guards"], json!([]));
    assert_eq!(protocol.report(), VALID_BOUND_MD);
    assert_eq!(protocol.history_lines("report.md"), 1);

    // 3. report_check on valid report returns ok: true.
    let checked = protocol.call("report_check", json!({ "dir": protocol.dir }));
    assert_ne!(checked["isError"], true, "{checked}");
    let csc = &checked["structuredContent"];
    assert_eq!(csc["ok"], true);
    assert_eq!(csc["bindings_checked"], 2);
    assert_eq!(csc["charts_checked"], 1);
    assert_eq!(csc["guards_checked"], 1);
    assert_eq!(csc["diagnostics"], json!([]));
    assert_eq!(csc["failed_guards"], json!([]));

    // 4. report_write refuses invalid binding with isError: true and leaves report.md untouched.
    let bad = protocol.call(
        "report_write",
        json!({ "dir": protocol.dir, "prose": "Bad: {{ tables.missing.col }}\n" }),
    );
    assert_eq!(bad["isError"], true, "{bad}");
    let bad_text = bad["content"][0]["text"].as_str().unwrap();
    assert!(
        bad_text.contains("line 1") && bad_text.contains("missing"),
        "{bad_text}"
    );
    assert_eq!(protocol.report(), VALID_BOUND_MD);

    // 5. Hand-edited invalid report makes report_check return ok: false with diagnostics.
    std::fs::write(
        protocol.dir.join("report.md"),
        "Line 1\nLine 2: {{ tables.top.missing_col }}\n",
    )
    .unwrap();
    let bad_check = protocol.call("report_check", json!({ "dir": protocol.dir }));
    assert_ne!(bad_check["isError"], true, "{bad_check}");
    let bcsc = &bad_check["structuredContent"];
    assert_eq!(bcsc["ok"], false);
    assert!(
        bcsc["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["severity"] == "error"
                && d["line"] == 2
                && d["message"].as_str().unwrap().contains("missing_col")),
        "{bcsc}"
    );

    // 6. Failing `severity: warn` guard allows report_write with warnings + failed_guards,
    //    and report_check returns ok: false with failed_guards populated.
    let warned = Protocol::with_warn_check_sql("SELECT id FROM top WHERE id >= 0;\n");
    warned.arc_run();
    let wres = warned.call(
        "report_write",
        json!({ "dir": warned.dir, "prose": VALID_BOUND_MD }),
    );
    assert_ne!(wres["isError"], true, "{wres}");
    let wsc = &wres["structuredContent"];
    assert_eq!(wsc["path"], "report.md");
    assert_eq!(wsc["guards_checked"], 1);
    assert!(
        !wsc["warnings"].as_array().unwrap().is_empty(),
        "expected warning: {wsc}"
    );
    assert_eq!(wsc["failed_guards"][0]["status"], "failed");
    assert_eq!(wsc["failed_guards"][0]["name"], "warn_positive");
    assert_eq!(warned.report(), VALID_BOUND_MD);

    let wcheck = warned.call("report_check", json!({ "dir": warned.dir }));
    assert_ne!(wcheck["isError"], true, "{wcheck}");
    assert_eq!(wcheck["structuredContent"]["ok"], false);
    assert_eq!(
        wcheck["structuredContent"]["failed_guards"][0]["name"],
        "warn_positive"
    );

    // 7. Missing report.md makes report_check return isError: true.
    let fresh = Protocol::new();
    let missing_check = fresh.call("report_check", json!({ "dir": fresh.dir }));
    assert_eq!(missing_check["isError"], true, "{missing_check}");
}
