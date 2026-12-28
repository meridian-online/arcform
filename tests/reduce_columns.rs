//! End to end for the `reduce_columns` operator: a real `arc run` of a one-step
//! Protocol over a Parquet file the test writes. The arithmetic is held to
//! scikit-learn's by the unit tests in `src/operator/reduce_columns/solve.rs`; these
//! hold what a run leaves on disk.

use std::path::Path;
use std::process::Command;

use crate::common;

/// Write `data/in.parquet`: `rows` rows of an id, a word, two related numbers and a
/// vector of three.
fn write_input(root: &Path, rows: usize) {
    std::fs::create_dir_all(root.join("data")).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT 1000 - i AS id, 'row ' || i AS word, i % 7 + i / 10.0 AS a, \
         (i * i) % 11 AS b, [sin(i), cos(i) * 2, (i % 5)::DOUBLE] AS v \
         FROM range({rows}) t(i) ORDER BY i) TO '{}' (FORMAT parquet)",
        root.join("data/in.parquet").display()
    ))
    .unwrap();
}

fn write_protocol(root: &Path, with: &str) {
    let with: String = with.lines().map(|l| format!("\n      {l}")).collect();
    std::fs::write(
        root.join("arcform.yaml"),
        format!(
            "name: reduce\nengine: duckdb\nsteps:\n  - name: reduce\n    op: reduce_columns@1\n    \
             with:\n      input: data/in.parquet\n      out: build/out.parquet{with}\n"
        ),
    )
    .unwrap();
}

/// One `arc run`: whether it succeeded, and all it printed.
fn run(root: &Path) -> (bool, String) {
    run_with(root, |_| ())
}

/// [`run`], with the command changed first.
fn run_with(root: &Path, change: impl FnOnce(&mut Command)) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
    change(&mut command);
    let out = command
        .current_dir(root)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(["run", "--force"])
        .output()
        .expect("spawn arc run");
    let said = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        common::strip_ansi(&String::from_utf8_lossy(&said)),
    )
}

fn runs(root: &Path) -> String {
    let (ok, said) = run(root);
    assert!(ok, "{said}");
    said
}

/// Every row of the output, in the file's order, each cell as DuckDB's text for it, which
/// tells any two numbers apart.
fn rows(root: &Path) -> Vec<Vec<String>> {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT COLUMNS(*)::VARCHAR FROM read_parquet('{}')",
            root.join("build/out.parquet").display()
        ))
        .unwrap();
    let mut found = stmt.query([]).unwrap();
    let mut rows = Vec::new();
    while let Some(row) = found.next().unwrap() {
        let mut cells = Vec::new();
        while let Ok(cell) = row.get::<_, String>(cells.len()) {
            cells.push(cell);
        }
        rows.push(cells);
    }
    rows
}

fn columns(root: &Path) -> Vec<(String, String)> {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "DESCRIBE SELECT * FROM read_parquet('{}')",
            root.join("build/out.parquet").display()
        ))
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

const PCA: &str = "columns: [a, b, v]\nmethod: pca\ncomponents: 3\nfit: build/fit.json";

#[test]
fn rows_added_later_are_placed_in_the_space_the_first_run_kept() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_input(root, 60);
    write_protocol(root, PCA);
    let said = runs(root);
    assert!(said.contains("pca placed 60 rows, keeping"), "{said}");
    assert!(said.contains("of the variance in 3 components"), "{said}");

    let names = columns(root);
    let names: Vec<(&str, &str)> = names
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    assert_eq!(names.len(), 9, "{names:?}");
    assert_eq!(names[0].0, "id");
    assert_eq!(
        names[5..],
        [
            ("component_1", "DOUBLE"),
            ("component_2", "DOUBLE"),
            ("component_3", "DOUBLE"),
            ("component_fit_id", "VARCHAR"),
        ]
    );
    let first = rows(root);
    assert_eq!(first.len(), 60);
    // The file's order, which is not the ids' order.
    assert_eq!(
        (first[0][0].as_str(), first[59][0].as_str()),
        ("1000", "941")
    );
    let kept = std::fs::read(root.join("build/fit.json")).unwrap();

    write_input(root, 75);
    let said = runs(root);
    assert!(said.contains("in the space fitted on 60 rows"), "{said}");
    let second = rows(root);
    assert_eq!(second.len(), 75);
    assert_eq!(second[..60], first[..], "an earlier row's components moved");
    assert!(second.iter().all(|r| r[8] == first[0][8]), "one fit id");
    assert_eq!(std::fs::read(root.join("build/fit.json")).unwrap(), kept);

    // Deleting the fit is how a step fits again, on what is there now.
    std::fs::remove_file(root.join("build/fit.json")).unwrap();
    runs(root);
    assert_ne!(rows(root)[0][8], first[0][8]);
}

