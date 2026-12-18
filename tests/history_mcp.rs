//! The `arc mcp` tools `protocol_edit`, `history_list`, `history_show` and
//! `history_restore`, asked of the real `arc` binary and held to what the
//! commands do:
//!
//!   1. **edit** — `protocol_edit` writes the bytes `arc edit-protocol` writes
//!      and returns the edited step list; a refused edit leaves the folder as it
//!      was;
//!   2. **list** — `history_list` returns the entries `arc history list --json`
//!      prints, for the spec or for one file beside it;
//!   3. **show** — `history_show` returns the exact bytes `arc history show`
//!      prints, for the spec or for one file beside it, without writing;
//!   4. **restore** — `history_restore` rolls the spec, or one file, back to an
//!      entry and says what it restored.
//!
//! Every write is a version of the Protocol, so each run points
//! `ARCFORM_HISTORY_DIR` at a directory of its own, outside the Protocol.

#![cfg(feature = "mcp")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use arcform::spec::LocalHistory;
use serde_json::{Value, json};

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

impl Protocol {
    /// A Protocol made by `arc create-protocol`.
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let protocol = Protocol {
            dir: root.path().join("rates"),
            history: root.path().join("history"),
            _root: root,
        };
        let out = protocol.arc_from(protocol._root.path(), &["create-protocol", "rates"]);
        assert!(out.status.success(), "create-protocol: {}", stderr(&out));
        protocol
    }

    fn arc_from(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(cwd)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args)
            .output()
            .expect("spawn arc")
    }

    fn arc(&self, args: &[&str]) -> Output {
        self.arc_from(&self.dir, args)
    }

    /// A SQL step recorded by the command.
    fn record(&self, name: &str) {
        let out = self.arc(&["sql", "record", "SELECT 1 AS x", "--name", name]);
        assert!(out.status.success(), "sql record: {}", stderr(&out));
    }

    fn manifest(&self) -> Vec<u8> {
        std::fs::read(self.dir.join("arcform.yaml")).unwrap()
    }

    /// One `tools/call` to a fresh `arc mcp` started in the Protocol's directory.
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

    /// The JSON a successful tool call returns.
    fn call_ok(&self, tool: &str, arguments: Value) -> Value {
        let result = self.call(tool, arguments);
        assert_ne!(result["isError"], true, "{result}");
        if let Some(structured) = result.get("structuredContent") {
            assert!(
                structured.is_object(),
                "{tool}: structuredContent must be a JSON object per MCP schema, got {structured}"
            );
        }
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn protocol_edit_matches_cli() {
    for (yaml_value, expected) in [
        ("The first step", "The first step"),
        ("'Sorted: #1 first'", "Sorted: #1 first"),
    ] {
        let by_command = Protocol::new();
        let by_tool = Protocol::new();
        for protocol in [&by_command, &by_tool] {
            protocol.record("first");
        }
        let out = by_command.arc(&[
            "edit-protocol",
            "add",
            "steps[0]",
            "description",
            yaml_value,
        ]);
        assert!(out.status.success(), "{yaml_value:?}: {}", stderr(&out));

        let steps = by_tool.call_ok(
            "protocol_edit",
            json!({
                "edit": "add",
                "path": "steps[0]",
                "key": "description",
                "value": yaml_value,
            }),
        );
        assert_eq!(by_command.manifest(), by_tool.manifest(), "{yaml_value:?}");
        assert_eq!(steps[0]["name"], "first");
        assert_eq!(steps[0]["description"], expected);
    }
}

#[test]
fn protocol_edit_takes_every_edit() {
    let protocol = Protocol::new();
    protocol.record("first");
    protocol.record("second");
    let edits = [
        json!({ "edit": "replace", "path": "name", "value": "renamed" }),
        json!({ "edit": "reorder", "path": "steps", "from": 1, "to": 0 }),
        json!({ "edit": "reorder", "path": "steps", "from": "name=first", "to": "before=second" }),
        json!({ "edit": "reorder", "path": "steps", "from": "name=second", "to": "before=first" }),
        json!({ "edit": "add", "path": "steps[0]", "key": "description", "value": "Second now" }),
        json!({ "edit": "rewrite", "path": "steps[0].description", "from": "now", "to": "first" }),
        json!({ "edit": "delete", "path": "steps[1]" }),
    ];
    let mut steps = Value::Null;
    for edit in edits {
        steps = protocol.call_ok("protocol_edit", edit);
    }
    let steps = steps.as_array().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["name"], "second");
    assert_eq!(steps[0]["description"], "Second first");
}

