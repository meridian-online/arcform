//! `arc chart check` and the `arc mcp` tool `chart_check`: a chart (one plot at
//! `charts/<name>.yaml`) or a dashboard (at `dashboards/<name>.yaml`, arranging
//! charts by name and holding plots of its own) that names a table, column or
//! chart the Protocol does not make is reported, and the same findings come back
//! as warnings when one is written.
//!
//!   1. **tables** — a mark's `data.from` is a key of the file's own `data:` or a
//!      table of the database;
//!   2. **columns** — a bare-string channel is a column of that table; an object
//!      channel is left alone;
//!   3. **before the first run** — with no database, the relations the steps produce
//!      stand in for the tables, and columns are not checked;
//!   4. **charts by name** — a dashboard's `chart: <name>` must have a file under
//!      `charts/`, and a mark may read that chart's own data;
//!   5. **write** — a file with a finding is still written, with the finding as a
//!      warning;
//!   6. **panels/** — a Protocol written before the two folders still checks, its
//!      `panels/` files read as dashboards, and `arc chart move-panels` moves them.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

#[cfg(feature = "mcp")]
use serde_json::{Value, json};

fn panel(from: &str, channels: &str) -> String {
    format!("plot:\n  - mark: barY\n    data: {{ from: {from} }}\n{channels}")
}

/// A Protocol whose database holds `trips(name, count)`.
fn protocol_with_database() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nengine: duckdb\ndb: data.duckdb\nsteps: []\nassets: {}\n",
    )
    .unwrap();
    let conn = duckdb::Connection::open(dir.path().join("data.duckdb")).unwrap();
    conn.execute_batch("CREATE TABLE trips (name VARCHAR, count INTEGER);")
        .unwrap();
    dir
}

/// A Protocol not yet run, whose one step makes two tables.
fn protocol_before_first_run() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("models")).unwrap();
    std::fs::write(
        dir.path().join("models/rank.sql"),
        "CREATE OR REPLACE TABLE details AS SELECT 1 AS id;\n\
         CREATE OR REPLACE TABLE ranking AS SELECT 1 AS id, 2 AS score;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nengine: duckdb\ndb: data.duckdb\nsteps:\n  - name: rank\n    sql: models/rank.sql\nassets: {}\n",
    )
    .unwrap();
    dir
}

fn put(dir: &Path, folder: &str, name: &str, text: &str) {
    std::fs::create_dir_all(dir.join(folder)).unwrap();
    std::fs::write(dir.join(folder).join(name), text).unwrap();
}

fn put_chart(dir: &Path, name: &str, text: &str) {
    put(dir, "charts", name, text);
}

fn put_dashboard(dir: &Path, name: &str, text: &str) {
    put(dir, "dashboards", name, text);
}

