//! What `arc::spec` gives an application that opens a Protocol written by an agent:
//! the Protocol's database path, the tables of its newest run with their content
//! hashes, the run its report names, and its version log.
//!
//!   1. **database** — arc's data folder without a `db:`, the named file with one;
//!   2. **run tables** — the newest run's tables and hashes, from the contract;
//!   3. **report run** — `None` without a report or for a bound report written by
//!      `arc report write`, the run id a legacy snapshot report names, and custom
//!      `manifest.report:` paths honoured;
//!   4. **log** — every kind of line read, a line that is not the log's skipped.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use arcform::spec::{
    HistoryKind, LocalHistory, MANIFEST_FILENAME, VERSIONS_FILENAME, VersionLine, VersionPlace,
    chart_tables, protocol_db_path, read_versions, report_run, run_tables, runs_dir, version_place,
};

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.path().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

fn arc(dir: &Path, history: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_HISTORY_DIR", history)
        .env("ARCFORM_DB_DIR", history.join("db"))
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
    let out = child.wait_with_output().expect("wait for arc");
    assert!(
        out.status.success(),
        "arc {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The skills fixture with the aggregate step `presenting-findings` records, run once.
fn ran_protocol() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("protocol");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/skills"),
        &dir,
    );
    let history = root.path().join("history");
    arc(
        &dir,
        &history,
        &[
            "sql",
            "record",
            "SELECT category, sum(amount) AS total FROM sales GROUP BY category",
            "--name",
            "spend_by_category",
        ],
        None,
    );
    arc(&dir, &history, &["run"], None);
    (root, dir, history)
}

#[test]
fn db_path_follows_an_explicit_db() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nengine: duckdb\ndb: data/x.duckdb\nsteps: []\nassets: {}\n",
    )
    .unwrap();
    assert_eq!(
        protocol_db_path(dir.path()).unwrap(),
        dir.path().join("data/x.duckdb")
    );
}