#[test]
fn protocol_edit_refuses_as_the_command_does() {
    let protocol = Protocol::new();
    protocol.record("first");
    let before = protocol.manifest();
    for arguments in [
        json!({ "edit": "delete", "path": "steps[7]" }),
        json!({ "edit": "bogus", "path": "name" }),
        json!({ "path": "name", "value": "x" }),
        json!({ "edit": "replace", "path": "name" }),
        json!({ "edit": "reorder", "path": "steps", "from": "a", "to": 0 }),
        json!({ "edit": "reorder", "path": "steps", "from": "name=first", "to": 0 }),
        json!({ "edit": "reorder", "path": "steps", "from": "name=nope", "to": "after=first" }),
        json!({ "edit": "replace", "path": "steps[0].name", "value": "" }),
    ] {
        let result = protocol.call("protocol_edit", arguments.clone());
        assert_eq!(result["isError"], true, "{arguments}: {result}");
        assert_eq!(protocol.manifest(), before, "{arguments}");
    }
}

/// A reorder's `from` or `to` that is neither a whole number nor a name is
/// refused by its own name, before the command's parsing sees anything.
#[test]
fn protocol_edit_names_the_reorder_argument_it_refuses() {
    let protocol = Protocol::new();
    protocol.record("first");
    protocol.record("second");
    for (arguments, says) in [
        (
            json!({ "edit": "reorder", "path": "steps", "from": true, "to": 0 }),
            "`from` must be",
        ),
        (
            json!({ "edit": "reorder", "path": "steps", "from": 1, "to": true }),
            "`to` must be",
        ),
    ] {
        let result = protocol.call("protocol_edit", arguments.clone());
        assert_eq!(result["isError"], true, "{arguments}: {result}");
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        assert!(text.contains(says), "{arguments}: {text}");
    }
}

#[test]
fn history_list_lists_after_record() {
    let protocol = Protocol::new();
    protocol.record("first");
    let by_tool = protocol.call_ok("history_list", json!({}));
    let out = protocol.arc(&["history", "list", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let by_command: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(by_tool, by_command);

    let entries = by_tool.as_array().unwrap();
    assert!(
        !entries.is_empty(),
        "recording is a version of the Protocol"
    );
    for entry in entries {
        for key in ["id", "kind", "at", "bytes", "way"] {
            assert!(entry.get(key).is_some(), "{key} in {entry}");
        }
    }
}

#[test]
fn history_list_given_a_dir_that_is_not_the_working_directory() {
    let protocol = Protocol::new();
    protocol.record("first");
    let elsewhere = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(elsewhere.path())
        .env("ARCFORM_HISTORY_DIR", &protocol.history)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "history_list", "arguments": { "dir": protocol.dir } } })
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    let response: Value =
        serde_json::from_slice(out.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_ne!(response["result"]["isError"], true, "{response}");
    let from_elsewhere: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(!from_elsewhere.as_array().unwrap().is_empty());
    assert_eq!(from_elsewhere, protocol.call_ok("history_list", json!({})));
}

