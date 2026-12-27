//! Helpers for the tests of blocks of steps and waits, which drive the real `arc` binary
//! on a Protocol in a fresh folder.

use std::path::Path;

use serde_json::Value;

/// The Protocol most list tests start from. `SITE` stands for a test server's address.
pub const COMPANIES: &str = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME, APEX, ZETA], key: ticker, not_found: [404] }
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: { url: "SITE/{{ticker}}.csv", out: "build/companies/{{ticker}}.csv" }
  - name: all_companies
    sql: all.sql
"#;

/// What `all.sql` holds in [`COMPANIES`].
pub const ALL_COMPANIES_SQL: &str =
    "CREATE OR REPLACE TABLE all_companies AS SELECT * FROM read_csv('build/companies/*.csv')";

/// A fresh folder holding each `(path, text)` file, with `build/` made.
pub fn folder(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    dir
}

/// One `arc run` in `dir`: its exit code, stdout and stderr.
pub fn run(dir: &Path) -> (Option<i32>, String, String) {
    let (code, stdout, stderr) = super::arc_run_raw(dir);
    (code, super::strip_ansi(&stdout), super::strip_ansi(&stderr))
}

/// Each run log in `dir`, oldest first.
fn log_paths(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(read) = std::fs::read_dir(dir.join("build/.arcform/runs")) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    paths.sort();
    paths
}

/// Whether any run in `dir` left a run log.
pub fn has_log(dir: &Path) -> bool {
    !log_paths(dir).is_empty()
}

/// The newest run log in `dir`.
pub fn log(dir: &Path) -> Value {
    let paths = log_paths(dir);
    let newest = paths
        .last()
        .unwrap_or_else(|| panic!("no run log in {}", dir.display()));
    serde_json::from_str(&std::fs::read_to_string(newest).unwrap()).unwrap()
}

/// The entry named `name` of a run log's `steps`.
pub fn entry<'a>(log: &'a Value, name: &str) -> &'a Value {
    log["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == name)
        .unwrap_or_else(|| panic!("no step {name} in {log}"))
}

/// The rows `sql` gives on `build/p.duckdb`, each value as text. NULL reads "NULL".
pub fn rows(dir: &Path, sql: &str) -> Vec<Vec<String>> {
    let conn = duckdb::Connection::open(dir.join("build/p.duckdb")).unwrap();
    let mut statement = conn
        .prepare(&format!("SELECT COLUMNS(*)::VARCHAR FROM ({sql})"))
        .unwrap();
    let mut found = Vec::new();
    let mut result = statement.query([]).unwrap();
    while let Some(row) = result.next().unwrap() {
        let width = row.as_ref().column_count();
        found.push(
            (0..width)
                .map(|at| {
                    row.get::<_, Option<String>>(at)
                        .unwrap()
                        .unwrap_or_else(|| "NULL".to_string())
                })
                .collect(),
        );
    }
    found
}
