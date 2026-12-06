//! The reader gate: DuckDB's own parse reads every statement of every SQL file in the
//! repo, and what it reads of six of those files is pinned statement by statement.
//!
//! Every `.sql` file under `tests/fixtures` and `examples` is read, so a new one joins
//! the gate without being listed; a `build` directory is a run's output and is skipped.
//! Each file is read as `arc run` reads a step: the file is the one SQL step of a
//! Protocol whose first step fails, so nothing runs and the run's contract still records,
//! for each statement of the step, what it produces and reads and which reader read it.
//!
//! arc reads a statement DuckDB's reading cannot take with sqlparser-rs, and a whole file
//! that way when no DuckDB 2 answers. Neither may happen here: a statement the contract
//! names any reader but `duckdb` for fails the gate, as does a run that says no DuckDB 2
//! answered, so a form DuckDB's reading stops taking is caught by the file that holds it.
//!
//! `PINNED` holds what each statement of six files produces and reads. They are the
//! files whose statements arc's own parser read differently or not at all: a `PIVOT`
//! over a `WITH`, `CREATE FUNCTION` and `CREATE MACRO`, `ATTACH`, `DROP TABLE`, `CALL`,
//! a column list `AS VALUES`, the tables read inside an `EXISTS` or a scalar subquery,
//! bare single-quoted `FROM '…'` file, pattern and URL reads, and a `join-tables` step
//! with `COLUMNS(t.* EXCLUDE (k)) AS 'p\0'`.
//!
//! The pins are of names only: the contract records what a statement produces and reads by
//! name, and not the kind of each (a file, a glob pattern, a directory) or the table
//! functions arc could not read. The tests in `src/introspect.rs` hold those, on the
//! recorded steps.
//!
//! The reading asks a DuckDB 2.0 command line, named by `ARC_DUCKDB_RECORD_BIN`, so the
//! test is `#[ignore]`d and an ordinary run skips it; `ci.yml`'s build job runs it on the
//! v2.0.0 release command line with `--include-ignored`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

const RECORD_ENV: &str = "ARC_DUCKDB_RECORD_BIN";

/// What the warning says when a command read the graph with sqlparser-rs because no DuckDB
/// 2 answered.
const NO_DUCKDB: &str = "because no DuckDB 2 answered";

/// One statement as it is pinned: what it produces, and what it reads.
type Pin = (&'static [&'static str], &'static [&'static str]);