#[test]
fn history_files_stay_inside_the_protocol() {
    let protocol = Protocol::new();
    let outside = protocol.dir.parent().unwrap().join("x.yaml");
    std::fs::write(&outside, "kept\n").unwrap();
    let store = LocalHistory::at_root(&protocol.history);
    let id = store
        .record_save_for_file(&outside, "old\n")
        .unwrap()
        .expect("recorded")
        .id;
    let before = protocol.manifest();
    let absolute = outside.display().to_string();
    for file in ["../x.yaml", absolute.as_str()] {
        let listed = protocol.call("history_list", json!({ "file": file }));
        assert_eq!(listed["isError"], true, "{file}: {listed}");
        let shown = protocol.call("history_show", json!({ "id": id, "file": file }));
        assert_eq!(shown["isError"], true, "{file}: {shown}");
        assert!(
            shown["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("outside the Protocol folder"),
            "{file}: {shown}"
        );
        let restored = protocol.call("history_restore", json!({ "id": id, "file": file }));
        assert_eq!(restored["isError"], true, "{file}: {restored}");
        assert!(
            !restored.to_string().contains("invalid manifest"),
            "{file}: {restored}"
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept\n");
        assert_eq!(protocol.manifest(), before);

        let out = protocol.arc(&["history", "restore", &id, "--file", file]);
        assert!(!out.status.success(), "{file}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("invalid manifest"),
            "{file}"
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept\n");
    }
}

#[test]
fn history_show_matches_cli_for_spec() {
    let protocol = Protocol::new();
    let earlier = protocol.manifest();
    protocol.record("first");
    let after = protocol.manifest();
    assert_ne!(after, earlier);

    let entries = protocol.call_ok("history_list", json!({}));
    let list = entries.as_array().unwrap();
    assert!(list.len() >= 2, "expected versions before and after record");

    let mut saw_earlier = false;
    for entry in list {
        let id = entry["id"].as_str().unwrap();
        let cli_out = protocol.arc(&["history", "show", id]);
        assert!(cli_out.status.success(), "{id}: {}", stderr(&cli_out));
        let cli_text = String::from_utf8(cli_out.stdout).unwrap();

        let raw = protocol.call("history_show", json!({ "id": id }));
        assert_ne!(raw["isError"], true, "{id}: {raw}");
        let shown: Value =
            serde_json::from_str(raw["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(raw["structuredContent"], shown, "{id}");
        assert_eq!(shown["id"], id);
        assert_eq!(shown["file"], "arcform.yaml");
        assert_eq!(shown["content"], cli_text);
        if cli_text.as_bytes() == earlier.as_slice() {
            saw_earlier = true;
        }
    }
    assert!(saw_earlier, "history_show can inspect the pre-record spec");
    assert_eq!(protocol.manifest(), after, "history_show writes nothing");
    assert_eq!(
        protocol.call_ok("history_list", json!({})),
        entries,
        "history_show records no new history entry"
    );
}

#[test]
fn history_show_for_chart_file() {
    let protocol = Protocol::new();
    let chart = protocol.dir.join("charts").join("x.yaml");
    std::fs::create_dir_all(chart.parent().unwrap()).unwrap();
    let store = LocalHistory::at_root(&protocol.history);
    let id = store
        .record_save_for_file(&chart, "mark: lineY\n")
        .unwrap()
        .expect("recorded")
        .id;
    std::fs::write(&chart, "mark: dot\n").unwrap();
    let spec = protocol.manifest();

    let shown = protocol.call_ok("history_show", json!({ "id": id, "file": "charts/x.yaml" }));
    assert_eq!(shown["id"], id.as_str());
    assert_eq!(shown["file"], "charts/x.yaml");
    assert_eq!(shown["content"], "mark: lineY\n");
    assert_eq!(std::fs::read_to_string(&chart).unwrap(), "mark: dot\n");
    assert_eq!(protocol.manifest(), spec, "history_show writes nothing");

    let wrong_file = protocol.call("history_show", json!({ "id": id }));
    assert_eq!(
        wrong_file["isError"], true,
        "chart entry must not resolve under the spec's history: {wrong_file}"
    );
}

#[test]
fn history_show_given_a_dir_that_is_not_the_working_directory() {
    let protocol = Protocol::new();
    protocol.record("first");
    let entries = protocol.call_ok("history_list", json!({}));
    let id = entries[0]["id"].as_str().unwrap();

    let elsewhere = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(elsewhere.path())
        .env("ARCFORM_HISTORY_DIR", &protocol.history)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "history_show", "arguments": { "id": id, "dir": protocol.dir } } })
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    let response: Value =
        serde_json::from_slice(out.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_ne!(response["result"]["isError"], true, "{response}");
    let from_elsewhere: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        from_elsewhere,
        protocol.call_ok("history_show", json!({ "id": id }))
    );
}

#[test]
fn history_show_refuses_unknown_or_invalid_arguments() {
    let protocol = Protocol::new();
    protocol.record("first");
    let entries = protocol.call_ok("history_list", json!({}));
    let id = entries[0]["id"].as_str().unwrap();
    for (arguments, expected) in [
        (json!({ "id": "not-an-id" }), "not-an-id"),
        (json!({}), "`id` is required"),
        (json!({ "id": 7 }), "`id` must be a string, not 7"),
        (
            json!({ "id": id, "file": 7 }),
            "`file` must be a string, not 7",
        ),
        (
            json!({ "id": id, "dir": 7 }),
            "`dir` must be a string, not 7",
        ),
    ] {
        let result = protocol.call("history_show", arguments.clone());
        assert_eq!(result["isError"], true, "{arguments}: {result}");
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        assert!(text.contains(expected), "{arguments}: {text}");
    }
}

#[test]
fn history_restore_undoes_record() {
    let protocol = Protocol::new();
    let earlier = protocol.manifest();
    protocol.record("first");
    assert_ne!(protocol.manifest(), earlier);

    let entries = protocol.call_ok("history_list", json!({}));
    let entry = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            let shown = protocol.arc(&["history", "show", entry["id"].as_str().unwrap()]);
            shown.stdout == earlier
        })
        .expect("an entry holds the text before the record");
    let id = entry["id"].as_str().unwrap();

    let restored = protocol.call_ok("history_restore", json!({ "id": id }));
    assert_eq!(restored["restored"], id);
    // `dir` defaults to the working directory, so the path reads from there.
    assert_eq!(restored["file"], "arcform.yaml");
    assert_eq!(protocol.manifest(), earlier);
}

