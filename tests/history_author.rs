//! Who made a version: the `author` each line of a Protocol's version log names,
//! asked of the real `arc` binary.
//!
//!   1. **declared** — `--author`, before or after the verb, names the author, and
//!      beats `ARCFORM_AUTHOR`, which beats the configuration;
//!   2. **the explorer's name** — with nothing declared, the `author` arc's
//!      configuration file sets, then the machine's account name;
//!   3. **refused** — a declared or configured name arc cannot keep refuses the
//!      command, saying where it came from, and writes nothing;
//!   4. **`arc mcp`** — a version a tool writes names the client's own name from
//!      the handshake, and `--author` on `arc mcp` beats it.

use std::path::PathBuf;
use std::process::{Command, Output};

/// A Protocol's folder, a history store and a configuration file of their own.
struct Place {
    root: tempfile::TempDir,
}

impl Place {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("protocol");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: p\nengine: duckdb\nsteps: []\nassets: {}\n",
        )
        .unwrap();
        Place { root }
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("protocol")
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config.yaml")
    }

    /// `arc` with `args` in the folder, with no author from the caller's own
    /// environment, the account named `account` and `env` set on top.
    fn command(&self, account: Option<&str>, env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
        command
            .current_dir(self.dir())
            .env("ARCFORM_HISTORY_DIR", self.root.path().join("history"))
            .env("ARCFORM_CONFIG", self.config())
            .env_remove("ARCFORM_AUTHOR")
            .env_remove("ARCFORM_HISTORY_WAY")
            .env_remove("USER")
            .env_remove("USERNAME")
            .env_remove("LOGNAME");
        if let Some(account) = account {
            command.env("USER", account);
        }
        command.envs(env.iter().copied());
        command
    }

    /// Record a step with `args` before the verb's own, as `arc <args> sql record`.
    fn record(&self, args: &[&str], account: Option<&str>, env: &[(&str, &str)]) -> Output {
        self.command(account, env)
            .args(args)
            .args(["sql", "record", "SELECT 1 AS x", "--name", "t"])
            .output()
            .expect("spawn arc")
    }

    /// The `author` of every line in the folder's log, in order.
    fn authors(&self) -> Vec<Option<String>> {
        let lines = arcform::spec::read_versions(&self.dir()).unwrap();
        assert!(!lines.is_empty(), "the log names no version");
        lines.into_iter().map(|line| line.author).collect()
    }

    fn log_exists(&self) -> bool {
        self.dir().join(arcform::spec::VERSIONS_FILENAME).exists()
    }
}

fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn all(authors: Vec<Option<String>>, name: &str) {
    assert!(
        authors.iter().all(|a| a.as_deref() == Some(name)),
        "expected every line by {name:?}: {authors:?}"
    );
}

#[test]
fn the_flag_names_the_author_before_or_after_the_verb() {
    let place = Place::new();
    std::fs::write(place.config(), "author: Ana Rivera\n").unwrap();
    let out = place.record(
        &["--author", "claude-code"],
        Some("hugh"),
        &[("ARCFORM_AUTHOR", "env")],
    );
    ok(&out);
    all(place.authors(), "claude-code");

    let place = Place::new();
    let out = place
        .command(Some("hugh"), &[])
        .args([
            "sql",
            "record",
            "SELECT 1 AS x",
            "--name",
            "t",
            "--author",
            "codex",
        ])
        .output()
        .unwrap();
    ok(&out);
    all(place.authors(), "codex");
}

#[test]
fn the_variable_beats_the_configuration() {
    let place = Place::new();
    std::fs::write(place.config(), "author: Ana Rivera\n").unwrap();
    ok(&place.record(&[], Some("hugh"), &[("ARCFORM_AUTHOR", "an agent")]));
    all(place.authors(), "an agent");
}

#[test]
fn with_nothing_declared_the_configuration_names_the_explorer_then_the_account() {
    let place = Place::new();
    std::fs::write(place.config(), "author: Ana Rivera\ntheme: dark\n").unwrap();
    ok(&place.record(&[], Some("hugh"), &[("ARCFORM_AUTHOR", "")]));
    all(place.authors(), "Ana Rivera");

    let place = Place::new();
    ok(&place.record(&[], Some("hugh"), &[]));
    all(place.authors(), "hugh");

    let place = Place::new();
    ok(&place.record(&[], None, &[]));
    assert!(place.authors().iter().all(Option::is_none));
}