/// Each statement of a file, in order, as `(produces, reads)`. Any change fails the test,
/// as does a row for a file that is no longer in the repo.
const PINNED: &[(&str, &[Pin])] = &[
    (
        "examples/brewtrend/models/trending.sql",
        &[
            // `SET VARIABLE`.
            (&[], &[]),
            // `CREATE OR REPLACE FUNCTION`.
            (&[], &[]),
            (&["categories"], &["brew_analytics"]),
            // `CREATE OR REPLACE TABLE … AS WITH … PIVOT`: the `WITH` name the PIVOT is
            // over is not read, and the table that name selects from is.
            (&["installs"], &["categories"]),
            (&["measures"], &["installs"]),
            (&["all_packages"], &["casks", "core"]),
        ],
    ),
    (
        "examples/code-lists/models/catalog.sql",
        &[
            // Two `SET`s, `INSTALL` and `LOAD`.
            (&[], &[]),
            (&[], &[]),
            (&[], &[]),
            (&[], &[]),
            // `ATTACH … (DATA_PATH …)`.
            (&[], &[]),
            // Two `DROP TABLE IF EXISTS`: what a statement drops is neither produced nor
            // read.
            (&[], &[]),
            (&[], &[]),
            (&["naics"], &[]),
            (&["icd10cm"], &[]),
            // Two `CALL`s, whose arguments arc does not read.
            (&[], &[]),
            (&[], &[]),
        ],
    ),
    (
        "examples/code-lists/models/validate.sql",
        &[
            // Two `SET`s, `INSTALL` and `LOAD`.
            (&[], &[]),
            (&[], &[]),
            (&[], &[]),
            (&[], &[]),
            // `ATTACH … (DATA_PATH …, READ_ONLY)`.
            (&[], &[]),
            // `CREATE TABLE name (columns) AS VALUES …`.
            (&["baseline"], &[]),
            (&["actual"], &["dist/icd10cm.parquet", "dist/naics.parquet"]),
            (&["rowcount_check"], &["actual", "baseline"]),
            (
                &["ri_check"],
                &["dist/icd10cm.parquet", "dist/naics.parquet"],
            ),
            (&["golden"], &[]),
            (
                &["golden_check"],
                &["dist/icd10cm.parquet", "dist/naics.parquet", "golden"],
            ),
            // The tables the scalar subqueries of a select list read.
            (&["catalog_check"], &["actual", "icd10cm", "naics"]),
            (
                &[],
                &[
                    "catalog_check",
                    "golden_check",
                    "ri_check",
                    "rowcount_check",
                ],
            ),
        ],
    ),
    (
        "tests/fixtures/open_analytics/edgar_gleif/models/load.sql",
        &[
            // `CREATE MACRO`.
            (&[], &[]),
            (&["edgar"], &["build/sec_entities.parquet"]),
            (&["gleif"], &["build/gleif.parquet"]),
            (&["gleif_ra_sec"], &["build/gleif_ra_sec.jsonl"]),
            // The table the `EXISTS` of the WHERE reads, in this statement and the next.
            (
                &["ncen_registrant"],
                &["build/ncen/*/REGISTRANT.tsv", "gleif"],
            ),
            (
                &["ncen_series"],
                &["build/ncen/*/FUND_REPORTED_INFO.tsv", "gleif"],
            ),
        ],
    ),
    (
        "tests/fixtures/bare_quoted_read.sql",
        &[
            (&["local_data"], &["Data/Raw.csv"]),
            (&["glob_data"], &["Data/*.parquet"]),
            (&["remote_data"], &["https://Example.Org/Feed.csv"]),
            (&["quoted_table"], &["quotedtable"]),
        ],
    ),
    (
        "tests/fixtures/join_tables.sql",
        &[(&["joined"], &["customers", "orders"])],
    ),
];

/// One statement as the contract records it: what it produces, and what it reads.
type Reading = (BTreeSet<String>, BTreeSet<String>);

/// A file's statements, which reader read each of them, and what `arc run` printed on
/// stderr.
type Read = (Vec<Reading>, Vec<String>, String);

fn duckdb() -> OsString {
    std::env::var_os(RECORD_ENV).unwrap_or_else(|| {
        panic!(
            "{RECORD_ENV} must name a DuckDB 2.0 build: this test is #[ignore]d so an \
             ordinary run skips it, and running it with --include-ignored says one is staged"
        )
    })
}

/// Every `.sql` file under `dir`, skipping `build` directories and hidden ones.
fn sql_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("a directory entry").path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if path.is_dir() {
            if name != "build" && !name.starts_with('.') {
                sql_files(&path, out);
            }
        } else if path.extension().is_some_and(|x| x == "sql") {
            out.push(path);
        }
    }
}