fn arc(dir: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_HISTORY_DIR", dir.join(".history"))
        .env("ARCFORM_DB_DIR", dir.join(".db"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc");
    {
        let mut pipe = child.stdin.take().unwrap();
        if let Some(text) = stdin {
            pipe.write_all(text.as_bytes()).unwrap();
        }
    }
    child.wait_with_output().expect("wait for arc")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn inline_data_is_not_missing() {
    let dir = protocol_with_database();
    put_chart(
        dir.path(),
        "fruit.yaml",
        "data:\n  fruit:\n    - { name: Apples, count: 30 }\nplot:\n  - mark: barY\n    data: { from: fruit }\n    x: name\n    y: whatever\n",
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_clean_chart_passes() {
    let dir = protocol_with_database();
    put_chart(
        dir.path(),
        "ok.yaml",
        &panel("trips", "    x: name\n    y: count\n    fill: steelblue\n"),
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn missing_table_reported() {
    let dir = protocol_with_database();
    put_chart(dir.path(), "bad.yaml", &panel("rides", "    x: name\n"));
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("charts/bad.yaml"), "{text}");
    assert!(text.contains("rides"), "{text}");
}

#[test]
fn missing_column_reported() {
    let dir = protocol_with_database();
    put_chart(
        dir.path(),
        "bad.yaml",
        &panel("trips", "    x: name\n    y: total\n"),
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("total") && text.contains("trips"), "{text}");
    assert!(!text.contains("column name"), "{text}");
}

#[test]
fn colours_are_not_columns_but_typos_are() {
    let dir = protocol_with_database();
    put_chart(
        dir.path(),
        "colours.yaml",
        &panel(
            "trips",
            "    x: name\n    fill: darkorange\n    stroke: oklch(0.7 0.1 200)\n",
        ),
    );
    put_chart(
        dir.path(),
        "none.yaml",
        &panel("trips", "    x: name\n    fill: none\n    stroke: none\n"),
    );
    put_chart(
        dir.path(),
        "variables.yaml",
        &panel(
            "trips",
            "    x: name\n    fill: var(--plot-accent)\n    stroke: var(--plot-background)\n",
        ),
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
    put_chart(
        dir.path(),
        "typo.yaml",
        &panel("trips", "    x: name\n    fill: cuont\n"),
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stdout(&out).contains("cuont"), "{}", stdout(&out));
}

#[test]
fn a_file_with_no_plot_is_a_finding() {
    let dir = protocol_with_database();
    put_chart(dir.path(), "empty.yaml", "data:\n  t: []\n");
    put_dashboard(dir.path(), "empty.yaml", "data:\n  t: []\n");
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains(
            "charts/empty.yaml: the file could not be checked: it has no `plot` at its top level"
        ),
        "{text}"
    );
    assert!(
        text.contains("dashboards/empty.yaml: the file could not be checked: it has no `plot` and names no chart"),
        "{text}"
    );
}

#[test]
fn nested_concat_marks_are_checked() {
    let dir = protocol_with_database();
    put_dashboard(
        dir.path(),
        "concat.yaml",
        "hconcat:\n  - plot:\n      - mark: dot\n        data: { from: rides }\n        x: name\n",
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stdout(&out).contains("rides"), "{}", stdout(&out));
}

#[test]
fn an_unreadable_chart_is_a_finding_and_the_rest_are_checked() {
    let dir = protocol_with_database();
    put_chart(dir.path(), "a_broken.yaml", "plot: [unclosed\n");
    put_chart(dir.path(), "b_bad.yaml", &panel("rides", "    x: name\n"));
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains("a_broken.yaml") && text.contains("not valid YAML"),
        "{text}"
    );
    assert!(
        text.contains("b_bad.yaml") && text.contains("rides"),
        "{text}"
    );
}

#[test]
fn expression_channel_not_checked() {
    let dir = protocol_with_database();
    put_chart(
        dir.path(),
        "agg.yaml",
        &panel("trips", "    x: name\n    y: { sum: nothing_here }\n"),
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_three_part_name_is_not_checked_before_or_after_a_run() {
    let before = protocol_before_first_run();
    put_chart(
        before.path(),
        "p.yaml",
        &panel("arc.main.nope", "    x: whatever\n"),
    );
    let out = arc(before.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");

    let after = protocol_with_database();
    put_chart(
        after.path(),
        "p.yaml",
        &panel("arc.main.trips", "    x: whatever\n"),
    );
    let out = arc(after.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn before_first_run_checks_produced_tables() {
    let dir = protocol_before_first_run();
    put_chart(
        dir.path(),
        "second.yaml",
        &panel("ranking", "    x: whatever\n"),
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
    put_chart(dir.path(), "third.yaml", &panel("nothing", "    x: id\n"));
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains("third.yaml") && !text.contains("second.yaml"),
        "{text}"
    );
}

#[test]
fn write_file_returns_findings_as_warnings() {
    let dir = protocol_with_database();
    let content = panel("trips", "    x: name\n    y: total\n");
    let out = arc(
        dir.path(),
        &["protocol", "write-file", "charts/new.yaml"],
        Some(&content),
    );
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("warning:") && stdout(&out).contains("total"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("charts/new.yaml")).unwrap(),
        content
    );
}

#[cfg(feature = "mcp")]
fn call(dir: &Path, name: &str, arguments: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_HISTORY_DIR", dir.join(".history"))
        .env("ARCFORM_DB_DIR", dir.join(".db"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn arc mcp");
    {
        let mut stdin = child.stdin.take().unwrap();
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        writeln!(stdin, "{request}").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let response: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    response["result"].clone()
}

#[cfg(feature = "mcp")]
#[test]
fn the_tool_reports_what_the_verb_does() {
    let dir = protocol_with_database();
    put_chart(dir.path(), "bad.yaml", &panel("trips", "    y: total\n"));
    let result = call(dir.path(), "chart_check", json!({ "dir": dir.path() }));
    assert_ne!(result["isError"], true, "{result}");
    let files = &result["structuredContent"]["files"];
    assert_eq!(files[0]["file"], "charts/bad.yaml", "{result}");
    assert!(files[0]["findings"][0].as_str().unwrap().contains("total"));
    assert_eq!(
        result["structuredContent"]["to_move"],
        json!([]),
        "{result}"
    );

    let written = call(
        dir.path(),
        "protocol_write_file",
        json!({ "dir": dir.path(), "path": "charts/w.yaml", "content": panel("trips", "    y: total\n") }),
    );
    assert!(
        written["structuredContent"]["warnings"][0]
            .as_str()
            .unwrap()
            .contains("total")
    );
}

/// A Protocol whose spec does not load, with a chart beside it: the check cannot say
/// what the Protocol makes.
fn protocol_with_broken_spec() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), "name: [unclosed\n").unwrap();
    put_chart(dir.path(), "a.yaml", &panel("trips", "    x: name\n"));
    dir
}

#[test]
fn a_check_that_cannot_run_is_an_error_not_a_clean_pass() {
    let dir = protocol_with_broken_spec();
    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(!out.status.success(), "{out:?}");
    assert!(!out.stderr.is_empty(), "{out:?}");
}

#[cfg(feature = "mcp")]
#[test]
fn the_tool_reports_a_check_that_cannot_run_as_an_error() {
    let dir = protocol_with_broken_spec();
    let result = call(dir.path(), "chart_check", json!({ "dir": dir.path() }));
    assert_eq!(result["isError"], true, "{result}");
}

#[test]
fn a_dashboard_names_charts_that_exist_and_reads_their_data() {
    let dir = protocol_with_database();
    put_chart(
        dir.path(),
        "by_name.yaml",
        &panel("trips", "    x: name\n    y: count\n"),
    );
    put_chart(
        dir.path(),
        "fruit.yaml",
        "data:\n  fruit:\n    - { name: Apples }\nplot:\n  - mark: barY\n    data: { from: fruit }\n    x: name\n",
    );
    // The dashboard's own plot reads `fruit`, which the chart it names brings.
    put_dashboard(
        dir.path(),
        "overview.yaml",
        "vconcat:\n  - hconcat:\n      - chart: by_name\n      - chart: fruit\n  - plot:\n      - mark: dot\n        data: { from: fruit }\n        x: name\n",
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_dashboard_naming_a_chart_with_no_file_is_a_finding() {
    let dir = protocol_with_database();
    put_dashboard(
        dir.path(),
        "overview.yaml",
        "hconcat:\n  - chart: gone\n  - chart: gone\n",
    );
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert_eq!(
        text,
        "dashboards/overview.yaml: the dashboard names the chart gone, which has no file charts/gone.yaml\n",
        "{out:?}"
    );
}

#[test]
fn write_file_refuses_a_chart_of_several_plots_and_panels() {
    let dir = protocol_with_database();
    let several = "hconcat:\n  - plot: []\n  - plot: []\n";
    let out = arc(
        dir.path(),
        &["protocol", "write-file", "charts/two.yaml"],
        Some(several),
    );
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("a chart holds one plot"),
        "{out:?}"
    );
    assert!(!dir.path().join("charts").exists());

    // The same content is a dashboard.
    let out = arc(
        dir.path(),
        &["protocol", "write-file", "dashboards/two.yaml"],
        Some(several),
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).starts_with("wrote dashboards/two.yaml as a dashboard"),
        "{out:?}"
    );

    let out = arc(
        dir.path(),
        &["protocol", "write-file", "panels/old.yaml"],
        Some(&panel("trips", "    x: name\n")),
    );
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("kept for the Panel"),
        "{out:?}"
    );
    assert!(!dir.path().join("panels").exists());
}

#[test]
fn panels_from_before_are_checked_as_dashboards_and_moved() {
    let dir = protocol_with_database();
    put_chart(dir.path(), "a.yaml", &panel("trips", "    x: name\n"));
    put(
        dir.path(),
        "panels",
        "old.yaml",
        "hconcat:\n  - chart: a\n  - plot:\n      - mark: dot\n        data: { from: trips }\n        x: name\n",
    );
    // The panel command still answers, as the chart command does.
    for verb in ["chart", "panel"] {
        let out = arc(dir.path(), &[verb, "check"], None);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(stdout(&out), "", "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(
                "note: panels/old.yaml is read as a dashboard; `arc chart move-panels` moves it to dashboards/old.yaml"
            ),
            "{out:?}"
        );
    }

    let text = std::fs::read_to_string(dir.path().join("panels/old.yaml")).unwrap();
    let out = arc(dir.path(), &["chart", "move-panels"], None);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out),
        "moved panels/old.yaml to dashboards/old.yaml\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("dashboards/old.yaml")).unwrap(),
        text
    );
    assert!(!dir.path().join("panels").exists());

    // The moved file has a version to restore.
    let out = arc(
        dir.path(),
        &["history", "list", "--json", "--file", "dashboards/old.yaml"],
        None,
    );
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("\"id\""), "{out:?}");

    let out = arc(dir.path(), &["chart", "check"], None);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
}

#[test]
fn a_move_onto_a_dashboard_already_there_moves_nothing() {
    let dir = protocol_with_database();
    let mine = panel("trips", "    x: name\n");
    put(dir.path(), "panels", "a.yaml", &mine);
    put(dir.path(), "panels", "b.yaml", &mine);
    put_dashboard(dir.path(), "b.yaml", "plot: []\n");
    let out = arc(dir.path(), &["chart", "move-panels"], None);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("dashboards/b.yaml, which is already there"),
        "{out:?}"
    );
    assert!(dir.path().join("panels/a.yaml").is_file());
    assert!(!dir.path().join("dashboards/a.yaml").exists());
}

#[cfg(feature = "mcp")]
#[test]
fn the_tools_offer_and_make_the_move() {
    let dir = protocol_with_database();
    put(
        dir.path(),
        "panels",
        "old.yaml",
        &panel("trips", "    x: name\n"),
    );
    let result = call(dir.path(), "chart_check", json!({ "dir": dir.path() }));
    assert_eq!(result["structuredContent"]["clean"], true, "{result}");
    assert_eq!(
        result["structuredContent"]["to_move"],
        json!([{ "from": "panels/old.yaml", "to": "dashboards/old.yaml" }]),
        "{result}"
    );
    let moved = call(
        dir.path(),
        "chart_move_panels",
        json!({ "dir": dir.path() }),
    );
    assert_ne!(moved["isError"], true, "{moved}");
    assert_eq!(
        moved["structuredContent"]["moved"],
        json!([{ "from": "panels/old.yaml", "to": "dashboards/old.yaml" }]),
        "{moved}"
    );
    assert!(dir.path().join("dashboards/old.yaml").is_file());
}

#[test]
fn a_chart_with_a_layout_or_an_unreadable_named_chart_is_a_finding() {
    let dir = protocol_with_database();
    put_chart(dir.path(), "two.yaml", "plot: []\nhconcat:\n  - plot: []\n");
    put_chart(dir.path(), "broken.yaml", "plot: [unclosed\n");
    put_dashboard(dir.path(), "d.yaml", "hconcat:\n  - chart: broken\n");
    let out = arc(dir.path(), &["chart", "check"], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(
        text.contains("charts/two.yaml: the file could not be checked: a chart holds one plot"),
        "{text}"
    );
    assert!(
        text.contains("dashboards/d.yaml: the dashboard names the chart broken, whose file charts/broken.yaml does not read as a chart"),
        "{text}"
    );
}

#[test]
fn the_library_reads_a_path_under_the_protocol_by_its_folder() {
    let dir = protocol_with_database();
    put_chart(dir.path(), "two.yaml", "plot: []\nhconcat:\n  - plot: []\n");
    for path in [
        dir.path().join("charts/two.yaml"),
        std::path::PathBuf::from("./charts/two.yaml"),
    ] {
        let findings = arcform::spec::check_chart(dir.path(), &path).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| f.to_string().contains("a chart holds one plot")),
            "{path:?}: {findings:?}"
        );
    }
}
