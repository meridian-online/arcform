//! `arc operator record` and the `arc mcp` tool `operator_record`: an operator
//! step recorded at the end of a Protocol with its `with:` checked against the
//! operator's schema, asked of the real `arc` binary.
//!
//!   1. **record** — the step lands at the end of `steps` with its `with:` as a
//!      block mapping that reads back equal, and is a version of the Protocol;
//!   2. **refuse** — a `with:` the schema does not admit, an operator arc does
//!      not hold and a step name already taken are each refused with the
//!      directory untouched and a message naming the fault;
//!   3. **mcp** — `operator_record` writes the bytes the command writes.
//!
//! Every recording is a version of the Protocol, so each run points
//! `ARCFORM_HISTORY_DIR` at a directory of its own, outside the Protocol.

#[cfg(feature = "mcp")]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(feature = "mcp")]
use std::process::Stdio;
use std::process::{Command, Output};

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

    fn record(&self, operator: &str, name: &str, with: &Value) -> Output {
        self.arc(&[
            "operator",
            "record",
            operator,
            "--name",
            name,
            "--with",
            &with.to_string(),
        ])
    }

    fn manifest(&self) -> Vec<u8> {
        std::fs::read(self.dir.join("arcform.yaml")).unwrap()
    }

    fn history_lines(&self) -> usize {
        let out = self.arc(&["history", "list"]);
        assert!(out.status.success(), "history list: {}", stderr(&out));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.contains(" bytes  "))
            .count()
    }

    /// One `tools/call` of `tool` to a fresh `arc mcp` started in the
    /// Protocol's directory.
    #[cfg(feature = "mcp")]
    fn call_tool(&self, tool: &str, arguments: Value) -> Value {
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

    /// One `tools/call` of `operator_record` to a fresh `arc mcp` started in the
    /// Protocol's directory.
    #[cfg(feature = "mcp")]
    fn call(&self, arguments: Value) -> Value {
        self.call_tool("operator_record", arguments)
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn rates_with() -> Value {
    json!({
        "url": "https://example.com/rates.csv",
        "out": "data/rates.csv",
        "headers": { "Accept": "text/csv" }
    })
}

#[test]
fn records_http_fetch_step_at_end() {
    let protocol = Protocol::new();
    let before = protocol.history_lines();
    let with = rates_with();
    let out = protocol.record("http_fetch", "fetch_rates", &with);
    assert!(out.status.success(), "record failed: {}", stderr(&out));

    let manifest: serde_yaml::Value = serde_yaml::from_slice(&protocol.manifest()).unwrap();
    let steps = manifest["steps"].as_sequence().unwrap();
    let last = steps.last().unwrap();
    assert_eq!(last["name"], "fetch_rates");
    assert_eq!(last["op"], "http_fetch");
    assert_eq!(serde_yaml::to_value(&with).unwrap(), last["with"]);
    assert!(last.get("description").is_none());
    assert!(
        protocol.history_lines() > before,
        "the recording is a version of the Protocol"
    );
}

#[test]
fn a_second_step_follows_the_first_and_carries_its_description() {
    let protocol = Protocol::new();
    let first = protocol.record("http_fetch", "fetch_rates", &rates_with());
    assert!(first.status.success(), "{}", stderr(&first));
    let out = protocol.arc(&[
        "operator",
        "record",
        "http_fetch",
        "--name",
        "fetch_more",
        "--with",
        &json!({ "url": "https://example.com/b.csv", "out": "b.csv" }).to_string(),
        "--description",
        "Fetch: the second file",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let manifest: serde_yaml::Value = serde_yaml::from_slice(&protocol.manifest()).unwrap();
    let steps = manifest["steps"].as_sequence().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["name"], "fetch_rates");
    assert_eq!(steps[1]["name"], "fetch_more");
    assert_eq!(steps[1]["description"], "Fetch: the second file");
}

#[test]
fn refuses_with_that_fails_schema() {
    let protocol = Protocol::new();
    let before = protocol.manifest();
    let out = protocol.record(
        "http_fetch",
        "fetch_rates",
        &json!({ "url": "https://example.com/rates.csv" }),
    );
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("`out`"),
        "names the field: {}",
        stderr(&out)
    );
    assert_eq!(protocol.manifest(), before);

    for (with, word) in [
        (json!({ "url": 3, "out": "x" }), "url"),
        (json!({ "url": "u", "out": "x", "bogus": 1 }), "bogus"),
        (
            json!({ "url": "u", "out": "x", "headers": { "A": 1 } }),
            "headers",
        ),
    ] {
        let out = protocol.record("http_fetch", "fetch_rates", &with);
        assert!(!out.status.success());
        assert!(stderr(&out).contains(word), "{word}: {}", stderr(&out));
        assert_eq!(protocol.manifest(), before);
    }
}

#[test]
fn refuses_unknown_operator() {
    let protocol = Protocol::new();
    let before = protocol.manifest();
    let out = protocol.record("no_such_operator", "x", &json!({}));
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("call operator_describe with no arguments to list the catalog"),
        "{}",
        stderr(&out)
    );
    assert_eq!(protocol.manifest(), before);
}

#[test]
fn refuses_duplicate_step_name() {
    let protocol = Protocol::new();
    let first = protocol.record("http_fetch", "fetch_rates", &rates_with());
    assert!(first.status.success(), "{}", stderr(&first));
    let before = protocol.manifest();
    let out = protocol.record("http_fetch", "fetch_rates", &rates_with());
    assert!(!out.status.success());
    assert!(stderr(&out).contains("fetch_rates"), "{}", stderr(&out));
    assert_eq!(protocol.manifest(), before);
}

#[test]
fn refuses_a_with_that_is_not_json_or_not_an_object() {
    let protocol = Protocol::new();
    let before = protocol.manifest();
    for with in ["{not json", "[1]"] {
        let out = protocol.arc(&[
            "operator",
            "record",
            "http_fetch",
            "--name",
            "x",
            "--with",
            with,
        ]);
        assert!(!out.status.success(), "{with}");
        assert_eq!(protocol.manifest(), before);
    }
}

#[test]
#[cfg(feature = "mcp")]
fn the_tool_writes_the_bytes_the_command_writes() {
    let with = rates_with();
    for description in ["Fetch the rates", "- fetch the rates", " fetch the rates "] {
        let by_command = Protocol::new();
        let by_tool = Protocol::new();
        let out = by_command.arc(&[
            "operator",
            "record",
            "http_fetch",
            "--name",
            "fetch_rates",
            "--with",
            &with.to_string(),
            "--description",
            description,
        ]);
        assert!(out.status.success(), "{description:?}: {}", stderr(&out));
        let result = by_tool.call(json!({
            "operator": "http_fetch",
            "name": "fetch_rates",
            "with": with,
            "description": description,
        }));
        assert_ne!(result["isError"], true, "{description:?}: {result}");
        let reported: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            reported,
            json!({ "step": "fetch_rates", "operator": "http_fetch" })
        );

        // The two Protocols were named alike, so their manifests agree whole.
        assert_eq!(
            by_command.manifest(),
            by_tool.manifest(),
            "{description:?}: the manifest the tool wrote differs from the command's"
        );
        let manifest =
            arcform::spec::Manifest::load(&by_tool.dir).expect("the recorded Protocol loads");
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
    }
}

