//! `arc mcp`'s `step_describe` tool: what a step an operator makes is given, beside what
//! the operator takes, asked of the real `arc mcp` server over stdio.
//!
//! An agent that reaches arc only over MCP asks the same question `arc step describe`
//! answers at a terminal. These tests put the question to both and compare the answers:
//!
//!   1. **parity**: on a 48-row `umap_project` Protocol, `step_describe` returns the
//!      exact JSON `arc step describe` prints, both with an explicit `dir` and with
//!      `dir` defaulted to the server's working directory;
//!   2. **read-only**: before the Protocol has run, the tool matches the command and
//!      writes no state database;
//!   3. **advertise**: `tools/list` holds `step_describe` as read-only with its schema,
//!      and both `arc mcp --help` and `initialize`'s `instructions` name it;
//!   4. **refuse**: an unknown step, a non-operator step, or arguments of the wrong
//!      shape are `isError: true` results (not protocol errors), and the server keeps
//!      answering the requests after them.

#![cfg(feature = "mcp")]

#[allow(dead_code)]
use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// The `with:` block the fixture's `project` step carries: `metric: cosine` set, the
/// other two parameters left at their defaults.
const WITH: &str = "      input: build/in.parquet
      columns: [x, y]
      out: maps/out.parquet
      metric: cosine
";

/// Build the 48-row `umap_project` Protocol under `dir`: `write_input` writes
/// `build/in.parquet`, and `project` is `umap_project@1` reading it.
fn protocol(dir: &Path, rows: u64, with: &str) {
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(
        dir.join("models/write_input.sql"),
        format!(
            "COPY (SELECT range AS id, range * 1.0 AS x, range * 2.0 AS y FROM range({rows})) \
             TO 'build/in.parquet' (FORMAT parquet);\n"
        ),
    )
    .unwrap();
    let manifest = format!(
        r#"name: mcp_step_describe
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: write_input
    sql: models/write_input.sql

  - name: project
    op: umap_project@1
    with:
{with}"#
    );
    std::fs::write(dir.join("arcform.yaml"), manifest).unwrap();
}

/// The `duckdb` executable on this machine's PATH, which the SQL step shells out to.
fn duckdb_on_path() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("duckdb"))
        .find(|p| p.is_file())
        .expect("the duckdb CLI must be on PATH: arc runs a SQL step through it")
}

/// A directory holding a link to `duckdb` and a stand-in `uv` that exits 0, so `arc run`
/// materialises `build/in.parquet` and marks `project` run without drawing a map.
fn bin_dir(project: &Path) -> PathBuf {
    let bin = project.join(".bin");
    if bin.is_dir() {
        return bin;
    }
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(duckdb_on_path(), bin.join("duckdb")).unwrap();
    let uv = bin.join("uv");
    std::fs::write(&uv, "#!/bin/sh\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// Run `arc` in `project` with the stand-in bin directory first on PATH.
fn arc_ok(project: &Path, args: &[&str]) -> String {
    let mut path = bin_dir(project).into_os_string();
    path.push(":/usr/bin:/bin");
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(project)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .env("PATH", path)
        .args(args)
        .output()
        .expect("spawn arc");
    assert!(
        out.status.success(),
        "arc {args:?} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("stdout is UTF-8")
}

/// Run `arc step describe <step>` in `project` and parse its JSON stdout.
fn cli_step_describe(project: &Path, step: &str) -> Value {
    let stdout = arc_ok(project, &["step", "describe", step]);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("arc step describe stdout is not JSON ({e}):\n{stdout}"))
}

/// Start `arc mcp` in `cwd`, send each request, and parse every stdout line as JSON.
fn mcp_json(cwd: &Path, requests: &[Value]) -> Vec<Value> {
    common::mcp_session(cwd, requests)
        .into_iter()
        .map(|line| {
            serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("response is not JSON ({e}): {line}"))
        })
        .collect()
}

/// A `tools/call` request for `step_describe` with `arguments`.
fn call_step_describe(id: u64, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": "step_describe", "arguments": arguments },
    })
}

/// The one response in `responses` that answers request `id`.
fn response_to(responses: &[Value], id: u64) -> &Value {
    responses
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no response to request {id} in {responses:?}"))
}

#[test]
fn the_tool_answers_what_the_command_prints() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);
    arc_ok(project, &["run"]);

    let from_cli = cli_step_describe(project, "project");

    // Explicit `dir` from an unrelated working directory.
    let elsewhere = tempfile::tempdir().unwrap();
    let responses = mcp_json(
        elsewhere.path(),
        &[call_step_describe(
            1,
            json!({ "step": "project", "dir": project.to_str().unwrap() }),
        )],
    );
    let result = &response_to(&responses, 1)["result"];
    assert_eq!(result["isError"], false, "result: {result}");
    assert_eq!(
        result["structuredContent"], from_cli,
        "the tool's answer with `dir` is not the command's"
    );
    let from_text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
        .expect("content text is JSON");
    assert_eq!(from_text, from_cli);

    // Omitted `dir` defaults to the server's working directory.
    let responses_default_dir = mcp_json(
        project,
        &[call_step_describe(1, json!({ "step": "project" }))],
    );
    let default_result = &response_to(&responses_default_dir, 1)["result"];
    assert_eq!(default_result["isError"], false, "result: {default_result}");
    assert_eq!(
        default_result["structuredContent"], from_cli,
        "the tool's answer with default `dir` is not the command's"
    );

    // Spot-check the worked-out values on the 48-row fixture.
    let neighbors = &result["structuredContent"]["values"]["neighbors"];
    assert_eq!(neighbors["set"], Value::Null);
    assert_eq!(neighbors["in_force"], 15);
    assert_eq!(neighbors["bound"]["at_most"], 47);
    assert_eq!(neighbors["bound"]["rows"], 48);
    assert_eq!(neighbors["bound"]["writer"], "write_input");
    assert_eq!(neighbors["bound"]["writer_stale"], false);
    assert_eq!(
        result["structuredContent"]["values"]["metric"]["set"],
        "cosine"
    );
}