#[test]
fn history_restore_for_chart_file() {
    let protocol = Protocol::new();
    let chart = protocol.dir.join("charts").join("x.yaml");
    std::fs::create_dir_all(chart.parent().unwrap()).unwrap();
    let store = LocalHistory::at_root(&protocol.history);
    let id = store
        .record_save_for_file(&chart, "mark: lineY\n")
        .unwrap()
        .expect("recorded")
        .id;
    std::fs::write(&chart, "mark: dot\n").unwrap();
    let spec = protocol.manifest();

    let listed = protocol.call_ok("history_list", json!({ "file": "charts/x.yaml" }));
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], id.as_str());

    let restored = protocol.call_ok(
        "history_restore",
        json!({ "id": id, "file": "charts/x.yaml" }),
    );
    assert_eq!(restored["restored"], id.as_str());
    assert_eq!(restored["file"], "charts/x.yaml");
    assert_eq!(std::fs::read_to_string(&chart).unwrap(), "mark: lineY\n");
    assert_eq!(protocol.manifest(), spec, "no other file is written");
}

#[test]
fn history_restore_refuses_an_unknown_entry() {
    let protocol = Protocol::new();
    protocol.record("first");
    let before = protocol.manifest();
    for arguments in [json!({ "id": "not-an-id" }), json!({})] {
        let result = protocol.call("history_restore", arguments.clone());
        assert_eq!(result["isError"], true, "{arguments}: {result}");
        assert_eq!(protocol.manifest(), before);
    }
}

#[cfg(unix)]
#[test]
fn history_files_do_not_follow_a_link_out_of_the_protocol() {
    let protocol = Protocol::new();
    let elsewhere = protocol.dir.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let outside = elsewhere.join("x.yaml");
    std::fs::write(&outside, "kept\n").unwrap();
    std::os::unix::fs::symlink(&elsewhere, protocol.dir.join("out")).unwrap();
    let id = LocalHistory::at_root(&protocol.history)
        .record_save_for_file(&outside, "old\n")
        .unwrap()
        .expect("recorded")
        .id;
    let before = protocol.manifest();

    let listed = protocol.call("history_list", json!({ "file": "out/x.yaml" }));
    assert_eq!(listed["isError"], true, "{listed}");
    let shown = protocol.call("history_show", json!({ "id": id, "file": "out/x.yaml" }));
    assert_eq!(shown["isError"], true, "{shown}");
    assert!(
        shown["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("outside the Protocol folder"),
        "{shown}"
    );
    let restored = protocol.call("history_restore", json!({ "id": id, "file": "out/x.yaml" }));
    assert_eq!(restored["isError"], true, "{restored}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept\n");
    assert_eq!(protocol.manifest(), before);
}