/// What arc makes of each statement of the SQL file at `file`, from the contract of an
/// `arc run` that stops before the step runs, and what that run printed on stderr. A step
/// arc refuses gives no contract; a statement no reader can read is given reading nothing.
fn read(file: &Path, duckdb: &OsString) -> Result<Read, String> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(file, dir.path().join("read.sql")).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: parity\nengine: duckdb\ndb: parity.duckdb\nsteps:\n  \
         - name: stop\n    command: exit 1\n  \
         - name: read\n    sql: read.sql\n",
    )
    .unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
    command.current_dir(dir.path()).arg("run");
    for var in ["ARC_DUCKDB_BIN", "ARC_ALLOW_UNTESTED_ENGINE"] {
        command.env_remove(var);
    }
    command.env("ARC_DUCKDB_BIN", duckdb);
    let out = command.output().expect("spawn arc run");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

    let runs = dir.path().join("build/.arcform/runs");
    let contract = std::fs::read_dir(&runs)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .ok_or_else(|| format!("arc run wrote no contract:\n{stderr}"))?;
    let contract: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contract).unwrap()).expect("the contract is JSON");
    let step = contract["steps"]
        .as_array()
        .and_then(|steps| steps.iter().find(|s| s["name"] == "read"))
        .ok_or_else(|| format!("the contract has no step `read`:\n{contract:#}"))?;
    let names = |list: &serde_json::Value| -> BTreeSet<String> {
        list.as_array()
            .into_iter()
            .flatten()
            .map(|v| v.as_str().expect("a name").to_string())
            .collect()
    };
    let statements: Vec<Reading> = step["sql"]["statements"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| (names(&s["produces"]), names(&s["reads"])))
        .collect();
    let read_by: Vec<String> = step["sql"]["statements"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| s["read_by"].as_str().unwrap_or("absent").to_string())
        .collect();
    Ok((statements, read_by, stderr))
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(ToString::to_string).collect()
}

fn show(reading: Option<&Reading>) -> String {
    match reading {
        Some((produces, reads)) => format!("produces {produces:?}, reads {reads:?}"),
        None => "no such statement".to_string(),
    }
}

#[test]
#[ignore = "needs the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build job \
            runs it on the v2.0.0 release CLI with --include-ignored"]
