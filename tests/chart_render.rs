//! `arc chart render` and the `arc mcp` tool `chart_render`: Brightfield draws a
//! chart or dashboard to a PNG in each theme, and arc says where they are.
//!
//! A stand-in `brightfield`, a shell script, records how it was called and
//! writes a file, so these run where there is no Brightfield or GPU. The last
//! test drives the real one.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[cfg(feature = "mcp")]
use serde_json::{Value, json};

#[cfg(feature = "mcp")]
#[allow(dead_code)]
use crate::common;

const THEMED: &str =
    "brightfield export-png <PROTOCOL> <PANEL> [--out PATH] [--scale N] [--theme light|dark]";
/// As v0.1.10 prints it: `--theme` is there, but for the window.
const UNTHEMED: &str = "brightfield export-png <PROTOCOL> <PANEL> [--out PATH] [--scale N]\n  --theme <system|light|dark>";

/// A Protocol holding one chart, with a dashboard and an old panel beside it.
fn protocol() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nengine: duckdb\ndb: data.duckdb\nsteps: []\nassets: {}\n",
    )
    .unwrap();
    for folder in ["charts", "dashboards", "panels"] {
        std::fs::create_dir(dir.path().join(folder)).unwrap();
        std::fs::write(
            dir.path().join(folder).join("trips.yaml"),
            "plot:\n  - mark: barX\n    data: { from: trips }\n    x: count\n    y: name\n",
        )
        .unwrap();
    }
    dir
}

/// A stand-in Brightfield in `dir`: `--help` prints `help`, and `export-png`
/// appends its arguments to `calls` and then runs `draw`, in which `$5` is the
/// path given to `--out`.
fn stand_in(dir: &Path, help: &str, draw: &str) -> PathBuf {
    let bin = dir.join("brightfield-stand-in");
    let calls = dir.join("calls");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then echo '{help}'; exit 0; fi\n\
             echo \"$*\" >> '{}'\n{draw}\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn render(dir: &Path, bin: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("BRIGHTFIELD_BIN", bin)
        .args(["chart", "render"])
        .args(args)
        .output()
        .expect("run arc")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn picture(dir: &Path, name: &str) -> PathBuf {
    std::fs::canonicalize(dir)
        .unwrap()
        .join("build/.arcform/renders")
        .join(name)
}

#[test]
fn a_chart_is_drawn_in_both_themes_and_each_path_printed() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(
        tools.path(),
        THEMED,
        "echo 'one mark left out' >&2; echo >&2; echo png > \"$5\"",
    );
    let out = render(dir.path(), &bin, &["charts/trips.yaml"]);
    assert!(out.status.success(), "{out:?}");
    let light = picture(dir.path(), "charts/trips-light.png");
    let dark = picture(dir.path(), "charts/trips-dark.png");
    assert_eq!(
        stdout(&out),
        format!("{}\n{}\n", light.display(), dark.display())
    );
    assert!(light.is_file() && dark.is_file());
    // Said for each theme, passed on once.
    assert_eq!(stderr(&out), "warning: one mark left out\n");

    let root = std::fs::canonicalize(dir.path()).unwrap();
    let calls = std::fs::read_to_string(tools.path().join("calls")).unwrap();
    let expected: String = [("light", &light), ("dark", &dark)]
        .iter()
        .map(|(theme, png)| {
            format!(
                "export-png {} charts/trips.yaml --out {} --scale 1 --theme {theme}\n",
                root.display(),
                png.display()
            )
        })
        .collect();
    assert_eq!(calls, expected);
}

#[test]
fn one_theme_draws_one_picture_and_a_name_shared_by_folders_stays_apart() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(tools.path(), THEMED, "echo \"$3\" > \"$5\"");
    for folder in ["charts", "dashboards", "panels"] {
        let file = format!("{folder}/trips.yaml");
        let out = render(dir.path(), &bin, &[&file, "--theme", "dark"]);
        assert!(out.status.success(), "{out:?}");
    }
    for folder in ["charts", "dashboards", "panels"] {
        let dark = picture(dir.path(), &format!("{folder}/trips-dark.png"));
        assert_eq!(
            std::fs::read_to_string(dark).unwrap(),
            format!("{folder}/trips.yaml\n")
        );
        assert!(!picture(dir.path(), &format!("{folder}/trips-light.png")).exists());
    }
}