#[test]
fn a_step_that_no_longer_matches_its_fit_is_refused_and_leaves_the_output_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_input(root, 40);
    write_protocol(root, PCA);
    runs(root);
    let before = std::fs::read(root.join("build/out.parquet")).unwrap();
    for (with, why) in [
        (PCA.replace("pca", "svd"), "made with method pca"),
        (
            PCA.replace("[a, b, v]", "[b, a, v]"),
            "made with columns a, b, v",
        ),
        (
            PCA.replace("components: 3", "components: 2"),
            "made with components 3",
        ),
    ] {
        write_protocol(root, &with);
        let (ok, said) = run(root);
        assert!(!ok && said.contains(why), "{with}\n{said}");
        assert_eq!(
            std::fs::read(root.join("build/out.parquet")).unwrap(),
            before
        );
    }
}

#[test]
fn pca_and_svd_take_no_notice_of_the_seed_and_tsne_repeats_with_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_input(root, 60);
    let output = |with: &str| {
        write_protocol(root, with);
        runs(root);
        std::fs::read(root.join("build/out.parquet")).unwrap()
    };
    for method in ["pca", "svd"] {
        let with = format!("columns: [a, b, v]\nmethod: {method}\nseed:");
        assert_eq!(output(&format!("{with} 1")), output(&format!("{with} 2")));
    }
    let with = "columns: [a, b, v]\nmethod: tsne\nseed:";
    let once = output(&format!("{with} 1"));
    assert_eq!(once, output(&format!("{with} 1")));
    assert_ne!(once, output(&format!("{with} 2")));
}

/// A step that fails says why and leaves the last good output as it was, whichever part
/// of the work it fails in.
#[test]
fn a_step_that_fails_part_way_leaves_the_output_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let write = |rows: &str| {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i::DOUBLE AS a, i::DOUBLE AS b FROM range(1, 21) t(i) {rows}) TO '{}' \
             (FORMAT parquet)",
            root.join("data/in.parquet").display()
        ))
        .unwrap();
    };
    let out = root.join("build/out.parquet");
    write("");
    write_protocol(
        root,
        "columns: [a, b]\nmethod: svd\ncomponents: 1\nfit: build/fit.json",
    );
    let said = runs(root);
    assert!(
        said.contains("of the sum of squares in 1 component\n"),
        "{said}"
    );
    let before = std::fs::read(&out).unwrap();
    let refuses = |why: &str| {
        let (ok, said) = run(root);
        assert!(!ok && said.contains(why), "{why}\n{said}");
        assert_eq!(std::fs::read(&out).unwrap(), before, "{why}");
    };

    // The added row's two numbers fit in a DOUBLE and their sum does not.
    write("UNION ALL SELECT 1.7e308::DOUBLE, 1.7e308::DOUBLE");
    refuses("the values are too large to work with");

    write("");
    write_protocol(root, "columns: [a, b]\nmethod: tsne\nperplexity: 7");
    refuses("it can be at most 6.3");

    std::fs::write(root.join("data/in.parquet"), "not Parquet").unwrap();
    refuses("read data/in.parquet:");

    // A folder stands where the file goes: the write fails, and clears up after itself,
    // the fit it had just made included.
    write("");
    write_protocol(
        root,
        "columns: [a, b]\nmethod: pca\nfit: build/new_fit.json",
    );
    std::fs::remove_file(&out).unwrap();
    std::fs::create_dir_all(out.join("held")).unwrap();
    let (ok, said) = run(root);
    assert!(!ok && said.contains("write build/out.parquet:"), "{said}");
    let left: Vec<_> = std::fs::read_dir(root.join("build"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(!root.join("build/new_fit.json").exists(), "{said}");
    assert!(!said.contains("left behind"), "{said}");

    // With the way clear the same step runs and keeps its fit; a later failure leaves it.
    std::fs::remove_dir_all(&out).unwrap();
    runs(root);
    let kept = std::fs::read(root.join("build/new_fit.json")).unwrap();
    std::fs::remove_file(&out).unwrap();
    std::fs::create_dir_all(out.join("held")).unwrap();
    assert!(!run(root).0);
    assert_eq!(
        std::fs::read(root.join("build/new_fit.json")).unwrap(),
        kept
    );
}

#[test]
fn input_that_cannot_be_reduced_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let write = |select: &str| {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY ({select}) TO '{}' (FORMAT parquet)",
            root.join("data/in.parquet").display()
        ))
        .unwrap();
    };
    write_protocol(root, "columns: [a, b]\nmethod: pca");
    let (ok, said) = run(root);
    assert!(!ok && said.contains("data/in.parquet"), "{said}");
    for (select, why) in [
        (
            "SELECT i AS a FROM range(9) t(i)",
            "has no column \"b\". It has: a",
        ),
        (
            "SELECT i AS a, 'x' AS b FROM range(9) t(i)",
            "\"b\" is VARCHAR",
        ),
        (
            "SELECT i AS a, CASE WHEN i < 2 THEN NULL WHEN i < 3 THEN 'nan'::DOUBLE ELSE i END \
             AS b FROM range(9) t(i)",
            "3 of 9 rows hold a NULL, a NaN or an infinity in \"b\"",
        ),
        (
            "SELECT i AS a, range(i + 1) AS b FROM range(9) t(i)",
            "the same length",
        ),
        ("SELECT i AS a, i AS b FROM range(0) t(i)", "has no rows"),
        ("SELECT 1 AS a, 2 AS b", "a fit needs two or more"),
        (
            "SELECT i AS a, []::DOUBLE[] AS b FROM range(9) t(i)",
            "the lists in column \"b\" are empty",
        ),
        (
            "SELECT i AS a, i AS b, 1 AS Component_2 FROM range(9) t(i)",
            "already has a column named \"Component_2\"",
        ),
    ] {
        write(select);
        let (ok, said) = run(root);
        assert!(!ok && said.contains(why), "{select}\n{said}");
        assert!(!root.join("build/out.parquet").exists(), "{select}");
    }
}

