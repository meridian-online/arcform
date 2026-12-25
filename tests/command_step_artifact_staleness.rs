//! End-to-end, through the real `arc` binary and a real DuckDB: the shape the
//! published `gleif` protocol ships, and what a warm `arc run` with no `--force`
//! does when the bytes underneath it move.
//!
//! `fetch` is a precondition-gated `command:` step declaring an ordering token
//! (`produces: [src_raw]` — there is no file at `./src_raw`), and `load` reads the
//! bytes it fetched through a glob (`read_csv('build/src/*.csv')`). Neither end used
//! to hash those bytes: `compute_staleness` returned before `is_hash_stale` for a
//! command step, and a glob was classified `Pattern` and excluded from hashing. So
//! after `load` settled, appending a row, truncating the CSV to zero and deleting it
//! outright each left `load [skip: hash_clean]` at exit 0 with the built table still
//! holding the original row — measured on `main` at 238735d with this manifest.
//!
//! Driven through the binary rather than in-process because the thing being pinned is
//! what a Run DOES over several invocations against one state store, and because the
//! built table is the observable an analyst actually gets. `MockEngine` runs no SQL,
//! so in-process it can only assert which steps the engine was handed.
//!
//! Needs a `duckdb` CLI on PATH, the same requirement as any `arc run`.

use std::path::Path;
use std::process::Command;

use crate::common;
use common::{arc_run, arc_run_raw, step_outcome};

const MANIFEST: &str = r#"name: glob_read
engine: duckdb
db: build/glob_read.db
steps:
  - name: fetch
    command: "mkdir -p build/src && printf 'lei,name\nA,Alpha\n' > build/src/data.csv"
    produces: [src_raw]
    preconditions:
      - modified_after: { path: build/src, period: 24h }
  - name: load
    sql: models/load.sql
    depends_on: [src_raw]
"#;

const MODEL: &str = "CREATE OR REPLACE TABLE t AS\n  \
                     SELECT * FROM read_csv('build/src/*.csv', header = true, all_varchar = true);\n";

const SEED: &[u8] = b"lei,name\nA,Alpha\n";

/// A project with the CSV already in place, so `fetch`'s `modified_after` precondition
/// on the freshly created `build/src` is FRESH from the first run onwards. That is the
/// point: the fetch must keep skipping throughout, so the only thing that can mark
/// `load` stale is the bytes it reads.
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    std::fs::create_dir_all(dir.path().join("build/src")).unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), MANIFEST).unwrap();
    std::fs::write(dir.path().join("models/load.sql"), MODEL).unwrap();
    std::fs::write(dir.path().join("build/src/data.csv"), SEED).unwrap();
    dir
}

/// The rows the built table actually holds, read back through the same DuckDB the
/// run used. This is the analyst-visible half: a step that skipped when it should not
/// have leaves the table disagreeing with the file on disk.
fn table_rows(project: &Path) -> usize {
    let out = Command::new("duckdb")
        .env("DUCKDB_AGENT_MODE", "0")
        .arg(project.join("build/glob_read.db"))
        .args([
            "-noheader",
            "-list",
            "-readonly",
            "-c",
            "SELECT count(*) FROM t",
        ])
        .output()
        .expect("spawn duckdb");
    assert!(out.status.success(), "duckdb: {:?}", out);
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("a row count")
}