#[test]
#[cfg(feature = "mcp")]
fn the_tool_refuses_as_the_command_does() {
    let protocol = Protocol::new();
    let before = protocol.manifest();
    for arguments in [
        json!({ "operator": "http_fetch", "name": "x", "with": { "url": "u" } }),
        json!({ "operator": "nope", "name": "x", "with": {} }),
        json!({ "operator": "http_fetch", "name": "x", "with": "not an object" }),
        json!({ "operator": "http_fetch", "name": "x" }),
    ] {
        let result = protocol.call(arguments.clone());
        assert_eq!(result["isError"], true, "{arguments}: {result}");
        assert_eq!(protocol.manifest(), before, "{arguments}");
    }
    let result = protocol.call(json!({ "operator": "nope", "name": "x", "with": {} }));
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("call operator_describe with no arguments to list the catalog")
    );
}

#[test]
fn operator_record_accepts_versioned_op_and_refuses_semantic_faults_via_cli() {
    let protocol = Protocol::new();
    let export_with = json!({
        "input": "orders",
        "dest": "build/orders.parquet",
    });
    let out = protocol.record("parquet_export@1", "export_orders", &export_with);
    assert!(out.status.success(), "record op@1 failed: {}", stderr(&out));

    let manifest = arcform::spec::Manifest::load(&protocol.dir).expect("manifest loads");
    let step = manifest.top_level_steps().last().unwrap();
    assert_eq!(step.name, "export_orders");
    assert_eq!(step.op.as_deref(), Some("parquet_export@1"));

    let before = protocol.manifest();

    // Unsatisfied semver constraint is refused without touching arcform.yaml.
    let unsat = protocol.record("parquet_export@99", "export_bad_ver", &export_with);
    assert!(!unsat.status.success());
    assert!(
        stderr(&unsat).contains("not satisfied"),
        "{}",
        stderr(&unsat)
    );
    assert_eq!(protocol.manifest(), before);

    // Semantic fault (dlt@1 missing source.client.base_url) is refused.
    let bad_dlt = protocol.record(
        "dlt@1",
        "fetch_api",
        &json!({ "source": {}, "out": "data/out.jsonl" }),
    );
    assert!(!bad_dlt.status.success());
    assert!(
        stderr(&bad_dlt).contains("base_url"),
        "{}",
        stderr(&bad_dlt)
    );
    assert_eq!(protocol.manifest(), before);
}