#[test]
fn before_the_input_is_written_the_tool_matches_the_command_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);

    let from_cli = cli_step_describe(project, "project");
    let responses = mcp_json(
        project,
        &[call_step_describe(1, json!({ "step": "project" }))],
    );
    let result = &response_to(&responses, 1)["result"];
    assert_eq!(result["isError"], false, "result: {result}");
    assert_eq!(result["structuredContent"], from_cli);
    assert_eq!(
        result["structuredContent"]["values"]["neighbors"]["bound"]["at_most"],
        Value::Null
    );
    assert_eq!(
        result["structuredContent"]["values"]["neighbors"]["bound"]["writer"],
        "write_input"
    );
    assert_eq!(
        result["structuredContent"]["values"]["neighbors"]["bound"]["writer_stale"],
        true
    );
    assert!(
        !project.join("build/fixture.duckdb").exists(),
        "step_describe wrote a database"
    );
}

#[test]
fn tools_list_advertises_step_describe_as_read_only_with_its_schema() {
    let dir = tempfile::tempdir().unwrap();
    let responses = mcp_json(
        dir.path(),
        &[json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })],
    );
    let tools = response_to(&responses, 1)["result"]["tools"]
        .as_array()
        .expect("tools/list returns an array");
    let tool = tools
        .iter()
        .find(|t| t["name"] == "step_describe")
        .unwrap_or_else(|| panic!("`step_describe` is missing from {tools:?}"));
    assert!(
        tool["description"]
            .as_str()
            .is_some_and(|d| !d.trim().is_empty()),
        "tool: {tool}"
    );
    assert_eq!(tool["inputSchema"]["type"], "object", "tool: {tool}");
    assert_eq!(
        tool["inputSchema"]["properties"]["step"]["type"], "string",
        "tool: {tool}"
    );
    assert_eq!(
        tool["inputSchema"]["properties"]["dir"]["type"], "string",
        "tool: {tool}"
    );
    assert_eq!(
        tool["inputSchema"]["required"],
        json!(["step"]),
        "tool: {tool}"
    );
    assert_eq!(
        tool["annotations"],
        json!({
            "readOnlyHint": true,
            "openWorldHint": false,
            "destructiveHint": false,
        }),
        "tool: {tool}"
    );
}

#[test]
fn help_and_instructions_name_step_describe() {
    let dir = tempfile::tempdir().unwrap();
    let help = arc_ok(dir.path(), &["mcp", "--help"]);
    let responses = mcp_json(
        dir.path(),
        &[json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" },
        })],
    );
    let instructions = response_to(&responses, 1)["result"]["instructions"]
        .as_str()
        .expect("initialize returns instructions");
    for (what, text) in [
        ("arc mcp --help", help.as_str()),
        ("instructions", instructions),
    ] {
        assert!(
            text.contains("step_describe"),
            "{what} does not name `step_describe`:\n{text}"
        );
    }
}

#[test]
fn refusals_are_error_results_and_the_server_keeps_answering() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    protocol(project, 48, WITH);
    let dir = project.to_str().unwrap();

    let responses = mcp_json(
        project,
        &[
            call_step_describe(1, json!({ "step": "nowhere", "dir": dir })),
            call_step_describe(2, json!({ "step": "write_input", "dir": dir })),
            call_step_describe(3, json!({ "dir": dir })),
            call_step_describe(4, json!({ "step": 7, "dir": dir })),
            call_step_describe(5, json!({ "step": "project", "dir": 7 })),
            call_step_describe(6, json!({ "step": "project", "dir": dir })),
            json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }),
        ],
    );

    for (id, expected) in [
        (1, "nowhere"),
        (2, "write_input"),
        (3, "`step` is required"),
        (4, "`step` must be a string, not 7"),
        (5, "`dir` must be a string, not 7"),
    ] {
        let resp = response_to(&responses, id);
        assert!(
            resp.get("error").is_none(),
            "request {id}: a refusal is a tool result, not a protocol error: {resp}"
        );
        assert_eq!(resp["result"]["isError"], true, "request {id}: {resp}");
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("error has text");
        assert!(
            text.contains(expected),
            "request {id}: expected `{expected}` in: {text}"
        );
    }

    let ok = &response_to(&responses, 6)["result"];
    assert_eq!(ok["isError"], false, "ok: {ok}");
    assert_eq!(ok["structuredContent"]["step"], "project");
    assert_eq!(response_to(&responses, 7)["result"], json!({}));
}