#[cfg(unix)]
#[test]
fn a_link_that_leaves_the_protocol_is_not_written_through() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_input(root, 20);
    std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();
    write_protocol(root, "columns: [a, b]\nmethod: pca\nfit: linked/fit.json");
    let (ok, said) = run(root);
    assert!(
        !ok && said.contains("outside the Protocol's folder"),
        "{said}"
    );
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn a_spec_or_a_version_log_is_not_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_input(root, 20);
    std::fs::create_dir_all(root.join("child")).unwrap();
    for kept in ["child/arcform.yaml", "child/protocol-versions.jsonl"] {
        std::fs::write(root.join(kept), "kept").unwrap();
        write_protocol(root, &format!("columns: [a, b]\nmethod: pca\nfit: {kept}"));
        let (ok, said) = run(root);
        assert!(
            !ok && said.contains("the step does not write over"),
            "{kept}\n{said}"
        );
        assert_eq!(std::fs::read_to_string(root.join(kept)).unwrap(), "kept");
        assert!(!root.join("build/out.parquet").exists(), "{kept}");
    }
}

/// The output is made in the temporary folder and the fit in a folder of its own. With
/// either one closed to the step it fails, and neither file is left.
#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_made_fails_the_step() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_input(root, 20);
    let fit = root.join("kept/fit.json");
    std::fs::create_dir(root.join("kept")).unwrap();
    write_protocol(root, "columns: [a, b]\nmethod: pca\nfit: kept/fit.json");
    let fails = |change: &dyn Fn(&mut Command), why: &str| {
        let (ok, said) = run_with(root, change);
        assert!(!ok && said.contains(why), "{why}\n{said}");
        assert!(!root.join("build/out.parquet").exists(), "{why}");
        assert!(!fit.exists(), "{why}");
    };
    fails(
        &|arc| {
            arc.env("TMPDIR", root.join("no such folder"));
        },
        "write build/out.parquet:",
    );

    let allow = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(root.join("kept"), mode).unwrap();
    };
    allow(0o555);
    fails(&|_| (), "write the fit kept/fit.json:");
    allow(0o755);
    runs(root);
    assert!(fit.exists());
}