#[test]
fn a_failed_render_says_why_and_leaves_no_earlier_picture() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(tools.path(), THEMED, "echo png > \"$5\"");
    assert!(
        render(dir.path(), &bin, &["charts/trips.yaml"])
            .status
            .success()
    );
    let bin = stand_in(tools.path(), THEMED, "echo 'no GPU here' >&2; exit 1");
    let out = render(dir.path(), &bin, &["charts/trips.yaml"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("no GPU here"), "{out:?}");
    for theme in ["light", "dark"] {
        let stale = picture(dir.path(), &format!("charts/trips-{theme}.png"));
        assert!(!stale.exists(), "{}", stale.display());
    }

    // Exiting 0 with nothing written is not a picture either.
    let bin = stand_in(tools.path(), THEMED, "exit 0");
    let out = render(dir.path(), &bin, &["charts/trips.yaml"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("wrote no picture"), "{out:?}");
}

#[test]
fn a_missing_or_older_brightfield_is_refused_naming_the_one_needed() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let old = stand_in(tools.path(), UNTHEMED, "echo png > \"$5\"");
    for (bin, why) in [
        (old, "cannot draw charts and dashboards in light and dark"),
        (tools.path().join("nowhere"), "could not run"),
    ] {
        let out = render(dir.path(), &bin, &["charts/trips.yaml"]);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            stderr(&out).contains("a Brightfield release after v0.1.10"),
            "{out:?}"
        );
        assert!(stderr(&out).contains(why), "{out:?}");
        assert!(!dir.path().join("build").exists());
    }
    assert!(!tools.path().join("calls").exists());
}

#[test]
fn a_path_that_is_no_chart_of_the_protocol_never_reaches_brightfield() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(tools.path(), THEMED, "echo png > \"$5\"");
    let outside = tools.path().join("outside.yaml");
    std::fs::write(&outside, "plot: []\n").unwrap();
    std::os::unix::fs::symlink(&outside, dir.path().join("charts/linked.yaml")).unwrap();
    for (file, why) in [
        ("arcform.yaml", "is not a chart or dashboard"),
        ("charts/../arcform.yaml", "is not a chart or dashboard"),
        (outside.to_str().unwrap(), "is not a chart or dashboard"),
        ("charts/missing.yaml", "has no charts/missing.yaml"),
        ("charts/linked.yaml", "outside"),
    ] {
        let out = render(dir.path(), &bin, &[file]);
        assert!(!out.status.success(), "{file}: {out:?}");
        assert!(stderr(&out).contains(why), "{file}: {out:?}");
    }
    let bare = tempfile::tempdir().unwrap();
    std::fs::create_dir(bare.path().join("charts")).unwrap();
    std::fs::write(bare.path().join("charts/trips.yaml"), "plot: []\n").unwrap();
    let out = render(bare.path(), &bin, &["charts/trips.yaml"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("holds no arcform.yaml"), "{out:?}");
    // Nor does a picture leave through a linked build folder.
    let elsewhere = tools.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.path().join("build")).unwrap();
    let out = render(dir.path(), &bin, &["charts/trips.yaml"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("outside"), "{out:?}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(!tools.path().join("calls").exists());
}

#[test]
fn a_place_that_cannot_be_written_stops_before_brightfield_draws() {
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(tools.path(), THEMED, "exit 0");

    // A folder where the picture goes cannot be cleared.
    let dir = protocol();
    std::fs::create_dir_all(picture(dir.path(), "charts/trips-dark.png")).unwrap();
    let out = render(dir.path(), &bin, &["charts/trips.yaml"]);
    assert!(!out.status.success(), "{out:?}");

    // Nor can the pictures' folder be made in one that takes no writes.
    let dir = protocol();
    let renders = dir.path().join("build/.arcform/renders");
    std::fs::create_dir_all(&renders).unwrap();
    std::fs::set_permissions(&renders, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = render(dir.path(), &bin, &["charts/trips.yaml"]);
    assert!(!out.status.success(), "{out:?}");

    assert!(!tools.path().join("calls").exists());
}

#[test]
fn an_empty_brightfield_bin_means_the_one_on_path() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(tools.path(), THEMED, "echo png > \"$5\"");
    std::fs::rename(bin, tools.path().join("brightfield")).unwrap();
    let path = format!("{}:/usr/bin:/bin", tools.path().display());
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir.path())
        .env("BRIGHTFIELD_BIN", "")
        .env("PATH", path)
        .args(["chart", "render", "charts/trips.yaml", "--theme", "light"])
        .output()
        .expect("run arc");
    assert!(out.status.success(), "{out:?}");
    assert!(picture(dir.path(), "charts/trips-light.png").is_file());
    assert!(!picture(dir.path(), "charts/trips-dark.png").exists());
}

