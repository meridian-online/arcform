//! `archive_create@1` and `stata_write@1` through the real `arc` binary: each writes a
//! file that reads back as what it was written from, shows what it would write first,
//! and leaves the last good file when it fails. `google_sheets_write@1`'s own tests,
//! against a local server standing in for Google, are beside it in
//! `src/operator/google_sheets_write.rs`.

use std::path::Path;

use arcform::spec::{check_operator_with, operator_preview_sql};
use serde_json::{Value, json};

use crate::common;
use common::{arc_run, arc_run_raw, step_outcome, strip_ansi};

const TABLE: &str = "CREATE OR REPLACE TABLE orders AS SELECT * FROM (VALUES \
    (1::BIGINT, 'north', 1.5::DOUBLE, DATE '2026-01-02'), (2, NULL, NULL, NULL)) \
    t(id, region, amount, day);\n";

fn protocol(steps: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("models")).unwrap();
    std::fs::write(dir.path().join("models/orders.sql"), TABLE).unwrap();
    std::fs::write(
        dir.path().join("models/files.sql"),
        "COPY orders TO 'out/a.csv' (FORMAT csv, HEADER true);\n\
         COPY orders TO 'out/b.json' (FORMAT json);\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        format!(
            "name: writers\nengine: duckdb\ndb: writers.duckdb\nsteps:\n  \
             - name: orders\n    sql: models/orders.sql\n{steps}"
        ),
    )
    .unwrap();
    dir
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn failing_run(dir: &Path) -> String {
    let (code, stdout, stderr) = arc_run_raw(dir);
    assert_ne!(code, Some(0), "the run succeeded");
    strip_ansi(&format!("{stdout}{stderr}"))
}

#[test]
fn an_archive_holds_the_files_an_earlier_step_wrote() {
    let step = |ending: &str| {
        format!(
            "  - name: pack_{}\n    op: archive_create@1\n    with:\n      files: ['out/*', notes.txt]\n      \
             dest: sent/all.{ending}\n",
            ending.replace('.', "_")
        )
    };
    let dir = protocol(&format!(
        "  - name: files\n    sql: models/files.sql\n{}{}{}  \
         - name: unpack\n    op: archive_extract@1\n    with:\n      archive: sent/all.zip\n      \
         pattern: '.*'\n      dest: back\n",
        step("zip"),
        step("tar"),
        step("tar.gz")
    ));
    let dir = dir.path();
    std::fs::write(dir.join("notes.txt"), "as sent").unwrap();
    let first = arc_run(dir);
    assert_eq!(step_outcome(&first, "pack_zip"), "ran");
    assert_eq!(
        names(&dir.join("sent")),
        ["all.tar", "all.tar.gz", "all.zip"]
    );

    let sent = ["notes.txt", "out/a.csv", "out/b.json"];
    let same = |back: &Path| {
        for file in sent {
            assert_eq!(
                std::fs::read(back.join(file)).unwrap(),
                std::fs::read(dir.join(file)).unwrap(),
                "{file}"
            );
        }
    };
    same(&dir.join("back"));
    for (archive, flags) in [("all.tar", "-xf"), ("all.tar.gz", "-xzf")] {
        let back = tempfile::tempdir().unwrap();
        let out = std::process::Command::new("tar")
            .arg(flags)
            .arg(dir.join("sent").join(archive))
            .arg("-C")
            .arg(back.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{archive}: {out:?}");
        same(back.path());
    }

    let again = arc_run(dir);
    for ending in ["zip", "tar", "tar_gz"] {
        assert_eq!(
            step_outcome(&again, &format!("pack_{ending}")),
            "skip: hash_clean"
        );
    }
    std::fs::write(dir.join("notes.txt"), "changed").unwrap();
    assert_eq!(step_outcome(&arc_run(dir), "pack_zip"), "ran");
    assert_eq!(
        std::fs::read_to_string(dir.join("back/notes.txt")).unwrap(),
        "changed"
    );

    // A file gone from the list's own names leaves the last archive as it was.
    let last = std::fs::read(dir.join("sent/all.zip")).unwrap();
    std::fs::remove_file(dir.join("notes.txt")).unwrap();
    assert!(failing_run(dir).contains("notes.txt"));
    assert_eq!(std::fs::read(dir.join("sent/all.zip")).unwrap(), last);
}

#[cfg(unix)]
fn run_with_parts(dir: &Path, parts: &Path) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(["run", "--input"])
        .arg(format!("parts={}", parts.display()))
        .output()
        .unwrap()
}