#[test]
fn a_name_arc_cannot_keep_refuses_the_command_and_says_where_it_came_from() {
    let place = Place::new();
    let out = place.record(&["--author", "  "], Some("hugh"), &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--author"));
    assert!(!place.log_exists(), "a refused command wrote a version");

    let long = "x".repeat(65);
    let out = place.record(&[], Some("hugh"), &[("ARCFORM_AUTHOR", &long)]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ARCFORM_AUTHOR"));

    std::fs::write(place.config(), "author: [not, a, name]\n").unwrap();
    let out = place.record(&[], Some("hugh"), &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("config.yaml"));
    assert!(!place.log_exists(), "a refused command wrote a version");

    // A verb that only reads lists the versions whatever the settings hold.
    let listed = place
        .command(Some("hugh"), &[("ARCFORM_AUTHOR", &long)])
        .args(["history", "list"])
        .output()
        .unwrap();
    ok(&listed);
}

#[test]
fn the_library_sets_the_name_the_command_line_reads() {
    let place = Place::new();
    // The library call reads `ARCFORM_CONFIG` from this process; set the same file
    // the child reads by writing it as the library does.
    let text = {
        std::fs::write(place.config(), "theme: dark\n").unwrap();
        // SAFETY: no other thread of this test binary reads or writes this variable.
        unsafe { std::env::set_var("ARCFORM_CONFIG", place.config()) };
        let author = arcform::spec::HistoryAuthor::new("Ana Rivera").unwrap();
        arcform::spec::set_configured_author(Some(&author)).unwrap();
        let read = arcform::spec::configured_author().unwrap();
        unsafe { std::env::remove_var("ARCFORM_CONFIG") };
        assert_eq!(read, Some(author));
        std::fs::read_to_string(place.config()).unwrap()
    };
    assert!(text.contains("theme: dark"), "{text}");
    ok(&place.record(&[], Some("hugh"), &[]));
    all(place.authors(), "Ana Rivera");
}

#[cfg(feature = "mcp")]
mod mcp {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Write;
    use std::process::Stdio;

    /// Run `arc mcp` with `args`, saying hello as `client`, then record a step
    /// through `sql_record` in the place's folder.
    fn record_through_mcp(place: &Place, args: &[&str], client: Option<&str>) {
        let mut hello = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25", "capabilities": {} },
        });
        if let Some(client) = client {
            hello["params"]["clientInfo"] = json!({ "name": client, "version": "1" });
        }
        let call = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "sql_record",
                "arguments": { "dir": place.dir(), "sql": "SELECT 1 AS x", "name": "t" },
            },
        });
        let mut child = place
            .command(Some("hugh"), &[])
            .args(args)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn arc mcp");
        {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "{hello}").unwrap();
            writeln!(stdin, "{call}").unwrap();
        }
        let out = child.wait_with_output().unwrap();
        ok(&out);
        let reply = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|v| v["id"] == 2)
            .expect("a reply to the call");
        assert_ne!(reply["result"]["isError"], json!(true), "{reply}");
    }

    #[test]
    fn a_tool_names_the_client_from_the_handshake() {
        let place = Place::new();
        std::fs::write(place.config(), "author: Ana Rivera\n").unwrap();
        record_through_mcp(&place, &[], Some("claude-code"));
        all(place.authors(), "claude-code");
    }

    #[test]
    fn the_flag_on_arc_mcp_beats_the_handshake() {
        let place = Place::new();
        record_through_mcp(&place, &["--author", "my agent"], Some("claude-code"));
        all(place.authors(), "my agent");
    }

    #[test]
    fn a_client_that_gives_no_name_records_under_the_explorer() {
        let place = Place::new();
        std::fs::write(place.config(), "author: Ana Rivera\n").unwrap();
        record_through_mcp(&place, &[], None);
        all(place.authors(), "Ana Rivera");
    }
}