#[cfg(feature = "mcp")]
fn call(dir: &Path, bin: &Path, arguments: Value) -> Value {
    let lines = common::mcp_session_env(
        dir,
        &[json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "chart_render", "arguments": arguments },
        })],
        &[("BRIGHTFIELD_BIN", bin)],
    );
    serde_json::from_str::<Value>(&lines[0]).unwrap()["result"].clone()
}

#[cfg(feature = "mcp")]
#[test]
fn the_tool_returns_the_pictures_themselves() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(tools.path(), THEMED, "printf %s \"$9\" > \"$5\"");
    let result = call(dir.path(), &bin, json!({ "path": "charts/trips.yaml" }));
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        result["structuredContent"]["pictures"],
        json!([
            { "theme": "light", "path": picture(dir.path(), "charts/trips-light.png") },
            { "theme": "dark", "path": picture(dir.path(), "charts/trips-dark.png") },
        ])
    );
    // The stand-in writes the theme's name: base64 of `light` and `dark`.
    assert_eq!(
        result["content"].as_array().unwrap()[1..],
        [
            json!({ "type": "image", "data": "bGlnaHQ=", "mimeType": "image/png" }),
            json!({ "type": "image", "data": "ZGFyaw==", "mimeType": "image/png" }),
        ]
    );

    for theme in ["light", "dark"] {
        let result = call(
            dir.path(),
            &bin,
            json!({ "path": "charts/trips.yaml", "theme": theme }),
        );
        let pictures = result["structuredContent"]["pictures"].as_array().unwrap();
        assert_eq!(pictures.len(), 1, "{result}");
        assert_eq!(pictures[0]["theme"], theme, "{result}");
    }
}

#[cfg(feature = "mcp")]
#[test]
fn the_tool_refuses_what_it_cannot_read_or_draw() {
    let dir = protocol();
    let tools = tempfile::tempdir().unwrap();
    let bin = stand_in(tools.path(), THEMED, "echo png > \"$5\"; chmod 000 \"$5\"");
    for (arguments, why) in [
        (json!({}), "`path` is required"),
        (
            json!({ "path": "charts/trips.yaml", "dir": 7 }),
            "`dir` must be a string",
        ),
        (
            json!({ "path": "charts/trips.yaml", "theme": 7 }),
            "`theme` must be a string",
        ),
        (
            json!({ "path": "charts/trips.yaml", "theme": "sepia" }),
            "`theme` must be light or dark, not sepia",
        ),
        (
            json!({ "path": "charts/missing.yaml" }),
            "has no charts/missing.yaml",
        ),
        // Drawn, but the picture cannot be read back.
        (json!({ "path": "charts/trips.yaml" }), "trips-light.png"),
    ] {
        let result = call(dir.path(), &bin, arguments);
        assert_eq!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(why), "{why}: {text}");
    }
}

/// The contract with the real thing. Run it with `BRIGHTFIELD_BIN` set to a
/// Brightfield that takes `--theme`, on a machine with a GPU.
#[test]
#[ignore = "not run by CI: it needs Brightfield and a GPU"]
fn the_real_brightfield_draws_a_chart_and_a_dashboard() {
    let dir = protocol();
    std::fs::write(
        dir.path().join("dashboards/trips.yaml"),
        "hconcat:\n  - chart: trips\n",
    )
    .unwrap();
    duckdb::Connection::open(dir.path().join("data.duckdb"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE trips AS SELECT * FROM (VALUES ('a', 3), ('b', 5)) t(name, count);",
        )
        .unwrap();
    let bin = std::env::var("BRIGHTFIELD_BIN").unwrap_or_else(|_| "brightfield".into());
    for folder in ["charts", "dashboards"] {
        let file = format!("{folder}/trips.yaml");
        let out = render(dir.path(), Path::new(&bin), &[&file]);
        assert!(out.status.success(), "{out:?}");
        let [light, dark] = ["light", "dark"].map(|theme| {
            std::fs::read(picture(dir.path(), &format!("{folder}/trips-{theme}.png"))).unwrap()
        });
        assert!(light.starts_with(b"\x89PNG") && dark.starts_with(b"\x89PNG"));
        assert_ne!(light, dark, "{folder}: the themes draw alike");
    }
}