/// A wildcard does not see the files behind the link, nor does the hash that lets the
/// step be skipped, so a folder first given on a later run must still be refused.
#[cfg(unix)]
#[test]
fn a_folder_given_after_the_archive_was_made_is_not_left_out_unsaid() {
    let dir = protocol(
        "  - name: pack\n    op: archive_create@1\n    with:\n      \
         files: ['data/**']\n      dest: sent/all.zip\n\
         inputs:\n  parts:\n    path: data/parts/\n    kind: directory\n    \
         required: false\n",
    );
    let dir = dir.path();
    std::fs::create_dir(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/notes.txt"), "as sent").unwrap();
    assert_eq!(step_outcome(&arc_run(dir), "pack"), "ran");
    assert_eq!(step_outcome(&arc_run(dir), "pack"), "skip: hash_clean");

    let given = tempfile::tempdir().unwrap();
    std::fs::write(given.path().join("a.csv"), "id\n1\n").unwrap();
    let out = run_with_parts(dir, given.path());
    assert!(!out.status.success(), "{out:?}");
    let said = [out.stdout, out.stderr].map(|text| String::from_utf8(text).unwrap());
    assert!(strip_ansi(&said.concat()).contains("add `data/parts/**` to `files`"));
}

/// A folder given with `--input` is a symbolic link arc made, so its files are outside
/// the Protocol's folder. The same link made by anyone else is refused.
#[cfg(unix)]
#[test]
fn an_archive_holds_the_files_of_a_folder_given_to_the_run() {
    let dir = protocol(
        "  - name: pack\n    op: archive_create@1\n    with:\n      \
         files: ['data/parts/*.csv']\n      dest: sent/all.zip\n      relative_to: data/parts\n\
         inputs:\n  parts:\n    path: data/parts/\n    kind: directory\n",
    );
    let dir = dir.path();
    let given = tempfile::tempdir().unwrap();
    std::fs::write(given.path().join("a.csv"), "id\n1\n").unwrap();
    std::fs::write(given.path().join("b.txt"), "not matched").unwrap();
    let run = || {
        let out = run_with_parts(dir, given.path());
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(step_outcome(&run(), "pack"), "ran");
    assert_eq!(step_outcome(&run(), "pack"), "skip: hash_clean");
    std::fs::write(given.path().join("a.csv"), "id\n2\n").unwrap();
    assert_eq!(step_outcome(&run(), "pack"), "ran");
    let mut zip =
        zip::ZipArchive::new(std::fs::File::open(dir.join("sent/all.zip")).unwrap()).unwrap();
    assert_eq!(zip.len(), 1);
    let packed = std::io::read_to_string(zip.by_name("a.csv").unwrap()).unwrap();
    assert_eq!(packed, "id\n2\n");

    // The preview, which is given no inputs, finds them in the Protocol's own spec.
    let with = json!({ "files": ["data/parts/*.csv"], "dest": "sent/all.zip" });
    let sql = operator_preview_sql(dir, "archive_create@1", &with)
        .unwrap()
        .unwrap();
    assert!(sql.contains("'data/parts/a.csv', 5"), "{sql}");

    let planted = tempfile::tempdir().unwrap();
    std::fs::write(planted.path().join("a.csv"), "private").unwrap();
    std::fs::remove_file(dir.join("data/parts")).unwrap();
    std::os::unix::fs::symlink(planted.path(), dir.join("data/parts")).unwrap();
    let refused = operator_preview_sql(dir, "archive_create@1", &with)
        .unwrap_err()
        .to_string();
    assert!(refused.contains("outside the Protocol"), "{refused}");
}

#[test]
fn hidden_files_an_archive_leaves_out_do_not_make_it_pack_again() {
    let step = |name: &str, files: &str| {
        format!(
            "  - name: {name}\n    op: archive_create@1\n    with:\n      files: [{files}]\n      \
             dest: sent/{name}.zip\n"
        )
    };
    // `made` is matched by what an earlier step declares, `build` by nothing but its own
    // pattern, and `named` names a hidden folder itself. `tally` is SQL that reads what
    // `build` packs: hidden files count for it, so arc's own run logs make it run each time.
    let dir = protocol(&format!(
        "  - name: make\n    command: mkdir -p made && echo 1 > made/a.csv\n    \
         produces: ['made/**']\n  - name: tally\n    sql: models/tally.sql\n    \
         depends_on: ['build/**']\n{}{}{}",
        step("build", "'build/**'"),
        step("made", "'made/**'"),
        step("named", "'build/.kept/*'"),
    ));
    let dir = dir.path();
    std::fs::write(
        dir.join("models/tally.sql"),
        "CREATE OR REPLACE TABLE tally AS SELECT 1 AS n;\n",
    )
    .unwrap();
    for file in ["build/a.csv", "build/.DS_Store", "build/.kept/k.csv"] {
        let file = dir.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "1").unwrap();
    }
    let outcomes = || {
        let out = arc_run(dir);
        assert_eq!(step_outcome(&out, "tally"), "ran");
        ["build", "made", "named"].map(|step| step_outcome(&out, step))
    };
    const CLEAN: &str = "skip: hash_clean";
    assert_eq!(outcomes(), ["ran", "ran", "ran"]);
    // Each run also writes its own log under `build/.arcform/runs/`.
    assert!(dir.join("build/.arcform/runs").is_dir());
    assert_eq!(outcomes(), [CLEAN; 3]);

    std::fs::write(dir.join("build/.DS_Store"), "changed").unwrap();
    std::fs::write(dir.join("made/.DS_Store"), "new").unwrap();
    assert_eq!(outcomes(), [CLEAN; 3]);

    std::fs::write(dir.join("build/.kept/k.csv"), "changed").unwrap();
    assert_eq!(outcomes(), [CLEAN, CLEAN, "ran"]);

    std::fs::write(dir.join("build/a.csv"), "changed").unwrap();
    assert_eq!(outcomes(), ["ran", CLEAN, CLEAN]);
}

#[test]
fn a_stata_file_is_written_replaced_and_kept_when_a_run_fails() {
    let dir = protocol(
        "  - name: stata\n    op: stata_write@1\n    with:\n      input: orders\n      \
         dest: out/orders.dta\n",
    );
    let dir = dir.path();
    let first = arc_run(dir);
    assert_eq!(step_outcome(&first, "stata"), "ran");
    let written = std::fs::read(dir.join("out/orders.dta")).unwrap();
    assert!(written.starts_with(b"<stata_dta><header><release>118<"));
    assert_eq!(step_outcome(&arc_run(dir), "stata"), "skip: hash_clean");

    std::fs::write(
        dir.join("models/orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT 1 AS \"unit price\";\n",
    )
    .unwrap();
    let failed = failing_run(dir);
    assert!(failed.contains("\"unit price\""), "{failed}");
    assert_eq!(std::fs::read(dir.join("out/orders.dta")).unwrap(), written);
    assert_eq!(names(&dir.join("out")), ["orders.dta"]);
}

#[test]
fn each_operator_shows_what_it_would_write_and_writes_nothing() {
    let dir = protocol("");
    let dir = dir.path();
    std::fs::write(dir.join("notes.txt"), "as sent").unwrap();
    let before = names(dir);
    let sheets = json!({
        "input": "main.orders", "spreadsheet": "abc", "sheet": "S", "credentials_env": "KEY",
    });
    let cases: [(&str, Value, i64); 3] = [
        (
            "archive_create@1",
            json!({ "files": ["models/*.sql", "notes.txt"], "dest": "out/a.zip" }),
            3,
        ),
        (
            "stata_write",
            json!({ "input": "orders", "dest": "out/a.dta" }),
            2,
        ),
        ("google_sheets_write", sheets.clone(), 2),
    ];
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!("{TABLE} SET enable_external_access = false;"))
        .unwrap();
    for (op, with, rows) in &cases {
        let sql = operator_preview_sql(dir, op, with)
            .unwrap()
            .unwrap_or_else(|| panic!("{op} has no preview"));
        let counted: i64 = conn
            .query_row(&format!("SELECT count(*) FROM ({sql})"), [], |row| {
                row.get(0)
            })
            .unwrap_or_else(|e| panic!("{op}: {sql}: {e}"));
        assert_eq!(counted, *rows, "{op}: {sql}");
        assert_eq!(names(dir), before, "{op} wrote something");
    }

    let checked = check_operator_with("google_sheets_write", &sheets).unwrap();
    let produces = &checked.assets.unwrap().produces[0];
    assert_eq!(produces.kind, "remote");
    assert_eq!(
        produces.name,
        "https://docs.google.com/spreadsheets/d/abc/edit#S"
    );
    let input = json!({ "input": "t", "output": "u", "column": "c", "from": "utf-8" });
    assert_eq!(
        operator_preview_sql(dir, "convert_charset", &input).unwrap(),
        None
    );
    assert!(operator_preview_sql(dir, "stata_write", &json!({ "input": "t" })).is_err());
    assert!(operator_preview_sql(dir, "no_such_operator", &json!({})).is_err());
}

/// A run needs the credential to start, and one told not to publish passes over the
/// step. The key here is unusable, so a run that reaches the step fails before it sends
/// anything.
#[test]
fn a_google_sheet_needs_its_credential_and_a_run_that_publishes() {
    let dir = protocol(
        "  - name: sheet\n    op: google_sheets_write@1\n    with:\n      input: orders\n      \
         spreadsheet: abc\n      sheet: S\n      credentials_env: ARC_TEST_SHEETS_KEY\n",
    );
    let failed = failing_run(dir.path());
    assert!(failed.contains("ARC_TEST_SHEETS_KEY"), "{failed}");

    let run = |flags: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir.path())
            .env(
                "ARC_TEST_SHEETS_KEY",
                r#"{"client_email": "nobody@example.com", "private_key": "unusable"}"#,
            )
            .arg("run")
            .args(flags)
            .output()
            .unwrap()
    };
    let skipped = run(&["--no-publish"]);
    let printed = String::from_utf8_lossy(&skipped.stderr);
    assert!(skipped.status.success(), "{printed}");
    let reached = run(&[]);
    let printed = String::from_utf8_lossy(&reached.stderr);
    assert!(!reached.status.success(), "{printed}");
    assert!(printed.contains("private_key"), "{printed}");
}