fn duckdbs_parse_reads_every_statement_of_every_sql_file_in_the_repo() {
    let duckdb = duckdb();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    sql_files(&root.join("tests/fixtures"), &mut files);
    sql_files(&root.join("examples"), &mut files);
    files.sort();
    assert!(!files.is_empty(), "no SQL files found");

    let mut failures = Vec::new();
    let mut statements_read = 0;
    for path in &files {
        let file = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let (statements, read_by, stderr) = match read(path, &duckdb) {
            Ok(read) => read,
            Err(why) => {
                failures.push(format!("{file}: {why}"));
                continue;
            }
        };
        if stderr.contains(NO_DUCKDB) {
            failures.push(format!(
                "{file}: arc read the file with sqlparser-rs, as no DuckDB 2 answered:\n{stderr}"
            ));
            continue;
        }
        if statements.is_empty() {
            failures.push(format!("{file}: arc gave no statement:\n{stderr}"));
            continue;
        }
        statements_read += statements.len();
        let fell_back: Vec<(usize, &str)> = read_by
            .iter()
            .enumerate()
            .filter(|(_, by)| *by != "duckdb")
            .map(|(i, by)| (i + 1, by.as_str()))
            .collect();
        if !fell_back.is_empty() {
            failures.push(format!(
                "{file}: DuckDB's parse did not read every statement; by statement, the \
                 reader the contract names instead: {fell_back:?}\n{stderr}"
            ));
        }
        let Some((_, pins)) = PINNED.iter().find(|(pinned, _)| *pinned == file) else {
            continue;
        };
        for i in 0..statements.len().max(pins.len()) {
            let read = statements.get(i);
            let pinned: Option<Reading> = pins
                .get(i)
                .map(|(produces, reads)| (set(produces), set(reads)));
            if read != pinned.as_ref() {
                failures.push(format!(
                    "{file}, statement {}:\n    read:    {}\n    pinned:  {}",
                    i + 1,
                    show(read),
                    show(pinned.as_ref()),
                ));
            }
        }
    }
    for (file, _) in PINNED {
        if !files
            .iter()
            .any(|path| path.strip_prefix(root).is_ok_and(|p| p == Path::new(file)))
        {
            failures.push(format!(
                "{file} is in PINNED and is not in the repo; remove its rows"
            ));
        }
    }
    eprintln!(
        "read {statements_read} statements of {} SQL files",
        files.len()
    );
    assert!(
        failures.is_empty(),
        "{} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
#[ignore = "needs the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build job \
            runs it on the v2.0.0 release CLI with --include-ignored"]
fn bare_quoted_reads_agree_under_both_readers() {
    use arcform::spec::{ReadOptions, read_protocol};

    let duckdb_bin = PathBuf::from(duckdb());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bare_quoted_read.sql");
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(&fixture, dir.path().join("read.sql")).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: parity\nengine: duckdb\ndb: parity.duckdb\nsteps:\n  \
         - name: read\n    sql: read.sql\n",
    )
    .unwrap();

    let by_duckdb = read_protocol(
        dir.path(),
        &ReadOptions {
            duckdb: Some(duckdb_bin),
        },
    )
    .expect("DuckDB reading");
    let by_fallback = read_protocol(
        dir.path(),
        &ReadOptions {
            duckdb: Some(dir.path().join("no-such-duckdb")),
        },
    )
    .expect("fallback reading");

    assert!(
        by_duckdb.steps[0]
            .statements
            .iter()
            .all(|s| s.read_by == "duckdb"),
        "expected DuckDB to read every statement: {:?}",
        by_duckdb.steps[0].statements
    );
    assert!(
        by_fallback.steps[0]
            .statements
            .iter()
            .all(|s| s.read_by == "sqlparser"),
        "expected sqlparser fallback to read every statement: {:?}",
        by_fallback.steps[0].statements
    );
    assert_eq!(
        by_duckdb.assets, by_fallback.assets,
        "asset names and kinds must match between DuckDB and the fallback reader"
    );
    let stmt_pairs = |stmts: &[arcform::spec::StatementReading]| -> Vec<_> {
        stmts
            .iter()
            .map(|s| (s.creates.clone(), s.changes.clone(), s.reads.clone()))
            .collect()
    };
    assert_eq!(
        stmt_pairs(&by_duckdb.steps[0].statements),
        stmt_pairs(&by_fallback.steps[0].statements),
        "per-statement creates, changes and reads must match between DuckDB and the fallback reader"
    );
    assert_eq!(
        by_fallback.steps[0]
            .statements
            .iter()
            .map(|s| s.reads.clone())
            .collect::<Vec<_>>(),
        vec![
            vec!["Data/Raw.csv".to_string()],
            vec!["Data/*.parquet".to_string()],
            vec!["https://Example.Org/Feed.csv".to_string()],
            vec!["quotedtable".to_string()],
        ],
        "fallback reader preserves case for single-quoted paths and lowercases double-quoted tables"
    );
    assert_eq!(by_duckdb.steps[0].reads, by_fallback.steps[0].reads);
    assert_eq!(by_duckdb.steps[0].creates, by_fallback.steps[0].creates);

    for (name, kind) in [
        ("data/raw.csv", "file"),
        ("data/*.parquet", "source"),
        ("https://example.org/feed.csv", "remote"),
        ("quotedtable", "source"),
    ] {
        let asset = by_fallback
            .assets
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("missing asset {name:?} in {:?}", by_fallback.assets));
        assert_eq!(asset.kind, kind, "asset {name:?}");
    }
}

fn setup_join_tables_protocol() -> (tempfile::TempDir, String) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/join_tables.sql");
    let sql = std::fs::read_to_string(&fixture).expect("read join_tables.sql fixture");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("joined.sql"), &sql).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: parity\nengine: duckdb\ndb: parity.duckdb\nsteps:\n  \
         - name: orders\n    sql: orders.sql\n  \
         - name: customers\n    sql: customers.sql\n  \
         - name: joined\n    sql: joined.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("orders.sql"),
        "CREATE OR REPLACE TABLE orders AS SELECT 1 AS customer_id, 'pen' AS item;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("customers.sql"),
        "CREATE OR REPLACE TABLE customers AS SELECT 1 AS customer_id, 'Ann' AS name;\n",
    )
    .unwrap();
    (dir, sql)
}