#[test]
fn a_change_to_what_a_command_step_fetched_makes_the_glob_reader_stale() {
    let dir = project();
    let p = dir.path();
    let csv = p.join("build/src/data.csv");

    // Settle. Three runs, not two: a step that re-ran once and then went quiet would
    // pass a two-run check, and every assertion below is about the difference between
    // a settled run and a mutated one.
    arc_run(p);
    for run in 2..=3 {
        let out = arc_run(p);
        assert_eq!(step_outcome(&out, "load"), "skip: hash_clean", "run {run}");
        assert_eq!(
            step_outcome(&out, "fetch"),
            "skip: precondition_modified_after",
            "run {run}"
        );
    }
    assert_eq!(table_rows(p), 1, "the settled table holds the seeded row");

    // APPEND. This is the case that produced wrong data rather than merely a skipped
    // step: the CSV held two rows and the built table held one.
    let mut appended = SEED.to_vec();
    appended.extend_from_slice(b"B,Beta\n");
    std::fs::write(&csv, &appended).unwrap();
    let out = arc_run(p);
    assert_eq!(
        step_outcome(&out, "load"),
        "ran",
        "append: load must re-run"
    );
    assert_eq!(
        step_outcome(&out, "fetch"),
        "skip: precondition_modified_after",
        "append: the fetch's precondition is untouched, and re-fetching is the \
         expensive answer this must not give"
    );
    assert_eq!(
        table_rows(p),
        2,
        "append: the table must hold what the CSV holds"
    );
    assert_eq!(
        step_outcome(&arc_run(p), "load"),
        "skip: hash_clean",
        "append: and settle again rather than re-running forever"
    );

    // TRUNCATE to zero bytes. `fs::read` succeeds on an empty file, so this is the
    // case a missing-file check cannot see and only a content hash catches.
    std::fs::write(&csv, b"").unwrap();
    assert_eq!(
        step_outcome(&arc_run(p), "load"),
        "ran",
        "truncate: load must re-run"
    );

    // Restore and settle, so the delete below starts from a clean skip.
    std::fs::write(&csv, SEED).unwrap();
    arc_run(p);
    assert_eq!(step_outcome(&arc_run(p), "load"), "skip: hash_clean");

    // DELETE outright. The match set loses its only member, which moves the digest,
    // so `load` re-runs — and re-running is when DuckDB says the source is gone. A
    // silent `[skip: hash_clean]` at exit 0 becomes a named failure at a non-zero
    // one, which is the whole difference between the two behaviours.
    std::fs::remove_file(&csv).unwrap();
    let (code, stdout, stderr) = arc_run_raw(p);
    assert_eq!(
        step_outcome(&stdout, "load"),
        "ran",
        "delete: load must re-run"
    );
    assert_ne!(code, Some(0), "delete: the run must not report success");
    assert!(
        stderr.contains("build/src/*.csv"),
        "delete: and it must name what it could not read:\n{stderr}"
    );
}

#[test]
fn an_unrelated_file_beside_the_matched_one_does_not_drag_the_reader_stale() {
    // The control for the test above, and the one that refuses a hash of the whole
    // build directory: only what the pattern MATCHES may move the digest. Without
    // this, `a_change_to_what_a_command_step_fetched...` is equally satisfied by a
    // mechanism that marks the reader stale on any write anywhere.
    let dir = project();
    let p = dir.path();

    arc_run(p);
    assert_eq!(step_outcome(&arc_run(p), "load"), "skip: hash_clean");

    std::fs::write(p.join("build/src/README.txt"), b"not a csv").unwrap();
    assert_eq!(
        step_outcome(&arc_run(p), "load"),
        "skip: hash_clean",
        "README.txt does not match build/src/*.csv, so writing it is not a change to \
         what `load` reads"
    );

    std::fs::write(
        p.join("build/src/README.txt"),
        b"rewritten, still not a csv",
    )
    .unwrap();
    assert_eq!(
        step_outcome(&arc_run(p), "load"),
        "skip: hash_clean",
        "and rewriting it is not one either"
    );
}

/// The same fetch, declaring the path it really writes rather than an ordering token.
const REAL_PRODUCES_MANIFEST: &str = r#"name: real_produces
engine: duckdb
db: build/real_produces.db
steps:
  - name: fetch
    command: "mkdir -p build/src && printf 'lei,name\nA,Alpha\n' > build/src/data.csv"
    produces: [build/src/data.csv]
    preconditions:
      - modified_after: { path: build/src/data.csv, period: 24h }
"#;

const NOTE: &str = "does not appear to have produced";

fn project_from(manifest: &str, with_model: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest).unwrap();
    if with_model {
        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        std::fs::write(dir.path().join("models/load.sql"), MODEL).unwrap();
    }
    dir
}