#[test]
fn run_tables_reads_the_newest_run() {
    let (_root, dir, _history) = ran_protocol();
    let runs = runs_dir(&dir);
    assert_eq!(runs, dir.join("build/.arcform/runs"));
    let newest = std::fs::read_dir(&runs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .max()
        .unwrap();
    let read = run_tables(&dir, None).unwrap();
    assert_eq!(
        read.run_id,
        newest.file_stem().unwrap().to_string_lossy(),
        "{read:?}"
    );
    let hash = read
        .tables
        .get("spend_by_category")
        .expect("the aggregate table");
    assert!(hash.as_ref().is_some_and(|h| !h.is_empty()), "{read:?}");
    assert_eq!(run_tables(&dir, Some(&read.run_id)).unwrap(), read);
    assert!(run_tables(&dir, Some("no-such-run")).is_err());
}

#[test]
fn report_run_names_the_reports_run() {
    let (_root, dir, history) = ran_protocol();
    assert_eq!(report_run(&dir).unwrap(), None);

    // 1. Bound reports written by `arc report write` carry no `- Run:` section, so `report_run` returns `None`.
    arc(
        &dir,
        &history,
        &["report", "write"],
        Some("Spend is even.\n"),
    );
    assert_eq!(report_run(&dir).unwrap(), None);

    // 2. A legacy snapshot report containing `- Run: `<id>`` returns `Some(run_id)`.
    let run_id = run_tables(&dir, None).unwrap().run_id;
    std::fs::write(
        dir.join("report.md"),
        format!("Spend is even.\n\n## Run\n\n- Run: `{run_id}`\n"),
    )
    .unwrap();
    assert_eq!(report_run(&dir).unwrap(), Some(run_id.clone()));

    // 3. A custom `report:` path in `arcform.yaml` is honoured (missing -> None, bound -> None, legacy -> Some).
    let manifest_path = dir.join("arcform.yaml");
    let manifest = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::write(
        &manifest_path,
        format!("report: reports/brief.md\n{manifest}"),
    )
    .unwrap();
    // Even though `report.md` still exists on disk, `report:` points at `reports/brief.md` which does not exist yet.
    assert_eq!(report_run(&dir).unwrap(), None);

    std::thread::sleep(std::time::Duration::from_millis(1100));
    arc(&dir, &history, &["run"], None);
    let custom_run_id = run_tables(&dir, None).unwrap().run_id;
    arc(
        &dir,
        &history,
        &["report", "write"],
        Some("Custom bound report.\n"),
    );
    assert!(dir.join("reports/brief.md").is_file());
    assert_eq!(report_run(&dir).unwrap(), None);

    std::fs::write(
        dir.join("reports/brief.md"),
        format!("Legacy custom.\n\n## Run\n\n- Run: `{custom_run_id}`\n"),
    )
    .unwrap();
    assert_eq!(report_run(&dir).unwrap(), Some(custom_run_id));

    // 4. A directory without `arcform.yaml` falls back to `report.md`.
    let no_manifest = tempfile::tempdir().unwrap();
    assert_eq!(report_run(no_manifest.path()).unwrap(), None);
    std::fs::write(
        no_manifest.path().join("report.md"),
        format!("Legacy.\n\n## Run\n\n- Run: `{run_id}`\n"),
    )
    .unwrap();
    assert_eq!(report_run(no_manifest.path()).unwrap(), Some(run_id));
}

#[test]
fn read_versions_parses_every_line_kind() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_versions(dir.path()).unwrap().is_empty());
    let lines = [
        r#"{"at":"2026-10-17T01:02:03.004Z","protocol":"orders","file":"arcform.yaml","kind":"save","author":"claude-code","interface":"mcp","version":"v1","step":"load","change":"added"}"#,
        r#"{"at":"2026-10-17T01:02:04.004Z","file":"arcform.yaml","kind":"checkpoint","interface":"terminal","version":"v2","steps":[{"step":"a","change":"edited"},{"step":"b","change":"removed"}]}"#,
        r#"{"at":"2026-10-17T01:02:05.004Z","file":"charts/a.yaml","kind":"save","version":"v3"}"#,
        "this is not a log line",
        r#"{"at":"2026-10-17T01:02:06.004Z","file":"report.md","kind":"save","interface":"brightfield","version":"v4"}"#,
    ];
    std::fs::write(dir.path().join(VERSIONS_FILENAME), lines.join("\n") + "\n").unwrap();
    let read = read_versions(dir.path()).unwrap();
    let line = |at: &str,
                file: &str,
                kind: &str,
                interface: Option<&str>,
                version: &str,
                steps: &[(&str, &str)]| VersionLine {
        at: at.into(),
        protocol: None,
        file: file.into(),
        kind: kind.into(),
        author: None,
        interface: interface.map(Into::into),
        version: version.into(),
        steps: steps
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
    };
    let named = |mut line: VersionLine| {
        line.protocol = Some("orders".into());
        line.author = Some("claude-code".into());
        line
    };
    assert_eq!(
        read,
        vec![
            named(line(
                "2026-10-17T01:02:03.004Z",
                "arcform.yaml",
                "save",
                Some("mcp"),
                "v1",
                &[("load", "added")]
            )),
            line(
                "2026-10-17T01:02:04.004Z",
                "arcform.yaml",
                "checkpoint",
                Some("terminal"),
                "v2",
                &[("a", "edited"), ("b", "removed")]
            ),
            line(
                "2026-10-17T01:02:05.004Z",
                "charts/a.yaml",
                "save",
                None,
                "v3",
                &[]
            ),
            line(
                "2026-10-17T01:02:06.004Z",
                "report.md",
                "save",
                Some("brightfield"),
                "v4",
                &[]
            ),
        ]
    );
}