#[test]
fn operator_update_cli_preserves_comments_and_description_modes() {
    let protocol = Protocol::new();
    let initial = "\
# Protocol comment
name: rates

steps:
  # Keep sibling comment
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.com/rates.csv
      out: data/rates.csv

  # UMAP projection step
  - name: project
    op: umap_project@1
    with:
      input: build/embed.parquet
      columns:
        - embedding
      out: build/umap.parquet
      neighbors: 15
      metric: euclidean
    description: Initial why
";
    std::fs::write(protocol.dir.join("arcform.yaml"), initial).unwrap();
    let before_history = protocol.history_lines();

    // 1. Update with: while omitting description -> preserves existing description & comments.
    let updated_with = json!({
        "input": "build/embed.parquet",
        "columns": ["embedding"],
        "out": "build/umap.parquet",
        "neighbors": 12,
        "metric": "cosine",
    });
    let out = protocol.arc(&[
        "operator",
        "update",
        "--step",
        "project",
        "--with",
        &updated_with.to_string(),
    ]);
    assert!(out.status.success(), "update failed: {}", stderr(&out));
    assert!(protocol.history_lines() > before_history);

    let text = String::from_utf8(protocol.manifest()).unwrap();
    assert!(text.contains("# Protocol comment\n"), "{text}");
    assert!(text.contains("  # Keep sibling comment\n"), "{text}");
    assert!(text.contains("  # UMAP projection step\n"), "{text}");
    let manifest = arcform::spec::Manifest::load(&protocol.dir).unwrap();
    assert_eq!(
        manifest.top_level_steps()[1].op.as_deref(),
        Some("umap_project@1")
    );
    assert_eq!(
        manifest.top_level_steps()[1].description.as_deref(),
        Some("Initial why")
    );
    assert_eq!(
        manifest.top_level_steps()[1].with,
        serde_yaml::to_value(&updated_with).ok()
    );

    // 2. Replace description via --description.
    let out = protocol.arc(&[
        "operator",
        "update",
        "--step",
        "project",
        "--with",
        &updated_with.to_string(),
        "--description",
        "Updated: tuned neighbours",
    ]);
    assert!(out.status.success(), "update desc failed: {}", stderr(&out));
    assert_eq!(
        arcform::spec::Manifest::load(&protocol.dir)
            .unwrap()
            .top_level_steps()[1]
            .description
            .as_deref(),
        Some("Updated: tuned neighbours")
    );

    // 3. Clear description via --clear-description.
    let out = protocol.arc(&[
        "operator",
        "update",
        "--step",
        "project",
        "--with",
        &updated_with.to_string(),
        "--clear-description",
    ]);
    assert!(out.status.success(), "clear desc failed: {}", stderr(&out));
    assert_eq!(
        arcform::spec::Manifest::load(&protocol.dir)
            .unwrap()
            .top_level_steps()[1]
            .description,
        None
    );

    // 4. Passing both --description and --clear-description is refused cleanly.
    let snapshot = protocol.manifest();
    let both = protocol.arc(&[
        "operator",
        "update",
        "--step",
        "project",
        "--with",
        &updated_with.to_string(),
        "--description",
        "both",
        "--clear-description",
    ]);
    assert!(!both.status.success());
    assert_eq!(protocol.manifest(), snapshot);
}