#[test]
fn a_command_step_whose_produces_names_no_file_says_so_when_it_runs() {
    // No `build/src`, so the `modified_after` precondition is stale and the fetch
    // really executes. It writes `build/src/data.csv`; its `produces:` says
    // `src_raw`, and there is no file at that name — arc cannot hold the step to
    // anything it declared, and exit 0 will not say so.
    let dir = project_from(MANIFEST, true);
    let p = dir.path();

    let (_, stdout, stderr) = arc_run_raw(p);
    assert_eq!(
        step_outcome(&stdout, "fetch"),
        "ran",
        "the fetch must run with no build/src to be fresh about"
    );
    assert!(
        stderr.contains(NOTE) && stderr.contains("src_raw"),
        "the run must name the declared produces: it could not read:\n{stderr}"
    );
    assert!(
        stderr.contains("preconditions"),
        "and say what the skip decision rests on instead, since it is not the \
         artifact hash:\n{stderr}"
    );

    // The control: the same command declaring the path it actually writes is not
    // warned about, on the run that writes it or on any run after. Without this,
    // a note printed unconditionally passes the assertions above.
    let control = project_from(REAL_PRODUCES_MANIFEST, false);
    let c = control.path();
    let (_, stdout, stderr) = arc_run_raw(c);
    assert_eq!(step_outcome(&stdout, "fetch"), "ran");
    assert!(
        c.join("build/src/data.csv").is_file(),
        "the control's command must really have written the file it declares"
    );
    assert!(
        !stderr.contains(NOTE),
        "a declared produces: that IS on disk must not be warned about:\n{stderr}"
    );
    let (_, stdout, stderr) = arc_run_raw(c);
    assert_eq!(
        step_outcome(&stdout, "fetch"),
        "skip: precondition_modified_after",
        "and it settles"
    );
    assert!(!stderr.contains(NOTE), "and stays quiet:\n{stderr}");
}

/// `MANIFEST` with a `command:` step after `load` that opens the database by the
/// relative path `db:` names, and one that writes down the path `ARC_DB_PATH` gives it.
const PEEK_MANIFEST: &str = r#"name: glob_read
engine: duckdb
db: build/glob_read.db
steps:
  - name: fetch
    command: "mkdir -p build/src && printf 'lei,name\nA,Alpha\n' > build/src/data.csv"
    produces: [src_raw]
    preconditions:
      - modified_after: { path: build/src, period: 24h }
  - name: load
    sql: models/load.sql
    depends_on: [src_raw]
  - name: peek
    command: "duckdb build/glob_read.db -noheader -list -c 'SELECT count(*) FROM t' > peek.txt"
    preconditions:
      - tool: { name: duckdb, contents: true }
  - name: told
    command: "printf '%s' \"$ARC_DB_PATH\" > told.txt"
"#;

// An explicit `db:` stays where its author wrote it: the database is the file `db:`
// names, a `command:` step opens it by that relative path, `ARC_DB_PATH` names the same
// file, and nothing is written in arc's data folder.
#[test]
fn an_explicit_db_stays_where_it_says_and_a_command_step_opens_it_by_its_relative_path() {
    let dir = project();
    let p = dir.path();
    std::fs::write(p.join("arcform.yaml"), PEEK_MANIFEST).unwrap();
    let data = tempfile::tempdir().unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(p)
        .arg("run")
        .env("ARCFORM_DB_DIR", data.path())
        .output()
        .expect("spawn arc run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "arc run:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        p.join("build/glob_read.db").is_file(),
        "the database db: names"
    );
    assert_eq!(table_rows(p), 1);
    assert_eq!(
        std::fs::read_to_string(p.join("peek.txt")).unwrap().trim(),
        "1",
        "the command step opened the database the SQL step built"
    );
    // arc resolves `db:` against the directory it runs in, which the operating system
    // reports with every link resolved: on macOS the temporary directory sits under
    // `/var`, a link to `/private/var`.
    assert_eq!(
        Path::new(&std::fs::read_to_string(p.join("told.txt")).unwrap()),
        p.canonicalize().unwrap().join("build/glob_read.db"),
        "ARC_DB_PATH names the db: file"
    );
    assert!(
        !common::strip_ansi(&stdout)
            .lines()
            .any(|l| l.starts_with("database:")),
        "a Protocol that names its db: is not told where it is:\n{stdout}"
    );
    assert_eq!(
        std::fs::read_dir(data.path()).unwrap().count(),
        0,
        "nothing in arc's data folder"
    );
}