#[test]
fn read_versions_reads_a_folder_whose_version_history_has_its_old_name() {
    let dir = tempfile::tempdir().unwrap();
    let line =
        r#"{"at":"2026-10-17T01:02:03.004Z","file":"arcform.yaml","kind":"save","version":"v1"}"#;
    std::fs::write(dir.path().join("arcform-log.txt"), format!("{line}\n")).unwrap();
    let read = read_versions(dir.path()).unwrap();
    assert_eq!(read.len(), 1, "{read:?}");
    assert_eq!(read[0].version, "v1");

    // A new file beside it does not hide the old one's lines.
    std::fs::write(dir.path().join(VERSIONS_FILENAME), "").unwrap();
    assert_eq!(read_versions(dir.path()).unwrap(), read);
}

#[test]
fn read_versions_reads_both_names_when_an_older_arc_wrote_the_old_one_again() {
    let dir = tempfile::tempdir().unwrap();
    let new =
        r#"{"at":"2026-10-17T01:02:03.004Z","file":"arcform.yaml","kind":"save","version":"v1"}"#;
    let old =
        r#"{"at":"2026-10-17T01:02:04.004Z","file":"arcform.yaml","kind":"save","version":"v2"}"#;
    std::fs::write(dir.path().join(VERSIONS_FILENAME), format!("{new}\n")).unwrap();
    std::fs::write(
        dir.path().join("arcform-log.txt"),
        format!("{new}\n{old}\n"),
    )
    .unwrap();
    let read = read_versions(dir.path()).unwrap();
    let versions: Vec<&str> = read.iter().map(|line| line.version.as_str()).collect();
    assert_eq!(
        versions,
        ["v1", "v2"],
        "each line once, the new file's first"
    );
}

#[test]
fn read_versions_names_the_file_it_could_not_read() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(VERSIONS_FILENAME), "").unwrap();
    std::fs::create_dir(dir.path().join("arcform-log.txt")).unwrap();
    let e = read_versions(dir.path()).unwrap_err().to_string();
    assert!(e.contains("arcform-log.txt"), "{e}");
}

#[test]
fn version_place_and_history_kind_match_recorded_versions() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("protocol");
    std::fs::create_dir_all(dir.join("charts/deep")).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILENAME),
        "name: p\nengine: duckdb\nsteps: []\nassets: {}\n",
    )
    .unwrap();
    let chart = dir.join("charts/deep/a.yaml");
    let store = LocalHistory::at_root(root.path().join("store"));
    let saved = store
        .record_save_for_file(&chart, "plot: []\n")
        .unwrap()
        .expect("saved");
    let unsaved = store
        .record_unsaved_for_file(&chart, "plot:\n  - mark: dot\n")
        .unwrap()
        .expect("unsaved");

    let place = version_place(&chart).expect("chart resolves to protocol folder");
    let canon_dir = dir.canonicalize().unwrap();
    assert_eq!(
        place,
        VersionPlace {
            folder: canon_dir.clone(),
            versions_file: canon_dir.join(VERSIONS_FILENAME),
            file: "charts/deep/a.yaml".to_string(),
        }
    );

    let lines: Vec<VersionLine> = read_versions(&place.folder)
        .unwrap()
        .into_iter()
        .filter(|l| l.file == place.file)
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0].version, saved.id);
    assert_eq!(
        HistoryKind::from_tag(&lines[0].kind),
        Some(HistoryKind::Save)
    );
    assert_eq!(lines[1].version, unsaved.id);
    assert_eq!(
        HistoryKind::from_tag(&lines[1].kind),
        Some(HistoryKind::Unsaved)
    );
    assert_eq!(HistoryKind::Checkpoint.tag(), "checkpoint");
    assert_eq!(HistoryKind::from_tag("unknown"), None);
}

#[test]
fn chart_tables_collects_database_tables_from_public_spec() {
    let yaml = r#"
data:
  inline: [{ x: 1 }]
hconcat:
  - plot:
      - mark: barY
        data: { from: orders }
      - mark: dot
        data: { from: inline }
  - plot:
      - mark: lineY
        data: { from: main.customers }
      - mark: dot
        data: { from: cat.main.remote }
"#;
    let expected: BTreeSet<String> = ["main.customers".to_string(), "orders".to_string()]
        .into_iter()
        .collect();
    assert_eq!(chart_tables(yaml), expected);
}