#[test]
#[cfg(feature = "mcp")]
fn operator_update_mcp_matches_cli_for_keep_set_and_clear() {
    let initial = "\
# Header comment
name: rates
steps:
  - name: project
    op: umap_project@1
    with:
      input: build/embed.parquet
      columns:
        - embedding
      out: build/umap.parquet
      neighbors: 15
    description: Existing note
";
    let with_keep = json!({
        "input": "build/embed.parquet",
        "columns": ["embedding"],
        "out": "build/umap.parquet",
        "neighbors": 12,
    });
    let with_set = json!({
        "input": "build/embed.parquet",
        "columns": ["embedding"],
        "out": "build/umap.parquet",
        "neighbors": 10,
    });

    let by_cli = Protocol::new();
    let by_mcp = Protocol::new();
    std::fs::write(by_cli.dir.join("arcform.yaml"), initial).unwrap();
    std::fs::write(by_mcp.dir.join("arcform.yaml"), initial).unwrap();

    // Keep description
    let cli_keep = by_cli.arc(&[
        "operator",
        "update",
        "--step",
        "project",
        "--with",
        &with_keep.to_string(),
    ]);
    assert!(cli_keep.status.success(), "{}", stderr(&cli_keep));
    let mcp_keep = by_mcp.call_tool(
        "operator_update",
        json!({ "step": "project", "with": with_keep }),
    );
    assert_ne!(mcp_keep["isError"], true, "{mcp_keep}");
    assert_eq!(
        mcp_keep["structuredContent"],
        json!({ "step": "project", "operator": "umap_project@1" })
    );
    assert_eq!(by_cli.manifest(), by_mcp.manifest());

    // Set description
    let cli_set = by_cli.arc(&[
        "operator",
        "update",
        "--step",
        "project",
        "--with",
        &with_set.to_string(),
        "--description",
        "Project: 10 neighbours",
    ]);
    assert!(cli_set.status.success(), "{}", stderr(&cli_set));
    let mcp_set = by_mcp.call_tool(
        "operator_update",
        json!({
            "step": "project",
            "with": with_set,
            "description": "Project: 10 neighbours",
        }),
    );
    assert_ne!(mcp_set["isError"], true, "{mcp_set}");
    assert_eq!(by_cli.manifest(), by_mcp.manifest());

    // Clear description
    let cli_clear = by_cli.arc(&[
        "operator",
        "update",
        "--step",
        "project",
        "--with",
        &with_set.to_string(),
        "--clear-description",
    ]);
    assert!(cli_clear.status.success(), "{}", stderr(&cli_clear));
    let mcp_clear = by_mcp.call_tool(
        "operator_update",
        json!({
            "step": "project",
            "with": with_set,
            "description": null,
        }),
    );
    assert_ne!(mcp_clear["isError"], true, "{mcp_clear}");
    assert_eq!(by_cli.manifest(), by_mcp.manifest());
    assert_eq!(
        arcform::spec::Manifest::load(&by_mcp.dir)
            .unwrap()
            .top_level_steps()[0]
            .description,
        None
    );

    // Refused update leaves manifest untouched
    let before = by_mcp.manifest();
    let refused = by_mcp.call_tool(
        "operator_update",
        json!({ "step": "missing_step", "with": {} }),
    );
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(by_mcp.manifest(), before);
}