#[test]
fn join_tables_fixture_matches_operation_model_and_reads_under_fallback() {
    use arcform::spec::{OperationRequest, ReadOptions, operation_model, read_protocol};

    let (dir, fixture_sql) = setup_join_tables_protocol();
    let reads = serde_json::json!({ "other": "customers" })
        .as_object()
        .unwrap()
        .clone();
    let arguments = serde_json::json!({ "using": ["customer_id"] })
        .as_object()
        .unwrap()
        .clone();
    let generated = operation_model(&OperationRequest {
        long_name: "join-tables",
        on: Some("orders"),
        reads: &reads,
        name: "joined",
        arguments: &arguments,
        description: None,
    })
    .expect("generate join-tables model");
    assert_eq!(
        fixture_sql, generated.model,
        "tests/fixtures/join_tables.sql must match what join-tables generates"
    );

    let by_fallback = read_protocol(
        dir.path(),
        &ReadOptions {
            duckdb: Some(dir.path().join("no-such-duckdb")),
        },
    )
    .expect("fallback reading");

    let joined = by_fallback
        .steps
        .iter()
        .find(|s| s.name == "joined")
        .expect("joined step");
    assert_eq!(joined.statements.len(), 1);
    assert_eq!(joined.statements[0].read_by, "sqlparser");
    assert_eq!(joined.statements[0].unread, None);
    assert_eq!(joined.statements[0].creates, vec!["joined"]);
    assert!(joined.statements[0].changes.is_empty());
    assert_eq!(joined.statements[0].reads, vec!["customers", "orders"]);
    assert_eq!(joined.creates, vec!["joined"]);
    assert_eq!(joined.reads, vec!["customers", "orders"]);
    assert!(
        by_fallback.warnings.is_empty(),
        "no unread warning expected: {:?}",
        by_fallback.warnings
    );

    for name in ["orders", "customers", "joined"] {
        let asset = by_fallback
            .assets
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("missing asset {name:?} in {:?}", by_fallback.assets));
        assert_eq!(asset.kind, "table", "asset {name:?}");
        assert_eq!(asset.created_by, vec![name], "asset {name:?}");
    }
}

#[test]
#[ignore = "needs the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's build job \
            runs it on the v2.0.0 release CLI with --include-ignored"]
fn join_tables_step_agrees_under_both_readers() {
    use arcform::spec::{ReadOptions, read_protocol};

    let duckdb_bin = PathBuf::from(duckdb());
    let (dir, _) = setup_join_tables_protocol();

    let by_duckdb = read_protocol(
        dir.path(),
        &ReadOptions {
            duckdb: Some(duckdb_bin),
        },
    )
    .expect("DuckDB reading");
    let by_fallback = read_protocol(
        dir.path(),
        &ReadOptions {
            duckdb: Some(dir.path().join("no-such-duckdb")),
        },
    )
    .expect("fallback reading");

    let duckdb_joined = by_duckdb
        .steps
        .iter()
        .find(|s| s.name == "joined")
        .expect("joined step");
    let fallback_joined = by_fallback
        .steps
        .iter()
        .find(|s| s.name == "joined")
        .expect("joined step");

    assert!(
        duckdb_joined
            .statements
            .iter()
            .all(|s| s.read_by == "duckdb"),
        "expected DuckDB to read join-tables step: {:?}",
        duckdb_joined.statements
    );
    assert!(
        fallback_joined
            .statements
            .iter()
            .all(|s| s.read_by == "sqlparser"),
        "expected sqlparser fallback to read join-tables step: {:?}",
        fallback_joined.statements
    );
    assert_eq!(
        by_duckdb.assets, by_fallback.assets,
        "asset graph (including upstream consumed_by edges) must match between DuckDB and the fallback reader"
    );
    let stmt_pairs = |stmts: &[arcform::spec::StatementReading]| -> Vec<_> {
        stmts
            .iter()
            .map(|s| (s.creates.clone(), s.changes.clone(), s.reads.clone()))
            .collect()
    };
    assert_eq!(
        stmt_pairs(&duckdb_joined.statements),
        stmt_pairs(&fallback_joined.statements),
        "per-statement creates, changes and reads must match between DuckDB and the fallback reader"
    );
    assert_eq!(duckdb_joined.reads, fallback_joined.reads);
    assert_eq!(duckdb_joined.creates, fallback_joined.creates);
}
