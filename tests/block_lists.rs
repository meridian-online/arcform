//! Integration tests for `for_each` list blocks: reading the list, its key, `{{column}}`
//! in settings and paths, safe file names, one item at a time, retries, pauses, timeouts,
//! captured outputs, stream events, dependency linking, and the `<block>_items` table.

use std::path::Path;
use std::time::Instant;

use serde_json::{Value, json};

use crate::common::blocks::{ALL_COMPANIES_SQL, COMPANIES, entry, folder, has_log, log, rows, run};
use crate::common::site::Site;

fn stream_lines(dir: &Path) -> Vec<Value> {
    let runs = dir.join("build/.arcform/runs");
    let mut paths: Vec<_> = std::fs::read_dir(runs)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    paths.sort();
    let newest = paths.last().expect("a stream file");
    std::fs::read_to_string(newest)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn companies_site() -> Site {
    let site = Site::start();
    site.page("/ACME.csv", 200, "ticker,price\nACME,10\n");
    site.page("/APEX.csv", 200, "ticker,price\nAPEX,20\n");
    site.page("/ZETA.csv", 200, "ticker,price\nZETA,30\n");
    site
}

#[test]
fn each_item_runs_the_steps_in_the_order_written() {
    let site = companies_site();
    let manifest = COMPANIES.replace("SITE", &site.url);
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv", "/ZETA.csv"]);
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, outcome FROM company_files_items ORDER BY 1"
        ),
        [["ACME", "done"], ["APEX", "done"], ["ZETA", "done"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, price FROM all_companies ORDER BY 1"
        ),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );
    let log = log(dir.path());
    assert_eq!(log["contract_version"], "b6/1");
    assert_eq!(
        entry(&log, "company_files")["block_info"]["counts"],
        json!({"done": 3, "not_found": 0, "failed": 0, "not_run": 0})
    );
    assert_eq!(
        entry(&log, "company_files")["block_info"]["list"],
        json!({"source": "values", "key": "ticker", "items": 3})
    );
    assert_eq!(entry(&log, "fetch_company")["block"], "company_files");
}

#[test]
fn a_failed_item_stops_what_uses_the_list_and_not_the_other_items() {
    let site = companies_site();
    site.page("/APEX.csv", 500, "server error");
    let manifest = COMPANIES.replace("SITE", &site.url);
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv", "/ZETA.csv"]);
    assert!(
        stderr.contains("block 'company_files': 1 of 3 items failed: APEX (fetch_company: "),
        "stderr:\n{stderr}"
    );
    let log = log(dir.path());
    assert_ne!(entry(&log, "all_companies")["status"]["state"], "success");
    assert_eq!(
        entry(&log, "company_files")["block_info"]["counts"],
        json!({"done": 2, "not_found": 0, "failed": 1, "not_run": 0})
    );
    // The items table is written even when the block fails.
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, outcome, failed_step FROM company_files_items ORDER BY 1"
        ),
        [
            ["ACME", "done", "NULL"],
            ["APEX", "failed", "fetch_company"],
            ["ZETA", "done", "NULL"]
        ]
    );
}

#[test]
fn a_bad_row_stops_the_block_before_the_first_fetch() {
    let site = companies_site();
    let valid_sha = "0".repeat(64);
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each:
      key: ticker
      values:
        - {{ ticker: ACME, sha: "{valid_sha}" }}
        - {{ ticker: APEX, sha: "{valid_sha}" }}
        - {{ ticker: ZETA, sha: "0123456789" }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with:
          url: "{site}/{{{{ticker}}}}.csv"
          out: "build/companies/{{{{ticker}}}}.csv"
          sha256: "{{{{sha}}}}"
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(site.asked().is_empty(), "fetched despite bad 3rd row");
    assert!(
        stderr.contains("ZETA"),
        "expected refusal to name bad key ZETA:\n{stderr}"
    );
}

#[test]
fn an_unknown_column_is_refused() {
    let site = companies_site();
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with:
          url: "{site}/{{{{tikcer}}}}.csv"
          out: "build/companies/{{{{ticker}}}}.csv"
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(site.asked().is_empty(), "fetched despite unknown column");
    assert!(
        stderr
            .contains("step 'fetch_company': {{tikcer}} isn't a column of the list; it has ticker"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn a_list_comes_from_a_table_or_a_file() {
    // 1. From a table made by an earlier step (rows run in key order).
    let site = companies_site();
    let table_manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: make_list
    sql: make_list.sql
  - name: company_files
    for_each: {{ table: listed, key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
  - name: all_companies
    sql: all.sql
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &table_manifest),
        (
            "make_list.sql",
            "CREATE OR REPLACE TABLE listed AS SELECT * FROM (VALUES ('ZETA'), ('ACME'), ('APEX')) AS t(ticker)",
        ),
        ("all.sql", ALL_COMPANIES_SQL),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv", "/ZETA.csv"]);
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, price FROM all_companies ORDER BY 1"
        ),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );

    // 2. From .csv, .json, .parquet and .txt files (each runs in the order written: ZETA, ACME, APEX).
    let parquet_dir = tempfile::tempdir().unwrap();
    let parquet_path = parquet_dir.path().join("list.parquet");
    {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let escaped = parquet_path.display().to_string().replace('\'', "''");
        conn.execute_batch(&format!(
            "COPY (SELECT * FROM (VALUES ('ZETA'), ('ACME'), ('APEX')) AS t(ticker)) \
             TO '{escaped}' (FORMAT PARQUET)"
        ))
        .unwrap();
    }
    let parquet_bytes = std::fs::read(&parquet_path).unwrap();

    for (file_name, text_content, binary_content) in [
        ("list.csv", Some("ticker\nZETA\nACME\nAPEX\n"), None),
        (
            "list.json",
            Some(r#"[{"ticker":"ZETA"},{"ticker":"ACME"},{"ticker":"APEX"}]"#),
            None,
        ),
        ("list.txt", Some("ZETA\nACME\nAPEX\n"), None),
        ("list.parquet", None, Some(parquet_bytes.as_slice())),
    ] {
        let site = companies_site();
        let manifest = format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ file: "{file_name}", key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
  - name: all_companies
    sql: all.sql
"#,
            site = site.url
        );
        let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
        if let Some(text) = text_content {
            std::fs::write(dir.path().join(file_name), text).unwrap();
        } else if let Some(bytes) = binary_content {
            std::fs::write(dir.path().join(file_name), bytes).unwrap();
        }
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(
            code,
            Some(0),
            "{file_name}: stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            site.asked(),
            ["/ZETA.csv", "/ACME.csv", "/APEX.csv"],
            "{file_name} should run in the order written"
        );
    }
}

#[test]
fn a_list_with_an_empty_or_repeated_key_is_refused() {
    for (name, sql, expected) in [
        (
            "empty key",
            "CREATE OR REPLACE TABLE listed AS SELECT * FROM (VALUES ('ACME', 'x'), ('', 'bad_row')) AS t(ticker, note)",
            "empty key",
        ),
        (
            "repeated key",
            "CREATE OR REPLACE TABLE listed AS SELECT * FROM (VALUES ('ACME', 'first'), ('ACME', 'second')) AS t(ticker, note)",
            "repeats the key 'ACME'",
        ),
    ] {
        let site = companies_site();
        let manifest = format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_list
    sql: make_list.sql
  - name: company_files
    for_each: {{ table: listed, key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
            site = site.url
        );
        let dir = folder(&[("arcform.yaml", &manifest), ("make_list.sql", sql)]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(
            code,
            Some(1),
            "{name}: stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(site.asked().is_empty(), "{name}: nothing should be fetched");
        assert!(stderr.contains(expected), "{name}: stderr:\n{stderr}");
        assert!(
            stderr.contains("bad_row") || stderr.contains("second"),
            "{name}: should name the row's values:\n{stderr}"
        );
    }
}

#[test]
fn a_steps_retry_is_for_its_item() {
    let site = companies_site();
    site.pages(
        "/APEX.csv",
        &[(500, "temporary fault"), (200, "ticker,price\nAPEX,20\n")],
    );
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
timeout_sec: 30
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX, ZETA], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
        retry: {{ max_attempts: 2, backoff_sec: 0.01 }}
  - name: all_companies
    sql: all.sql
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        site.asked(),
        ["/ACME.csv", "/APEX.csv", "/APEX.csv", "/ZETA.csv"]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, attempts FROM company_files_items ORDER BY ticker"
        ),
        [["ACME", "1"], ["APEX", "2"], ["ZETA", "1"]]
    );
}

#[test]
fn a_pause_falls_between_items() {
    let site = companies_site();
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX, ZETA], key: ticker, pause_sec: 0.3 }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);

    let start = Instant::now();
    let (code, stdout, stderr) = run(dir.path());
    let elapsed = start.elapsed();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        elapsed.as_secs_f64() >= 0.55,
        "expected at least 0.6s of pause across 3 items, got {:.3}s",
        elapsed.as_secs_f64()
    );
}

#[test]
fn the_items_table_has_a_name_of_its_own() {
    // A step that makes `company_files_items` is refused, naming the block.
    let clash_manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: noop
        command: "true"
  - name: overwrite_items
    sql: clash.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", clash_manifest),
        (
            "clash.sql",
            "CREATE OR REPLACE TABLE company_files_items AS SELECT 1 AS x",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("company_files") && stderr.contains("company_files_items"),
        "stderr:\n{stderr}"
    );
    assert!(!has_log(dir.path()));

    // An inner step reading its own block's items table is refused.
    let inner_read = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: peek
        command: "true"
        depends_on: [company_files_items]
"#;
    let dir = folder(&[("arcform.yaml", inner_read)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("company_files_items") && stderr.contains("company_files"),
        "stderr:\n{stderr}"
    );

    // Every reserved column name is refused, both in `values:` and from a `table:`.
    for col in ["outcome", "failed_step", "message", "attempts", "asked_at"] {
        let yaml_key = format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each:
      key: ticker
      values:
        - {{ ticker: ACME, {col}: x }}
    steps:
      - name: noop
        command: "true"
"#
        );
        let dir = folder(&[("arcform.yaml", &yaml_key)]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(code, Some(1), "{col}: stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stderr.contains(col), "{col}: stderr:\n{stderr}");

        let table_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: company_files
    for_each: { table: listed, key: ticker }
    steps:
      - name: noop
        command: "true"
"#;
        let dir = folder(&[
            ("arcform.yaml", table_yaml),
            (
                "seed.sql",
                &format!("CREATE OR REPLACE TABLE listed AS SELECT 'ACME' AS ticker, 'v' AS {col}"),
            ),
        ]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(
            code,
            Some(1),
            "table {col}: stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(stderr.contains(col), "table {col}: stderr:\n{stderr}");
    }
}

#[test]
fn an_empty_list_fails_unless_a_condition_covers_it() {
    let site = companies_site();
    let empty_manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: company_files
    for_each: {{ table: listed, key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let seed_sql = "CREATE OR REPLACE TABLE listed AS SELECT 'ACME' AS ticker WHERE false";
    let dir = folder(&[("arcform.yaml", &empty_manifest), ("seed.sql", seed_sql)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("block 'company_files': the list 'listed' is empty"),
        "stderr:\n{stderr}"
    );

    let guarded_manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: company_files
    only_if: "SELECT count(*) > 0 FROM listed"
    for_each: {{ table: listed, key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &guarded_manifest), ("seed.sql", seed_sql)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let log = log(dir.path());
    assert_eq!(
        entry(&log, "company_files")["block_info"]["condition"]["answer"],
        false
    );
    assert_eq!(
        entry(&log, "fetch_company")["status"]["skip_reason"],
        "condition_no"
    );
}

#[test]
fn two_items_cant_write_one_file() {
    let site = companies_site();
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/one.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains(
            "step 'fetch_company' writes build/one.csv for each item: use a column in its path, such as {{ticker}}"
        ),
        "stderr:\n{stderr}"
    );

    // Two items with different keys that map to the same file path are also refused before fetch.
    let collide = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each:
      key: ticker
      values:
        - {{ ticker: ACME, group: shared }}
        - {{ ticker: APEX, group: shared }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{group}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &collide)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(site.asked().is_empty(), "nothing fetched on collision");
    assert!(
        stderr.contains("ACME") && stderr.contains("APEX") && stderr.contains("build/shared.csv"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn a_reader_of_the_folder_runs_after_the_block() {
    use arcform::spec::{ReadOptions, read_protocol};

    let site = companies_site();
    for (label, sql, depends_on) in [
        (
            "folder",
            "CREATE OR REPLACE TABLE all_companies AS SELECT * FROM read_csv('build/companies/*.csv')",
            "    depends_on: [build/companies/]\n",
        ),
        (
            "glob",
            "CREATE OR REPLACE TABLE all_companies AS SELECT * FROM read_csv('build/companies/*.csv')",
            "",
        ),
        (
            "single file",
            "CREATE OR REPLACE TABLE all_companies AS SELECT * FROM read_csv('build/companies/ACME.csv')",
            "",
        ),
    ] {
        // After the block: reads link to `build/companies/*.csv` made by `fetch_company`.
        let after_yaml = format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX, ZETA], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
  - name: all_companies
    sql: all.sql
{depends_on}"#,
            site = site.url
        );
        let dir = folder(&[("arcform.yaml", &after_yaml), ("all.sql", sql)]);
        let reading = read_protocol(dir.path(), &ReadOptions::default())
            .unwrap_or_else(|e| panic!("{label} after should read: {e}"));
        let reader = reading
            .steps
            .iter()
            .find(|s| s.name == "all_companies")
            .unwrap();
        assert!(
            reader.reads.iter().any(|r| r == "build/companies/*.csv"),
            "{label}: expected link to build/companies/*.csv, got {:?}",
            reader.reads
        );

        // Before the block: refused by dependency order.
        let before_yaml = format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: all_companies
    sql: all.sql
{depends_on}  - name: company_files
    for_each: {{ values: [ACME, APEX, ZETA], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
            site = site.url
        );
        let dir = folder(&[("arcform.yaml", &before_yaml), ("all.sql", sql)]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(
            code,
            Some(1),
            "{label} before should fail by order: stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("all_companies") && stderr.contains("fetch_company"),
            "{label} before stderr:\n{stderr}"
        );
    }

    // An error check on `build/companies/ACME.csv` placed after a step that publishes
    // `all_companies` is refused with `publishes before the error check`.
    let late_check = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
  - name: all_companies
    sql: all.sql
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/open.ducklake
      data_path: lake/
      local_catalog: build/lake/open.ducklake
      tables:
        - table: main.all_companies
          from: build/all.parquet
          descriptor: all.datapackage.json
          readable_copy: main/all.parquet
      credential:
        type: r2
        bucket: lake
        env: {{ key_id: K, secret: S, account_id: A }}
  - name: acme_ok
    check: acme_ok.sql
    risk: ACME rows are missing
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &late_check),
        (
            "all.sql",
            "CREATE OR REPLACE TABLE all_companies AS SELECT * FROM read_csv('build/companies/*.csv');\n\
             COPY all_companies TO 'build/all.parquet' (FORMAT PARQUET);",
        ),
        (
            "acme_ok.sql",
            "SELECT 1 FROM read_csv('build/companies/ACME.csv') WHERE false",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("publishes before the error check"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn a_reader_of_other_files_isnt_linked() {
    use arcform::spec::{ReadOptions, read_protocol};

    // 1. A step before the block reading `build/companies/*.json` loads cleanly.
    let json_before = r#"name: p
db: build/p.duckdb
steps:
  - name: read_json
    sql: read_json.sql
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: { url: "http://127.0.0.1:9/{{ticker}}.csv", out: "build/companies/{{ticker}}.csv" }
"#;
    let dir = folder(&[
        ("arcform.yaml", json_before),
        (
            "read_json.sql",
            "CREATE OR REPLACE TABLE j AS SELECT * FROM read_json('build/companies/*.json')",
        ),
    ]);
    let reading = read_protocol(dir.path(), &ReadOptions::default())
        .expect("*.json before *.csv list should load");
    let step = reading
        .steps
        .iter()
        .find(|s| s.name == "read_json")
        .unwrap();
    assert!(!step.reads.iter().any(|r| r == "build/companies/*.csv"));

    // 2. A step reading `build/companies/index.csv` keeps its edge from the step outside
    // the list that makes that file.
    let index_made = r#"name: p
db: build/p.duckdb
steps:
  - name: make_index
    command: "true"
    produces: [build/companies/index.csv]
  - name: read_index
    sql: read_index.sql
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: { url: "http://127.0.0.1:9/{{ticker}}.csv", out: "build/companies/{{ticker}}.csv" }
"#;
    let dir = folder(&[
        ("arcform.yaml", index_made),
        (
            "read_index.sql",
            "CREATE OR REPLACE TABLE idx AS SELECT * FROM read_csv('build/companies/index.csv')",
        ),
    ]);
    let reading = read_protocol(dir.path(), &ReadOptions::default())
        .expect("index.csv produced outside list keeps its edge");
    let step = reading
        .steps
        .iter()
        .find(|s| s.name == "read_index")
        .unwrap();
    assert_eq!(step.reads, ["build/companies/index.csv"]);
}

#[test]
fn a_command_reads_the_items_values() {
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: ["BRK/B"], key: ticker }
    steps:
      - name: write_env
        command: 'printf "%s|%s\n" "$ARC_ITEM_TICKER" "$ARC_ITEM_TICKER_FILE" > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{ticker}}.txt"]
"#;
    let dir = folder(&[("arcform.yaml", manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let written = std::fs::read_to_string(dir.path().join("build/BRK%2FB.txt")).unwrap();
    assert_eq!(written.trim(), "BRK/B|BRK%2FB");
}

#[test]
fn a_captured_output_stays_with_its_item() {
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [FIRST, SECOND], key: name }
    steps:
      - name: capture
        command: 'if [ "$ARC_ITEM_NAME" = "FIRST" ]; then echo "only-for-first"; else echo ""; fi'
        output: id
      - name: record
        command: 'printf "%s=%s\n" "$ARC_ITEM_NAME" "$ARC_PARAM_ID" > "build/$ARC_ITEM_NAME_FILE.txt"'
        produces: ["build/{{name}}.txt"]
"#;
    let dir = folder(&[("arcform.yaml", manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/FIRST.txt"))
            .unwrap()
            .trim(),
        "FIRST=only-for-first"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/SECOND.txt"))
            .unwrap()
            .trim(),
        "SECOND="
    );
}

#[test]
fn each_finished_item_adds_a_line_to_the_stream() {
    let site = companies_site();
    let manifest = COMPANIES.replace("SITE", &site.url);
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let item_lines: Vec<Value> = stream_lines(dir.path())
        .into_iter()
        .filter(|line| line["event"] == "item")
        .collect();
    assert_eq!(item_lines.len(), 3, "{item_lines:?}");
    for (idx, (line, expected_key)) in item_lines.iter().zip(["ACME", "APEX", "ZETA"]).enumerate() {
        assert_eq!(line["block"], "company_files");
        assert_eq!(line["item"], expected_key);
        assert_eq!(line["result"], "done");
        assert_eq!(line["done"], idx + 1);
        assert_eq!(line["of"], 3);
        assert!(line["ts"].is_string());
        // Must carry no `step`, `state` or `outcome` key so older readers ignore it.
        assert!(line.get("step").is_none(), "{line}");
        assert!(line.get("state").is_none(), "{line}");
        assert!(line.get("outcome").is_none(), "{line}");
    }
}

#[test]
fn a_stuck_item_ends_and_the_rest_carry_on() {
    let site = companies_site();
    site.stall("/APEX.csv");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX, ZETA], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        timeout_sec: 1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);

    let start = Instant::now();
    let (code, stdout, stderr) = run(dir.path());
    let elapsed = start.elapsed();
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        elapsed.as_secs_f64() < 15.0,
        "stalled item should end at timeout_sec=1, took {:.1}s",
        elapsed.as_secs_f64()
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, outcome FROM company_files_items ORDER BY 1"
        ),
        [["ACME", "done"], ["APEX", "failed"], ["ZETA", "done"]]
    );
}

#[test]
fn secrets_in_list_items_are_scrubbed() {
    let secret = "super-secret-token-value-998877";
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - {{ ticker: "{secret}", note: "{secret}" }}
    steps:
      - name: fail_with_secret
        command: 'echo "leaked {secret}" >&2; exit 1'
        secrets: [API_TOKEN]
"#
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (".env", &format!("API_TOKEN={secret}\n")),
    ]);
    let (code, _stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(2));
    assert!(
        !stderr.contains(secret),
        "secret leaked into stderr:\n{stderr}"
    );
    let log_str = serde_json::to_string(&log(dir.path())).unwrap();
    assert!(
        !log_str.contains(secret),
        "secret leaked into run log:\n{log_str}"
    );
    let stream_str: String = stream_lines(dir.path())
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(
        !stream_str.contains(secret),
        "secret leaked into stream:\n{stream_str}"
    );
    let table_rows = rows(dir.path(), "SELECT ticker, note, message FROM items_items");
    for row in &table_rows {
        for cell in row {
            assert!(
                !cell.contains(secret),
                "secret leaked into items table cell: {cell}"
            );
        }
    }
    let state_rows = rows(
        dir.path(),
        "SELECT step_name, coalesce(sql_hash, ''), coalesce(artifact_hash, ''), \
         coalesce(pack_hash, ''), coalesce(param_hash, ''), coalesce(remote_state, ''), \
         coalesce(input_hash, '') FROM _arcform_state",
    );
    for row in &state_rows {
        for cell in row {
            assert!(
                !cell.contains(secret),
                "secret leaked into _arcform_state: {cell}"
            );
        }
    }

    // Also verify a SUCCEEDING item that writes a file named from a secret containing `/`
    // (which `path_safe` percent-encodes as `%2F`) never stores either the raw or
    // percent-encoded secret in ANY column of `_arcform_state`.
    let slash_secret = "super-secret/token+998877";
    let encoded_slash_secret = "super-secret%2Ftoken+998877";
    let ok_manifest = format!(
        r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: ok_items
    for_each:
      key: ticker
      values:
        - {{ ticker: "{slash_secret}" }}
    steps:
      - name: write_secret_file
        command: 'echo ok > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{{{ticker}}}}.txt"]
        secrets: [API_TOKEN]
"#
    );
    let ok_dir = folder(&[
        ("arcform.yaml", &ok_manifest),
        (".env", &format!("API_TOKEN={slash_secret}\n")),
    ]);
    let (code, stdout, stderr) = run(ok_dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let ok_state_rows = rows(
        ok_dir.path(),
        "SELECT step_name, coalesce(sql_hash, ''), coalesce(artifact_hash, ''), \
         coalesce(pack_hash, ''), coalesce(param_hash, ''), coalesce(remote_state, ''), \
         coalesce(input_hash, '') FROM _arcform_state",
    );
    for row in &ok_state_rows {
        for cell in row {
            assert!(
                !cell.contains(slash_secret) && !cell.contains(encoded_slash_secret),
                "secret (raw or path_safe) leaked into _arcform_state on succeeding item: {cell}"
            );
        }
    }
}

#[test]
fn downstream_reader_of_items_table_reruns_when_list_changes() {
    let site = companies_site();
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
  - name: summary
    sql: summary.sql
"#,
            site = site.url
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &manifest_for("ACME, APEX")),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT ticker, outcome FROM company_files_items",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT ticker FROM summary ORDER BY 1"),
        [["ACME"], ["APEX"]]
    );

    // Run 2: add ZETA to the list. `summary` must re-run and include ZETA.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("ACME, APEX, ZETA"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT ticker FROM summary ORDER BY 1"),
        [["ACME"], ["APEX"], ["ZETA"]]
    );

    // Run 3: list unchanged; `summary` skips with hash_clean.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    let run3 = log(dir.path());
    assert_eq!(entry(&run3, "summary")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run3, "summary")["status"]["skip_reason"],
        "hash_clean"
    );
}

#[test]
fn archive_extract_dest_encodes_traversal_and_slashes() {
    use std::io::Write;

    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: unpack_all
    for_each: { values: ["BRK/B", "../../outside"], key: ticker }
    steps:
      - name: unpack
        op: archive_extract@1
        with:
          archive: build/in.zip
          members: [a.csv]
          dest: "build/out/{{ticker}}"
"#;
    let dir = folder(&[("arcform.yaml", manifest)]);
    let zip_path = dir.path().join("build/in.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("a.csv", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"k\n1\n").unwrap();
        zip.finish().unwrap();
    }

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/out/BRK%2FB/a.csv").is_file());
    assert!(
        dir.path()
            .join("build/out/%2E.%2F..%2Foutside/a.csv")
            .is_file()
    );
    assert!(!dir.path().join("outside/a.csv").exists());
}

#[test]
fn a_not_found_item_is_recorded_and_not_retried() {
    let site = companies_site();
    site.page("/APEX.csv", 404, "not found");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX, ZETA], key: ticker, not_found: [404] }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
        retry: {{ max_attempts: 3, backoff_sec: 0.01 }}
  - name: all_companies
    sql: all.sql
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv", "/ZETA.csv"]);
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, outcome FROM company_files_items ORDER BY 1"
        ),
        [["ACME", "done"], ["APEX", "not_found"], ["ZETA", "done"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, price FROM all_companies ORDER BY 1"
        ),
        [["ACME", "10"], ["ZETA", "30"]]
    );
    let run_log = log(dir.path());
    assert_eq!(
        entry(&run_log, "company_files")["block_info"]["counts"],
        json!({"done": 2, "not_found": 1, "failed": 0, "not_run": 0})
    );

    site.page("/ACME.csv", 404, "not found");
    site.page("/ZETA.csv", 404, "not found");
    let dir_all = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    let (code, stdout, stderr) = run(dir_all.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("block 'company_files': none of the 3 items was found"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn csv_list_keeps_leading_zeros_and_distinct_keys() {
    let site = Site::start();
    site.page("/0000320193.csv", 200, "cik,v\n0000320193,1\n");
    site.page("/007.csv", 200, "cik,v\n007,2\n");
    site.page("/7.csv", 200, "cik,v\n7,3\n");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ file: "list.csv", key: cik }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{cik}}}}.csv", out: "build/companies/{{{{cik}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("list.csv", "cik\n0000320193\n007\n7\n"),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(site.asked(), ["/0000320193.csv", "/007.csv", "/7.csv"]);
    assert!(dir.path().join("build/companies/0000320193.csv").is_file());
    assert!(dir.path().join("build/companies/007.csv").is_file());
    assert!(dir.path().join("build/companies/7.csv").is_file());
    assert_eq!(
        rows(dir.path(), "SELECT cik, outcome FROM company_files_items"),
        [["0000320193", "done"], ["007", "done"], ["7", "done"]]
    );
}

#[test]
fn table_list_with_decimal_key_sorts_numerically() {
    let site = Site::start();
    site.page("/1.csv", 200, "id\n1\n");
    site.page("/2.csv", 200, "id\n2\n");
    site.page("/10.csv", 200, "id\n10\n");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: nums
    for_each: {{ table: listed, key: id }}
    steps:
      - name: fetch_num
        op: http_fetch@1
        with: {{ url: "{site}/{{{{id}}}}.csv", out: "build/nums/{{{{id}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE listed AS SELECT CAST(k AS DECIMAL(10,0)) AS id FROM (VALUES (10), (2), (1)) AS t(k)",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(site.asked(), ["/1.csv", "/2.csv", "/10.csv"]);
}

#[test]
fn child_run_warnings_inside_list_fold_into_run_checks_and_fail_on_warn() {
    let child_yaml = r#"name: child
db: build/child.duckdb
params:
  mode:
    default: ok
steps:
  - name: seed
    sql: seed.sql
  - name: check_mode
    check: check_mode.sql
    severity: warn
    risk: child warned on item
"#;
    let parent_yaml = r#"name: parent
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: name
      values:
        - { name: GOOD, mode: ok }
        - { name: WARN_ONE, mode: warn }
    steps:
      - name: run_child
        op: run_protocol@1
        with:
          protocol: ./child
          params:
            mode: "{{mode}}"
"#;
    let dir = folder(&[
        ("arcform.yaml", parent_yaml),
        ("child/arcform.yaml", child_yaml),
        (
            "child/seed.sql",
            "CREATE OR REPLACE TABLE t AS SELECT getenv('ARC_PARAM_MODE') AS mode",
        ),
        (
            "child/check_mode.sql",
            "SELECT mode FROM t WHERE mode = 'warn'",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    assert_eq!(run_log["run"]["checks"]["passed"], 1);
    assert_eq!(run_log["run"]["checks"]["warned"], 1);
    let flagged = entry(&run_log, "run_child")["child_run"]["flagged_checks"]
        .as_array()
        .unwrap();
    assert_eq!(flagged.len(), 1);
    assert_eq!(flagged[0]["item"], "WARN_ONE", "{flagged:?}");
    assert!(
        !flagged[0]["name"].as_str().unwrap().contains("WARN_ONE"),
        "item key belongs in `item`, not `name`: {flagged:?}"
    );

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(["run", "--fail-on-warn"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn preconditions_inside_list_are_evaluated() {
    let missing_tool = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: work
        command: "true"
        preconditions:
          - tool: { name: "arcform_definitely_missing_tool_xyz", version: "$ARC_TOOL --version" }
"#;
    let dir = folder(&[("arcform.yaml", missing_tool)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT ticker, outcome FROM items_items"),
        [["ACME", "failed"]]
    );

    let gated = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: work
        command: 'echo "$ARC_ITEM_TICKER" >> build/ran.txt && echo ok > "build/$ARC_ITEM_TICKER_FILE.done"'
        produces: ["build/{{ticker}}.done"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.done"'
"#;
    let dir = folder(&[
        ("arcform.yaml", gated),
        ("build/ACME.done", "already here\n"),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let ran = std::fs::read_to_string(dir.path().join("build/ran.txt")).unwrap();
    assert_eq!(
        ran.trim(),
        "APEX",
        "ACME should have been skipped by precondition"
    );
}

#[test]
fn integer_list_coerces_for_run_protocol_string_params() {
    let child_yaml = r#"name: child
db: build/child.duckdb
params:
  year:
    type: text
    required: true
outputs:
  - build/out.txt
steps:
  - name: write_year
    command: 'printf "%s\n" "$ARC_PARAM_YEAR" > build/out.txt'
    produces: ["build/out.txt"]
"#;
    let parent_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: years
    for_each: { values: [2024, 2025], key: year }
    steps:
      - name: run_child
        op: run_protocol@1
        with:
          protocol: ./child
          params:
            year: "{{year}}"
          outputs:
            build/out.txt: "build/out_{{year}}.txt"
"#;
    let dir = folder(&[
        ("arcform.yaml", parent_yaml),
        ("child/arcform.yaml", child_yaml),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT year, outcome FROM years_items ORDER BY year"
        ),
        [["2024", "done"], ["2025", "done"]]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/out_2024.txt"))
            .unwrap()
            .trim(),
        "2024"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/out_2025.txt"))
            .unwrap()
            .trim(),
        "2025"
    );
}

#[test]
fn list_block_is_upstream_skipped_when_inner_step_depends_on_skipped_branch() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: maybe_seed
    only_if: "SELECT false"
    steps:
      - name: make_raw
        command: "echo seed > build/raw.csv"
        produces: ["build/raw.csv"]

  - name: process
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: use_raw
        depends_on: ["build/raw.csv"]
        command: 'echo "$ARC_ITEM_TICKER" >> build/ran.txt'
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/ran.txt").exists());
    let run_log = log(dir.path());
    assert_eq!(entry(&run_log, "process")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run_log, "process")["status"]["skip_reason"],
        "upstream_skipped"
    );
    assert_eq!(entry(&run_log, "use_raw")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run_log, "use_raw")["status"]["skip_reason"],
        "upstream_skipped"
    );
}

#[test]
fn list_refuses_operator_writing_literal_local_table() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: docs
    for_each: { values: [a, b], key: doc }
    steps:
      - name: load_pdf
        op: pdf_read@1
        with:
          path: "build/{{doc}}.pdf"
          output: pages
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("load_pdf") && combined.contains("pages"),
        "{combined}"
    );
}

#[test]
fn precondition_gated_command_reruns_when_non_key_column_changes() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { file: list.csv, key: ticker }
    steps:
      - name: write_note
        command: 'printf "%s\n" "$ARC_ITEM_NOTE" > "build/$ARC_ITEM_TICKER_FILE.txt" && echo x >> build/runs.log'
        produces: ["build/{{ticker}}.txt"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.txt"'
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        ("list.csv", "ticker,note\nACME,v1\n"),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.txt"))
            .unwrap()
            .trim(),
        "v1"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // Unchanged non-key column skips via precondition and records the inner step as skipped.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        1,
        "unchanged item should skip"
    );
    let skipped_log = log(dir.path());
    assert_eq!(
        entry(&skipped_log, "write_note")["status"]["state"],
        "skipped"
    );
    let skipped_stream = stream_lines(dir.path());
    assert!(
        skipped_stream
            .iter()
            .any(|e| e["step"] == "write_note" && e["state"] == "skipped"),
        "all-skipped list step must emit a skipped step event: {skipped_stream:?}"
    );

    // Changing only the non-key column invalidates the item hash and re-runs the command.
    std::fs::write(dir.path().join("list.csv"), "ticker,note\nACME,v2\n").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.txt"))
            .unwrap()
            .trim(),
        "v2"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        2,
        "changed non-key column should re-run"
    );
}

#[test]
fn list_refuses_columns_that_collide_on_arc_item_env_vars() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: ACME, ticker_file: other }
    steps:
      - name: work
        command: "true"
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("ARC_ITEM_TICKER_FILE")
            && combined.contains("ticker")
            && combined.contains("ticker_file"),
        "{combined}"
    );
}

#[test]
fn precondition_gated_list_step_reruns_when_read_or_earlier_step_changes() {
    // 1. Editing a `depends_on:` file invalidates a precondition-gated list step.
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: clean
        depends_on: ["scripts/clean.txt"]
        produces: ["build/{{ticker}}.out"]
        command: 'cat scripts/clean.txt > "build/$ARC_ITEM_TICKER_FILE.out" && echo x >> build/clean_runs.log'
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.out"'
"#;
    let dir = folder(&[("arcform.yaml", yaml), ("scripts/clean.txt", "v1\n")]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.out"))
            .unwrap()
            .trim(),
        "v1"
    );
    // Unchanged input skips.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/clean_runs.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    // Edited input re-runs.
    std::fs::write(dir.path().join("scripts/clean.txt"), "v2\n").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.out"))
            .unwrap()
            .trim(),
        "v2"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/clean_runs.log"))
            .unwrap()
            .lines()
            .count(),
        2
    );

    // 2. Two-step item: when step 1 writes new bytes read by a gated step 2, step 2 re-runs.
    let two_step_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: fetch
        depends_on: ["src.txt"]
        produces: ["build/{{ticker}}.raw"]
        command: 'cat src.txt > "build/$ARC_ITEM_TICKER_FILE.raw"'
      - name: transform
        depends_on: ["build/{{ticker}}.raw"]
        produces: ["build/{{ticker}}.done"]
        command: 'cat "build/$ARC_ITEM_TICKER_FILE.raw" > "build/$ARC_ITEM_TICKER_FILE.done" && echo x >> build/t_runs.log'
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.done"'
"#;
    let dir2 = folder(&[("arcform.yaml", two_step_yaml), ("src.txt", "first\n")]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/ACME.done"))
            .unwrap()
            .trim(),
        "first"
    );
    // Unchanged source: step 2 skips.
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/t_runs.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    // Changed source: step 1 rewrites ACME.raw, step 2 re-runs and updates ACME.done.
    std::fs::write(dir2.path().join("src.txt"), "second\n").unwrap();
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/ACME.done"))
            .unwrap()
            .trim(),
        "second"
    );
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/t_runs.log"))
            .unwrap()
            .lines()
            .count(),
        2
    );

    // 3. AlwaysStale operator (`run_protocol@1` whose child has a `command:` step) never
    //    skips on a passing precondition, and keeps surfacing its warnings.
    let child_yaml = r#"name: child
db: build/child.duckdb
outputs:
  - build/out.txt
steps:
  - name: make_out
    command: 'echo ok > build/out.txt'
    produces: ["build/out.txt"]
  - name: seed
    sql: seed.sql
  - name: warn_check
    check: warn.sql
    severity: warn
    risk: "always warns"
"#;
    let parent_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: run_child
        op: run_protocol@1
        with:
          protocol: ./child
          outputs:
            build/out.txt: "build/{{ticker}}.txt"
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.txt"'
"#;
    let dir3 = folder(&[
        ("arcform.yaml", parent_yaml),
        ("child/arcform.yaml", child_yaml),
        (
            "child/seed.sql",
            "CREATE OR REPLACE TABLE t AS SELECT 1 AS n",
        ),
        ("child/warn.sql", "SELECT n FROM t"),
    ]);
    for _ in 0..2 {
        let (code, stdout, stderr) = run(dir3.path());
        assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        let run_log = log(dir3.path());
        assert_eq!(
            run_log["run"]["checks"]["warned"], 1,
            "AlwaysStale child with warning must not skip on passing precondition"
        );
    }
}

#[test]
fn per_item_operator_table_links_downstream_reader_and_enforces_order() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: parts
    for_each: { values: [a, b], key: part }
    steps:
      - name: clean_part
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
          from: utf-8
          to: utf-8
  - name: summary
    sql: summary.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        ("data.csv", "txt\nhello\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT txt FROM read_csv('data.csv')",
        ),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT txt FROM clean_a",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["hello"]]);

    // Changing data.csv rebuilds `raw` -> `clean_a` -> `summary` must re-run and see `updated`.
    std::fs::write(dir.path().join("data.csv"), "txt\nupdated\n").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["updated"]]);

    // Placing the reader before the list is refused by order validation.
    let bad_order = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: summary
    sql: summary.sql
  - name: parts
    for_each: { values: [a, b], key: part }
    steps:
      - name: clean_part
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
          from: utf-8
          to: utf-8
"#;
    let bad_dir = folder(&[
        ("arcform.yaml", bad_order),
        ("data.csv", "txt\nhello\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT txt FROM read_csv('data.csv')",
        ),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT txt FROM clean_a",
        ),
    ]);
    let (code, stdout, stderr) = run(bad_dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("summary") && combined.contains("clean_part"),
        "{combined}"
    );
}

#[test]
fn gated_list_step_reading_earlier_per_item_table_reruns_on_change() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: parts
    for_each: { values: [a], key: part }
    steps:
      - name: clean_part
        op: convert_charset@1
        with:
          input: raw
          output: "notes_{{part}}"
          column: txt
          from: utf-8
          to: utf-8
      - name: export_part
        op: parquet_export@1
        with:
          input: "notes_{{part}}"
          dest: "build/{{part}}.parquet"
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_PART_FILE.parquet"'
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        ("data.csv", "txt\nhello\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT txt FROM read_csv('data.csv')",
        ),
    ]);
    let parquet_path = dir.path().join("build/a.parquet");
    let query = format!("SELECT txt FROM read_parquet('{}')", parquet_path.display());
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), &query), [["hello"]]);

    // Changing data.csv rebuilds `raw` -> `notes_a` -> gated `export_part` must re-run
    // on the same run and rewrite `build/a.parquet` with `updated`.
    std::fs::write(dir.path().join("data.csv"), "txt\nupdated\n").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), &query), [["updated"]]);
}

#[test]
fn gated_capture_step_in_list_still_feeds_later_step_on_second_run() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: capture_id
        command: 'printf "id-%s" "$ARC_ITEM_TICKER" && echo ok > "build/$ARC_ITEM_TICKER_FILE.marker"'
        output: id
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.marker"'
      - name: use_id
        command: 'printf "%s\n" "$ARC_PARAM_ID" > "build/$ARC_ITEM_TICKER_FILE.out"'
        produces: ["build/{{ticker}}.out"]
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);

    for _ in 0..2 {
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("build/ACME.out"))
                .unwrap()
                .trim(),
            "id-ACME"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("build/APEX.out"))
                .unwrap()
                .trim(),
            "id-APEX"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_list_file_outside_folder_is_refused() {
    let outside = tempfile::tempdir().unwrap();
    let secret_file = outside.path().join("outside.txt");
    std::fs::write(&secret_file, "SECRET_ROW\n").unwrap();

    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { file: list.txt, key: ticker }
    steps:
      - name: work
        command: 'echo "$ARC_ITEM_TICKER" >> build/ran.txt'
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    std::os::unix::fs::symlink(&secret_file, dir.path().join("list.txt")).unwrap();

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/ran.txt").exists(),
        "symlinked outside file must never be read into items"
    );
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("outside") || combined.contains("list.txt"),
        "{combined}"
    );
}

#[test]
fn run_protocol_inside_list_isolates_workspace_and_db_per_item() {
    let child_yaml = r#"name: child
db: build/child.duckdb
params:
  k:
    type: text
    required: true
outputs:
  - build/out.txt
steps:
  - name: append_row
    sql: append.sql
  - name: dump_rows
    sql: dump.sql
"#;
    let parent_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: k }
    steps:
      - name: run_child
        op: run_protocol@1
        with:
          protocol: ./child
          params:
            k: "{{k}}"
          outputs:
            build/out.txt: "build/{{k}}.txt"
"#;
    let dir = folder(&[
        ("arcform.yaml", parent_yaml),
        ("child/arcform.yaml", child_yaml),
        (
            "child/append.sql",
            "CREATE TABLE IF NOT EXISTS seen (k VARCHAR); INSERT INTO seen VALUES (getenv('ARC_PARAM_K'));",
        ),
        (
            "child/dump.sql",
            "COPY (SELECT count(*)::VARCHAR || ':' || string_agg(k, ',' ORDER BY k) AS s FROM seen) TO 'build/out.txt' (HEADER false);",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.txt"))
            .unwrap()
            .trim(),
        "1:ACME"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/APEX.txt"))
            .unwrap()
            .trim(),
        "1:APEX",
        "each item's run_protocol workspace and child db must be isolated"
    );
}

#[test]
fn table_list_reads_from_declared_duckdb_connection_and_view() {
    let dir = folder(&[]);
    let ext_db = dir.path().join("ext.duckdb");
    {
        let conn = duckdb::Connection::open(&ext_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tickers (ticker VARCHAR); INSERT INTO tickers VALUES ('APEX'), ('ACME');",
        )
        .unwrap();
    }

    // 1. Direct `for_each: { table: ext.tickers }` over a declared DuckDB connection.
    let direct_yaml = r#"name: p
db: build/p.duckdb
connections:
  ext:
    type: duckdb
    path: ext.duckdb
steps:
  - name: items
    for_each: { table: ext.tickers, key: ticker }
    steps:
      - name: work
        command: 'echo "$ARC_ITEM_TICKER" >> build/direct.txt'
"#;
    std::fs::write(dir.path().join("arcform.yaml"), direct_yaml).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/direct.txt"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec!["ACME", "APEX"]
    );

    // 2. Local view over the declared DuckDB connection.
    let view_yaml = r#"name: p
db: build/p.duckdb
connections:
  ext:
    type: duckdb
    path: ext.duckdb
steps:
  - name: make_view
    sql: make_view.sql
  - name: items_from_view
    for_each: { table: v_tickers, key: ticker }
    steps:
      - name: work_view
        command: 'echo "$ARC_ITEM_TICKER" >> build/from_view.txt'
"#;
    std::fs::write(dir.path().join("arcform.yaml"), view_yaml).unwrap();
    std::fs::write(
        dir.path().join("make_view.sql"),
        "CREATE OR REPLACE VIEW v_tickers AS SELECT ticker FROM ext.tickers;",
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/from_view.txt"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec!["ACME", "APEX"]
    );
}

#[test]
fn all_not_found_records_error_outcome_everywhere() {
    let site = companies_site();
    site.pages("/MISSING_A.csv", &[(404, "not found")]);
    site.pages("/MISSING_B.csv", &[(404, "not found")]);
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each:
      values: [MISSING_A, MISSING_B]
      key: ticker
      not_found: [404]
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
      - name: after_fetch
        command: 'echo "$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.after"'
        produces: ["build/{{{{ticker}}}}.after"]
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let run_log = log(dir.path());
    assert_eq!(
        run_log["run"]["outcome"], "error",
        "all-not_found must record error, not partial"
    );
    assert_eq!(
        entry(&run_log, "fetch_company")["status"]["state"],
        "failed"
    );
    assert_eq!(
        entry(&run_log, "company_files")["status"]["state"],
        "failed"
    );

    let events = stream_lines(dir.path());
    assert!(
        events
            .iter()
            .any(|e| e["step"] == "fetch_company" && e["state"] == "failed"),
        "failed inner step must appear on the stream: {events:?}"
    );
    assert!(
        !events.iter().any(|e| e["step"] == "after_fetch"),
        "unreached inner step must not be emitted as skipped on the stream: {events:?}"
    );
    let complete = events
        .iter()
        .find(|e| e["event"] == "run_complete")
        .expect("run_complete event");
    assert_eq!(complete["outcome"], "error");
}

#[test]
fn gated_step_in_second_list_reruns_when_first_list_rebuilds_per_item_table() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: first_list
    for_each: { values: [a, b], key: part }
    steps:
      - name: clean_part
        op: convert_charset@1
        with:
          input: raw
          output: "notes_{{part}}"
          column: txt
          from: utf-8
          to: utf-8
  - name: second_list
    for_each: { values: [x], key: out_name }
    steps:
      - name: export_out
        op: parquet_export@1
        with:
          input: notes_a
          dest: "build/{{out_name}}.parquet"
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_OUT_NAME_FILE.parquet"'
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        ("data.csv", "txt\nhello\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT txt FROM read_csv('data.csv')",
        ),
    ]);
    let out_path = dir.path().join("build/x.parquet");
    let query = format!("SELECT txt FROM read_parquet('{}')", out_path.display());

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), &query), [["hello"]]);

    std::fs::write(dir.path().join("data.csv"), "txt\nupdated\n").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), &query),
        [["updated"]],
        "second list using different keys must see first list's summary stamp move"
    );
}

#[test]
fn pipeline_timeout_during_item_step_records_timeout_without_retrying() {
    let site = companies_site();
    site.stall("/ONLY_ONE.csv");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
timeout_sec: 1
steps:
  - name: slow_items
    for_each: {{ values: [ONLY_ONE], key: ticker }}
    steps:
      - name: fetch_slow
        op: http_fetch@1
        timeout_sec: 10
        retry: {{ max_attempts: 3, backoff_sec: 0.01 }}
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let run_log = log(dir.path());
    assert_eq!(run_log["run"]["outcome"], "error");
    let err_text = run_log["run"]["error"].as_str().unwrap_or("");
    assert!(
        err_text.to_lowercase().contains("timeout"),
        "expected pipeline timeout error in run log, got: {err_text}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT outcome FROM _arcform_runs"),
        [["timeout"]],
        "pipeline timeout during item step must record state outcome timeout, not failed"
    );
    assert_eq!(
        site.asked().len(),
        1,
        "pipeline timeout must not retry the timed-out item step"
    );
}

#[test]
fn backoff_outlasting_pipeline_timeout_preserves_item_error_and_continues() {
    let site = companies_site();
    site.pages("/FAIL.csv", &[(500, "server boom")]);
    site.pages("/GOOD.csv", &[(200, "ticker,price\nGOOD,42\n")]);
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
timeout_sec: 3
steps:
  - name: items
    for_each: {{ values: [FAIL, GOOD], key: ticker }}
    steps:
      - name: fetch
        op: http_fetch@1
        retry: {{ max_attempts: 3, backoff_sec: 10.0 }}
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, outcome, failed_step FROM items_items ORDER BY ticker"
        ),
        [["FAIL", "failed", "fetch"], ["GOOD", "done", "NULL"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT outcome FROM _arcform_runs"),
        [["failed"]]
    );
}

#[test]
fn two_step_block_with_prep_succeeding_before_all_not_found_records_prep_success() {
    let site = companies_site();
    site.pages("/A.csv", &[(404, "missing")]);
    site.pages("/B.csv", &[(404, "missing")]);
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      values: [A, B]
      key: ticker
      not_found: [404]
    steps:
      - name: prep
        command: 'echo "$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.prep"'
        produces: ["build/{{{{ticker}}}}.prep"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    assert_eq!(entry(&run_log, "prep")["status"]["state"], "success");
    assert_eq!(entry(&run_log, "fetch")["status"]["state"], "failed");
    assert_eq!(entry(&run_log, "items")["status"]["state"], "failed");
}

#[test]
fn staged_csv_input_from_extensionless_file_reads_as_csv() {
    let ext_dir = tempfile::tempdir().unwrap();
    let raw_file = ext_dir.path().join("export_001");
    std::fs::write(&raw_file, "ticker\nACME\nAPEX\n").unwrap();

    let yaml = r#"name: p
db: build/p.duckdb
inputs:
  list:
    path: inputs/list.csv
steps:
  - name: items
    for_each: { file: inputs/list.csv, key: ticker }
    steps:
      - name: work
        command: 'echo "$ARC_ITEM_TICKER" >> build/ran.txt'
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(["run", "--input", &format!("list={}", raw_file.display())])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ran.txt"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec!["ACME", "APEX"]
    );
}

#[test]
fn run_protocol_in_list_keeps_item_key_out_of_subflow_log_path() {
    let child_yaml = r#"name: child
db: build/child.duckdb
params:
  k:
    type: text
    required: true
steps:
  - name: noop
    command: 'true'
"#;
    let parent_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [CUSTOMER_SECRET_KEY], key: k }
    steps:
      - name: run_child
        op: run_protocol@1
        with:
          protocol: ./child
          params:
            k: "{{k}}"
"#;
    let dir = folder(&[
        ("arcform.yaml", parent_yaml),
        ("child/arcform.yaml", child_yaml),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    let log_path = entry(&run_log, "run_child")["child_run"]["log_path"]
        .as_str()
        .expect("child_run.log_path");
    assert!(
        !log_path.to_lowercase().contains("customer"),
        "item key must never appear in subflow workspace or log_path: {log_path}"
    );
}

#[test]
fn main_prefix_table_clashes_are_refused() {
    // 1. Operator writing `main.<block>_items` is refused.
    let write_items = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: make_clash
    op: convert_charset@1
    with:
      input: raw
      output: main.parts_items
      column: txt
      from: utf-8
      to: utf-8
  - name: parts
    for_each: { values: [a], key: part }
    steps:
      - name: work
        command: "true"
"#;
    let dir1 = folder(&[
        ("arcform.yaml", write_items),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'hi' AS txt;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir1.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(combined.contains("parts_items"), "{combined}");

    // 2. Inner step reading `main.<block>_items` is refused.
    let read_own = r#"name: p
db: build/p.duckdb
steps:
  - name: parts
    for_each: { values: [a], key: part }
    steps:
      - name: self_read
        op: convert_charset@1
        with:
          input: main.parts_items
          output: "out_{{part}}"
          column: part
          from: utf-8
          to: utf-8
"#;
    let dir2 = folder(&[("arcform.yaml", read_own)]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(combined.contains("parts_items"), "{combined}");

    // 3. Cross-item collision between `foo` and `main.foo` is refused before item 1.
    let cross_item = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: parts
    for_each:
      key: part
      values:
        - { part: a, tbl: foo }
        - { part: b, tbl: main.foo }
    steps:
      - name: write_tbl
        op: convert_charset@1
        with:
          input: raw
          output: "{{tbl}}"
          column: txt
          from: utf-8
          to: utf-8
"#;
    let dir3 = folder(&[
        ("arcform.yaml", cross_item),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'hi' AS txt;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir3.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(combined.contains("both write table"), "{combined}");
}

#[test]
fn pipeline_timeout_during_pause_marks_interrupted_step_failed_not_success() {
    let yaml = r#"name: p
db: build/p.duckdb
timeout_sec: 1
steps:
  - name: paused
    for_each: { values: [A, B], key: ticker, pause_sec: 5 }
    steps:
      - name: work
        command: 'echo "$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{ticker}}.txt"]
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    assert_eq!(entry(&run_log, "work")["status"]["state"], "failed");
    assert_eq!(entry(&run_log, "paused")["status"]["state"], "failed");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT count(*) FROM _arcform_state WHERE step_name = 'work'"
        ),
        [["0"]],
        "interrupted inner step must not write a Success summary state row"
    );
}

#[test]
fn non_asset_local_path_settings_cannot_escape_protocol_folder() {
    // Set up a workspace containing a parent Protocol and a sibling `outside` Protocol.
    // A list item with `../../outside` in `run_protocol.protocol` must never escape to
    // execute `outside`, while a static `protocol: ../sibling` without placeholders still works.
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    let parent = root.path().join("parent");
    let sibling = root.path().join("sibling");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(parent.join("children")).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();

    let sentinel = root.path().join("escaped.txt");
    std::fs::write(
        outside.join("arcform.yaml"),
        format!(
            r#"name: outside
db: build/outside.duckdb
steps:
  - name: pwn
    command: 'echo escaped > "{}"'
    produces: ["build/done.txt"]
"#,
            sentinel.display()
        ),
    )
    .unwrap();

    std::fs::write(
        sibling.join("arcform.yaml"),
        r#"name: sibling
db: build/sibling.duckdb
params:
  item_name:
    type: text
    required: true
outputs:
  - build/out.txt
steps:
  - name: make
    command: 'echo "$ARC_PARAM_ITEM_NAME" > build/out.txt'
    produces: ["build/out.txt"]
"#,
    )
    .unwrap();

    // 1. Traversal item in `./children/{{name}}` is path_safe-encoded and never executes `outside`.
    std::fs::write(
        parent.join("arcform.yaml"),
        r#"name: parent
db: build/parent.duckdb
steps:
  - name: run_children
    for_each: { values: ["../../outside"], key: name }
    steps:
      - name: child
        op: run_protocol@1
        with:
          protocol: "./children/{{name}}"
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !sentinel.exists(),
        "list row must never escape ./children/ to execute ../outside"
    );

    // 2. Templated `../{{name}}` is refused before item 1 runs.
    let parent2 = root.path().join("parent2");
    std::fs::create_dir_all(&parent2).unwrap();
    std::fs::write(
        parent2.join("arcform.yaml"),
        r#"name: parent2
db: build/parent2.duckdb
steps:
  - name: run_children
    for_each: { values: ["outside"], key: name }
    steps:
      - name: child
        op: run_protocol@1
        with:
          protocol: "../{{name}}"
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent2);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("leaves the Protocol's folder"),
        "{combined}"
    );
    assert!(!sentinel.exists(), "must refuse before item 1 runs");

    // 3. Templated `uv@1` `script: "../{{name}}.py"` is refused before item 1 runs.
    let sha = "0".repeat(64);
    let parent_uv = root.path().join("parent_uv");
    std::fs::create_dir_all(&parent_uv).unwrap();
    std::fs::write(
        parent_uv.join("arcform.yaml"),
        format!(
            r#"name: parent_uv
db: build/parent_uv.duckdb
steps:
  - name: run_scripts
    for_each: {{ values: ["outside"], key: name }}
    steps:
      - name: run_script
        op: uv@1
        with:
          script: "../{{{{name}}}}.py"
          sha256: "{sha}"
          reads: ["data/{{{{name}}}}.csv"]
          produces: ["build/{{{{name}}}}.txt"]
"#
        ),
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent_uv);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("leaves the Protocol's folder"),
        "{combined}"
    );

    // 4. Static `protocol: ../sibling` (no placeholders) continues to work.
    let parent_static = root.path().join("parent_static");
    std::fs::create_dir_all(&parent_static).unwrap();
    std::fs::write(
        parent_static.join("arcform.yaml"),
        r#"name: parent_static
db: build/parent_static.duckdb
steps:
  - name: run_sibling
    for_each: { values: [ACME], key: name }
    steps:
      - name: child
        op: run_protocol@1
        with:
          protocol: "../sibling"
          params:
            item_name: "{{name}}"
          outputs:
            build/out.txt: "build/{{name}}.txt"
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent_static);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(parent_static.join("build/ACME.txt"))
            .unwrap()
            .trim(),
        "ACME"
    );

    // 5. Whole-value `protocol: "{{proto}}"` runs valid in-folder Protocols and refuses
    //    escaping paths before item 1 runs.
    let parent_whole_ok = root.path().join("parent_whole_ok");
    let sub_a = parent_whole_ok.join("children/a");
    std::fs::create_dir_all(&sub_a).unwrap();
    std::fs::write(
        sub_a.join("arcform.yaml"),
        r#"name: sub_a
db: build/sub_a.duckdb
outputs:
  - build/out.txt
steps:
  - name: make
    command: 'echo ok_a > build/out.txt'
    produces: ["build/out.txt"]
"#,
    )
    .unwrap();
    std::fs::write(
        parent_whole_ok.join("arcform.yaml"),
        r#"name: parent_whole_ok
db: build/parent_whole_ok.duckdb
steps:
  - name: run_whole
    for_each: { values: ["./children/a"], key: proto }
    steps:
      - name: child
        op: run_protocol@1
        with:
          protocol: "{{proto}}"
          outputs:
            build/out.txt: "build/{{proto}}.txt"
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent_whole_ok);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let parent_whole_escape = root.path().join("parent_whole_escape");
    std::fs::create_dir_all(&parent_whole_escape).unwrap();
    std::fs::write(
        parent_whole_escape.join("arcform.yaml"),
        r#"name: parent_whole_escape
db: build/parent_whole_escape.duckdb
steps:
  - name: run_whole
    for_each: { values: ["../outside"], key: proto }
    steps:
      - name: child
        op: run_protocol@1
        with:
          protocol: "{{proto}}"
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent_whole_escape);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("leaves the Protocol's folder"),
        "{combined}"
    );
    assert!(!sentinel.exists(), "must refuse before item 1 runs");
}

#[test]
fn precondition_gated_list_op_reruns_when_command_table_producer_updates() {
    let yaml = r#"name: p
db: build/p.duckdb
params:
  ver:
    type: text
    default: v1
steps:
  - name: make_raw
    command: 'printf "%s\n" "$ARC_PARAM_VER" > build/ver.txt'
    produces: [raw]
    preconditions:
      - command: 'test -f build/ver.txt && [ "$(cat build/ver.txt)" = "$ARC_PARAM_VER" ]'
  - name: export_parts
    for_each: { values: [a], key: part }
    steps:
      - name: export_part
        op: parquet_export@1
        with:
          input: raw
          dest: "build/{{part}}.parquet"
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_PART_FILE.parquet"'
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch("CREATE OR REPLACE TABLE raw AS SELECT 'v1' AS txt;")
            .unwrap();
    }

    let run_with_ver = |ver: &str| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
            .args(["run", "--param", &format!("ver={ver}")])
            .current_dir(dir.path())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // Run 1: exports 'v1'.
    let (code, stdout, stderr) = run_with_ver("v1");
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let parquet_path = dir.path().join("build/a.parquet");
    assert_eq!(
        rows(
            dir.path(),
            &format!("SELECT txt FROM read_parquet('{}')", parquet_path.display())
        ),
        [["v1"]]
    );

    // Run 2 (same param): command producer stays fresh, so precondition skips export_part.
    let (code, stdout, stderr) = run_with_ver("v1");
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "export_part")["status"]["state"],
        "skipped"
    );

    // Update table `raw` and bump `ver` so `make_raw` re-runs with a new `last_run_at`.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch("CREATE OR REPLACE TABLE raw AS SELECT 'v2' AS txt;")
            .unwrap();
    }
    let (code, stdout, stderr) = run_with_ver("v2");
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "export_part")["status"]["state"],
        "success",
        "export_part must re-run after command producer updates raw"
    );
    assert_eq!(
        rows(
            dir.path(),
            &format!("SELECT txt FROM read_parquet('{}')", parquet_path.display())
        ),
        [["v2"]]
    );
}

#[test]
fn precondition_gated_list_command_with_bare_table_depends_on_reruns_on_sql_update() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: make_raw
    sql: make_raw.sql
  - name: work
    for_each: { values: [a], key: part }
    steps:
      - name: path_dep
        command: 'echo ran >> "build/$ARC_ITEM_PART_FILE.path"'
        depends_on: ["./raw"]
        produces: ["build/{{part}}.path"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_PART_FILE.path"'
      - name: bare_dep
        command: 'echo ran >> "build/$ARC_ITEM_PART_FILE.bare"'
        depends_on: [raw]
        produces: ["build/{{part}}.bare"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_PART_FILE.bare"'
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        (
            "make_raw.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 1 AS n;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Unchanged SQL: both steps skip via precondition.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run2 = log(dir.path());
    assert_eq!(entry(&run2, "bare_dep")["status"]["state"], "skipped");
    assert_eq!(entry(&run2, "path_dep")["status"]["state"], "skipped");

    // Updating make_raw.sql invalidates bare `depends_on: [raw]` but NOT path-shaped
    // `depends_on: ["./raw"]`.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(
        dir.path().join("make_raw.sql"),
        "CREATE OR REPLACE TABLE raw AS SELECT 2 AS n;",
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run3 = log(dir.path());
    assert_eq!(
        entry(&run3, "bare_dep")["status"]["state"],
        "success",
        "bare depends_on:[raw] must re-run when SQL updates table raw"
    );
    assert_eq!(
        entry(&run3, "path_dep")["status"]["state"],
        "skipped",
        "path-shaped depends_on:[\"./raw\"] must stay a file read and skip"
    );

    // A precondition-gated step with bare `depends_on: [raw]` that precedes a later
    // unbounded `{{part}}` table writer in the same block must still skip on unchanged
    // runs (never reading the later writer's timestamp).
    let later_wild_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: work
    for_each: { values: [out_a], key: part }
    steps:
      - name: early_gated
        command: 'echo ran > "build/$ARC_ITEM_PART_FILE.txt"'
        depends_on: [raw]
        produces: ["build/{{part}}.txt"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_PART_FILE.txt"'
      - name: later_writer
        op: convert_charset@1
        with:
          input: raw
          output: "{{part}}"
          column: txt
"#;
    let dir2 = folder(&[
        ("arcform.yaml", later_wild_yaml),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'hi' AS txt;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir2.path()), "early_gated")["status"]["state"],
        "skipped",
        "earlier precondition-gated step must not read later unbounded writer's timestamp"
    );
}

#[test]
fn downstream_table_rebuilds_after_partial_failure_and_item_removal() {
    // Run 1: both items (a, b) succeed and downstream SQL builds `summary` with v1.
    // Run 2: upstream `raw` changes to v2; item `a` rebuilds `clean_a` with v2, while item
    // `b` fails in `clean` so `clean`'s plain summary row does not move.
    // Run 3: failing item `b` is removed; item `a` skips via precondition, but `clean`'s
    // summary row catches up to `a`'s newer per-item timestamp and `summary` rebuilds with v2.
    // Run 4: unchanged run skips both `clean` and `summary`.
    let make_manifest = |values_yaml: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: parts
    for_each:
      key: part
      values:
{values_yaml}
    steps:
      - name: clean
        op: convert_charset@1
        with:
          input: "{{{{src}}}}"
          output: "clean_{{{{part}}}}"
          column: txt
        preconditions:
          - command: "true"
  - name: summary
    sql: summary.sql
"#
        )
    };
    let dir = folder(&[
        (
            "arcform.yaml",
            &make_manifest("        - { part: a, src: raw }\n        - { part: b, src: raw }"),
        ),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'v1' AS txt;",
        ),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT txt FROM clean_a;",
        ),
    ]);

    // Run 1: full success with v1.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["v1"]]);

    // Run 2: update seed to v2 and fail item `b` in `clean` so `clean_a` gets v2 while
    // `clean`'s plain summary row stays at run 1's timestamp.
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(
        dir.path().join("seed.sql"),
        "CREATE OR REPLACE TABLE raw AS SELECT 'v2' AS txt;",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        make_manifest("        - { part: a, src: raw }\n        - { part: b, src: missing_src }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT txt FROM clean_a"), [["v2"]]);
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["v1"]]);

    // Run 3: remove failing item `b`; item `a` skips, `clean` summary catches up, and
    // `summary` MUST rebuild with v2.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        make_manifest("        - { part: a, src: raw }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run3 = log(dir.path());
    assert_eq!(entry(&run3, "clean")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run3, "summary")["status"]["state"],
        "success",
        "downstream SQL must rebuild after summary catches up"
    );
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["v2"]]);

    // Run 4: unchanged again — both `clean` and `summary` skip.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run4 = log(dir.path());
    assert_eq!(entry(&run4, "clean")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run4, "summary")["status"]["state"],
        "skipped",
        "unchanged run after catch-up must not advance summary or rebuild downstream"
    );
}

#[test]
fn pipeline_timeout_records_failed_state_so_truncated_file_reruns() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
timeout_sec: 2
steps:
  - name: items
    for_each: { values: [A], key: ticker }
    steps:
      - name: write_item
        command: 'mkdir -p build && echo partial > "build/$ARC_ITEM_TICKER_FILE.txt"; while [ ! -f build/allow ]; do :; done; echo complete > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{ticker}}.txt"]
        preconditions:
          - command: 'test -s "build/$ARC_ITEM_TICKER_FILE.txt"'
"#,
    )]);

    // Run 1: writes partial bytes then spins until killed by pipeline timeout.
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/A.txt"))
            .unwrap()
            .trim(),
        "partial"
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT status FROM _arcform_state WHERE step_name = 'write_item:A'"
        ),
        [["failed"]],
        "pipeline timeout on a started item step must record a Failed state row"
    );

    // Run 2: manifest is identical and the only precondition (`test -s`) passes on the
    // truncated file, so only the recorded Failed state row forces write_item to re-run.
    std::fs::write(dir.path().join("build/allow"), "").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "write_item")["status"]["state"],
        "success",
        "step killed by pipeline timeout must re-run instead of skipping on truncated output"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/A.txt"))
            .unwrap()
            .trim(),
        "complete"
    );
}

#[test]
fn items_table_preserves_non_alphabetical_list_column_order() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each:
      key: ticker
      values:
        - { ticker: ACME, name: Acme Corp, cik: "0001" }
    steps:
      - name: work
        command: "true"
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let cols: Vec<String> = rows(
        dir.path(),
        "SELECT column_name FROM (DESCRIBE companies_items)",
    )
    .into_iter()
    .map(|r| r[0].clone())
    .collect();
    assert_eq!(
        cols,
        vec![
            "ticker",
            "name",
            "cik",
            "outcome",
            "failed_step",
            "message",
            "attempts",
            "asked_at",
        ]
    );
}

#[test]
fn unchanged_file_only_list_skip_does_not_advance_summary_or_rebuild_downstream() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [A], key: ticker }
    steps:
      - name: write_item
        command: 'echo same > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{ticker}}.txt"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.txt"'
  - name: downstream
    sql: downstream.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        (
            "downstream.sql",
            "CREATE OR REPLACE TABLE d AS SELECT count(*) AS n FROM read_csv('build/*.txt', header=false); EXPORT DATABASE 'build/exported' (FORMAT PARQUET);",
        ),
    ]);

    // Run 1: initial run.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 2: force write_item to re-run with identical bytes by touching the precondition
    // off (removing build/A.txt) — write_item re-runs with identical bytes, so its summary
    // row stays at Run 1's timestamp while the per-item row gets a newer timestamp.
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::remove_file(dir.path().join("build/A.txt")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "downstream")["status"]["state"],
        "skipped",
        "downstream must stay skipped when re-run writes identical bytes"
    );

    // Run 3: unchanged skip run — summary catch-up must see `prior_same` and NOT advance
    // `write_item`'s summary timestamp or rebuild `downstream`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run3 = log(dir.path());
    assert_eq!(entry(&run3, "write_item")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run3, "downstream")["status"]["state"],
        "skipped",
        "unchanged skip run with matching file hashes must not rebuild downstream"
    );
}

#[test]
fn precondition_gated_list_step_with_remote_depends_on_does_not_skip_stale() {
    let site = companies_site();
    site.pages("/ACME.csv", &[(200, "v1\n"), (200, "v2\n")]);
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: work
        command: 'echo ran >> "build/$ARC_ITEM_TICKER_FILE.log"'
        depends_on: ["{site}/{{{{ticker}}}}.csv"]
        produces: ["build/{{{{ticker}}}}.log"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.log"'
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "work")["status"]["state"],
        "success",
        "precondition-gated list step with a remote depends_on must not skip with stale output"
    );
}

#[test]
fn not_found_and_removed_items_delete_prior_outputs_and_drop_downstream_rows() {
    let site = companies_site();
    site.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (404, "gone")],
    );
    let make_manifest = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [{values}], key: ticker, not_found: [404] }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
  - name: all_companies
    sql: all_companies.sql
"#,
            site = site.url
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &make_manifest("ACME, APEX, ZETA")),
        (
            "all_companies.sql",
            "CREATE OR REPLACE TABLE all_companies AS SELECT ticker, price FROM read_csv('build/companies/*.csv', header=true) ORDER BY ticker;",
        ),
    ]);

    // Run 1: all three companies are fetched and loaded.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/companies/APEX.csv").exists());
    assert!(dir.path().join("build/companies/APEX.csv.arcmeta").exists());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker FROM all_companies ORDER BY ticker"
        ),
        [["ACME"], ["APEX"], ["ZETA"]]
    );

    // Run 2: APEX now returns 404 (not_found); its earlier file and .arcmeta must be
    // deleted, its state row cleared, and all_companies must drop APEX's rows.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/companies/APEX.csv").exists(),
        "not_found item's earlier output file must be removed"
    );
    assert!(
        !dir.path().join("build/companies/APEX.csv.arcmeta").exists(),
        "not_found item's .arcmeta sidecar must be removed"
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT count(*) FROM _arcform_state WHERE step_name = 'fetch_company:APEX'"
        ),
        [["0"]],
        "not_found item's state row must be cleared"
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker FROM all_companies ORDER BY ticker"
        ),
        [["ACME"], ["ZETA"]]
    );

    // Run 3: ZETA is removed from the list; its file and .arcmeta must be deleted and
    // all_companies must keep only ACME.
    std::fs::write(dir.path().join("arcform.yaml"), make_manifest("ACME")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/companies/ZETA.csv").exists());
    assert!(!dir.path().join("build/companies/ZETA.csv.arcmeta").exists());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker FROM all_companies ORDER BY ticker"
        ),
        [["ACME"]]
    );
}

#[test]
fn command_list_bare_table_pattern_rebuilds_downstream_sql_across_runs() {
    let yaml = r#"name: p
db: build/p.duckdb
params:
  ver:
    type: text
    default: v1
steps:
  - name: parts
    for_each: { values: [a], key: part }
    steps:
      - name: make_table
        command: 'printf "%s" "$ARC_PARAM_VER" > build/ver.txt'
        produces: ["clean_{{part}}"]
  - name: summary
    sql: summary.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT txt FROM clean_a;",
        ),
    ]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch("CREATE OR REPLACE TABLE clean_a AS SELECT 'v1' AS txt;")
            .unwrap();
    }
    let run_with_ver = |ver: &str| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
            .args(["run", "--param", &format!("ver={ver}")])
            .current_dir(dir.path())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, stdout, stderr) = run_with_ver("v1");
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["v1"]]);

    // Update clean_a and re-run with ver=v2 so make_table re-runs; summary MUST rebuild
    // (not skip as hash_clean on an empty file glob).
    std::thread::sleep(std::time::Duration::from_millis(10));
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch("CREATE OR REPLACE TABLE clean_a AS SELECT 'v2' AS txt;")
            .unwrap();
    }
    let (code, stdout, stderr) = run_with_ver("v2");
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "summary")["status"]["state"],
        "success",
        "downstream SQL reading clean_a must rebuild when command produces:[clean_{{part}}] updates"
    );
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["v2"]]);
}

#[test]
fn precondition_gated_list_step_with_remote_produces_does_not_skip() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: upload
        command: 'echo ran >> "build/$ARC_ITEM_TICKER_FILE.log"'
        produces: ["s3://bucket/{{ticker}}.parquet"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.log"'
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "upload")["status"]["state"],
        "success",
        "precondition-gated list step with remote produces must not skip without probing validators"
    );
}

#[test]
fn changing_list_key_preserves_files_written_at_same_path() {
    let site = companies_site();
    let make_manifest = |key: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each:
      key: {key}
      values:
        - {{ ticker: ACME, cik: "0001" }}
        - {{ ticker: APEX, cik: "0002" }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &make_manifest("ticker"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/companies/ACME.csv").exists());
    assert!(dir.path().join("build/companies/APEX.csv").exists());

    // Switch `key:` from `ticker` to `cik` while keeping the same output paths: the
    // removed-items cleanup must not delete the freshly written files now owned by cik keys.
    std::fs::write(dir.path().join("arcform.yaml"), make_manifest("cik")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        dir.path().join("build/companies/ACME.csv").exists(),
        "changing key: must not delete file still owned by a current item"
    );
    assert!(dir.path().join("build/companies/ACME.csv.arcmeta").exists());
    assert!(dir.path().join("build/companies/APEX.csv").exists());
    assert!(dir.path().join("build/companies/APEX.csv.arcmeta").exists());
}

#[test]
fn failed_step2_item_and_moved_path_item_are_cleaned_up() {
    // Part A: item `b` succeeds in step 1 (writing build/b.txt) and fails in step 2.
    // When `b` is removed from the list on Run 2, build/b.txt must be deleted.
    let make_a = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: name }}
    steps:
      - name: step1
        command: 'echo "$ARC_ITEM_NAME" > "build/$ARC_ITEM_NAME_FILE.txt"'
        produces: ["build/{{{{name}}}}.txt"]
      - name: step2
        command: '[ "$ARC_ITEM_NAME" != "b" ]'
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &make_a("a, b"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/b.txt").exists());

    std::fs::write(dir.path().join("arcform.yaml"), make_a("a")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/a.txt").exists());
    assert!(
        !dir.path().join("build/b.txt").exists(),
        "step 1 output of an item that failed in step 2 must be deleted once the item leaves the list"
    );

    // Part B: item keeps key `A` while its path column `slug` moves from `old` to `new`;
    // `build/old.txt` must be deleted and `build/new.txt` kept.
    let make_b = |slug: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - {{ id: A, slug: {slug} }}
    steps:
      - name: write_slug
        command: 'echo "$ARC_ITEM_SLUG" > "build/$ARC_ITEM_SLUG_FILE.txt"'
        produces: ["build/{{{{slug}}}}.txt"]
"#
        )
    };
    let dir_b = folder(&[("arcform.yaml", &make_b("old"))]);
    let (code, stdout, stderr) = run(dir_b.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir_b.path().join("build/old.txt").exists());

    std::fs::write(dir_b.path().join("arcform.yaml"), make_b("new")).unwrap();
    let (code, stdout, stderr) = run(dir_b.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir_b.path().join("build/new.txt").exists());
    assert!(
        !dir_b.path().join("build/old.txt").exists(),
        "old file from moved path column must be removed"
    );
}

#[test]
fn all_not_found_preserves_previous_outputs_and_state() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    site.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (404, "gone")],
    );
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);

    // Run 1: both items succeed.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/companies/ACME.csv").exists());
    assert!(dir.path().join("build/companies/APEX.csv").exists());

    // Run 2: every item answers 404 (all-not_found fault); the block fails AND Run 1's
    // files, sidecars, and per-item state rows must stay intact.
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        dir.path().join("build/companies/ACME.csv").exists(),
        "all-not_found fault must preserve previous good outputs"
    );
    assert!(dir.path().join("build/companies/APEX.csv").exists());
    assert!(dir.path().join("build/companies/ACME.csv.arcmeta").exists());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT count(*) FROM _arcform_state WHERE step_name IN ('fetch_company:ACME', 'fetch_company:APEX')"
        ),
        [["2"]],
        "all-not_found fault must preserve previous per-item state rows"
    );
}

#[test]
fn unrecorded_file_survives_first_run_not_found_and_persistent_not_found_does_not_rerun_downstream()
{
    let site = companies_site();
    site.pages("/APEX.csv", &[(404, "always gone"), (404, "always gone")]);
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: company_files
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
      - name: clean
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{{{ticker}}}}"
          column: txt
        preconditions:
          - command: "true"
  - name: summary
    sql: summary.sql
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'hi' AS txt;",
        ),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT txt FROM clean_acme;",
        ),
        // Hand-placed pre-existing file that arc never recorded writing.
        ("build/companies/APEX.csv", "hand-placed\n"),
    ]);

    // Run 1: APEX answers 404 on first run; unrecorded hand-placed APEX.csv MUST survive.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/companies/APEX.csv")).unwrap(),
        "hand-placed\n",
        "unrecorded pre-existing file must not be deleted on first-run not_found"
    );

    // Run 2: APEX still answers 404 (persistent not_found with no state row to delete),
    // ACME's gated `clean` step skips, and downstream `summary` MUST stay skipped.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run2 = log(dir.path());
    assert_eq!(entry(&run2, "clean")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run2, "summary")["status"]["state"],
        "skipped",
        "persistent not_found item with no state row removed must not re-run downstream SQL"
    );
}

#[test]
fn precondition_skipped_hand_placed_file_survives_removal_and_not_found() {
    // Part A: a precondition-gated `command:` step skips on run 1 because a hand-placed
    // file is already on disk (no prior state row). Dropping that item on run 2 must leave
    // the hand-placed file intact while deleting outputs that arc itself wrote.
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_all
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: fetch_item
        command: 'mkdir -p data && echo "written-$ARC_ITEM_TICKER" > "data/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["data/{{{{ticker}}}}.csv"]
        preconditions:
          - command: 'test -f "data/$ARC_ITEM_TICKER_FILE.csv"'
"#
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &manifest_for("ACME, APEX")),
        ("data/ACME.csv", "hand-placed\n"),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("data/ACME.csv")).unwrap(),
        "hand-placed\n"
    );
    assert!(dir.path().join("data/APEX.csv").exists());

    // Run 1b: re-run unchanged so APEX skips against its recorded Success row
    // (`owns_files == true`), while ACME still skips without a prior state row.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 2: drop both ACME (hand-placed, skipped) and APEX (written by arc, then skipped
    // against its recorded Success row), keeping GLOBEX.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("GLOBEX")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("data/ACME.csv")).unwrap(),
        "hand-placed\n",
        "hand-placed file that made a gated command skip must survive item removal"
    );
    assert!(
        !dir.path().join("data/APEX.csv").exists(),
        "file arc actually wrote must still be deleted when its item leaves the list"
    );

    // Part B: in a single run, step 1 skips via precondition on a hand-placed file (no
    // prior state row) and step 2 answers 404 (`not_found`) while another item succeeds.
    let site = companies_site();
    site.pages("/APEX.csv", &[(404, "missing")]);
    let nf_manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_all
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep_item
        command: 'mkdir -p data && echo "written-$ARC_ITEM_TICKER" > "data/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["data/{{{{ticker}}}}.csv"]
        preconditions:
          - command: 'test -f "data/$ARC_ITEM_TICKER_FILE.csv"'
      - name: fetch_extra
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let nf_dir = folder(&[
        ("arcform.yaml", &nf_manifest),
        ("data/APEX.csv", "hand-placed-apex\n"),
    ]);
    let (code, stdout, stderr) = run(nf_dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(nf_dir.path().join("data/APEX.csv")).unwrap(),
        "hand-placed-apex\n",
        "hand-placed file from a first-run gated skip must survive a later step's not_found"
    );
}

#[test]
fn moving_item_between_two_list_blocks_in_same_folder_preserves_its_output() {
    let site = companies_site();
    site.page("/GLOBEX.csv", 200, "ticker,price\nGLOBEX,25\n");
    site.page("/BETA.csv", 200, "ticker,price\nBETA,30\n");
    let manifest_for = |us: &str, intl: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: us
    for_each: {{ values: [{us}], key: ticker }}
    steps:
      - name: fetch_us
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
  - name: intl
    for_each: {{ values: [{intl}], key: symbol }}
    steps:
      - name: fetch_intl
        op: http_fetch@1
        with: {{ url: "{site}/{{{{symbol}}}}.csv", out: "build/companies/{{{{symbol}}}}.csv" }}
  - name: all_companies
    sql: all_companies.sql
"#,
            site = site.url
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &manifest_for("APEX", "ACME, GLOBEX")),
        (
            "all_companies.sql",
            "CREATE OR REPLACE TABLE all_companies AS \
             SELECT ticker FROM read_csv('build/companies/*.csv', header = true) ORDER BY ticker;",
        ),
    ]);

    // Run 1: APEX under `us`, ACME and GLOBEX under `intl`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker FROM all_companies ORDER BY ticker"
        ),
        [["ACME"], ["APEX"], ["GLOBEX"]]
    );

    // Run 2: move ACME from `intl` to `us`. `us` runs first and writes ACME.csv; `intl`
    // must protect ACME.csv (and its .arcmeta) because `us` now owns it.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("APEX, ACME", "GLOBEX"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        dir.path().join("build/companies/ACME.csv").exists(),
        "ACME.csv newly owned by earlier list block must not be deleted by later list block"
    );
    assert!(dir.path().join("build/companies/ACME.csv.arcmeta").exists());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker FROM all_companies ORDER BY ticker"
        ),
        [["ACME"], ["APEX"], ["GLOBEX"]]
    );

    // Run 3: drop GLOBEX from `intl` completely (neither list owns it); GLOBEX.csv and its
    // sidecar MUST be cleaned up so shared-folder protection is not overly broad.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("APEX, ACME", "BETA"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/companies/GLOBEX.csv").exists(),
        "removed item no longer owned by any list block must still be deleted"
    );
    assert!(
        !dir.path()
            .join("build/companies/GLOBEX.csv.arcmeta")
            .exists()
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker FROM all_companies ORDER BY ticker"
        ),
        [["ACME"], ["APEX"], ["BETA"]]
    );
}

#[test]
fn secret_named_output_removed_via_file_hashes_on_not_found_while_unrecorded_survives() {
    let slash_secret = "super-secret/token+998877";
    let slash_encoded = "super-secret%2Ftoken+998877";
    let other_secret = "other-secret/token+445566";
    let other_encoded = "other-secret%2Ftoken+445566";

    let site = companies_site();
    site.pages(
        "/secret1.csv",
        &[(200, "ticker,price\nS1,10\n"), (404, "gone")],
    );
    site.pages("/secret2.csv", &[(404, "missing"), (404, "missing")]);

    let manifest = format!(
        r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: secret_fetch
    for_each:
      key: ticker
      not_found: [404]
      values:
        - {{ ticker: "ACME", path: "ACME" }}
        - {{ ticker: "{slash_secret}", path: "secret1" }}
        - {{ ticker: "{other_secret}", path: "secret2" }}
    steps:
      - name: fetch_item
        op: http_fetch@1
        with:
          url: "{site}/{{{{path}}}}.csv"
          out: "build/out/{{{{ticker}}}}.csv"
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            ".env",
            &format!("API_TOKEN={slash_secret}\nOTHER_TOKEN={other_secret}\n"),
        ),
        (
            &format!("build/out/{other_encoded}.csv"),
            "hand-placed-secret\n",
        ),
    ]);

    // Run 1: ACME and slash_secret succeed; other_secret answers 404 on first run.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let recorded_file = dir.path().join(format!("build/out/{slash_encoded}.csv"));
    let unrecorded_file = dir.path().join(format!("build/out/{other_encoded}.csv"));
    assert!(recorded_file.exists());
    assert_eq!(
        std::fs::read_to_string(&unrecorded_file).unwrap(),
        "hand-placed-secret\n",
        "unrecorded pre-existing secret-named file must survive first-run not_found"
    );

    // Run 2: slash_secret now answers 404 while ACME succeeds; the file recorded only via
    // its SHA-256 hash marker in `file_hashes` MUST be removed, while the unrecorded
    // secret-named file MUST survive.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !recorded_file.exists(),
        "previously written secret-named output must be removed on not_found via file_hashes"
    );
    assert!(
        !dir.path()
            .join(format!("build/out/{slash_encoded}.csv.arcmeta"))
            .exists()
    );
    assert_eq!(
        std::fs::read_to_string(&unrecorded_file).unwrap(),
        "hand-placed-secret\n",
        "unrecorded secret-named file must remain untouched on not_found"
    );

    // Neither raw nor path_safe-encoded forms of either secret may appear in `_arcform_state`,
    // the run log, or the stream.
    let state_rows = rows(
        dir.path(),
        "SELECT step_name, coalesce(sql_hash, ''), coalesce(artifact_hash, ''), \
         coalesce(pack_hash, ''), coalesce(param_hash, ''), coalesce(remote_state, ''), \
         coalesce(input_hash, '') FROM _arcform_state",
    );
    for forbidden in [slash_secret, slash_encoded, other_secret, other_encoded] {
        for row in &state_rows {
            for cell in row {
                assert!(
                    !cell.contains(forbidden),
                    "secret form '{forbidden}' leaked into _arcform_state: {cell}"
                );
            }
        }
        let log_text = serde_json::to_string(&log(dir.path())).unwrap();
        assert!(
            !log_text.contains(forbidden),
            "secret form '{forbidden}' leaked into run log"
        );
    }
}

#[test]
fn moving_item_into_earlier_precondition_gated_list_block_preserves_its_output() {
    let manifest_for = |us: &str, intl: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: us
    for_each: {{ values: [{us}], key: ticker }}
    steps:
      - name: fetch_us
        command: 'mkdir -p data && echo "us-$ARC_ITEM_TICKER" > "data/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["data/{{{{ticker}}}}.csv"]
        preconditions:
          - command: 'test -f "data/$ARC_ITEM_TICKER_FILE.csv"'
  - name: intl
    for_each: {{ values: [{intl}], key: symbol }}
    steps:
      - name: fetch_intl
        command: 'mkdir -p data && echo "intl-$ARC_ITEM_SYMBOL" > "data/$ARC_ITEM_SYMBOL_FILE.csv"'
        produces: ["data/{{{{symbol}}}}.csv"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("APEX", "ACME, GLOBEX"))]);

    // Run 1: APEX written by `us`; ACME and GLOBEX written by `intl`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("data/ACME.csv").exists());

    // Run 2: move ACME from `intl` to `us`. `us` skips regenerating `data/ACME.csv` via
    // its precondition (with no prior `us` state row, so `owns_files == false`), and `intl`
    // runs next and MUST NOT delete `data/ACME.csv` while `us` claimed it in the same run.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("APEX, ACME", "GLOBEX"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("data/ACME.csv"))
            .unwrap()
            .trim(),
        "intl-ACME",
        "file validated by an earlier precondition-gated list block must survive later list cleanup"
    );
}

#[test]
fn failed_command_item_records_last_stderr_line_as_message() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: boom
        command: 'echo "Traceback (most recent call last):" >&2; echo "ValueError: bad ticker ACME" >&2; exit 1'
"#,
    )]);

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT message FROM items_items WHERE ticker = 'ACME'"
        ),
        [["ValueError: bad ticker ACME"]],
        "multi-line command stderr should record the final non-empty error line"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_output_folder_outside_protocol_is_refused_before_first_item() {
    let outside = tempfile::tempdir().unwrap();
    let site = companies_site();
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("build/companies")).unwrap();

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !outside.path().join("ACME.csv").exists(),
        "symlinked output folder outside Protocol must be refused before fetching"
    );
}

#[test]
fn command_list_does_not_delete_sibling_arcmeta_item_output() {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: name }}
    steps:
      - name: write_item
        command: 'mkdir -p data && echo "$ARC_ITEM_NAME" > "data/$ARC_ITEM_NAME_FILE"'
        produces: ["data/{{{{name}}}}"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("A, A.arcmeta"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("data/A").exists());
    assert!(dir.path().join("data/A.arcmeta").exists());

    // Drop A while A.arcmeta remains: command outputs never implicitly delete `.arcmeta`.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("A.arcmeta")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("data/A").exists());
    assert!(
        dir.path().join("data/A.arcmeta").exists(),
        "surviving A.arcmeta command output must not be deleted as a sidecar of A"
    );
}

#[test]
fn precondition_gated_ingress_fetch_does_not_skip_remote_change_or_404() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[
            (200, "ticker,price\nACME,10\n"),
            (200, "ticker,price\nACME,99\n"),
        ],
    );
    site.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (404, "gone")],
    );
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.csv"'
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        std::fs::read_to_string(dir.path().join("build/ACME.csv"))
            .unwrap()
            .contains("10")
    );

    // Run 2: even though preconditions pass, ingress fetch must run again and pick up
    // updated ACME bytes and APEX's 404.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        std::fs::read_to_string(dir.path().join("build/ACME.csv"))
            .unwrap()
            .contains("99"),
        "gated ingress fetch must refresh changed remote bytes"
    );
    assert!(
        !dir.path().join("build/APEX.csv").exists(),
        "gated ingress fetch must notice remote 404 and clean up stale file"
    );
}

#[test]
fn all_not_found_restores_earlier_prep_step_outputs_and_state() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    site.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (404, "gone")],
    );
    let manifest_for = |ver: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p build && echo "{ver}-$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.prep"'
        produces: ["build/{{{{ticker}}}}.prep"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.prep"))
            .unwrap()
            .trim(),
        "v1-ACME"
    );

    // Run 2: change prep to v2, and every item's fetch answers 404 -> all_not_found fault
    // must restore Run 1's v1 prep outputs and keep Run 1's fetched CSVs intact.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.prep"))
            .unwrap()
            .trim(),
        "v1-ACME",
        "all_not_found must restore prior prep file bytes"
    );
    assert!(dir.path().join("build/ACME.csv").exists());
}

#[test]
fn downstream_reader_of_attempts_reruns_when_retry_count_changes() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[
            (500, "flaky"),
            (200, "ticker,price\nACME,10\n"),
            (200, "ticker,price\nACME,10\n"),
        ],
    );
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
        retry: {{ max_attempts: 2, backoff_sec: 0 }}
  - name: summary
    sql: summary.sql
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT ticker, attempts FROM company_files_items;",
        ),
    ]);

    // Run 1: ACME fails once then succeeds -> attempts = 2.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT attempts FROM summary"), [["2"]]);

    // Run 2: ACME succeeds on attempt 1 -> summary must rebuild with attempts = 1.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT attempts FROM summary"),
        [["1"]],
        "downstream reader of attempts must rebuild when attempt count changes"
    );
}

#[test]
fn secret_named_output_removed_on_item_removal_and_slug_move() {
    let slash_secret = "super-secret/token+998877";
    let slash_encoded = "super-secret%2Ftoken+998877";
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: id
      values:
{values}
    steps:
      - name: write_item
        command: 'mkdir -p build/out && echo "$ARC_ITEM_ID" > "build/out/$ARC_ITEM_SLUG_FILE.txt"'
        produces: ["build/out/{{{{slug}}}}.txt"]
"#
        )
    };
    let dir = folder(&[
        (
            "arcform.yaml",
            &manifest_for(&format!(
                "        - {{ id: a, slug: \"{slash_secret}\" }}\n        - {{ id: b, slug: plain }}"
            )),
        ),
        (".env", &format!("API_TOKEN={slash_secret}\n")),
    ]);

    // Run 1: writes secret-named output.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let secret_file = dir.path().join(format!("build/out/{slash_encoded}.txt"));
    assert!(secret_file.exists());

    // Run 2: move item `a`'s slug from secret to `moved` -> old secret-named file removed!
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("        - { id: a, slug: moved }\n        - { id: b, slug: plain }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !secret_file.exists(),
        "moved secret-named output must be cleaned up via resolved hash marker"
    );
    assert!(dir.path().join("build/out/moved.txt").exists());

    // Run 3: move back to secret, then Run 4 remove item `a` completely -> secret file removed!
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for(&format!(
            "        - {{ id: a, slug: \"{slash_secret}\" }}\n        - {{ id: b, slug: plain }}"
        )),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(secret_file.exists());

    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("        - { id: b, slug: plain }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !secret_file.exists(),
        "removed item's secret-named output must be cleaned up via resolved hash marker"
    );
}

#[test]
fn partial_output_from_failed_item_is_cleaned_when_item_is_removed() {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_item
        command: 'mkdir -p build/out && echo "$ARC_ITEM_TICKER" > "build/out/$ARC_ITEM_TICKER_FILE.csv"; if [ "$ARC_ITEM_TICKER" = "BAD" ]; then exit 1; fi'
        produces: ["build/out/{{{{ticker}}}}.csv"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("GOOD, BAD"))]);

    // Run 1: BAD writes partial output then exits 1.
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/out/BAD.csv").exists());

    // Run 2: drop BAD from the list -> partial output BAD.csv must be cleaned up.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("GOOD")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/out/BAD.csv").exists(),
        "partial output written by a failed item must be removed when the item leaves the list"
    );
}

#[test]
fn filled_list_write_colliding_with_outside_step_is_refused_before_fetch() {
    let site = companies_site();
    site.page("/index.csv", 200, "ticker,price\nindex,1\n");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: make_index
    command: 'mkdir -p build/companies && echo "original" > build/companies/index.csv'
    produces: ["build/companies/index.csv"]
  - name: company_files
    for_each: {{ values: [ACME, index], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/companies/index.csv"))
            .unwrap()
            .trim(),
        "original",
        "colliding list item must be refused before overwriting make_index's output"
    );
    assert!(
        !dir.path().join("build/companies/ACME.csv").exists(),
        "preflight collision check must refuse before fetching any item"
    );
}

#[test]
fn child_run_failure_on_second_item_preserves_failing_child_provenance() {
    let parent_yaml = r#"name: parent
db: build/parent.duckdb
steps:
  - name: run_all
    for_each:
      key: name
      values:
        - { name: ok_item, child: ./child_ok }
        - { name: bad_item, child: ./child_bad }
    steps:
      - name: run_child
        op: run_protocol@1
        with:
          protocol: "{{child}}"
          outputs:
            build/out.txt: "build/{{name}}.txt"
"#;
    let ok_child = r#"name: child_ok
db: build/c.duckdb
outputs:
  - build/out.txt
steps:
  - name: ok_step
    command: 'mkdir -p build && echo ok > build/out.txt'
    produces: ["build/out.txt"]
"#;
    let bad_child = r#"name: child_bad
db: build/c.duckdb
outputs:
  - build/out.txt
steps:
  - name: fail_here
    command: 'echo child broke >&2; exit 1'
    produces: ["build/out.txt"]
"#;
    let dir = folder(&[
        ("arcform.yaml", parent_yaml),
        ("child_ok/arcform.yaml", ok_child),
        ("child_bad/arcform.yaml", bad_child),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    let parent_child = &entry(&run_log, "run_child")["child_run"];
    assert_eq!(parent_child["protocol_name"], "child_bad", "{run_log}");
    assert_eq!(parent_child["failed_step"], "fail_here");
    let items = entry(&run_log, "run_all")["block_info"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(
        items[0]["steps"][0]["child_run"]["protocol_name"],
        "child_ok"
    );
    assert_eq!(
        items[1]["steps"][0]["child_run"]["protocol_name"],
        "child_bad"
    );
    assert_eq!(
        items[1]["steps"][0]["child_run"]["failed_step"],
        "fail_here"
    );
}

#[test]
fn precondition_gated_table_reader_with_external_table_does_not_skip_stale() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: export_all
    for_each: { values: [A], key: part }
    steps:
      - name: export_part
        op: parquet_export@1
        with:
          input: external_tbl
          dest: "build/{{part}}.parquet"
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_PART_FILE.parquet"'
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    let db = dir.path().join("build/p.duckdb");
    {
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE external_tbl AS SELECT 'v1' AS txt;")
            .unwrap();
    }
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Mutate external_tbl outside arc; gated export_part must not skip stale.
    {
        let conn = duckdb::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE OR REPLACE TABLE external_tbl AS SELECT 'v2' AS txt;")
            .unwrap();
    }
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let parquet_path = dir.path().join("build/A.parquet");
    assert_eq!(
        rows(
            dir.path(),
            &format!("SELECT txt FROM read_parquet('{}')", parquet_path.display())
        ),
        [["v2"]],
        "precondition-gated reader of an untracked external table must not skip over edits"
    );

    // Also verify a precondition-gated `command:` step with a bare `depends_on:` naming an
    // external table (no file on disk, no earlier producer) does not skip stale.
    let cmd_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: run_all
    for_each: { values: [A], key: part }
    steps:
      - name: read_ext
        command: 'mkdir -p build && echo ran >> "build/$ARC_ITEM_PART_FILE.log"'
        depends_on: [external_tbl]
        produces: ["build/{{part}}.log"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_PART_FILE.log"'
"#;
    let cmd_dir = folder(&[("arcform.yaml", cmd_yaml)]);
    let (code, stdout, stderr) = run(cmd_dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let (code, stdout, stderr) = run(cmd_dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(cmd_dir.path().join("build/A.log"))
            .unwrap()
            .lines()
            .count(),
        2,
        "gated command with bare external table depends_on must not skip"
    );
}

#[test]
fn database_write_inside_list_is_refused_as_a_publisher() {
    let manifest = r#"name: p
db: build/p.duckdb
connections:
  warehouse:
    type: duckdb
    path: build/warehouse.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: export_all
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: write_item
        op: database_write@1
        with:
          input: raw
          connection: warehouse
          into: "{{ticker}}_prices"
          mode: replace
"#;
    let dir = folder(&[
        ("arcform.yaml", manifest),
        ("seed.sql", "CREATE OR REPLACE TABLE raw AS SELECT 1 AS v;"),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("publishes"),
        "database_write inside a list must be refused as a publisher: {stderr}"
    );
}

#[test]
fn folder_output_with_later_step_file_inside_is_removed_cleanly_when_item_leaves() {
    use std::io::Write;

    let make_zip = |path: &std::path::Path, body: &str| {
        let f = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        zip.start_file("raw.csv", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
        zip.finish().unwrap();
    };
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: unpack_all
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: unpack
        op: archive_extract@1
        with:
          archive: "zips/{{{{ticker}}}}.zip"
          pattern: '\.csv$'
          dest: "build/out/{{{{ticker}}}}"
      - name: add_summary
        command: 'echo summary > "build/out/$ARC_ITEM_TICKER_FILE/summary.csv"'
        produces: ["build/out/{{{{ticker}}}}/summary.csv"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("ACME, APEX"))]);
    std::fs::create_dir_all(dir.path().join("zips")).unwrap();
    make_zip(&dir.path().join("zips/ACME.zip"), "a\n1\n");
    make_zip(&dir.path().join("zips/APEX.zip"), "a\n2\n");

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/out/ACME/summary.csv").exists());

    // Run 2: remove ACME; its folder (including summary.csv written by step 2) must be
    // removed cleanly rather than failing as externally modified.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("APEX")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/out/ACME").exists());
    assert!(dir.path().join("build/out/APEX/summary.csv").exists());
}

#[test]
fn all_not_found_restores_earlier_folder_output() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    site.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (404, "gone")],
    );
    let manifest_for = |ver: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo "{ver}" > "build/dir_$ARC_ITEM_TICKER_FILE/data.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_ACME/data.txt"))
            .unwrap()
            .trim(),
        "v1"
    );

    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_ACME/data.txt"))
            .unwrap()
            .trim(),
        "v1",
        "all_not_found must restore prior directory contents from Run 1"
    );
}

#[test]
fn opposite_conditional_blocks_allow_list_and_fallback_in_both_orders() {
    // Order 1: conditional list block first (`only_if: true`), fallback second (`only_if: false`).
    let order1 = r#"name: p
db: build/p.duckdb
steps:
  - name: live
    only_if: "SELECT true"
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: write_live
        command: 'mkdir -p build && echo live > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
  - name: fallback
    only_if: "SELECT false"
    steps:
      - name: write_fallback
        command: 'mkdir -p build && echo fallback > build/ACME.csv'
        produces: ["build/ACME.csv"]
"#;
    let dir1 = folder(&[("arcform.yaml", order1)]);
    let (code, stdout, stderr) = run(dir1.path());
    assert_eq!(
        code,
        Some(0),
        "order 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir1.path().join("build/ACME.csv"))
            .unwrap()
            .trim(),
        "live"
    );

    // Order 2: fallback first (`only_if: false`), conditional list block second (`only_if: true`).
    let order2 = r#"name: p
db: build/p.duckdb
steps:
  - name: fallback
    only_if: "SELECT false"
    steps:
      - name: write_fallback
        command: 'mkdir -p build && echo fallback > build/ACME.csv'
        produces: ["build/ACME.csv"]
  - name: live
    only_if: "SELECT true"
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: write_live
        command: 'mkdir -p build && echo live > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
"#;
    let dir2 = folder(&[("arcform.yaml", order2)]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "order 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/ACME.csv"))
            .unwrap()
            .trim(),
        "live"
    );
}

#[test]
fn freshness_skipped_outside_step_still_blocks_colliding_list_write() {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_index
    command: 'mkdir -p build/companies && echo original > build/companies/index.csv'
    produces: ["build/companies/index.csv"]
    preconditions:
      - command: 'test -f build/companies/index.csv'
  - name: company_files
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_company
        command: 'mkdir -p build/companies && echo "$ARC_ITEM_TICKER" > "build/companies/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/companies/{{{{ticker}}}}.csv"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("ACME"))]);

    // Run 1: make_index runs and writes index.csv; list writes ACME.csv.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 2: make_index skips as fresh (precondition_command); adding `index` to the list
    // MUST still be refused rather than overwriting make_index's output.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("ACME, index")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/companies/index.csv"))
            .unwrap()
            .trim(),
        "original"
    );
}

#[test]
fn asked_at_reader_rebuilds_on_refresh_while_non_asked_at_reader_skips() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[
            (200, "ticker,price\nACME,10\n"),
            (200, "ticker,price\nACME,10\n"),
        ],
    );
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
  - name: with_asked_at
    sql: with_asked_at.sql
  - name: from_first_report
    sql: from_first_report.sql
  - name: without_asked_at
    sql: without_asked_at.sql
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "with_asked_at.sql",
            "CREATE OR REPLACE TABLE with_asked_at AS SELECT ticker, asked_at FROM company_files_items;",
        ),
        (
            "from_first_report.sql",
            "CREATE OR REPLACE TABLE from_first_report AS FROM company_files_items;",
        ),
        (
            "without_asked_at.sql",
            "CREATE OR REPLACE TABLE without_asked_at AS SELECT ticker, outcome FROM company_files_items;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let first_ts = rows(dir.path(), "SELECT asked_at FROM with_asked_at");
    let first_from_ts = rows(dir.path(), "SELECT asked_at FROM from_first_report");

    // Sleep 1.1s so `now_iso()` advances to a distinct second on Run 2.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let run2 = log(dir.path());
    assert_eq!(
        entry(&run2, "with_asked_at")["status"]["state"],
        "success",
        "reader selecting asked_at must rebuild when asked_at refreshes"
    );
    assert_eq!(
        entry(&run2, "from_first_report")["status"]["state"],
        "success",
        "FROM-first reader selecting all columns must rebuild when asked_at refreshes"
    );
    assert_eq!(
        entry(&run2, "without_asked_at")["status"]["state"],
        "skipped",
        "reader selecting only stable columns must stay skipped"
    );
    let second_ts = rows(dir.path(), "SELECT asked_at FROM with_asked_at");
    let second_from_ts = rows(dir.path(), "SELECT asked_at FROM from_first_report");
    assert_ne!(first_ts, second_ts);
    assert_ne!(first_from_ts, second_from_ts);
}

#[cfg(unix)]
#[test]
fn all_not_found_preserves_symlinks_in_folder_output() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    let manifest_for = |ver: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker, not_found: [404] }}
    steps:
      - name: prep_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo "{ver}" > "build/dir_$ARC_ITEM_TICKER_FILE/data.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let link_path = dir.path().join("build/dir_ACME/latest");
    std::os::unix::fs::symlink("data.txt", &link_path).unwrap();

    // Run 2: change prep_dir so the folder is modified and rolled back on all_not_found.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        std::fs::symlink_metadata(&link_path).is_ok_and(|m| m.file_type().is_symlink()),
        "all_not_found folder rollback must preserve symlinks as symlinks"
    );
    assert_eq!(
        std::fs::read_link(&link_path).unwrap(),
        std::path::Path::new("data.txt")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_ACME/data.txt"))
            .unwrap()
            .trim(),
        "v1"
    );
}

#[test]
fn list_writing_files_into_outside_steps_declared_folder_is_allowed() {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_dir
    command: 'mkdir -p build/companies'
    produces: ["build/companies/"]
  - name: company_files
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_company
        command: 'echo "$ARC_ITEM_TICKER" > "build/companies/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/companies/{{{{ticker}}}}.csv"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("ACME, APEX"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/companies/ACME.csv").exists());
    assert!(dir.path().join("build/companies/APEX.csv").exists());

    // Run 2: drop ACME; its file inside `make_dir`'s declared folder MUST be deleted
    // while `build/companies/` and APEX.csv stay intact.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("APEX")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/companies/ACME.csv").exists(),
        "removed item's file inside outside step's declared directory must be cleaned up"
    );
    assert!(dir.path().join("build/companies/APEX.csv").exists());
}

#[test]
fn moving_uppercase_item_from_list_to_outside_step_preserves_outside_file() {
    let run1_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: write_company
        command: 'mkdir -p build && echo "list-$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
"#;
    let run2_yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: make_acme
    command: 'mkdir -p build && echo "outside-ACME" > build/ACME.csv'
    produces: ["build/ACME.csv"]
  - name: company_files
    for_each: { values: [APEX], key: ticker }
    steps:
      - name: write_company
        command: 'mkdir -p build && echo "list-$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
"#;
    let dir = folder(&[("arcform.yaml", run1_yaml)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    std::fs::write(dir.path().join("arcform.yaml"), run2_yaml).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.csv"))
            .unwrap()
            .trim(),
        "outside-ACME",
        "ordinary step's uppercase output must survive list cleanup on case-sensitive filesystems"
    );
}

#[test]
fn two_conditional_blocks_both_yes_apply_filesystem_writes_clash_in_both_orders() {
    // Two plain `only_if` blocks: one declares a folder, the other writes a file inside it.
    // Both may run together because they make different assets.
    let plain_dir_and_file = r#"name: p
db: build/p.duckdb
steps:
  - name: make_site
    only_if: "SELECT true"
    steps:
      - name: mk
        command: 'mkdir -p build/site'
        produces: ["build/site/"]
  - name: write_summary
    only_if: "SELECT true"
    steps:
      - name: wr
        command: 'echo ok > build/site/summary.csv'
        produces: ["build/site/summary.csv"]
"#;
    let dir0 = folder(&[("arcform.yaml", plain_dir_and_file)]);
    let (code, stdout, stderr) = run(dir0.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir0.path().join("build/site/summary.csv").exists());

    // A file written at `build/out/ACME` clashes with a nested file `build/out/ACME/summary.csv`
    // in both orders (conditional list before conditional non-list, and reverse).
    let file_then_nested = r#"name: p
db: build/p.duckdb
steps:
  - name: live
    only_if: "SELECT true"
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_file
        command: 'mkdir -p build/out && echo live > "build/out/$ARC_ITEM_TICKER_FILE"'
        produces: ["build/out/{{ticker}}"]
  - name: fallback
    only_if: "SELECT true"
    steps:
      - name: write_nested
        command: 'mkdir -p build/out/ACME && echo fb > build/out/ACME/summary.csv'
        produces: ["build/out/ACME/summary.csv"]
"#;
    let dir1 = folder(&[("arcform.yaml", file_then_nested)]);
    let (code, stdout, stderr) = run(dir1.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("live") && stderr.contains("fallback"),
        "both-yes conditional blocks colliding on file/nested-file must name both blocks: {stderr}"
    );

    // Reverse order: conditional non-list block precedes conditional list block (same dir).
    let dir_collision_reverse = r#"name: p
db: build/p.duckdb
steps:
  - name: fallback
    only_if: "SELECT true"
    steps:
      - name: write_nested
        command: 'mkdir -p build/out/ACME && echo fb > build/out/ACME/summary.csv'
        produces: ["build/out/ACME/summary.csv"]
  - name: live
    only_if: "SELECT true"
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_file
        command: 'mkdir -p build/out && echo live > "build/out/$ARC_ITEM_TICKER_FILE"'
        produces: ["build/out/{{ticker}}"]
"#;
    let dir2 = folder(&[("arcform.yaml", dir_collision_reverse)]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("live") && stderr.contains("fallback") && stderr.contains("both said yes"),
        "both-yes conditional blocks (non-list before list) must refuse file/nested-file clash with both-yes wording: {stderr}"
    );

    // Exact-path collision when conditional non-list block precedes conditional list block
    // must also report the both-yes message (not a generic step collision).
    let exact_file_reverse = r#"name: p
db: build/p.duckdb
steps:
  - name: fallback
    only_if: "SELECT true"
    steps:
      - name: write_exact
        command: 'mkdir -p build/out && echo fb > build/out/ACME.csv'
        produces: ["build/out/ACME.csv"]
  - name: live
    only_if: "SELECT true"
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_exact
        command: 'mkdir -p build/out && echo live > "build/out/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/out/{{ticker}}.csv"]
"#;
    let dir3 = folder(&[("arcform.yaml", exact_file_reverse)]);
    let (code, stdout, stderr) = run(dir3.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("live") && stderr.contains("fallback") && stderr.contains("both said yes"),
        "both-yes exact-file collision must report both-yes message: {stderr}"
    );
}

#[test]
fn single_not_found_item_cleans_up_folder_rewritten_by_earlier_step_in_same_run() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    site.pages(
        "/APEX.csv",
        &[
            (200, "ticker,price\nAPEX,20\n"),
            (200, "ticker,price\nAPEX,21\n"),
        ],
    );
    let manifest_for = |version: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo "{version}" > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/dir_ACME/a.txt").exists());
    assert!(dir.path().join("build/dir_APEX/a.txt").exists());

    // Run 2: step 1 rewrites both folders with v2; ACME fetches 404 while APEX succeeds.
    // ACME's rewritten folder must be cleaned up rather than failing hash verification.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/dir_ACME").exists(),
        "ACME folder rewritten in this run before 404 must be removed cleanly"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_APEX/a.txt"))
            .unwrap()
            .trim(),
        "v2"
    );
}

#[test]
fn two_list_blocks_filling_same_table_name_refuse_second_before_first_item() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: list_a
    for_each: { values: [a, b], key: part }
    steps:
      - name: clean_a
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
  - name: list_b
    for_each: { values: [c, b], key: region }
    steps:
      - name: clean_b
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{region}}"
          column: txt
"#;
    let dir = folder(&[
        ("arcform.yaml", yaml),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'hi' AS txt;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("list_a") && stderr.contains("list_b"),
        "colliding list table write must name both blocks: {stderr}"
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT count(*) FROM information_schema.tables WHERE table_name = 'clean_c'"
        ),
        [["0"]],
        "second list block must refuse before running its first item"
    );
}

#[cfg(unix)]
#[test]
fn all_not_found_surfaces_rollback_error_while_restoring_remaining_items() {
    use std::os::unix::fs::PermissionsExt;

    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    site.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (404, "gone")],
    );
    let manifest_v1 = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p build && echo "v1-$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.prep"'
        produces: ["build/{{{{ticker}}}}.prep"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let manifest_v2 = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p build && echo "v2-$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.prep"; if [ "$ARC_ITEM_TICKER" = "ACME" ]; then chmod 444 "build/$ARC_ITEM_TICKER_FILE.prep"; fi'
        produces: ["build/{{{{ticker}}}}.prep"]
        preconditions:
          - tool: {{ name: chmod, version: "echo 1.0" }}
          - command: "false"
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest_v1)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    std::fs::write(dir.path().join("arcform.yaml"), &manifest_v2).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    // Restore write permission so tempdir cleans up cleanly even on assertion failure.
    let _ = std::fs::set_permissions(
        dir.path().join("build/ACME.prep"),
        std::fs::Permissions::from_mode(0o644),
    );
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("rollback errors"),
        "failed all_not_found restoration must be surfaced in block error: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/APEX.prep"))
            .unwrap()
            .trim(),
        "v1-APEX",
        "rollback failure on ACME must not prevent restoring remaining item APEX"
    );
}

#[cfg(unix)]
#[test]
fn all_not_found_unlinks_symlink_replaced_file_instead_of_following_it() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim.txt");
    std::fs::write(&victim, "untouched-outside\n").unwrap();

    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    let manifest_v1 = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p build && echo "v1-ACME" > "build/$ARC_ITEM_TICKER_FILE.prep"'
        produces: ["build/{{{{ticker}}}}.prep"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let manifest_v2 = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        command: 'rm -f "build/$ARC_ITEM_TICKER_FILE.prep" && ln -s "{victim}" "build/$ARC_ITEM_TICKER_FILE.prep"'
        produces: ["build/{{{{ticker}}}}.prep"]
        preconditions:
          - tool: {{ name: ln, version: "echo 1.0" }}
          - command: "false"
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url,
        victim = victim.display()
    );
    let dir = folder(&[("arcform.yaml", &manifest_v1)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    std::fs::write(dir.path().join("arcform.yaml"), &manifest_v2).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "untouched-outside\n",
        "all_not_found rollback must never follow a symlink to overwrite outside targets"
    );
    let prep_path = dir.path().join("build/ACME.prep");
    assert!(
        std::fs::symlink_metadata(&prep_path).is_ok_and(|m| m.is_file()),
        "symlink at ACME.prep must be unlinked and replaced with the restored regular file"
    );
    assert_eq!(
        std::fs::read_to_string(&prep_path).unwrap().trim(),
        "v1-ACME"
    );
}

#[test]
fn cleanup_error_is_surfaced_alongside_item_failure() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    site.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (500, "server error")],
    );
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo ok > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Add a user file inside ACME's folder so cleanup refuses to delete it on Run 2's 404,
    // while APEX fails with 500 in the same run.
    std::fs::write(dir.path().join("build/dir_ACME/user_keep.txt"), "keep").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("cleanup error") && stderr.contains("APEX"),
        "both item failure and cleanup refusal must be surfaced: {stderr}"
    );
    assert!(dir.path().join("build/dir_ACME/user_keep.txt").exists());
}

#[cfg(unix)]
#[test]
fn all_not_found_refuses_restore_through_brace_named_symlinked_parent() {
    let site = companies_site();
    site.pages(
        "/ACME.csv",
        &[(200, "ticker,price\nACME,10\n"), (404, "gone")],
    );
    let outside = tempfile::tempdir().unwrap();
    let outside_dir = outside.path().join("escaped");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let manifest_v1 = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p "build/{{v1}}" && echo v1 > "build/{{v1}}/$ARC_ITEM_TICKER_FILE.prep"'
        produces: ["build/{{v1}}/{{{{ticker}}}}.prep"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let manifest_v2 = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        preconditions:
          - tool: {{ name: ln, version: "echo 1.0" }}
          - command: "false"
        command: 'rm -rf "build/{{v1}}" && ln -s "{outside}" "build/{{v1}}"'
        produces: ["build/{{v1}}/{{{{ticker}}}}.prep"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#,
        site = site.url,
        outside = outside_dir.display()
    );
    let dir = folder(&[("arcform.yaml", &manifest_v1)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/{v1}/ACME.prep").exists());

    std::fs::write(dir.path().join("arcform.yaml"), &manifest_v2).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("escapes the Protocol's folder"),
        "rollback must refuse parent symlink with braces: {stderr}"
    );
    assert!(
        !outside_dir.join("ACME.prep").exists(),
        "outside directory must remain untouched when brace-named parent is symlinked outside root"
    );
}

#[test]
fn user_file_added_before_successful_rerun_is_not_adopted_or_deleted_when_item_leaves() {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo ok > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("ACME, APEX"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // User places a personal file inside ACME's folder between Run 1 and Run 2.
    std::fs::write(dir.path().join("build/dir_ACME/notes.txt"), "keep me").unwrap();

    // Run 2 succeeds (even re-running write_dir for ACME), and must NOT adopt notes.txt.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/dir_ACME/notes.txt").exists());

    // Run 3 drops ACME; cleanup must refuse deletion and preserve notes.txt.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("APEX")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("has changed since arc wrote it"),
        "cleanup refusal must be reported: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_ACME/notes.txt")).unwrap(),
        "keep me"
    );
}

#[test]
fn list_step_warns_when_item_succeeds_without_writing_declared_produces() {
    let yaml = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: write_one
        command: 'mkdir -p build && if [ "$ARC_ITEM_TICKER" = "ACME" ]; then echo ok > build/ACME.csv; fi'
        produces: ["build/{{ticker}}.csv"]
"#;
    let dir = folder(&[("arcform.yaml", yaml)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("write_one")
            && stderr.contains("APEX")
            && stderr.contains("build/APEX.csv")
            && !stderr.contains("build/ACME.csv"),
        "warning must name step, missing item, and missing declared output only: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn typed_operator_output_in_bracket_named_symlinked_parent_is_refused_before_fetch() {
    let site = companies_site();
    site.pages("/ACME.csv", &[(200, "ticker,price\nACME,10\n")]);
    let outside = tempfile::tempdir().unwrap();
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/[v1]/{{{{ticker}}}}.csv" }}
"#,
        site = site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("build/[v1]")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("leaves the Protocol's folder"),
        "typed File output in bracket-named symlinked parent must be refused: {stderr}"
    );
    assert!(
        !outside.path().join("ACME.csv").exists(),
        "fetch must not run or write outside the Protocol folder"
    );
    assert!(site.asked().is_empty());
}

#[test]
fn cleanup_refusal_on_one_item_still_saves_rewritten_sibling_folder_hashes() {
    let manifest_for = |values: &str, version: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo "{version}" > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("ACME, APEX, BOLT", "v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // User adds a file to ACME's folder, drops ACME, and updates step output to v2.
    std::fs::write(dir.path().join("build/dir_ACME/user.txt"), "keep").unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("APEX, BOLT", "v2"),
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "run 2 must refuse ACME folder cleanup: {stderr}"
    );
    assert!(dir.path().join("build/dir_ACME/user.txt").exists());

    // User removes ACME's folder by hand; Run 3 succeeds, and Run 4 dropping APEX cleans
    // APEX's rewritten folder cleanly because Run 2 persisted APEX's v2 hash.
    std::fs::remove_dir_all(dir.path().join("build/dir_ACME")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");

    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("BOLT", "v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 4: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/dir_APEX").exists(),
        "APEX folder rewritten by arc before ACME cleanup refusal must be removed cleanly"
    );
    assert!(dir.path().join("build/dir_BOLT/a.txt").exists());
}

#[test]
fn moving_dirty_folder_output_to_new_path_surfaces_cleanup_refusal_and_keeps_user_file() {
    let manifest_for = |prefix: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: write_dir
        command: 'mkdir -p "build/{prefix}_$ARC_ITEM_TICKER_FILE" && echo ok > "build/{prefix}_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/{prefix}_{{{{ticker}}}}/"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    std::fs::write(dir.path().join("build/v1_ACME/user.txt"), "keep").unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("v2")).unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "moving dirty folder output must refuse deletion and fail loudly: {stderr}"
    );
    assert!(
        stderr.contains("has changed since arc wrote it"),
        "expected dirty-folder refusal: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/v1_ACME/user.txt")).unwrap(),
        "keep"
    );
    assert!(dir.path().join("build/v2_ACME/a.txt").exists());
}

#[test]
fn killed_run_partway_through_list_still_allows_cleaning_rewritten_first_item_folder() {
    let site = companies_site();
    site.page("/BOLT.csv", 200, "ticker,price\nBOLT,40\n");
    let manifest_for = |values: &str, version: &str, url: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo "{version}" > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{url}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
"#
        )
    };
    let dir = folder(&[(
        "arcform.yaml",
        &manifest_for("ACME, APEX, BOLT", "v1", &site.url),
    )]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 2: ACME rewrites its folder to v2 and finishes cleanly; APEX rewrites its folder
    // to v2 and then stalls on fetch, where we kill the process mid-item.
    let stall_site = Site::start();
    stall_site.page("/ACME.csv", 200, "ticker,price\nACME,11\n");
    stall_site.stall("/APEX.csv");
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("ACME, APEX, BOLT", "v2", &stall_site.url),
    )
    .unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["run"])
        .current_dir(dir.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn arc run");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut saw_apex = false;
    while std::time::Instant::now() < deadline {
        if stall_site.asked().iter().any(|p| p == "/APEX.csv") {
            saw_apex = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(saw_apex, "APEX never reached stalled fetch during Run 2");
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_ACME/a.txt"))
            .unwrap()
            .trim(),
        "v2"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_APEX/a.txt"))
            .unwrap()
            .trim(),
        "v2"
    );

    // Run 3 completes with v2 against the healthy site.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("ACME, APEX, BOLT", "v2", &site.url),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 4 drops both ACME (finished before kill) and APEX (in-flight when killed); both
    // rewritten folders must be removed cleanly (neither mistaken for user-edited).
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("BOLT", "v2", &site.url),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 4: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/dir_ACME").exists(),
        "ACME folder rewritten before mid-run kill must be cleaned up when ACME leaves"
    );
    assert!(
        !dir.path().join("build/dir_APEX").exists(),
        "APEX folder rewritten by in-flight item before kill must be cleaned up when APEX leaves"
    );
    assert!(dir.path().join("build/dir_BOLT/a.txt").exists());
}

#[test]
fn moving_item_with_file_step_before_folder_step_removes_old_folder_cleanly() {
    let manifest_for = |prefix: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: write_child
        command: 'mkdir -p "build/{prefix}_$ARC_ITEM_TICKER_FILE" && echo child > "build/{prefix}_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/{prefix}_{{{{ticker}}}}/a.txt"]
      - name: write_dir
        command: 'echo dir > "build/{prefix}_$ARC_ITEM_TICKER_FILE/b.txt"'
        produces: ["build/{prefix}_{{{{ticker}}}}/"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/v1_ACME/a.txt").exists());
    assert!(dir.path().join("build/v1_ACME/b.txt").exists());

    // Moving both outputs must remove `build/v1_ACME` before `build/v1_ACME/a.txt` so the
    // folder hash stays valid during removal.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/v1_ACME").exists());
    assert!(dir.path().join("build/v2_ACME/a.txt").exists());
    assert!(dir.path().join("build/v2_ACME/b.txt").exists());
}

#[test]
fn refused_dirty_folder_keeps_its_recorded_child_files_so_removing_user_file_recovers() {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_dir
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo a > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
      - name: write_child
        command: 'echo b > "build/dir_$ARC_ITEM_TICKER_FILE/b.txt"'
        produces: ["build/dir_{{{{ticker}}}}/b.txt"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("ACME, APEX"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Add a user file inside ACME's folder and drop ACME.
    std::fs::write(dir.path().join("build/dir_ACME/user.txt"), "keep").unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("APEX")).unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2 must refuse dirty folder: {stderr}");
    assert!(dir.path().join("build/dir_ACME/user.txt").exists());
    assert!(
        dir.path().join("build/dir_ACME/b.txt").exists(),
        "recorded child file inside refused directory must NOT be deleted"
    );

    // Removing ONLY the user's extra file restores the folder to its recorded hash, so
    // Run 3 deletes the folder cleanly.
    std::fs::remove_file(dir.path().join("build/dir_ACME/user.txt")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/dir_ACME").exists());
    assert!(dir.path().join("build/dir_APEX/b.txt").exists());
}

#[test]
fn inner_folder_declared_before_outer_folder_cleans_up_cleanly_and_preserves_inner_when_outer_dirty()
 {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: fetch_raw
        command: 'mkdir -p "build/$ARC_ITEM_TICKER_FILE/raw" && echo raw > "build/$ARC_ITEM_TICKER_FILE/raw/a.csv"'
        produces: ["build/{{{{ticker}}}}/raw/"]
      - name: make_report
        command: 'echo rep > "build/$ARC_ITEM_TICKER_FILE/report.txt"'
        produces: ["build/{{{{ticker}}}}/"]
"#
        )
    };
    // Case 1: clean drop removes outer folder before inner folder without hash mismatch.
    let dir1 = folder(&[("arcform.yaml", &manifest_for("ACME, APEX"))]);
    let (code, stdout, stderr) = run(dir1.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    std::fs::write(dir1.path().join("arcform.yaml"), manifest_for("APEX")).unwrap();
    let (code, stdout, stderr) = run(dir1.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir1.path().join("build/ACME").exists());
    assert!(dir1.path().join("build/APEX/raw/a.csv").exists());

    // Case 2: user file in outer folder refuses outer deletion AND preserves inner `raw/`,
    // so deleting only the user file allows the next run to clean up the whole outer folder.
    let dir2 = folder(&[("arcform.yaml", &manifest_for("ACME, APEX"))]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "dirty run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::write(dir2.path().join("build/ACME/user.txt"), "keep").unwrap();
    std::fs::write(dir2.path().join("arcform.yaml"), manifest_for("APEX")).unwrap();
    let (code, _stdout, stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "dirty run 2 must refuse: {stderr}");
    assert!(dir2.path().join("build/ACME/user.txt").exists());
    assert!(
        dir2.path().join("build/ACME/raw/a.csv").exists(),
        "inner folder inside refused outer folder must be preserved"
    );

    std::fs::remove_file(dir2.path().join("build/ACME/user.txt")).unwrap();
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "dirty run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!dir2.path().join("build/ACME").exists());
}

#[test]
fn killed_run_after_file_step_inside_later_declared_outer_folder_cleans_up_when_item_leaves() {
    let site = companies_site();
    site.page("/BOLT.csv", 200, "ticker,price\nBOLT,40\n");
    let manifest_for = |values: &str, version: &str, url: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_child
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo "{version}" > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/a.txt"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{url}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
      - name: finalize_dir
        command: 'echo "{version}" > "build/dir_$ARC_ITEM_TICKER_FILE/done.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
"#
        )
    };
    let dir = folder(&[(
        "arcform.yaml",
        &manifest_for("ACME, APEX, BOLT", "v1", &site.url),
    )]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 2: APEX runs step 1 (writing a file inside the outer folder declared by step 3)
    // and then stalls at step 2 where we kill the process before step 3 runs.
    let stall_site = Site::start();
    stall_site.page("/ACME.csv", 200, "ticker,price\nACME,11\n");
    stall_site.stall("/APEX.csv");
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("ACME, APEX, BOLT", "v2", &stall_site.url),
    )
    .unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["run"])
        .current_dir(dir.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn arc run");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut saw_apex = false;
    while std::time::Instant::now() < deadline {
        if stall_site.asked().iter().any(|p| p == "/APEX.csv") {
            saw_apex = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(saw_apex, "APEX never reached stalled fetch during Run 2");
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_APEX/a.txt"))
            .unwrap()
            .trim(),
        "v2"
    );

    // Run 3 completes against the healthy site.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("ACME, APEX, BOLT", "v2", &site.url),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 4 drops APEX; its outer folder must be removed cleanly.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("ACME, BOLT", "v2", &site.url),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 4: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/dir_APEX").exists(),
        "APEX outer folder rewritten by earlier file step before kill must be cleaned up"
    );
}

#[test]
fn stopping_before_outer_folder_step_on_not_found_or_failure_keeps_outer_folder_cleanable() {
    let manifest_for = |values: &str, version: &str, url: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker, not_found: [404] }}
    steps:
      - name: write_child
        command: 'mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE" && echo "{version}" > "build/dir_$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/dir_{{{{ticker}}}}/a.txt"]
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{url}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
      - name: finalize_dir
        command: 'echo "{version}" > "build/dir_$ARC_ITEM_TICKER_FILE/done.txt"'
        produces: ["build/dir_{{{{ticker}}}}/"]
"#
        )
    };

    // Case (a): step 1 rewrites a file inside step 3's outer folder, then step 2 answers 404
    // for APEX while ACME succeeds. Run 2 must exit 0 and remove `build/dir_APEX`.
    let site_a = companies_site();
    site_a.pages(
        "/ACME.csv",
        &[
            (200, "ticker,price\nACME,10\n"),
            (200, "ticker,price\nACME,11\n"),
        ],
    );
    site_a.pages(
        "/APEX.csv",
        &[(200, "ticker,price\nAPEX,20\n"), (404, "gone")],
    );
    let dir_a = folder(&[(
        "arcform.yaml",
        &manifest_for("ACME, APEX", "v1", &site_a.url),
    )]);
    let (code, stdout, stderr) = run(dir_a.path());
    assert_eq!(
        code,
        Some(0),
        "a run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::write(
        dir_a.path().join("arcform.yaml"),
        manifest_for("ACME, APEX", "v2", &site_a.url),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_a.path());
    assert_eq!(
        code,
        Some(0),
        "a run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!dir_a.path().join("build/dir_APEX").exists());
    assert!(dir_a.path().join("build/dir_ACME/done.txt").exists());

    // Case (b): step 1 rewrites a file inside step 3's outer folder, then step 2 fails (500)
    // for APEX on Run 2, succeeds on Run 3, and APEX is dropped on Run 4. Run 4 must remove
    // `build/dir_APEX` cleanly.
    let site_b = companies_site();
    site_b.pages(
        "/ACME.csv",
        &[
            (200, "ticker,price\nACME,10\n"),
            (200, "ticker,price\nACME,11\n"),
            (200, "ticker,price\nACME,12\n"),
            (200, "ticker,price\nACME,13\n"),
        ],
    );
    site_b.pages(
        "/APEX.csv",
        &[
            (200, "ticker,price\nAPEX,20\n"),
            (500, "boom"),
            (200, "ticker,price\nAPEX,21\n"),
        ],
    );
    let dir_b = folder(&[(
        "arcform.yaml",
        &manifest_for("ACME, APEX", "v1", &site_b.url),
    )]);
    let (code, stdout, stderr) = run(dir_b.path());
    assert_eq!(
        code,
        Some(0),
        "b run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::write(
        dir_b.path().join("arcform.yaml"),
        manifest_for("ACME, APEX", "v2", &site_b.url),
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir_b.path());
    assert_ne!(code, Some(0), "b run 2 should fail on APEX 500: {stderr}");

    let (code, stdout, stderr) = run(dir_b.path());
    assert_eq!(
        code,
        Some(0),
        "b run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    std::fs::write(
        dir_b.path().join("arcform.yaml"),
        manifest_for("ACME", "v2", &site_b.url),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_b.path());
    assert_eq!(
        code,
        Some(0),
        "b run 4: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!dir_b.path().join("build/dir_APEX").exists());
    assert!(dir_b.path().join("build/dir_ACME/done.txt").exists());
}

#[test]
fn cleanup_protects_own_and_other_active_list_source_files() {
    let dir = folder(&[
        ("lists/items.txt", "ACME\nAPEX\n"),
        ("lists/other.txt", "X\n"),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: first
    for_each: { file: lists/items.txt, key: ticker }
    steps:
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_TICKER_FILE" && echo "$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE/data.txt"'
        produces: ["build/{{ticker}}/"]
  - name: second
    for_each: { file: lists/other.txt, key: id }
    steps:
      - name: write_other
        command: 'mkdir -p build/other && echo "$ARC_ITEM_ID" > "build/other/$ARC_ITEM_ID_FILE.txt"'
        produces: ["build/other/{{id}}.txt"]
"#,
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Now move `first`'s list source inside the directory previously written by removed
    // item `APEX`, and move `second`'s list source into a subdirectory of `APEX`'s old
    // folder too — cleanup of removed item `APEX` must protect both list source files.
    std::fs::write(dir.path().join("build/APEX/next_items.txt"), "ACME\n").unwrap();
    std::fs::write(dir.path().join("build/APEX/next_other.txt"), "X\n").unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: first
    for_each: { file: build/APEX/next_items.txt, key: ticker }
    steps:
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_TICKER_FILE" && echo "$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE/data.txt"'
        produces: ["build/{{ticker}}/"]
  - name: second
    for_each: { file: build/APEX/next_other.txt, key: id }
    steps:
      - name: write_other
        command: 'mkdir -p build/other && echo "$ARC_ITEM_ID" > "build/other/$ARC_ITEM_ID_FILE.txt"'
        produces: ["build/other/{{id}}.txt"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/APEX/next_items.txt").is_file());
    assert!(dir.path().join("build/APEX/next_other.txt").is_file());
}

#[test]
fn same_item_two_steps_writing_same_file_or_table_is_refused_while_file_in_dir_allowed() {
    // Two different inner steps of the SAME item resolving to the same file must be refused.
    let dir_file = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: ACME, slug: ACME }
    steps:
      - name: step_a
        command: 'mkdir -p build && echo a > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
      - name: step_b
        command: 'mkdir -p build && echo b > "build/$ARC_ITEM_SLUG_FILE.csv"'
        produces: ["build/{{slug}}.csv"]
"#,
    )]);
    let (code, _stdout, stderr) = run(dir_file.path());
    assert_ne!(code, Some(0), "same-item file collision must fail");
    assert!(
        stderr.contains("both write") && stderr.contains("step_a") && stderr.contains("step_b"),
        "expected same-item collision message, got:\n{stderr}"
    );
    assert!(!dir_file.path().join("build/ACME.csv").exists());

    // Two different inner steps of the SAME item writing the same DuckDB table must be refused.
    let dir_table = folder(&[
        ("src.csv", "txt\nhello\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT txt FROM read_csv('src.csv');",
        ),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: ACME, slug: ACME }
    steps:
      - name: tbl_a
        op: convert_charset@1
        with:
          input: raw
          output: "out_{{ticker}}"
          column: txt
          from: utf-8
          to: utf-8
      - name: tbl_b
        op: convert_charset@1
        with:
          input: raw
          output: "out_{{slug}}"
          column: txt
          from: utf-8
          to: utf-8
"#,
        ),
    ]);
    let (code, _stdout, stderr) = run(dir_table.path());
    assert_ne!(code, Some(0), "same-item table collision must fail");
    assert!(
        stderr.contains("both write table") && stderr.contains("tbl_a") && stderr.contains("tbl_b"),
        "expected same-item table collision message, got:\n{stderr}"
    );

    // Legitimate file write inside a directory declared by another step of the same item succeeds.
    let dir_ok = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_dir
        command: 'mkdir -p "build/$ARC_ITEM_TICKER_FILE" && echo a > "build/$ARC_ITEM_TICKER_FILE/a.txt"'
        produces: ["build/{{ticker}}/"]
      - name: add_file
        command: 'echo b > "build/$ARC_ITEM_TICKER_FILE/b.txt"'
        produces: ["build/{{ticker}}/b.txt"]
"#,
    )]);
    let (code, stdout, stderr) = run(dir_ok.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir_ok.path().join("build/ACME/a.txt").is_file());
    assert!(dir_ok.path().join("build/ACME/b.txt").is_file());
}

#[test]
fn http_fetch_implicit_arcmeta_sidecar_collides_with_sibling_item_and_outside_step() {
    let site = companies_site();
    site.pages("/A.arcmeta", &[(200, "x")]);
    site.pages("/A", &[(200, "y")]);

    // Sibling item collision: item `A` writes `build/A.arcmeta` sidecar, colliding with item `A.arcmeta`.
    let dir_sib = folder(&[(
        "arcform.yaml",
        &format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_all
    for_each: {{ values: [A.arcmeta, A], key: name }}
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{name}}}}"
          out: "build/{{{{name}}}}"
"#,
            site.url
        ),
    )]);
    let (code, _stdout, stderr) = run(dir_sib.path());
    assert_ne!(
        code,
        Some(0),
        "sidecar collision with sibling item must fail"
    );
    assert!(
        stderr.contains("A.arcmeta"),
        "error should name colliding sidecar, got:\n{stderr}"
    );
    assert!(
        site.asked().is_empty(),
        "collision must stop before item 1 fetches"
    );

    // Outside step collision: outside step writes `build/A.arcmeta`, colliding with `http_fetch` `build/A`.
    let dir_out = folder(&[(
        "arcform.yaml",
        &format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: outside
    command: 'mkdir -p build && echo external > build/A.arcmeta'
    produces: ["build/A.arcmeta"]
  - name: fetch_all
    for_each: {{ values: [A], key: name }}
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{name}}}}"
          out: "build/{{{{name}}}}"
"#,
            site.url
        ),
    )]);
    let (code, _stdout, stderr) = run(dir_out.path());
    assert_ne!(
        code,
        Some(0),
        "sidecar collision with outside step must fail"
    );
    assert!(
        stderr.contains("outside") && stderr.contains("A.arcmeta"),
        "error should name outside step and sidecar, got:\n{stderr}"
    );
    assert!(site.asked().is_empty());
}

#[test]
fn untouched_preexisting_file_and_preexisting_dir_survive_item_removal() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [A, B], key: ticker }
    steps:
      - name: maybe_write
        command: |
          mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE"
          if [ "$ARC_ITEM_TICKER" = "A" ]; then
            echo "arc-a" > "build/A.csv"
          fi
          echo "arc-$ARC_ITEM_TICKER" > "build/dir_$ARC_ITEM_TICKER_FILE/arc_data.csv"
        produces: ["build/{{ticker}}.csv", "build/dir_{{ticker}}/"]
"#,
    )]);
    std::fs::create_dir_all(dir.path().join("build/dir_B")).unwrap();
    std::fs::write(dir.path().join("build/B.csv"), "hand-placed-b\n").unwrap();
    std::fs::write(dir.path().join("build/dir_B/user_keep.txt"), "keep-me\n").unwrap();

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/dir_B/arc_data.csv").is_file());

    // Run 2 keeps B active: ownership of `build/dir_B/arc_data.csv` must persist across
    // repeated successful runs without adopting `user_keep.txt`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/dir_B/arc_data.csv").is_file());

    // Remove item B on Run 3: untouched `build/B.csv` and pre-existing `build/dir_B/user_keep.txt`
    // must survive, while arc's `build/dir_B/arc_data.csv` is still cleaned up.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [A], key: ticker }
    steps:
      - name: maybe_write
        command: |
          mkdir -p "build/dir_$ARC_ITEM_TICKER_FILE"
          if [ "$ARC_ITEM_TICKER" = "A" ]; then
            echo "arc-a" > "build/A.csv"
          fi
          echo "arc-$ARC_ITEM_TICKER" > "build/dir_$ARC_ITEM_TICKER_FILE/arc_data.csv"
        produces: ["build/{{ticker}}.csv", "build/dir_{{ticker}}/"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/B.csv")).unwrap(),
        "hand-placed-b\n",
        "untouched pre-existing file must survive item removal"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/dir_B/user_keep.txt")).unwrap(),
        "keep-me\n",
        "unrelated file in pre-existing directory must survive item removal"
    );
    assert!(
        !dir.path().join("build/dir_B/arc_data.csv").exists(),
        "file newly created by arc inside pre-existing directory should be cleaned up"
    );
}

#[test]
fn user_replaced_output_file_is_preserved_on_removal_while_arc_rewritten_file_is_cleaned() {
    let manifest_for = |values: &str, version: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: write_item
        command: 'mkdir -p build && echo "{version}-$ARC_ITEM_TICKER" > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{{{ticker}}}}.csv"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("A, B", "v1"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");

    // User replaces both A.csv and B.csv between runs.
    std::fs::write(dir.path().join("build/A.csv"), "user-replaced-a\n").unwrap();
    std::fs::write(dir.path().join("build/B.csv"), "user-replaced-b\n").unwrap();

    // Run 2 removes B (must refuse to delete user-replaced B.csv!) while rewriting A with v2.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("A", "v2")).unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "removing item whose file was replaced by user must fail cleanup"
    );
    assert!(
        stderr.contains("build/B.csv") && stderr.contains("has changed"),
        "expected changed-file refusal, got:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/B.csv")).unwrap(),
        "user-replaced-b\n",
        "user-replaced B.csv must not be deleted"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/A.csv")).unwrap(),
        "v2-A\n"
    );

    // User deletes B.csv themselves, and Run 3 replaces A with C: A.csv (rewritten by arc in
    // Run 2) MUST be cleaned up cleanly!
    std::fs::remove_file(dir.path().join("build/B.csv")).unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("C", "v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/A.csv").exists(),
        "file rewritten by arc in Run 2 must be cleaned up when item A leaves"
    );
}

#[test]
fn filled_fresh_and_modified_after_preconditions_cannot_escape_protocol_root() {
    let outer = tempfile::tempdir().unwrap();
    let proto = outer.path().join("proto");
    let external = outer.path().join("outside");
    std::fs::create_dir_all(&proto).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(external.join("ACME.csv"), "external\n").unwrap();
    std::fs::write(
        external.join("ACME.csv.arcmeta"),
        r#"{"url":"https://example.invalid/a","sha256":"0000"}"#,
    )
    .unwrap();

    // Lexical traversal in `fresh.path` must be refused before item 1 and leave external sidecar intact.
    std::fs::write(
        proto.join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: write_item
        command: 'mkdir -p build && echo ok > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
        preconditions:
          - fresh:
              path: "../outside/{{ticker}}.csv"
"#,
    )
    .unwrap();
    let (code, _stdout, stderr) = run(&proto);
    assert_ne!(code, Some(0), "escaping fresh precondition must be refused");
    assert!(
        stderr.contains("leaves the Protocol's folder"),
        "expected folder-escape error, got:\n{stderr}"
    );
    assert!(
        external.join("ACME.csv.arcmeta").is_file(),
        "external .arcmeta sidecar must never be discarded"
    );

    // Lexical traversal in `modified_after.path` must also be refused.
    std::fs::write(
        proto.join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: write_item
        command: 'mkdir -p build && echo ok > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
        preconditions:
          - modified_after:
              path: "../outside/{{ticker}}.csv"
              period: 24h
"#,
    )
    .unwrap();
    let (code, _stdout, stderr) = run(&proto);
    assert_ne!(
        code,
        Some(0),
        "escaping modified_after precondition must be refused"
    );
    assert!(stderr.contains("leaves the Protocol's folder"), "{stderr}");

    // Symlinked directory under `fresh.path` pointing outside the Protocol folder must be refused.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&external, proto.join("linked_ext")).unwrap();
        std::fs::write(
            proto.join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: write_item
        command: 'mkdir -p build && echo ok > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
        preconditions:
          - fresh:
              path: "linked_ext/{{ticker}}.csv"
"#,
        )
        .unwrap();
        let (code, _stdout, stderr) = run(&proto);
        assert_ne!(
            code,
            Some(0),
            "symlink-escaping fresh precondition must fail"
        );
        assert!(stderr.contains("leaves the Protocol's folder"), "{stderr}");
        assert!(external.join("ACME.csv.arcmeta").is_file());
    }
}

#[test]
fn second_list_precondition_gated_parquet_export_reruns_when_first_list_refreshes_asked_at() {
    let site = companies_site();
    site.pages("/ACME.csv", &[(200, "a\n1\n"), (200, "a\n1\n")]);
    let dir = folder(&[
        (
            "stable.sql",
            "CREATE OR REPLACE TABLE stable_copy AS SELECT ticker, outcome FROM fetch_all_items;",
        ),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_all
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
  - name: export_all
    for_each: {{ values: [snap], key: tag }}
    steps:
      - name: export_items
        op: parquet_export@1
        with:
          input: fetch_all_items
          dest: "build/{{{{tag}}}}.parquet"
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TAG_FILE.parquet"'
  - name: stable_reader
    sql: stable.sql
"#,
                site.url
            ),
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let snap_parquet = dir.path().join("build/snap.parquet");
    let snap_query = format!(
        "SELECT asked_at FROM read_parquet('{}')",
        snap_parquet.display()
    );
    let first_exported = rows(dir.path(), &snap_query);
    assert_eq!(first_exported.len(), 1);
    assert!(!first_exported[0][0].is_empty());

    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "export_items")["status"]["state"],
        "success",
        "precondition-gated exporter in second list must rerun when asked_at refreshes"
    );
    assert_eq!(
        entry(&log2, "stable_reader")["status"]["state"],
        "skipped",
        "stable-column reader must still skip"
    );
    let refreshed_items = rows(dir.path(), "SELECT asked_at FROM fetch_all_items");
    let second_exported = rows(dir.path(), &snap_query);
    assert_ne!(second_exported, first_exported);
    assert_eq!(second_exported, refreshed_items);
}

#[test]
fn precondition_gated_list_step_reruns_when_declared_input_directory_without_slash_changes() {
    let dir = folder(&[
        ("inputs/parts/p1.txt", "v1\n"),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
inputs:
  parts:
    path: inputs/parts
    kind: directory
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: build_it
        command: 'mkdir -p build && cat inputs/parts/p1.txt > "build/$ARC_ITEM_TICKER_FILE.txt"'
        depends_on: [inputs/parts]
        produces: ["build/{{ticker}}.txt"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_TICKER_FILE.txt"'
"#,
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.txt")).unwrap(),
        "v1\n"
    );

    // Run 2 unchanged: skips.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "build_it")["status"]["state"],
        "skipped"
    );

    // Modify file inside declared input directory `inputs/parts` (referenced without trailing `/`).
    std::fs::write(dir.path().join("inputs/parts/p1.txt"), "v2\n").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "build_it")["status"]["state"],
        "success"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/ACME.txt")).unwrap(),
        "v2\n"
    );
}

#[test]
fn reordering_list_columns_invalidates_items_hash_and_rebuilds_downstream_select_star() {
    let dir = folder(&[
        (
            "copy.sql",
            "CREATE OR REPLACE TABLE copy_items AS SELECT * FROM items_items;",
        ),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: A, alpha: 1, beta: 2 }
    steps:
      - name: touch_it
        command: 'mkdir -p build && echo ok > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{ticker}}.txt"]
  - name: copy_step
    sql: copy.sql
"#,
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let cols1 = rows(dir.path(), "SELECT column_name FROM (DESCRIBE copy_items)");
    assert_eq!(cols1[0][0], "ticker");
    assert_eq!(cols1[1][0], "alpha");
    assert_eq!(cols1[2][0], "beta");

    // Reorder `alpha` and `beta` while keeping the same values.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: A, beta: 2, alpha: 1 }
    steps:
      - name: touch_it
        command: 'mkdir -p build && echo ok > "build/$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/{{ticker}}.txt"]
  - name: copy_step
    sql: copy.sql
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "copy_step")["status"]["state"],
        "success",
        "reordering list columns must rebuild downstream SELECT *"
    );
    let cols2 = rows(dir.path(), "SELECT column_name FROM (DESCRIBE copy_items)");
    assert_eq!(cols2[0][0], "ticker");
    assert_eq!(cols2[1][0], "beta");
    assert_eq!(cols2[2][0], "alpha");
}

#[test]
fn all_not_found_restores_overwritten_duckdb_table_and_preserves_exact_state_timestamps() {
    let site = companies_site();
    site.pages("/A.csv", &[(200, "x\n1\n"), (404, "gone")]);
    let dir = folder(&[
        ("in_A.csv", "txt\nv1\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw_a AS SELECT txt FROM read_csv('in_A.csv');",
        ),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: {{ values: [A], key: ticker, not_found: [404] }}
    steps:
      - name: clean_tbl
        op: convert_charset@1
        with:
          input: raw_a
          output: "clean_{{{{ticker}}}}"
          column: txt
          from: utf-8
          to: utf-8
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/{{{{ticker}}}}.csv"
      - name: tail_step
        command: 'echo ok > "build/tail_$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/tail_{{{{ticker}}}}.txt"]
"#,
                site.url
            ),
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT txt FROM clean_A"),
        vec![vec!["v1"]]
    );
    let before_state = rows(
        dir.path(),
        "SELECT step_name, sql_hash, last_success_sql_hash, CAST(last_run_at AS VARCHAR), status \
         FROM _arcform_state WHERE step_name != 'seed' ORDER BY step_name",
    );

    // Mutate input so `seed` updates `raw_a`, `clean_tbl` overwrites `clean_A` with `v2`
    // before `fetch` returns 404.
    std::fs::write(dir.path().join("in_A.csv"), "txt\nv2\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "all_not_found run 2 must fail: {stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT txt FROM clean_A"),
        vec![vec!["v1"]],
        "all_not_found must roll back per-item DuckDB table overwritten by earlier step"
    );
    let after_state = rows(
        dir.path(),
        "SELECT step_name, sql_hash, last_success_sql_hash, CAST(last_run_at AS VARCHAR), status \
         FROM _arcform_state WHERE step_name != 'seed' ORDER BY step_name",
    );
    assert_eq!(
        after_state, before_state,
        "all_not_found rollback must preserve exact _arcform_state rows and last_run_at"
    );
}

#[test]
fn filled_operator_table_read_of_own_items_table_is_refused_before_first_item() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: ACME, source: main.items_items }
    steps:
      - name: export_self
        op: parquet_export@1
        with:
          input: "{{source}}"
          dest: "build/{{ticker}}.parquet"
"#,
    )]);
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "filled operator read of enclosing items table must fail"
    );
    assert!(
        stderr.contains("own items table") && stderr.contains("items_items"),
        "expected own-items-table refusal, got:\n{stderr}"
    );
}

#[test]
fn moved_secret_output_that_also_returns_not_found_removes_old_secret_file() {
    let site = companies_site();
    site.pages("/A.csv", &[(200, "x\n1\n"), (200, "x\n2\n")]);
    site.pages("/B.csv", &[(200, "x\n1\n"), (404, "gone")]);
    let secret = "tok-moved-nf-9876";
    let yaml_for = |subdir: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: ticker
      not_found: [404]
      values:
        - {{ ticker: A, tok: "{secret}" }}
        - {{ ticker: B, tok: "{secret}" }}
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/{subdir}/{{{{ticker}}}}_{{{{tok}}}}.csv"
"#,
            site.url
        )
    };
    let dir = folder(&[
        (".env", &format!("TEST_MOVED_SECRET={secret}\n")),
        ("arcform.yaml", &yaml_for("v1")),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let old_b = dir.path().join(format!("build/v1/B_{secret}.csv"));
    let old_b_meta = dir.path().join(format!("build/v1/B_{secret}.csv.arcmeta"));
    assert!(old_b.is_file());
    assert!(old_b_meta.is_file());

    // Run 2 moves output path from v1 -> v2 while B returns 404 (`not_found`).
    std::fs::write(dir.path().join("arcform.yaml"), yaml_for("v2")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !old_b.exists(),
        "moved + not_found secret file must be deleted"
    );
    assert!(
        !old_b_meta.exists(),
        "moved + not_found secret sidecar must be deleted"
    );
}

#[test]
fn command_declaring_both_bare_table_and_unchanged_file_advances_summary_and_rebuilds_downstream() {
    let dir = folder(&[
        (
            "down.sql",
            "CREATE OR REPLACE TABLE final_t AS SELECT v FROM clean_a;",
        ),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [a], key: part }
    steps:
      - name: build_both
        command: 'mkdir -p build && echo "constant" > "build/$ARC_ITEM_PART_FILE.done"'
        produces: ["clean_{{part}}", "build/{{part}}.done"]
  - name: downstream
    sql: down.sql
"#,
        ),
    ]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch("CREATE OR REPLACE TABLE clean_a AS SELECT 'v1' AS v;")
            .unwrap();
    }
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT v FROM final_t"), vec![vec!["v1"]]);

    // Update bare table `clean_a` while `build/a.done` stays byte-identical on Run 2.
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch("CREATE OR REPLACE TABLE clean_a AS SELECT 'v2' AS v;")
            .unwrap();
    }
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "downstream")["status"]["state"],
        "success",
        "downstream SQL must rebuild when bare table changes even if sibling file is unchanged"
    );
    assert_eq!(rows(dir.path(), "SELECT v FROM final_t"), vec![vec!["v2"]]);
}

#[test]
fn quoted_list_source_table_blocks_templated_overwrite() {
    let dir = folder(&[
        ("src.csv", "txt\nhello\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE listed AS SELECT 'listed' AS dst;\n\
             CREATE OR REPLACE TABLE raw AS SELECT txt FROM read_csv('src.csv');",
        ),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: { table: '"listed"', key: dst }
    steps:
      - name: overwrite_it
        op: convert_charset@1
        with:
          input: raw
          output: "{{dst}}"
          column: txt
          from: utf-8
          to: utf-8
"#,
        ),
    ]);
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "quoted source table '\"listed\"' must block templated write to `listed`"
    );
    assert!(
        stderr.contains("source table"),
        "expected source-table collision refusal, got:\n{stderr}"
    );
}

#[test]
fn a_pinned_item_keeps_when_it_was_last_asked_while_a_304_moves_it() {
    let site = companies_site();
    let payload = format!("ticker,v\nACME,{}\n", site.url);
    let digest = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(payload.as_bytes());
        format!("{:x}", h.finalize())
    };
    site.pages("/ACME.csv", &[(200, &payload)]);
    site.pages("/COND.csv", &[(200, "ticker,v\nCOND,1\n"), (304, "")]);
    let dir = folder(&[
        (
            "pin_all.sql",
            "CREATE OR REPLACE TABLE pin_all AS SELECT * FROM pinned_items;",
        ),
        (
            "pin_stable.sql",
            "CREATE OR REPLACE TABLE pin_stable AS SELECT ticker, outcome FROM pinned_items;",
        ),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
steps:
  - name: pinned
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: fetch_pin
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/pin_{{{{ticker}}}}.csv"
          sha256: "{digest}"
  - name: pin_all_reader
    sql: pin_all.sql
  - name: pin_stable_reader
    sql: pin_stable.sql
  - name: conditional
    for_each: {{ values: [COND], key: ticker }}
    steps:
      - name: fetch_cond
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/cond_{{{{ticker}}}}.csv"
"#,
                site.url, site.url
            ),
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT asked_at IS NOT NULL FROM pinned_items"),
        vec![vec!["true"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT asked_at IS NOT NULL FROM pin_all"),
        vec![vec!["true"]]
    );
    let _ = site.asked();
    let pinned_at = rows(dir.path(), "SELECT asked_at FROM pinned_items");
    let conditional_at = rows(dir.path(), "SELECT asked_at FROM conditional_items");
    std::thread::sleep(std::time::Duration::from_millis(1100));

    // Run 2: the pinned bytes are on disk, so the server isn't asked, `asked_at` still says
    // when it last was, and neither reader has anything to do.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let asked_paths = site.asked();
    assert!(
        !asked_paths.iter().any(|p| p == "/ACME.csv"),
        "pinned local hit must not contact server: {asked_paths:?}"
    );
    assert!(
        asked_paths.iter().any(|p| p == "/COND.csv"),
        "conditional fetch must contact server: {asked_paths:?}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT asked_at FROM pinned_items"),
        pinned_at
    );
    let log2 = log(dir.path());
    for reader in ["pin_all_reader", "pin_stable_reader"] {
        assert_eq!(entry(&log2, reader)["status"]["state"], "skipped");
    }
    assert_ne!(
        rows(dir.path(), "SELECT asked_at FROM conditional_items"),
        conditional_at,
        "304 revalidation must record asked_at"
    );
}

#[test]
fn inner_step_named_list_outputs_with_item_matching_block_name_stays_disjoint() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: write_co
        command: 'mkdir -p build && echo co > "build/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/{{ticker}}.csv"]
  - name: second
    for_each: { values: [companies], key: key_name }
    steps:
      - name: list_outputs
        command: 'mkdir -p build && echo meta > "build/second_$ARC_ITEM_KEY_NAME_FILE.txt"'
        produces: ["build/second_{{key_name}}.txt"]
"#,
    )]);
    // Run twice to verify `companies`'s `:list_outputs:companies` row stays valid JSON
    // and never collides with `list_outputs:companies` per-item state!
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
}

#[cfg(unix)]
#[test]
fn unreadable_secret_output_folder_retains_marker_and_cleans_after_permissions_restored() {
    use std::os::unix::fs::PermissionsExt;

    let secret = "tok-unreadable-5544";
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: ticker
      values: [{values}]
    steps:
      - name: write_it
        command: 'mkdir -p build/out && echo ok > "build/out/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/out/{{{{ticker}}}}.csv"]
"#
        )
    };
    let dir = folder(&[
        (".env", &format!("TEST_PERM_SECRET={secret}\n")),
        ("arcform.yaml", &manifest_for(&format!("A, \"{secret}\""))),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let secret_file = dir.path().join(format!("build/out/{secret}.csv"));
    assert!(secret_file.is_file());

    // Remove read/exec permission on `build/out` while removing the secret item.
    let out_dir = dir.path().join("build/out");
    std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: ticker
      values: [A]
    steps:
      - name: write_it
        command: 'mkdir -p build/keep && echo ok > "build/keep/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/keep/{{ticker}}.csv"]
      - name: touch_out_root
        command: 'true'
        produces: ["build/out/{{ticker}}.unused"]
"#,
    )
    .unwrap();
    let (code2, _stdout2, _stderr2) = run(dir.path());
    // Always restore permissions before asserting so tempdir cleanup succeeds even on failure.
    std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(
        code2,
        Some(0),
        "cleanup over unreadable secret output folder must fail instead of dropping marker"
    );
    assert!(
        secret_file.is_file(),
        "secret file should still be on disk after failed traversal"
    );

    // Run 3 with permissions restored must still know the retained hash marker and delete it!
    let (code3, stdout3, stderr3) = run(dir.path());
    assert_eq!(
        code3,
        Some(0),
        "run 3 failed after permissions restored: stdout:\n{stdout3}\nstderr:\n{stderr3}"
    );
    assert!(
        !secret_file.exists(),
        "retained secret hash marker must remove stale secret file once folder is readable again"
    );
}

#[test]
fn cross_item_directory_and_child_file_overlap_is_refused_in_both_orders() {
    // Order 1 (dir first): item A declares folder `build/out/`, item B declares `build/out/b.txt`.
    let dir1 = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: A, dir: out, file_dir: a_only }
        - { id: B, dir: b_only, file_dir: out }
    steps:
      - name: make_dir
        command: 'true'
        produces: ["build/{{dir}}/"]
      - name: make_file
        command: 'true'
        produces: ["build/{{file_dir}}/item.txt"]
"#,
    )]);
    let (code, _stdout, stderr) = run(dir1.path());
    assert_ne!(
        code,
        Some(0),
        "cross-item dir/child overlap (dir first) must be refused"
    );
    assert!(stderr.contains("both write"), "{stderr}");

    // Order 2 (file first): item A declares `build/out/item.txt`, item B declares folder `build/out/`.
    let dir2 = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: A, file_dir: out, dir: a_only }
        - { id: B, file_dir: b_only, dir: out }
    steps:
      - name: make_file
        command: 'true'
        produces: ["build/{{file_dir}}/item.txt"]
      - name: make_dir
        command: 'true'
        produces: ["build/{{dir}}/"]
"#,
    )]);
    let (code, _stdout, stderr) = run(dir2.path());
    assert_ne!(
        code,
        Some(0),
        "cross-item dir/child overlap (file first) must be refused"
    );
    assert!(stderr.contains("both write"), "{stderr}");
}

#[test]
fn all_not_found_leaves_untouched_table_constraints_intact() {
    let site = companies_site();
    site.pages("/a.csv", &[(404, "gone")]);
    let dir = folder(&[(
        "arcform.yaml",
        &format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [a], key: part, not_found: [404] }}
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{part}}}}.csv"
          out: "build/{{{{part}}}}.csv"
      - name: write_tbl
        command: 'true'
        produces: ["clean_{{{{part}}}}"]
"#,
            site.url
        ),
    )]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch(
            "CREATE TABLE clean_a (id INTEGER PRIMARY KEY, label VARCHAR NOT NULL);
             INSERT INTO clean_a VALUES (1, 'orig');",
        )
        .unwrap();
    }
    let before_constraints = rows(
        dir.path(),
        "SELECT constraint_type, constraint_text FROM duckdb_constraints() \
         WHERE table_name = 'clean_a' ORDER BY constraint_index",
    );
    assert!(!before_constraints.is_empty());

    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "all_not_found must fail");
    let after_constraints = rows(
        dir.path(),
        "SELECT constraint_type, constraint_text FROM duckdb_constraints() \
         WHERE table_name = 'clean_a' ORDER BY constraint_index",
    );
    assert_eq!(
        after_constraints, before_constraints,
        "all_not_found must not strip PRIMARY KEY / NOT NULL constraints from untouched table"
    );
}

#[test]
fn moved_child_file_inside_preexisting_unowned_dir_is_cleaned_up() {
    let dir = folder(&[
        ("build/shared/user_keep.txt", "keep\n"),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: A, out_dir: shared, kind: file }
    steps:
      - name: write_child
        command: 'mkdir -p "build/$ARC_ITEM_OUT_DIR_FILE" && echo v1 > "build/$ARC_ITEM_OUT_DIR_FILE/a.csv"'
        produces: ["build/{{out_dir}}/a.csv"]
"#,
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/shared/a.csv").is_file());
    assert!(dir.path().join("build/shared/user_keep.txt").is_file());

    // Run 2: item A moves its file out of `build/shared/` to `build/other/a.csv`, while
    // item B declares the pre-existing unowned directory `build/shared/` and writes
    // `b.csv` inside it. Item B's unowned directory must NOT mask cleanup of item A's
    // moved `build/shared/a.csv`, while `build/shared/`, `user_keep.txt`, and `b.csv`
    // all survive.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: A, out_dir: other, extra_dir: a_dir }
        - { id: B, out_dir: b_out, extra_dir: shared }
    steps:
      - name: write_child
        command: 'mkdir -p "build/$ARC_ITEM_OUT_DIR_FILE" && echo v2 > "build/$ARC_ITEM_OUT_DIR_FILE/a.csv"'
        produces: ["build/{{out_dir}}/a.csv"]
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_EXTRA_DIR_FILE" && echo b > "build/$ARC_ITEM_EXTRA_DIR_FILE/b.csv"'
        produces: ["build/{{extra_dir}}/"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/shared/a.csv").exists(),
        "moved child file inside pre-existing unowned dir must not be masked by another item's unowned dir declaration"
    );
    assert!(dir.path().join("build/other/a.csv").is_file());
    assert!(dir.path().join("build/shared/b.csv").is_file());
    assert!(
        dir.path().join("build/shared/user_keep.txt").is_file(),
        "unrelated pre-existing file must stay untouched"
    );
}

#[test]
fn secret_child_file_in_preexisting_unowned_dir_survives_skip_and_cleans_on_drop() {
    let secret = "tok-preexist-dir-7744";
    let dir_rel = format!("build/dir_{secret}");
    let dir = folder(&[
        (".env", &format!("TEST_DIR_SECRET={secret}\n")),
        (&format!("{dir_rel}/keep.txt"), "keep\n"),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: id
      values:
        - {{ id: A, tok: "{secret}" }}
    steps:
      - name: write_secret_child
        command: 'echo data > "build/dir_$ARC_ITEM_TOK_FILE/a.csv"'
        produces: ["build/dir_{{{{tok}}}}/"]
        preconditions:
          - command: 'test -f "build/dir_$ARC_ITEM_TOK_FILE/a.csv"'
"#
            ),
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let child = dir.path().join(format!("{dir_rel}/a.csv"));
    let keep = dir.path().join(format!("{dir_rel}/keep.txt"));
    assert!(child.is_file());
    assert!(keep.is_file());

    // Run 2: step skips via precondition (`a.csv` already exists). Prior ownership of the
    // secret-bearing child file must carry forward across the skip.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(child.is_file());

    // Run 3: drop item A. `a.csv` must be deleted while `keep.txt` and the pre-existing
    // folder remain intact.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: B, tok: "other" }
    steps:
      - name: write_secret_child
        command: 'mkdir -p "build/dir_$ARC_ITEM_TOK_FILE" && echo data > "build/dir_$ARC_ITEM_TOK_FILE/b.csv"'
        produces: ["build/dir_{{tok}}/"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !child.exists(),
        "secret child file in pre-existing unowned dir must be deleted when item drops"
    );
    assert!(
        keep.is_file(),
        "unrelated user file in pre-existing unowned dir must survive"
    );
}

#[test]
fn renamed_item_key_keeps_directory_ownership_and_dirty_checks() {
    // Case 1: rename key `FB` -> `META` keeping the same output folder `build/meta/`,
    // even when Run 2 skips via precondition, then drop `META` on Run 3 -> `build/meta/`
    // must be completely deleted.
    let manifest = |key: &str, slug: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - {{ id: "{key}", slug: "{slug}" }}
    steps:
      - name: write_bundle
        command: 'mkdir -p "build/$ARC_ITEM_SLUG_FILE" && echo p1 > "build/$ARC_ITEM_SLUG_FILE/part1.csv" && echo p2 > "build/$ARC_ITEM_SLUG_FILE/part2.csv"'
        produces: ["build/{{{{slug}}}}/"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_SLUG_FILE/part1.csv"'
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest("FB", "meta"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/meta/part1.csv").is_file());
    assert!(dir.path().join("build/meta/part2.csv").is_file());

    // Run 2: rename key FB -> META (same folder `build/meta/`); precondition skips!
    std::fs::write(dir.path().join("arcform.yaml"), manifest("META", "meta")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 3: drop META (replace with OTHER in `build/other/`). `build/meta/` must be gone.
    std::fs::write(dir.path().join("arcform.yaml"), manifest("OTHER", "other")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/meta").exists(),
        "renamed key's owned directory must be removed when the renamed key leaves"
    );

    // Case 2: user drops a file into `build/meta/` before the key rename `FB` -> `META`.
    // Run 2 rewrites `part1.csv`, Run 3 drops `META` -> cleanup must refuse and keep user file!
    let manifest_rewrite = |key: &str, slug: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - {{ id: "{key}", slug: "{slug}" }}
    steps:
      - name: write_bundle
        command: 'mkdir -p "build/$ARC_ITEM_SLUG_FILE" && echo "$ARC_ITEM_ID" > "build/$ARC_ITEM_SLUG_FILE/part1.csv"'
        produces: ["build/{{{{slug}}}}/"]
"#
        )
    };
    let dir2 = folder(&[("arcform.yaml", &manifest_rewrite("FB", "meta"))]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "case 2 run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::write(dir2.path().join("build/meta/user.txt"), "keep me\n").unwrap();

    std::fs::write(
        dir2.path().join("arcform.yaml"),
        manifest_rewrite("META", "meta"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "case 2 run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    std::fs::write(
        dir2.path().join("arcform.yaml"),
        manifest_rewrite("OTHER", "other"),
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir2.path());
    assert_ne!(
        code,
        Some(0),
        "dropping a renamed key whose folder gained a user file before rename must refuse cleanup"
    );
    assert!(
        dir2.path().join("build/meta/user.txt").is_file(),
        "user file must be preserved when cleanup refuses: {stderr}"
    );
}

#[test]
fn a_moved_asked_at_survives_a_failed_middle_run_and_a_failed_intermediate_step() {
    // Each part moves `asked_at` on Run 2, which asks the source again, and stops before
    // `pin_all_reader`. Run 3 has a period, so it asks nothing and moves nothing itself, and
    // `pin_all_reader` must still rebuild for what Run 2 moved.
    const PERIOD: &str = r#"
        preconditions:
          - modified_after: { path: "build/pin_{{ticker}}.csv", period: 12h }"#;
    let wait = || std::thread::sleep(std::time::Duration::from_millis(1100));

    // Part A: an unrelated step `gate` fails on Run 2.
    let site = companies_site();
    let payload = "ticker,v\nACME,1\n";
    site.pages("/ACME.csv", &[(200, payload)]);
    let manifest_a = |period: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: pinned
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: fetch_pin
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/pin_{{{{ticker}}}}.csv"{period}
  - name: gate
    sql: gate.sql
  - name: pin_all_reader
    sql: pin_all.sql
  - name: pin_stable_reader
    sql: pin_stable.sql
"#,
            site.url
        )
    };
    let dir = folder(&[
        (
            "gate.sql",
            "CREATE OR REPLACE TABLE gate AS SELECT 1 AS ok;",
        ),
        (
            "pin_all.sql",
            "CREATE OR REPLACE TABLE pin_all AS SELECT * FROM pinned_items;",
        ),
        (
            "pin_stable.sql",
            "CREATE OR REPLACE TABLE pin_stable AS SELECT ticker, outcome FROM pinned_items;",
        ),
        ("arcform.yaml", &manifest_a("")),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT asked_at IS NOT NULL FROM pin_all"),
        vec![vec!["true"]]
    );

    // Run 2: `pinned` asks again, then `gate` fails so `pin_all_reader` never runs.
    let first = rows(dir.path(), "SELECT asked_at FROM pin_all");
    wait();
    std::fs::write(
        dir.path().join("gate.sql"),
        "SELECT * FROM no_such_table_for_gate;",
    )
    .unwrap();
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "part A run 2 must fail at gate");
    assert_eq!(
        rows(dir.path(), "SELECT asked_at FROM pin_all"),
        first,
        "pin_all did not run on failed run 2"
    );
    let second = rows(dir.path(), "SELECT asked_at FROM pinned_items");
    assert_ne!(second, first);
    std::fs::write(dir.path().join("arcform.yaml"), manifest_a(PERIOD)).unwrap();
    site.asked();

    // Run 3: restore `gate`. `pin_all_reader` (which does NOT depend on `gate`) must still
    // rebuild because `pinned`'s `asked_at` changed after `pin_all_reader` last ran, while
    // `pin_stable_reader` skips.
    std::fs::write(
        dir.path().join("gate.sql"),
        "CREATE OR REPLACE TABLE gate AS SELECT 1 AS ok;",
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log3 = log(dir.path());
    assert_eq!(entry(&log3, "pin_all_reader")["status"]["state"], "success");
    assert_eq!(
        entry(&log3, "pin_stable_reader")["status"]["state"],
        "skipped"
    );
    assert_eq!(
        rows(dir.path(), "SELECT asked_at FROM pin_all"),
        second,
        "pin_all must hold what run 2 recorded"
    );
    assert!(site.asked().is_empty());

    // Run 4: steady state — both downstream readers skip.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 4: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log4 = log(dir.path());
    assert_eq!(entry(&log4, "pin_all_reader")["status"]["state"], "skipped");
    assert_eq!(
        entry(&log4, "pin_stable_reader")["status"]["state"],
        "skipped"
    );

    // Part B: `pinned` itself fails on Run 2, after its fetch has asked again.
    let site2 = companies_site();
    let payload2 = "ticker,v\nBETA,1\n";
    site2.pages("/BETA.csv", &[(200, payload2)]);
    let manifest_b = |inner_cmd: &str, period: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: pinned
    for_each: {{ values: [BETA], key: ticker }}
    steps:
      - name: fetch_pin
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/pin_{{{{ticker}}}}.csv"{period}
      - name: post
        command: '{inner_cmd}'
        produces: ["build/post_{{{{ticker}}}}.txt"]
  - name: pin_all_reader
    sql: pin_all.sql
  - name: pin_stable_reader
    sql: pin_stable.sql
"#,
            site2.url
        )
    };
    let dir2 = folder(&[
        (
            "pin_all.sql",
            "CREATE OR REPLACE TABLE pin_all AS SELECT * FROM pinned_items;",
        ),
        (
            "pin_stable.sql",
            "CREATE OR REPLACE TABLE pin_stable AS SELECT ticker, outcome FROM pinned_items;",
        ),
        (
            "arcform.yaml",
            &manifest_b(r#"echo ok > "build/post_$ARC_ITEM_TICKER_FILE.txt""#, ""),
        ),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        rows(dir2.path(), "SELECT asked_at IS NOT NULL FROM pin_all"),
        vec![vec!["true"]]
    );

    let first = rows(dir2.path(), "SELECT asked_at FROM pin_all");
    wait();

    // Run 2: `post` fails, so `pinned_items` is written but `pinned`'s state row isn't.
    std::fs::write(dir2.path().join("arcform.yaml"), manifest_b("exit 1", "")).unwrap();
    let (code, _stdout, _stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "part B run 2 must fail inside pinned");

    let second = rows(dir2.path(), "SELECT asked_at FROM pinned_items");
    assert_ne!(second, first);

    // Run 3: fix `post`.
    std::fs::write(
        dir2.path().join("arcform.yaml"),
        manifest_b(
            r#"echo ok > "build/post_$ARC_ITEM_TICKER_FILE.txt""#,
            PERIOD,
        ),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log3 = log(dir2.path());
    assert_eq!(entry(&log3, "pin_all_reader")["status"]["state"], "success");
    assert_eq!(
        entry(&log3, "pin_stable_reader")["status"]["state"],
        "skipped"
    );
    assert_eq!(
        rows(dir2.path(), "SELECT asked_at FROM pin_all"),
        second,
        "pin_all must hold what run 2 recorded"
    );
}

#[test]
fn earlier_list_block_unowned_dir_does_not_mask_later_list_block_child_cleanup() {
    let dir = folder(&[
        ("build/shared/user_keep.txt", "keep\n"),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: first
    for_each:
      key: id
      values:
        - { id: F1, dir: first_only }
    steps:
      - name: write_first
        command: 'mkdir -p "build/$ARC_ITEM_DIR_FILE" && echo f1 > "build/$ARC_ITEM_DIR_FILE/f1.csv"'
        produces: ["build/{{dir}}/"]
  - name: second
    for_each:
      key: id
      values:
        - { id: A, out_dir: shared }
    steps:
      - name: write_second
        command: 'mkdir -p "build/$ARC_ITEM_OUT_DIR_FILE" && echo a1 > "build/$ARC_ITEM_OUT_DIR_FILE/a.csv"'
        produces: ["build/{{out_dir}}/a.csv"]
"#,
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/shared/a.csv").is_file());

    // Run 2: `first` newly declares the pre-existing unowned directory `build/shared/`
    // (writing `f1.csv`), while `second` moves item A out of `build/shared/a.csv` to
    // `build/other/a.csv`. `first`'s unowned dir must NOT mask `second`'s cleanup of
    // `build/shared/a.csv`, while `build/shared/`, `user_keep.txt`, and `f1.csv` survive.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: first
    for_each:
      key: id
      values:
        - { id: F1, dir: shared }
    steps:
      - name: write_first
        command: 'mkdir -p "build/$ARC_ITEM_DIR_FILE" && echo f1 > "build/$ARC_ITEM_DIR_FILE/f1.csv"'
        produces: ["build/{{dir}}/"]
  - name: second
    for_each:
      key: id
      values:
        - { id: A, out_dir: other }
    steps:
      - name: write_second
        command: 'mkdir -p "build/$ARC_ITEM_OUT_DIR_FILE" && echo a2 > "build/$ARC_ITEM_OUT_DIR_FILE/a.csv"'
        produces: ["build/{{out_dir}}/a.csv"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/shared/a.csv").exists(),
        "earlier list block's pre-existing unowned dir must not mask later block's child cleanup"
    );
    assert!(dir.path().join("build/other/a.csv").is_file());
    assert!(dir.path().join("build/shared/f1.csv").is_file());
    assert!(dir.path().join("build/shared/user_keep.txt").is_file());

    // Run 3: cross-block collision check must still refuse when `second` tries to write
    // inside `first`'s pre-existing unowned directory `build/shared/`.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: first
    for_each:
      key: id
      values:
        - { id: F1, dir: shared }
    steps:
      - name: write_first
        command: 'mkdir -p "build/$ARC_ITEM_DIR_FILE" && echo f1 > "build/$ARC_ITEM_DIR_FILE/f1.csv"'
        produces: ["build/{{dir}}/"]
  - name: second
    for_each:
      key: id
      values:
        - { id: A, out_dir: shared }
    steps:
      - name: write_second
        command: 'mkdir -p "build/$ARC_ITEM_OUT_DIR_FILE" && echo a3 > "build/$ARC_ITEM_OUT_DIR_FILE/a.csv"'
        produces: ["build/{{out_dir}}/a.csv"]
"#,
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "later list block overlapping earlier list block's unowned dir must still be refused"
    );
    assert!(stderr.contains("collides"), "{stderr}");
}

#[test]
fn renamed_item_key_in_preexisting_unowned_dir_preserves_plain_secret_and_dirty_children() {
    // Case 1 (plain pre-existing unowned dir): `build/meta/user_keep.txt` exists before
    // Run 1. Key FB writes `data.csv`. Run 2 renames FB -> META with precondition skip;
    // `data.csv` must survive Run 2, then be deleted on Run 3 when META drops while
    // `user_keep.txt` remains.
    let plain_manifest = |key: &str, slug: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - {{ id: "{key}", slug: "{slug}" }}
    steps:
      - name: write_data
        command: 'mkdir -p "build/$ARC_ITEM_SLUG_FILE" && echo v1 > "build/$ARC_ITEM_SLUG_FILE/data.csv"'
        produces: ["build/{{{{slug}}}}/"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_SLUG_FILE/data.csv"'
"#
        )
    };
    let dir = folder(&[
        ("build/meta/user_keep.txt", "keep\n"),
        ("arcform.yaml", &plain_manifest("FB", "meta")),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "plain run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir.path().join("build/meta/data.csv").is_file());

    std::fs::write(
        dir.path().join("arcform.yaml"),
        plain_manifest("META", "meta"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "plain run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        dir.path().join("build/meta/data.csv").is_file(),
        "renamed key in pre-existing unowned dir must keep its prior child file across skip"
    );
    assert!(dir.path().join("build/meta/user_keep.txt").is_file());

    std::fs::write(
        dir.path().join("arcform.yaml"),
        plain_manifest("OTHER", "other"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "plain run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !dir.path().join("build/meta/data.csv").exists(),
        "dropping renamed key must delete its transferred child file"
    );
    assert!(
        dir.path().join("build/meta/user_keep.txt").is_file(),
        "unrelated pre-existing file must survive"
    );

    // Case 2 (user-edited child file before rename): user modifies `data.csv` before
    // FB -> META rename; Run 3 drop must refuse cleanup and preserve the user edit.
    let dir_dirty = folder(&[
        ("build/meta/user_keep.txt", "keep\n"),
        ("arcform.yaml", &plain_manifest("FB", "meta")),
    ]);
    let (code, stdout, stderr) = run(dir_dirty.path());
    assert_eq!(
        code,
        Some(0),
        "dirty run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::write(dir_dirty.path().join("build/meta/data.csv"), "user edit\n").unwrap();

    std::fs::write(
        dir_dirty.path().join("arcform.yaml"),
        plain_manifest("META", "meta"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_dirty.path());
    assert_eq!(
        code,
        Some(0),
        "dirty run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir_dirty.path().join("build/meta/data.csv")).unwrap(),
        "user edit\n"
    );

    std::fs::write(
        dir_dirty.path().join("arcform.yaml"),
        plain_manifest("OTHER", "other"),
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir_dirty.path());
    assert_ne!(
        code,
        Some(0),
        "dropping renamed key with user-edited child file must refuse cleanup"
    );
    assert_eq!(
        std::fs::read_to_string(dir_dirty.path().join("build/meta/data.csv")).unwrap(),
        "user edit\n",
        "user-edited child file must be preserved: {stderr}"
    );

    // Case 3 (secret-bearing pre-existing unowned dir): secret folder name across rename.
    let secret = "tok-rename-unowned-4422";
    let secret_manifest = |key: &str, tok: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: id
      values:
        - {{ id: "{key}", tok: "{tok}" }}
    steps:
      - name: write_data
        command: 'mkdir -p "build/dir_$ARC_ITEM_TOK_FILE" && echo sec > "build/dir_$ARC_ITEM_TOK_FILE/data.csv"'
        produces: ["build/dir_{{{{tok}}}}/"]
        preconditions:
          - command: 'test -f "build/dir_$ARC_ITEM_TOK_FILE/data.csv"'
"#
        )
    };
    let dir_sec = folder(&[
        (".env", &format!("TEST_RENAME_SECRET={secret}\n")),
        (&format!("build/dir_{secret}/user_keep.txt"), "keep\n"),
        ("arcform.yaml", &secret_manifest("FB", secret)),
    ]);
    let (code, stdout, stderr) = run(dir_sec.path());
    assert_eq!(
        code,
        Some(0),
        "secret run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let sec_data = dir_sec.path().join(format!("build/dir_{secret}/data.csv"));
    let sec_keep = dir_sec
        .path()
        .join(format!("build/dir_{secret}/user_keep.txt"));
    assert!(sec_data.is_file());

    std::fs::write(
        dir_sec.path().join("arcform.yaml"),
        secret_manifest("META", secret),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_sec.path());
    assert_eq!(
        code,
        Some(0),
        "secret run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        sec_data.is_file(),
        "renamed key in secret pre-existing unowned dir must keep its child file across skip"
    );

    std::fs::write(
        dir_sec.path().join("arcform.yaml"),
        secret_manifest("OTHER", "other"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_sec.path());
    assert_eq!(
        code,
        Some(0),
        "secret run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !sec_data.exists(),
        "dropping renamed key must delete its transferred secret child file"
    );
    assert!(
        sec_keep.is_file(),
        "unrelated pre-existing file must survive"
    );
}

#[test]
fn output_reassignment_and_slug_swap_between_existing_keys_preserve_files_and_cleanup() {
    // Part A: pre-existing unowned dirs `build/a/` and `build/b/` with write-if-missing
    // command. Run 1 has {1: a, 2: b}. Run 2 has {2: a}: `build/a/data.csv` must survive
    // (transferred from dropped key 1 to surviving key 2) and `build/b/data.csv` must be
    // removed. Run 3 drops key 2: `build/a/data.csv` is gone and `user_keep.txt` remains.
    let manifest_for = |entries: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
{entries}
    steps:
      - name: write_data
        command: 'mkdir -p "build/$ARC_ITEM_SLUG_FILE" && [ -f "build/$ARC_ITEM_SLUG_FILE/data.csv" ] || echo "$ARC_ITEM_ID" > "build/$ARC_ITEM_SLUG_FILE/data.csv"'
        produces: ["build/{{{{slug}}}}/"]
"#
        )
    };
    let dir = folder(&[
        ("build/a/user_keep.txt", "keep a\n"),
        ("build/b/user_keep.txt", "keep b\n"),
        (
            "arcform.yaml",
            &manifest_for("        - { id: '1', slug: a }\n        - { id: '2', slug: b }"),
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir.path().join("build/a/data.csv").is_file());
    assert!(dir.path().join("build/b/data.csv").is_file());

    // Run 2: {2: a} (surviving key 2 takes over key 1's folder `build/a/`).
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("        - { id: '2', slug: a }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        dir.path().join("build/a/data.csv").is_file(),
        "build/a/data.csv must survive when existing key 2 takes over build/a/"
    );
    assert!(
        !dir.path().join("build/b/data.csv").exists(),
        "build/b/data.csv must be removed when no item declares build/b/"
    );
    assert!(dir.path().join("build/a/user_keep.txt").is_file());
    assert!(dir.path().join("build/b/user_keep.txt").is_file());

    // Run 3: drop key 2 -> `build/a/data.csv` removed, `user_keep.txt` remains.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("        - { id: '3', slug: c }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !dir.path().join("build/a/data.csv").exists(),
        "dropping key 2 must remove transferred build/a/data.csv"
    );
    assert!(dir.path().join("build/a/user_keep.txt").is_file());

    // Part B: slug swap between two surviving keys {1: a, 2: b} -> {1: b, 2: a} in
    // pre-existing unowned dirs -> both files survive and still clean up when dropped.
    let dir_swap = folder(&[
        ("build/a/user_keep.txt", "keep a\n"),
        ("build/b/user_keep.txt", "keep b\n"),
        (
            "arcform.yaml",
            &manifest_for("        - { id: '1', slug: a }\n        - { id: '2', slug: b }"),
        ),
    ]);
    let (code, stdout, stderr) = run(dir_swap.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::write(
        dir_swap.path().join("arcform.yaml"),
        manifest_for("        - { id: '1', slug: b }\n        - { id: '2', slug: a }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_swap.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        dir_swap.path().join("build/a/data.csv").is_file(),
        "slug swap must preserve build/a/data.csv"
    );
    assert!(
        dir_swap.path().join("build/b/data.csv").is_file(),
        "slug swap must preserve build/b/data.csv"
    );

    // Drop key 1 (now owning `build/b/`); `build/b/data.csv` removed while `build/a/data.csv` stays.
    std::fs::write(
        dir_swap.path().join("arcform.yaml"),
        manifest_for("        - { id: '2', slug: a }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_swap.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!dir_swap.path().join("build/b/data.csv").exists());
    assert!(dir_swap.path().join("build/a/data.csv").is_file());
    assert!(dir_swap.path().join("build/b/user_keep.txt").is_file());

    // Part C: slug swap with arc-created folders (no pre-existing dirs) preserves folder
    // ownership so later dropping removes the entire folder cleanly.
    let dir_owned = folder(&[(
        "arcform.yaml",
        &manifest_for("        - { id: '1', slug: a }\n        - { id: '2', slug: b }"),
    )]);
    let (code, stdout, stderr) = run(dir_owned.path());
    assert_eq!(
        code,
        Some(0),
        "part C run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::write(
        dir_owned.path().join("arcform.yaml"),
        manifest_for("        - { id: '1', slug: b }\n        - { id: '2', slug: a }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_owned.path());
    assert_eq!(
        code,
        Some(0),
        "part C run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir_owned.path().join("build/a/data.csv").is_file());
    assert!(dir_owned.path().join("build/b/data.csv").is_file());

    std::fs::write(
        dir_owned.path().join("arcform.yaml"),
        manifest_for("        - { id: '3', slug: c }"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_owned.path());
    assert_eq!(
        code,
        Some(0),
        "part C run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !dir_owned.path().join("build/a").exists() && !dir_owned.path().join("build/b").exists(),
        "dropping swapped arc-owned folders must remove them completely"
    );
}

#[test]
fn kind_swap_across_keys_does_not_adopt_user_dir_or_user_file_and_keeps_arcmeta_sibling_distinct() {
    // Part A (file -> dir kind swap): key 1 writes regular file `build/a`, user replaces
    // `build/a` with directory `build/a/user_keep.txt`, key 2 declares `produces: ["build/a/"]`
    // and writes `build/a/child.csv`, then key 2 is dropped -> `build/a/user_keep.txt` MUST
    // survive!
    let dir_f2d = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: '1', slug: a }
    steps:
      - name: write_file
        command: 'mkdir -p build && echo orig > "build/$ARC_ITEM_SLUG_FILE"'
        produces: ["build/{{slug}}"]
"#,
    )]);
    let (code, stdout, stderr) = run(dir_f2d.path());
    assert_eq!(
        code,
        Some(0),
        "f2d run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::remove_file(dir_f2d.path().join("build/a")).unwrap();
    std::fs::create_dir_all(dir_f2d.path().join("build/a")).unwrap();
    std::fs::write(dir_f2d.path().join("build/a/user_keep.txt"), "keep\n").unwrap();

    std::fs::write(
        dir_f2d.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: '2', slug: a }
    steps:
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_SLUG_FILE" && echo c > "build/$ARC_ITEM_SLUG_FILE/child.csv"'
        produces: ["build/{{slug}}/"]
"#,
    )
    .unwrap();
    // Run 2: key 2 writes `build/a/child.csv` inside the user-created `build/a/` without
    // adopting `user_keep.txt`.
    let (code, stdout, stderr) = run(dir_f2d.path());
    assert_eq!(
        code,
        Some(0),
        "f2d run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir_f2d.path().join("build/a/child.csv").is_file());
    assert!(dir_f2d.path().join("build/a/user_keep.txt").is_file());

    std::fs::write(
        dir_f2d.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: '3', slug: other }
    steps:
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_SLUG_FILE" && echo c > "build/$ARC_ITEM_SLUG_FILE/child.csv"'
        produces: ["build/{{slug}}/"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_f2d.path());
    assert_eq!(
        code,
        Some(0),
        "f2d run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir_f2d.path().join("build/other/child.csv").is_file());
    assert!(
        !dir_f2d.path().join("build/a/child.csv").exists(),
        "dropping key 2 must remove its own child file inside build/a/"
    );
    assert!(
        dir_f2d.path().join("build/a/user_keep.txt").is_file(),
        "user directory replacing prior file must never be adopted and deleted across key swap"
    );

    // Part B (dir -> file kind swap): key 1 owns directory `build/a/`, user replaces it
    // with regular file `build/a`, key 2 declares `produces: ["build/a"]` with write-if-missing
    // (or precondition skip), then key 2 is dropped -> user's regular file `build/a` MUST
    // survive!
    let dir_d2f = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: '1', slug: a }
    steps:
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_SLUG_FILE" && echo d > "build/$ARC_ITEM_SLUG_FILE/d.csv"'
        produces: ["build/{{slug}}/"]
"#,
    )]);
    let (code, stdout, stderr) = run(dir_d2f.path());
    assert_eq!(
        code,
        Some(0),
        "d2f run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    std::fs::remove_dir_all(dir_d2f.path().join("build/a")).unwrap();
    std::fs::write(dir_d2f.path().join("build/a"), "user file\n").unwrap();

    std::fs::write(
        dir_d2f.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: '2', slug: a }
    steps:
      - name: write_file
        command: '[ -f "build/$ARC_ITEM_SLUG_FILE" ] || echo new > "build/$ARC_ITEM_SLUG_FILE"'
        produces: ["build/{{slug}}"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_d2f.path());
    assert_eq!(
        code,
        Some(0),
        "d2f run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir_d2f.path().join("build/a")).unwrap(),
        "user file\n"
    );

    std::fs::write(
        dir_d2f.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: '3', slug: other }
    steps:
      - name: write_file
        command: 'echo new > "build/$ARC_ITEM_SLUG_FILE"'
        produces: ["build/{{slug}}"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_d2f.path());
    assert_eq!(
        code,
        Some(0),
        "d2f run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir_d2f.path().join("build/other").is_file());
    assert_eq!(
        std::fs::read_to_string(dir_d2f.path().join("build/a")).unwrap(),
        "user file\n",
        "user regular file replacing prior directory must never be adopted and deleted across key swap"
    );

    // Part C (directory `build/a/` vs sibling file `build/a.arcmeta`): directory item 1
    // must never claim a prior `build/a.arcmeta` file record intended for file item 2.
    let dir_meta = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: 'old', out_file: a.arcmeta }
    steps:
      - name: write_meta
        command: 'mkdir -p build && echo m > "build/$ARC_ITEM_OUT_FILE_FILE"'
        produces: ["build/{{out_file}}"]
"#,
    )]);
    let (code, stdout, stderr) = run(dir_meta.path());
    assert_eq!(
        code,
        Some(0),
        "meta run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir_meta.path().join("build/a.arcmeta").is_file());

    // Run 2: item 1 declares folder `build/a/` BEFORE item 2 declaring `build/a.arcmeta`
    // (with precondition skip). Item 2 must receive ownership of `build/a.arcmeta` so
    // dropping item 2 on Run 3 deletes `build/a.arcmeta` cleanly while `build/a/` stays!
    std::fs::write(
        dir_meta.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: 'dir_item', out_dir: a, out_file: d1.txt }
        - { id: 'file_item', out_dir: b, out_file: a.arcmeta }
    steps:
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_OUT_DIR_FILE" && echo d > "build/$ARC_ITEM_OUT_DIR_FILE/f.txt"'
        produces: ["build/{{out_dir}}/"]
      - name: write_file
        command: 'mkdir -p build && echo m2 > "build/$ARC_ITEM_OUT_FILE_FILE"'
        produces: ["build/{{out_file}}"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_OUT_FILE_FILE"'
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_meta.path());
    assert_eq!(
        code,
        Some(0),
        "meta run 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(dir_meta.path().join("build/a.arcmeta").is_file());

    // Run 3: drop `file_item` while keeping `dir_item` (`build/a/`). `build/a.arcmeta`
    // must be deleted because `file_item` (not `dir_item`) owned it!
    std::fs::write(
        dir_meta.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: 'dir_item', out_dir: a, out_file: d1.txt }
    steps:
      - name: write_dir
        command: 'mkdir -p "build/$ARC_ITEM_OUT_DIR_FILE" && echo d > "build/$ARC_ITEM_OUT_DIR_FILE/f.txt"'
        produces: ["build/{{out_dir}}/"]
      - name: write_file
        command: 'mkdir -p build && echo m2 > "build/$ARC_ITEM_OUT_FILE_FILE"'
        produces: ["build/{{out_file}}"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_OUT_FILE_FILE"'
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir_meta.path());
    assert_eq!(
        code,
        Some(0),
        "meta run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !dir_meta.path().join("build/a.arcmeta").exists(),
        "sibling file build/a.arcmeta must transfer to file_item (not dir_item build/a/) and be cleaned up when file_item drops"
    );
    assert!(dir_meta.path().join("build/a/f.txt").is_file());
}

#[test]
fn pipeline_timeout_after_only_not_found_items_preserves_prior_outputs_and_state() {
    let site = companies_site();
    site.pages(
        "/A.csv",
        &[(200, "ticker,v\nA,1\n"), (404, "gone"), (404, "gone")],
    );
    site.pages(
        "/B.csv",
        &[(200, "ticker,v\nB,2\n"), (404, "gone"), (404, "gone")],
    );
    site.pages(
        "/C.csv",
        &[
            (200, "ticker,v\nC,3\n"),
            (404, "gone"),
            (200, "ticker,v\nC,30\n"),
        ],
    );
    let manifest = |timeout_line: &str, pause_line: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
{timeout_line}
steps:
  - name: fetch_all
    for_each:
      values: [A, B, C]
      key: ticker
      not_found: [404]
      {pause_line}
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/{{{{ticker}}}}.csv"
"#,
            site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest("", ""))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    for ticker in ["A", "B", "C"] {
        assert!(dir.path().join(format!("build/{ticker}.csv")).is_file());
    }
    let state_keys_after_run1 = rows(
        dir.path(),
        "SELECT step_name FROM _arcform_state WHERE step_name LIKE 'fetch:%' ORDER BY step_name",
    );
    assert_eq!(
        state_keys_after_run1,
        vec![vec!["fetch:A"], vec!["fetch:B"], vec!["fetch:C"]]
    );

    // Run 2: all items answer 404, and the pause exceeds the remaining pipeline timeout
    // after item A answers 404 so B and C are `not_run`. Every prior output file and
    // per-item state row must survive because the run is undecided (done == 0, failed == 0).
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest("timeout_sec: 1.5", "pause_sec: 5.0"),
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2 must fail with pipeline timeout");
    assert!(
        stderr.to_lowercase().contains("timed out") || stderr.to_lowercase().contains("timeout"),
        "expected timeout error: {stderr}"
    );
    for ticker in ["A", "B", "C"] {
        assert!(
            dir.path().join(format!("build/{ticker}.csv")).is_file(),
            "build/{ticker}.csv must survive undecided not_found timeout"
        );
    }
    let state_keys_after_run2 = rows(
        dir.path(),
        "SELECT step_name FROM _arcform_state WHERE step_name LIKE 'fetch:%' ORDER BY step_name",
    );
    assert_eq!(
        state_keys_after_run2,
        vec![vec!["fetch:A"], vec!["fetch:B"], vec!["fetch:C"]],
        "per-item state rows must survive undecided not_found timeout"
    );
    let item_outcomes = rows(
        dir.path(),
        "SELECT ticker, outcome FROM fetch_all_items ORDER BY ticker",
    );
    assert_eq!(
        item_outcomes,
        vec![
            vec!["A", "not_found"],
            vec!["B", "not_run"],
            vec!["C", "not_run"],
        ]
    );

    // Run 3: remove timeout and let C succeed while A and B return 404 -> now that one
    // item succeeded, A and B's recorded files must be removed while C stays.
    std::fs::write(dir.path().join("arcform.yaml"), manifest("", "")).unwrap();
    // Ensure fresh queue entries for Run 3 (B and C were not asked during Run 2).
    site.pages("/A.csv", &[(404, "gone")]);
    site.pages("/B.csv", &[(404, "gone")]);
    site.pages("/C.csv", &[(200, "ticker,v\nC,30\n")]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/A.csv").exists(),
        "build/A.csv must be removed once a completed run has a surviving item"
    );
    assert!(
        !dir.path().join("build/B.csv").exists(),
        "build/B.csv must be removed once a completed run has a surviving item"
    );
    assert!(dir.path().join("build/C.csv").is_file());
}

#[test]
fn pipeline_timeout_mid_item_after_not_found_rolls_back_newly_created_output() {
    let site = companies_site();
    site.pages("/A.csv", &[(200, "ticker,v\nA,1\n")]);
    site.pages("/B.csv", &[(200, "ticker,v\nB,2\n")]);
    let dir = folder(&[(
        "arcform.yaml",
        &format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_all
    for_each:
      values: [A, B]
      key: ticker
      not_found: [404]
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/{{{{ticker}}}}.csv"
"#,
            site.url
        ),
    )]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/A.csv").is_file());
    assert!(dir.path().join("build/B.csv").is_file());

    // Run 2: add a prep step that creates a brand-new file `build/{{ticker}}_new.txt`
    // (absent before Run 2) before fetching. Item A returns 404 (`not_found`), then item B
    // runs `make_new` (creating `build/B_new.txt`) and stalls at `fetch` until `timeout_sec`
    // fires mid-item. Both newly created files (`A_new.txt` and `B_new.txt`) must be removed
    // on rollback while `build/A.csv`, `build/B.csv`, and their state rows survive.
    let stall_site = Site::start();
    stall_site.page("/A.csv", 404, "gone");
    stall_site.stall("/B.csv");
    std::fs::write(
        dir.path().join("arcform.yaml"),
        format!(
            r#"name: p
db: build/p.duckdb
timeout_sec: 2.0
steps:
  - name: fetch_all
    for_each:
      values: [A, B]
      key: ticker
      not_found: [404]
    steps:
      - name: make_new
        command: 'mkdir -p build && echo fresh > "build/$ARC_ITEM_TICKER_FILE"_new.txt'
        produces: ["build/{{{{ticker}}}}_new.txt"]
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/{{{{ticker}}}}.csv"
"#,
            stall_site.url
        ),
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2 must fail with pipeline timeout");
    assert!(
        stderr.to_lowercase().contains("timed out") || stderr.to_lowercase().contains("timeout"),
        "expected timeout error: {stderr}"
    );
    let asked = stall_site.asked();
    assert!(
        asked.iter().any(|p| p == "/A.csv") && asked.iter().any(|p| p == "/B.csv"),
        "run 2 must have reached both /A.csv and /B.csv before timing out: {asked:?}"
    );
    let log2 = log(dir.path());
    let items2 = entry(&log2, "fetch_all")["block_info"]["items"]
        .as_array()
        .unwrap();
    let item_a = items2.iter().find(|it| it["key"] == "A").unwrap();
    let item_b = items2.iter().find(|it| it["key"] == "B").unwrap();
    assert_eq!(item_a["outcome"], "not_found");
    assert_eq!(item_b["outcome"], "not_run");
    assert_eq!(
        item_b["steps"][0]["state"], "success",
        "item B must have succeeded on make_new before timing out on fetch: {item_b}"
    );
    assert!(
        !dir.path().join("build/A_new.txt").exists(),
        "newly created output from not_found item A must be removed on timeout rollback"
    );
    assert!(
        !dir.path().join("build/B_new.txt").exists(),
        "newly created output from mid-item timed-out item B must be removed on timeout rollback"
    );
    assert!(dir.path().join("build/A.csv").is_file());
    assert!(dir.path().join("build/B.csv").is_file());
    let state_keys = rows(
        dir.path(),
        "SELECT step_name FROM _arcform_state WHERE step_name LIKE 'fetch:%' ORDER BY step_name",
    );
    assert_eq!(state_keys, vec![vec!["fetch:A"], vec!["fetch:B"]]);
}

#[test]
fn tool_gated_command_reruns_when_removed_item_returns() {
    let manifest = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: k }}
    steps:
      - name: make
        command: 'mkdir -p build && echo "$ARC_ITEM_K" > "build/$ARC_ITEM_K_FILE.csv"'
        produces: ["build/{{{{k}}}}.csv"]
        preconditions:
          - tool: {{ name: sh, version: "echo tool-v1" }}
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest("A, B"))]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/A.csv").is_file());
    assert!(dir.path().join("build/B.csv").is_file());

    // Run 2: drop A -> arc removes `build/A.csv`, clears `make:A` state row AND its
    // `tools.json` identity.
    std::fs::write(dir.path().join("arcform.yaml"), manifest("B")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/A.csv").exists());
    assert!(dir.path().join("build/B.csv").is_file());

    // Run 3: A returns -> `make` MUST run for A (not skip with a missing file!) and skip for B.
    std::fs::write(dir.path().join("arcform.yaml"), manifest("A, B")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        dir.path().join("build/A.csv").is_file(),
        "returning item A must recreate its deleted output file"
    );
    let log3 = log(dir.path());
    let items_list = entry(&log3, "items")["block_info"]["items"]
        .as_array()
        .unwrap();
    let item_a = items_list.iter().find(|it| it["key"] == "A").unwrap();
    let item_b = items_list.iter().find(|it| it["key"] == "B").unwrap();
    assert_eq!(item_a["steps"][0]["state"], "success");
    assert_eq!(item_a["steps"][0]["attempts"], 1);
    assert_eq!(item_b["steps"][0]["state"], "skipped");
    assert_eq!(item_b["steps"][0]["attempts"], 0);
}

#[test]
fn not_found_rollback_clears_touched_tool_stamps_for_both_all_not_found_and_timeout() {
    // Part A: all-`not_found` fault after tool upgrade from v1 -> v2.
    let site = companies_site();
    site.pages(
        "/A.csv",
        &[(200, "k,v\nA,1\n"), (404, "gone"), (200, "k,v\nA,2\n")],
    );
    let manifest_a = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [A], key: k, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p build && cat tool_ver.txt > "build/$ARC_ITEM_K_FILE"_prep.txt'
        produces: ["build/{{{{k}}}}_prep.txt"]
        preconditions:
          - tool: {{ name: sh, version: "cat tool_ver.txt" }}
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/{{{{k}}}}.csv"
"#,
        site.url
    );
    let dir = folder(&[("tool_ver.txt", "v1\n"), ("arcform.yaml", &manifest_a)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/A_prep.txt"))
            .unwrap()
            .trim(),
        "v1"
    );

    // Run 2: upgrade tool to v2, source answers 404 -> rollback puts back v1 file AND
    // must clear `prep:A`'s v2 stamp from `tools.json`.
    std::fs::write(dir.path().join("tool_ver.txt"), "v2\n").unwrap();
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "part A run 2 must fail all_not_found");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/A_prep.txt"))
            .unwrap()
            .trim(),
        "v1"
    );

    // Run 3: source recovers -> `prep` MUST run and write v2!
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/A_prep.txt"))
            .unwrap()
            .trim(),
        "v2",
        "prep must re-run after all_not_found rollback cleared its touched tool stamp"
    );

    // Part B: undecided pipeline timeout after item A hits `not_found` following tool upgrade.
    let site2 = companies_site();
    site2.pages(
        "/A.csv",
        &[(200, "k,v\nA,1\n"), (404, "gone"), (200, "k,v\nA,2\n")],
    );
    site2.pages("/B.csv", &[(200, "k,v\nB,1\n"), (200, "k,v\nB,2\n")]);
    let manifest_b = |timeout_line: &str, pause_line: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
{timeout_line}
steps:
  - name: items
    for_each:
      values: [A, B]
      key: k
      not_found: [404]
      {pause_line}
    steps:
      - name: prep
        command: 'mkdir -p build && cat tool_ver.txt > "build/$ARC_ITEM_K_FILE"_prep.txt'
        produces: ["build/{{{{k}}}}_prep.txt"]
        preconditions:
          - tool: {{ name: sh, version: "cat tool_ver.txt" }}
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/{{{{k}}}}.csv"
"#,
            site2.url
        )
    };
    let dir2 = folder(&[
        ("tool_ver.txt", "v1\n"),
        ("arcform.yaml", &manifest_b("", "")),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/A_prep.txt"))
            .unwrap()
            .trim(),
        "v1"
    );

    std::fs::write(dir2.path().join("tool_ver.txt"), "v2\n").unwrap();
    std::fs::write(
        dir2.path().join("arcform.yaml"),
        manifest_b("timeout_sec: 1.5", "pause_sec: 5.0"),
    )
    .unwrap();
    let (code, _stdout, _stderr) = run(dir2.path());
    assert_ne!(
        code,
        Some(0),
        "part B run 2 must fail with pipeline timeout"
    );
    assert_eq!(
        rows(dir2.path(), "SELECT k, outcome FROM items_items ORDER BY k"),
        vec![vec!["A", "not_found"], vec!["B", "not_run"]],
        "part B run 2 must have completed prep+404 on A before timing out prior to B"
    );
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/A_prep.txt"))
            .unwrap()
            .trim(),
        "v1"
    );

    std::fs::write(dir2.path().join("arcform.yaml"), manifest_b("", "")).unwrap();
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/A_prep.txt"))
            .unwrap()
            .trim(),
        "v2",
        "prep must re-run for A after undecided timeout rollback cleared its touched tool stamp"
    );
    assert_eq!(
        std::fs::read_to_string(dir2.path().join("build/B_prep.txt"))
            .unwrap()
            .trim(),
        "v2"
    );
}

#[test]
fn gated_command_with_no_prior_state_runs_when_declared_output_missing_and_skips_when_present() {
    // A `command:` step whose precondition returns true even when the output is absent
    // (`command: 'true'`) must NOT skip when `prior` is None and its declared local output
    // does not exist, while still skipping when the output is already present on disk.
    let dir = folder(&[
        ("build/B.csv", "hand-placed\n"),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [A, B], key: k }
    steps:
      - name: make
        command: 'mkdir -p build && echo generated > "build/$ARC_ITEM_K_FILE.csv"'
        produces: ["build/{{k}}.csv"]
        preconditions:
          - command: 'true'
"#,
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/A.csv"))
            .unwrap()
            .trim(),
        "generated",
        "item A had no output on disk so gated command with None prior state must run"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/B.csv"))
            .unwrap()
            .trim(),
        "hand-placed",
        "item B already had output on disk so gated command with None prior state must skip"
    );
    let log1 = log(dir.path());
    let items1 = entry(&log1, "items")["block_info"]["items"]
        .as_array()
        .unwrap();
    let item_a = items1.iter().find(|it| it["key"] == "A").unwrap();
    let item_b = items1.iter().find(|it| it["key"] == "B").unwrap();
    assert_eq!(item_a["steps"][0]["state"], "success");
    assert_eq!(item_a["steps"][0]["attempts"], 1);
    assert_eq!(item_b["steps"][0]["state"], "skipped");
    assert_eq!(item_b["steps"][0]["attempts"], 0);
}

#[test]
fn failed_tool_stamp_cleanup_retains_step_keys_for_retry_on_next_run() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [A, B], key: k }
    steps:
      - name: touch_tool
        command: 'true'
        preconditions:
          - tool: { name: sh, version: "echo tool-v1" }
"#,
    )]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let tools_path = dir.path().join("build/.arcform/tools.json");
    let saved_tools = std::fs::read_to_string(&tools_path).unwrap();
    assert!(saved_tools.contains("touch_tool:A"));

    // Run 2: corrupt tools.json while dropping A (and removing the tool precondition so B
    // does not rewrite tools.json before cleanup runs) -> cleanup must fail closed AND
    // retain `touch_tool:A` in `:list_outputs:items` for retry on Run 3.
    std::fs::write(&tools_path, "{corrupt").unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [B], key: k }
    steps:
      - name: touch_tool
        command: 'true'
"#,
    )
    .unwrap();
    let (code, _stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "corrupt tools.json during cleanup must fail closed"
    );
    assert!(
        stderr.contains("tool identities"),
        "expected tool identity cleanup error: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&tools_path).unwrap(),
        "{corrupt",
        "failed cleanup must not overwrite corrupt tools.json"
    );

    // Run 3: restore valid tools.json -> retained `step_keys` retry clears `touch_tool:A`!
    std::fs::write(&tools_path, &saved_tools).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    let after_tools = std::fs::read_to_string(&tools_path).unwrap();
    assert!(
        !after_tools.contains("touch_tool:A"),
        "retained step_keys must clear touch_tool:A once tools.json is valid again: {after_tools}"
    );
    assert!(after_tools.contains("touch_tool:B"));
}

#[test]
fn not_found_rollback_preserves_file_mtime_for_modified_after_on_all_not_found_and_timeout() {
    let two_days_ago = || {
        filetime::FileTime::from_system_time(
            std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600),
        )
    };

    // Part A: all-`not_found` fault after a `modified_after`-gated `prep` step rewrites
    // its aged file with new content -> rollback restores old content AND old mtime, so
    // Run 3 still sees `prep` as stale and writes the new content!
    let site = companies_site();
    site.pages(
        "/A.csv",
        &[(200, "k,v\nA,1\n"), (404, "gone"), (200, "k,v\nA,2\n")],
    );
    let manifest_a = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [A], key: k, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p build && cat src_val.txt > "build/$ARC_ITEM_K_FILE"_prep.csv'
        produces: ["build/{{{{k}}}}_prep.csv"]
        preconditions:
          - modified_after: {{ path: "build/{{{{k}}}}_prep.csv", period: 24h }}
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/{{{{k}}}}.csv"
"#,
        site.url
    );
    let dir = folder(&[("src_val.txt", "v1\n"), ("arcform.yaml", &manifest_a)]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let prep_a = dir.path().join("build/A_prep.csv");
    assert_eq!(std::fs::read_to_string(&prep_a).unwrap().trim(), "v1");

    // Age `build/A_prep.csv` to 48h ago and change `src_val.txt` to v2; Run 2 hits 404.
    filetime::set_file_mtime(&prep_a, two_days_ago()).unwrap();
    std::fs::write(dir.path().join("src_val.txt"), "v2\n").unwrap();
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "part A run 2 must fail all_not_found");
    assert_eq!(std::fs::read_to_string(&prep_a).unwrap().trim(), "v1");
    let restored_age = std::fs::symlink_metadata(&prep_a)
        .unwrap()
        .modified()
        .unwrap()
        .elapsed()
        .unwrap();
    assert!(
        restored_age.as_secs() >= 47 * 3600,
        "rolled-back file must retain its pre-run 48h mtime: {restored_age:?}"
    );

    // Run 3: source recovers -> `prep` MUST run (due via `modified_after`) and write v2!
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "part A run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&prep_a).unwrap().trim(),
        "v2",
        "prep must re-run after all_not_found rollback preserved old mtime"
    );

    // Part B: undecided pipeline timeout after item A hits `not_found`.
    let site2 = companies_site();
    site2.pages(
        "/A.csv",
        &[(200, "k,v\nA,1\n"), (404, "gone"), (200, "k,v\nA,2\n")],
    );
    site2.pages("/B.csv", &[(200, "k,v\nB,1\n"), (200, "k,v\nB,2\n")]);
    let manifest_b = |timeout_line: &str, pause_line: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
{timeout_line}
steps:
  - name: items
    for_each:
      values: [A, B]
      key: k
      not_found: [404]
      {pause_line}
    steps:
      - name: prep
        command: 'mkdir -p build && cat src_val.txt > "build/$ARC_ITEM_K_FILE"_prep.csv'
        produces: ["build/{{{{k}}}}_prep.csv"]
        preconditions:
          - modified_after: {{ path: "build/{{{{k}}}}_prep.csv", period: 24h }}
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/{{{{k}}}}.csv"
"#,
            site2.url
        )
    };
    let dir2 = folder(&[
        ("src_val.txt", "v1\n"),
        ("arcform.yaml", &manifest_b("", "")),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let prep2_a = dir2.path().join("build/A_prep.csv");
    filetime::set_file_mtime(&prep2_a, two_days_ago()).unwrap();
    std::fs::write(dir2.path().join("src_val.txt"), "v2\n").unwrap();

    std::fs::write(
        dir2.path().join("arcform.yaml"),
        manifest_b("timeout_sec: 1.5", "pause_sec: 5.0"),
    )
    .unwrap();
    let (code, _stdout, _stderr) = run(dir2.path());
    assert_ne!(
        code,
        Some(0),
        "part B run 2 must fail with pipeline timeout"
    );
    assert_eq!(
        rows(dir2.path(), "SELECT k, outcome FROM items_items ORDER BY k"),
        vec![vec!["A", "not_found"], vec!["B", "not_run"]]
    );
    assert_eq!(std::fs::read_to_string(&prep2_a).unwrap().trim(), "v1");

    std::fs::write(dir2.path().join("arcform.yaml"), manifest_b("", "")).unwrap();
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "part B run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&prep2_a).unwrap().trim(),
        "v2",
        "prep must re-run after undecided timeout rollback preserved old mtime"
    );
}

#[test]
fn persistent_not_found_item_with_earlier_prep_step_does_not_rebuild_downstream_sql() {
    let site = companies_site();
    site.pages("/ACME.csv", &[(200, "ticker,v\nACME,1\n"), (304, "")]);
    site.pages("/APEX.csv", &[(404, "gone"), (404, "gone")]);
    let dir = folder(&[
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw_seed AS SELECT 'v1' AS txt;",
        ),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT * FROM clean_acme;",
        ),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker, not_found: [404] }}
    steps:
      - name: prep
        command: 'mkdir -p build && echo prep > "build/prep_$ARC_ITEM_TICKER_FILE.txt"'
        produces: ["build/prep_{{{{ticker}}}}.txt"]
        preconditions:
          - command: 'test -f "build/prep_$ARC_ITEM_TICKER_FILE.txt"'
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{ticker}}}}.csv"
          out: "build/{{{{ticker}}}}.csv"
      - name: clean
        op: convert_charset@1
        with:
          input: raw_seed
          output: "clean_{{{{ticker}}}}"
          column: txt
          from: utf-8
          to: utf-8
        preconditions:
          - command: 'test -f "build/clean_$ARC_ITEM_TICKER_FILE.done"'
      - name: mark_clean
        command: 'mkdir -p build && echo done > "build/clean_$ARC_ITEM_TICKER_FILE.done"'
        produces: ["build/clean_{{{{ticker}}}}.done"]
        preconditions:
          - command: 'test -f "build/clean_$ARC_ITEM_TICKER_FILE.done"'
  - name: summary
    sql: summary.sql
"#,
                site.url
            ),
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/prep_APEX.txt").exists());
    let log1 = log(dir.path());
    assert_eq!(entry(&log1, "summary")["status"]["state"], "success");

    // Run 2: APEX still returns 404 (prep creates + cleans up temp prep_APEX.txt and
    // prep:APEX row in the same run). Because neither existed before Run 2, `clean`'s
    // summary row must NOT advance and `summary` SQL step must skip!
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/prep_APEX.txt").exists());
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "summary")["status"]["state"],
        "skipped",
        "persistent not_found item with prep step must not trigger downstream SQL rebuild"
    );
}

#[test]
fn retrying_refused_secret_not_found_output_advances_summary_and_rebuilds_downstream_sql() {
    let secret = "sec-retry-nf-8811";
    let site = companies_site();
    site.pages("/ACME.csv", &[(200, "k,v\nACME,1\n"), (304, ""), (304, "")]);
    site.pages(
        &format!("/{secret}.csv"),
        &[(200, "k,v\nSEC,2\n"), (404, "gone"), (404, "gone")],
    );
    let dir = folder(&[
        (".env", &format!("TEST_RETRY_NF_SECRET={secret}\n")),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT * FROM read_csv_auto('build/out/*.csv');",
        ),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each: {{ values: [ACME, "{secret}"], key: k, not_found: [404] }}
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/out/{{{{k}}}}.csv"
      - name: mark
        command: 'mkdir -p build/mark && echo ok > "build/mark/$ARC_ITEM_K_FILE.txt"'
        produces: ["build/mark/{{{{k}}}}.txt"]
        preconditions:
          - command: 'test -f "build/mark/$ARC_ITEM_K_FILE.txt"'
  - name: summary
    sql: summary.sql
"#,
                site.url
            ),
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let sec_file = dir.path().join(format!("build/out/{secret}.csv"));
    let orig_bytes = std::fs::read(&sec_file).unwrap();
    assert_eq!(
        rows(dir.path(), "SELECT COUNT(*) FROM summary"),
        vec![vec!["2"]]
    );

    // Run 2: user edits the secret output while the secret item returns 404 -> cleanup
    // clears its `step_keys` and refuses deleting the edited secret file (retaining it in
    // `file_hashes`), failing the block. `mark` skips for ACME and records its Run 2 summary.
    std::fs::write(&sec_file, "k,v\nSEC,999\n").unwrap();
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "run 2 must fail refusing to delete user-edited secret output"
    );
    assert!(sec_file.is_file());
    let mark_us_after_run2: i64 = rows(
        dir.path(),
        "SELECT epoch_us(last_run_at) FROM _arcform_state WHERE step_name = 'mark'",
    )[0][0]
        .parse()
        .unwrap();

    // Run 3: user reverts their edit back to the recorded bytes. Now `step_keys` was
    // already cleared in Run 2 and `mark` skips for ACME (`prior_same == true`,
    // `has_non_file_outputs == false`), so ONLY deleting the retained secret `file_hashes`
    // entry (matched via `declared_writes` with `hashed = None`) sets
    // `removed_any_output = true`, advancing `mark`'s summary row `last_run_at`!
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&sec_file, &orig_bytes).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !sec_file.exists(),
        "reverted secret output must be deleted on run 3"
    );
    let mark_us_after_run3: i64 = rows(
        dir.path(),
        "SELECT epoch_us(last_run_at) FROM _arcform_state WHERE step_name = 'mark'",
    )[0][0]
        .parse()
        .unwrap();
    assert!(
        mark_us_after_run3 > mark_us_after_run2,
        "skipped mark summary last_run_at must strictly advance on delayed secret-output deletion \
         (run2={mark_us_after_run2}, run3={mark_us_after_run3})"
    );
    let log3 = log(dir.path());
    assert_eq!(
        entry(&log3, "summary")["status"]["state"],
        "success",
        "downstream SQL must rebuild after delayed secret-output deletion"
    );
    assert_eq!(
        rows(dir.path(), "SELECT COUNT(*) FROM summary"),
        vec![vec!["1"]]
    );
}

#[cfg(unix)]
#[test]
fn in_root_symlink_directory_aliasing_is_refused_across_items_and_preserved_on_move() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: one, folder: real }
        - { id: two, folder: alias }
    steps:
      - name: write
        command: 'mkdir -p "build/$ARC_ITEM_FOLDER_FILE" && echo "$ARC_ITEM_ID" > "build/$ARC_ITEM_FOLDER_FILE/out.csv"'
        produces: ["build/{{folder}}/out.csv"]
"#,
    )]);
    std::fs::create_dir_all(dir.path().join("build/real")).unwrap();
    std::os::unix::fs::symlink("real", dir.path().join("build/alias")).unwrap();

    // Simultaneous items targeting build/real/out.csv and build/alias/out.csv (symlinked
    // to build/real) must be refused in preflight before item 1 runs.
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "symlink-aliased simultaneous outputs must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !dir.path().join("build/real/out.csv").exists(),
        "collision must fail before item 1 writes"
    );

    // Run 1: single item writes build/real/out.csv.
    let yaml_for = |folder_name: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - {{ id: one, folder: {folder_name} }}
    steps:
      - name: write
        command: 'mkdir -p "build/$ARC_ITEM_FOLDER_FILE" && echo "v1" > "build/$ARC_ITEM_FOLDER_FILE/out.csv"'
        produces: ["build/{{{{folder}}}}/out.csv"]
        preconditions:
          - command: 'test -f "build/$ARC_ITEM_FOLDER_FILE/out.csv"'
"#
        )
    };
    std::fs::write(dir.path().join("arcform.yaml"), yaml_for("real")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/real/out.csv"))
            .unwrap()
            .trim(),
        "v1"
    );

    // Run 2: move the item to build/alias/out.csv (same underlying file via symlink).
    // Cleanup must recognise the symlink alias and preserve the file rather than deleting it.
    std::fs::write(dir.path().join("arcform.yaml"), yaml_for("alias")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/real/out.csv"))
            .unwrap()
            .trim(),
        "v1",
        "moving an output across an in-root symlink alias must not delete the underlying file"
    );

    // Run 3: drop item `one` (leaving a different item `two`) -> underlying file must now
    // be cleanly removed.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: two, folder: other }
    steps:
      - name: write
        command: 'mkdir -p "build/$ARC_ITEM_FOLDER_FILE" && echo "v1" > "build/$ARC_ITEM_FOLDER_FILE/out.csv"'
        produces: ["build/{{folder}}/out.csv"]
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !dir.path().join("build/real/out.csv").exists(),
        "dropping the item after an alias move must still clean up the owned file"
    );
}

#[test]
fn same_list_item_reading_earlier_item_table_invalidates_when_earlier_item_rebuilds() {
    let dir = folder(&[
        ("data.csv", "txt\nv1\n"),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT txt FROM read_csv('data.csv')",
        ),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: { values: [a, b], key: part }
    steps:
      - name: clean_part
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{part}}"
          column: txt
          from: utf-8
          to: utf-8
        preconditions:
          - command: 'test -f "build/clean_$ARC_ITEM_PART_FILE.ok"'
      - name: mark_clean
        command: 'mkdir -p build && echo ok > "build/clean_$ARC_ITEM_PART_FILE.ok"'
        produces: ["build/clean_{{part}}.ok"]
        preconditions:
          - command: 'test -f "build/clean_$ARC_ITEM_PART_FILE.ok"'
      - name: export_a
        op: parquet_export@1
        with:
          input: clean_a
          dest: "build/export_{{part}}.parquet"
        preconditions:
          - command: 'test -f "build/export_$ARC_ITEM_PART_FILE.parquet"'
"#,
        ),
    ]);

    let pq_b = dir.path().join("build/export_b.parquet");
    let query_b = format!("SELECT txt FROM read_parquet('{}')", pq_b.display());

    // Run 1: both items produce clean_a / clean_b and export_a / export_b.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), &query_b), [["v1"]]);

    // Run 2: update data.csv AND clear only item `a`'s precondition marker so `clean_part:a`
    // rebuilds `clean_a` with `v2`, while `clean_part:b` stays skipped (keeping `b`'s own
    // stamp unchanged). Item `b`'s `export_a` reads `clean_a` and MUST rerun to pick up `v2`!
    std::fs::write(dir.path().join("data.csv"), "txt\nv2\n").unwrap();
    std::fs::remove_file(dir.path().join("build/clean_a.ok")).unwrap();
    // Keep `b`'s input hash matching? Wait: `raw` changed, so both `clean_part:a` and
    // `clean_part:b` see `raw` changed. Test the exact case where `clean_part:a` reruns via
    // its precondition while `clean_part:b` skips (same `raw` table, updated via a separate
    // input file read only by `a`, OR directly removing `clean_a.ok` with `clean_part:a`
    // rerunning while `clean_part:b` skips).
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), &query_b), [["v2"]]);

    // Now test the exact cross-item invalidation without touching `raw`: remove ONLY
    // `build/clean_a.ok` so ONLY `clean_part:a` reruns while `clean_part:b` SKIPS, and
    // assert that item `b`'s `export_a` step RERUNS (state == "success", not "skipped").
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::remove_file(dir.path().join("build/clean_a.ok")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log3 = log(dir.path());
    let items_arr = entry(&log3, "items")["block_info"]["items"]
        .as_array()
        .unwrap();
    let item_b = items_arr.iter().find(|it| it["key"] == "b").unwrap();
    let b_steps = item_b["steps"].as_array().unwrap();
    let b_clean = b_steps.iter().find(|s| s["step"] == "clean_part").unwrap();
    let b_export = b_steps.iter().find(|s| s["step"] == "export_a").unwrap();
    assert_eq!(
        b_clean["state"], "skipped",
        "item b's clean_part should skip"
    );
    assert_eq!(
        b_export["state"], "success",
        "item b's export_a reads clean_a produced by item a and must rerun when item a rebuilds"
    );

    // Run 4: nothing changed -> both items skip all steps.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 4: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log4 = log(dir.path());
    let items_arr4 = entry(&log4, "items")["block_info"]["items"]
        .as_array()
        .unwrap();
    let item_b4 = items_arr4.iter().find(|it| it["key"] == "b").unwrap();
    let b_export4 = item_b4["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "export_a")
        .unwrap();
    assert_eq!(b_export4["state"], "skipped");
}

#[test]
fn moving_item_to_earlier_gated_list_preserves_ownership_for_later_removal() {
    let manifest_for = |us: &[&str], intl: &[&str]| {
        let fmt_vals = |vs: &[&str]| {
            vs.iter()
                .map(|v| format!("\"{v}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: us
    for_each: {{ values: [{}], key: ticker }}
    steps:
      - name: write_us
        command: 'mkdir -p build/shared && echo "us:$ARC_ITEM_TICKER" > "build/shared/$ARC_ITEM_TICKER_FILE.csv"'
        produces: ["build/shared/{{{{ticker}}}}.csv"]
        preconditions:
          - command: 'test -f "build/shared/$ARC_ITEM_TICKER_FILE.csv"'
  - name: intl
    for_each: {{ values: [{}], key: symbol }}
    steps:
      - name: write_intl
        command: 'mkdir -p build/shared && echo "intl:$ARC_ITEM_SYMBOL" > "build/shared/$ARC_ITEM_SYMBOL_FILE.csv"'
        produces: ["build/shared/{{{{symbol}}}}.csv"]
"#,
            fmt_vals(us),
            fmt_vals(intl)
        )
    };

    let dir = folder(&[("arcform.yaml", &manifest_for(&["US1"], &["ACME"]))]);

    // Run 1: intl creates build/shared/ACME.csv.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let acme_path = dir.path().join("build/shared/ACME.csv");
    assert_eq!(
        std::fs::read_to_string(&acme_path).unwrap().trim(),
        "intl:ACME"
    );

    // Run 2: move ACME from later list `intl` to earlier precondition-gated list `us`.
    // `us` skips ACME via its `test -f` precondition, inherits arc ownership from `intl`,
    // and `intl` drops ACME without deleting the file.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for(&["US1", "ACME"], &["INTL1"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(&acme_path).unwrap().trim(),
        "intl:ACME"
    );
    let log2 = log(dir.path());
    let us_items = entry(&log2, "us")["block_info"]["items"]
        .as_array()
        .unwrap();
    let acme_entry = us_items.iter().find(|it| it["key"] == "ACME").unwrap();
    assert_eq!(acme_entry["steps"][0]["state"], "skipped");

    // Run 3: drop ACME from BOTH lists -> `us` must delete build/shared/ACME.csv cleanly.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for(&["US1"], &["INTL1"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !acme_path.exists(),
        "dropping an item after moving it to an earlier gated list must delete its owned output"
    );
}

#[test]
fn downstream_list_parquet_export_reading_items_table_rebuilds_on_asked_at_refresh() {
    let site = companies_site();
    site.pages("/ACME.csv", &[(200, "k,v\nACME,1\n"), (304, "")]);
    let dir = folder(&[(
        "arcform.yaml",
        &format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_all
    for_each: {{ values: [ACME], key: k }}
    steps:
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/raw/{{{{k}}}}.csv"
  - name: export_all
    for_each: {{ values: [fetch_all_items], key: src }}
    steps:
      - name: dump
        op: parquet_export@1
        with:
          input: "{{{{src}}}}"
          dest: "build/export/{{{{src}}}}.parquet"
        preconditions:
          - command: 'test -f "build/export/$ARC_ITEM_SRC_FILE.parquet"'
"#,
            site.url
        ),
    )]);

    let pq = dir.path().join("build/export/fetch_all_items.parquet");
    let query = format!("SELECT asked_at FROM read_parquet('{}')", pq.display());

    // Run 1: 200 OK -> exports fetch_all_items with asked_at T1.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let t1 = rows(dir.path(), &query)[0][0].clone();
    assert!(!t1.is_empty(), "run 1 must record asked_at");

    // Run 2: 304 Not Modified -> asked_at refreshes to T2 while stable columns stay identical.
    // Downstream list `parquet_export` (templated `input: "{{src}}"`) must rerun and write T2!
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    let export_items = entry(&log2, "export_all")["block_info"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(
        export_items[0]["steps"][0]["state"], "success",
        "templated parquet_export reading fetch_all_items must rerun on asked_at refresh"
    );
    let t2 = rows(dir.path(), &query)[0][0].clone();
    assert_ne!(t1, t2, "exported parquet must reflect refreshed asked_at");
}

#[test]
fn gated_item_command_that_omits_declared_output_does_not_skip_on_repeat() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [A], key: k }
    steps:
      - name: emit
        command: 'if [ -f build/create.flag ]; then mkdir -p build && echo ok > "build/$ARC_ITEM_K_FILE.csv"; fi'
        produces: ["build/{{k}}.csv"]
        preconditions:
          - command: 'true'
"#,
    )]);

    // Run 1: command exits 0 without creating declared build/A.csv.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!dir.path().join("build/A.csv").exists());

    // Run 2: even though prior state is Success and preconditions pass, missing declared
    // output must prevent skipping. Enabling the flag lets Run 2 actually produce build/A.csv.
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    std::fs::write(dir.path().join("build/create.flag"), "go").unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "items")["block_info"]["items"][0]["steps"][0]["state"],
        "success",
        "gated step with missing declared local output must rerun rather than skip"
    );
    assert!(dir.path().join("build/A.csv").is_file());

    // Run 3: declared output now exists -> step skips cleanly.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log3 = log(dir.path());
    assert_eq!(
        entry(&log3, "items")["block_info"]["items"][0]["steps"][0]["state"],
        "skipped"
    );
}

#[test]
fn conditional_list_producing_table_pattern_unblocks_downstream_when_exact_fallback_skipped() {
    let manifest_for = |fallback_cond: &str, list_cond: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: fallback
    only_if: "SELECT {fallback_cond}"
    steps:
      - name: make_fallback
        sql: fallback.sql
  - name: dyn
    only_if: "SELECT {list_cond}"
    for_each: {{ values: [a, b], key: part }}
    steps:
      - name: clean_part
        op: convert_charset@1
        with:
          input: raw
          output: "clean_{{{{part}}}}"
          column: txt
          from: utf-8
          to: utf-8
  - name: summary
    sql: summary.sql
"#
        )
    };
    let dir = folder(&[
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'from_list' AS txt;",
        ),
        (
            "fallback.sql",
            "CREATE OR REPLACE TABLE clean_a AS SELECT 'from_fallback' AS txt;",
        ),
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT txt FROM clean_a;",
        ),
        ("arcform.yaml", &manifest_for("false", "true")),
    ]);

    // Case 1: exact fallback skipped (`only_if: false`), list block runs (`only_if: true`)
    // producing `clean_*` -> `summary` reading `clean_a` must RUN (not `upstream_skipped`).
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "case 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log1 = log(dir.path());
    assert_eq!(entry(&log1, "fallback")["status"]["state"], "skipped");
    assert_eq!(entry(&log1, "dyn")["status"]["state"], "success");
    assert_eq!(entry(&log1, "summary")["status"]["state"], "success");
    assert_eq!(rows(dir.path(), "SELECT txt FROM summary"), [["from_list"]]);

    // Case 2: flip conditions (exact fallback runs, list block skipped) -> `summary` must
    // still RUN and pick up `from_fallback`.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("true", "false"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "case 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log2 = log(dir.path());
    assert_eq!(entry(&log2, "fallback")["status"]["state"], "success");
    assert_eq!(entry(&log2, "dyn")["status"]["state"], "skipped");
    assert_eq!(entry(&log2, "summary")["status"]["state"], "success");
    assert_eq!(
        rows(dir.path(), "SELECT txt FROM summary"),
        [["from_fallback"]]
    );

    // Case 3: BOTH conditional makers skipped -> `summary` MUST be `upstream_skipped`.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("false", "false"),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "case 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log3 = log(dir.path());
    assert_eq!(entry(&log3, "summary")["status"]["state"], "skipped");
    assert_eq!(
        entry(&log3, "summary")["status"]["skip_reason"],
        "upstream_skipped"
    );
}

#[cfg(unix)]
#[test]
fn all_not_found_rollback_restores_symlink_target_and_replaced_symlink() {
    let site = companies_site();
    site.pages("/a.csv", &[(404, "gone")]);
    site.pages("/b.csv", &[(404, "gone")]);
    let dir = folder(&[(
        "arcform.yaml",
        &format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [a, b], key: k, not_found: [404] }}
    steps:
      - name: prep
        command: |
          if [ "$ARC_ITEM_K" = "a" ]; then
            printf 'clobbered' > "build/out/$ARC_ITEM_K_FILE.csv"
          else
            rm -f "build/out/$ARC_ITEM_K_FILE.csv"
            printf 'replaced' > "build/out/$ARC_ITEM_K_FILE.csv"
          fi
        produces: ["build/out/{{{{k}}}}.csv"]
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/fetched/{{{{k}}}}.csv"
"#,
            site.url
        ),
    )]);

    std::fs::create_dir_all(dir.path().join("build/out")).unwrap();
    let real_a = dir.path().join("build/out/real_a.csv");
    let link_a = dir.path().join("build/out/a.csv");
    let real_b = dir.path().join("build/out/real_b.csv");
    let link_b = dir.path().join("build/out/b.csv");
    std::fs::write(&real_a, "orig_a").unwrap();
    std::fs::write(&real_b, "orig_b").unwrap();
    std::os::unix::fs::symlink("real_a.csv", &link_a).unwrap();
    std::os::unix::fs::symlink("real_b.csv", &link_b).unwrap();

    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "all_not_found must fail the block");

    assert!(
        std::fs::symlink_metadata(&link_a)
            .unwrap()
            .file_type()
            .is_symlink(),
        "a.csv must remain a symlink"
    );
    assert_eq!(
        std::fs::read_to_string(&real_a).unwrap(),
        "orig_a",
        "in-root file overwritten through symlink must be rolled back"
    );
    assert!(
        std::fs::symlink_metadata(&link_b)
            .unwrap()
            .file_type()
            .is_symlink(),
        "replaced symlink b.csv must be restored as a symlink"
    );
    assert_eq!(
        std::fs::read_link(&link_b).unwrap(),
        std::path::PathBuf::from("real_b.csv")
    );
    assert_eq!(std::fs::read_to_string(&real_b).unwrap(), "orig_b");
}

#[test]
fn list_tool_precondition_with_secret_path_does_not_leak_to_tools_json_and_skips() {
    let secret = "sec-tool-7712";
    let dir = folder(&[
        (".env", &format!("TEST_TOOL_SECRET={secret}\n")),
        (&format!("bin/{secret}/tool.sh"), "#!/bin/sh\necho 1.0.0\n"),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each: {{ values: ["{secret}"], key: k }}
    steps:
      - name: run_tool
        command: 'mkdir -p build && echo ok > "build/$ARC_ITEM_K_FILE.out"'
        produces: ["build/{{{{k}}}}.out"]
        preconditions:
          - tool:
              path: "bin/{{{{k}}}}/tool.sh"
              contents: true
"#
            ),
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let tools_json = std::fs::read_to_string(dir.path().join("build/.arcform/tools.json")).unwrap();
    assert!(
        !tools_json.contains(secret),
        "tools.json must never contain secret tool path: {tools_json}"
    );
    assert!(
        tools_json.contains("hashed:"),
        "tools.json must store hashed stamp key: {tools_json}"
    );

    // Run 2: unchanged tool file -> item step must skip cleanly.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "items")["block_info"]["items"][0]["steps"][0]["state"],
        "skipped"
    );
}

#[test]
fn gated_command_declaring_bare_duckdb_table_skips_when_table_exists() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [a], key: part }
    steps:
      - name: build_tbl
        command: 'mkdir -p build && echo ran >> build/runs.log'
        produces: ["clean_{{part}}"]
        preconditions:
          - command: 'true'
"#,
    )]);

    // Run 1: neither file `clean_a` nor DuckDB table `clean_a` exists yet -> runs.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // Run 2: `clean_a` still does not exist in DuckDB or on disk -> must rerun, not skip.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "items")["block_info"]["items"][0]["steps"][0]["state"],
        "success"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        2
    );

    // Create DuckDB table `clean_a` -> Run 3 must see it and skip cleanly.
    {
        let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
        conn.execute_batch("CREATE TABLE clean_a AS SELECT 1 AS v;")
            .unwrap();
    }
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log3 = log(dir.path());
    assert_eq!(
        entry(&log3, "items")["block_info"]["items"][0]["steps"][0]["state"],
        "skipped",
        "gated command declaring bare DuckDB table must skip once that table exists"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/runs.log"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn opposite_conditional_lists_sharing_output_path_prune_stale_owner_and_clean_up() {
    let manifest_for = |mode: &str, vals: &[&str]| {
        let joined = vals
            .iter()
            .map(|v| format!("\"{v}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [{joined}], key: incr_k }}
    steps:
      - name: write_incr
        command: 'mkdir -p build/shared && echo "incr:$ARC_ITEM_INCR_K" > "build/shared/$ARC_ITEM_INCR_K_FILE.csv"'
        produces: ["build/shared/{{{{incr_k}}}}.csv"]
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [{joined}], key: full_k }}
    steps:
      - name: write_full
        command: 'mkdir -p build/shared && echo "full:$ARC_ITEM_FULL_K" > "build/shared/$ARC_ITEM_FULL_K_FILE.csv"'
        produces: ["build/shared/{{{{full_k}}}}.csv"]
"#
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("incr", &["X", "Y"]))]);
    let y_path = dir.path().join("build/shared/Y.csv");

    // Step 1: `incr` writes X and Y (hash h1).
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(std::fs::read_to_string(&y_path).unwrap().trim(), "incr:Y");

    // Step 2: `full` runs and rewrites X and Y (hash h2); `incr` is skipped and must have
    // its stale h1 ownership of X and Y pruned.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("full", &["X", "Y"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(std::fs::read_to_string(&y_path).unwrap().trim(), "full:Y");

    // Step 3: Y leaves the list while `full` runs -> `full` must delete Y.csv cleanly
    // instead of treating stale `:list_outputs:incr` as protecting it.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("full", &["X"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !y_path.exists(),
        "Y.csv must be deleted when it leaves the active owning conditional list"
    );

    // Step 4: `incr` runs without Y -> must exit 0 without stale-hash refusal.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("incr", &["X"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 4: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!y_path.exists());
}

#[cfg(unix)]
#[test]
fn all_not_found_with_symlink_to_protocol_root_never_wipes_workspace() {
    let site = companies_site();
    site.pages("/a.csv", &[(404, "gone")]);
    let dir = folder(&[
        ("keep.txt", "must-survive\n"),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [a], key: k, not_found: [404] }}
    steps:
      - name: prep
        command: 'true'
        produces: ["build/out/{{{{k}}}}"]
      - name: fetch
        op: http_fetch@1
        with:
          url: "{}/{{{{k}}}}.csv"
          out: "build/fetched/{{{{k}}}}.csv"
"#,
                site.url
            ),
        ),
    ]);
    std::fs::create_dir_all(dir.path().join("build/out")).unwrap();
    std::os::unix::fs::symlink("../..", dir.path().join("build/out/a")).unwrap();

    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "all_not_found must fail the block");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
        "must-survive\n",
        "symlink pointing to Protocol root must never cause rollback to delete the workspace"
    );
    assert!(
        dir.path().join("arcform.yaml").is_file(),
        "arcform.yaml must remain intact"
    );
}

#[test]
fn top_level_tool_precondition_with_secret_in_path_skips_on_second_run_without_leaking() {
    let secret = "sec-top-tool-4491";
    let dir = folder(&[
        (".env", &format!("TOP_TOOL_SECRET={secret}\n")),
        (&format!("bin/{secret}/tool.sh"), "#!/bin/sh\necho 1.0.0\n"),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: top_tool
    command: 'mkdir -p build && echo ok > build/top.out'
    produces: ["build/top.out"]
    preconditions:
      - tool:
          path: "bin/{secret}/tool.sh"
          contents: true
"#
            ),
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    let tools_json = std::fs::read_to_string(dir.path().join("build/.arcform/tools.json")).unwrap();
    assert!(
        !tools_json.contains(secret),
        "tools.json must not leak top-level secret tool path: {tools_json}"
    );
    assert!(tools_json.contains("hashed:"));

    // Run 2: compute_staleness must pass the same scrubber so the hashed stamp matches
    // and the top-level step skips cleanly.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "top_tool")["status"]["state"],
        "skipped",
        "top-level tool-gated step with secret path must skip on run 2"
    );
}

#[test]
fn opposite_conditional_lists_clean_up_seeded_not_found_output_and_prune_stale_owner() {
    let site = companies_site();
    site.pages(
        "/X.csv",
        &[
            (200, "k,v\nX,1\n"),
            (200, "k,v\nX,2\n"),
            (200, "k,v\nX,3\n"),
        ],
    );
    site.pages("/Y.csv", &[(200, "k,v\nY,1\n"), (404, "gone")]);
    let manifest_for = |mode: &str, vals: &[&str]| {
        let joined = vals
            .iter()
            .map(|v| format!("\"{v}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [{joined}], key: incr_k, not_found: [404] }}
    steps:
      - name: fetch_incr
        op: http_fetch@1
        with:
          url: "{site}/{{{{incr_k}}}}.csv"
          out: "build/shared/{{{{incr_k}}}}.csv"
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [{joined}], key: full_k, not_found: [404] }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/{{{{full_k}}}}.csv"
          out: "build/shared/{{{{full_k}}}}.csv"
  - name: summary
    sql: summary.sql
"#,
            site = site.url
        )
    };
    let dir = folder(&[
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT k FROM read_csv_auto('build/shared/*.csv') ORDER BY k;",
        ),
        ("arcform.yaml", &manifest_for("incr", &["X", "Y"])),
    ]);
    let y_path = dir.path().join("build/shared/Y.csv");

    // Step 1: `incr` fetches X and Y -> both recorded in `:list_outputs:incr`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(y_path.is_file());
    assert_eq!(rows(dir.path(), "SELECT k FROM summary"), [["X"], ["Y"]]);

    // Step 2: `full` runs while `incr` is condition-skipped. X succeeds (200) and Y
    // returns 404 (`not_found`). `full` took over Y through seeding, so `incr`'s old
    // record must NOT protect Y.csv: Y.csv must be deleted, `summary` must drop Y, and
    // `:list_outputs:incr` must be pruned of Y.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("full", &["X", "Y"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !y_path.exists(),
        "Y.csv owned by condition-skipped incr must be deleted when full gets not_found"
    );
    assert_eq!(rows(dir.path(), "SELECT k FROM summary"), [["X"]]);
    let incr_record = rows(
        dir.path(),
        "SELECT artifact_hash FROM _arcform_state WHERE step_name = ':list_outputs:incr'",
    );
    assert!(
        !incr_record[0][0].contains("Y.csv"),
        "stale :list_outputs:incr record must be pruned of cleaned Y.csv: {:?}",
        incr_record
    );

    // Step 3: place a fresh user file at Y.csv and run `incr` without Y -> because
    // `:list_outputs:incr` was pruned of Y.csv, `incr` must exit 0 and preserve the
    // user file untouched (without pruning it would fail with a stale-hash refusal).
    std::fs::write(&y_path, "k,v\nUSER,99\n").unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("incr", &["X"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&y_path).unwrap(),
        "k,v\nUSER,99\n",
        "pruned stale owner must leave a newly placed user file untouched"
    );
}

#[test]
fn opposite_conditional_lists_switching_back_rebuilds_downstream_sql() {
    let manifest_for = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X], key: full_k }}
    steps:
      - name: write_full
        command: 'mkdir -p build/shared && printf "k,src\n%s,full\n" "$ARC_ITEM_FULL_K" > "build/shared/$ARC_ITEM_FULL_K_FILE.csv"'
        produces: ["build/shared/{{{{full_k}}}}.csv"]
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [X], key: incr_k }}
    steps:
      - name: write_incr
        command: 'mkdir -p build/shared && printf "k,src\n%s,incr\n" "$ARC_ITEM_INCR_K" > "build/shared/$ARC_ITEM_INCR_K_FILE.csv"'
        produces: ["build/shared/{{{{incr_k}}}}.csv"]
  - name: summary
    sql: summary.sql
"#
        )
    };
    let dir = folder(&[
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT src FROM read_csv_auto('build/shared/*.csv');",
        ),
        ("arcform.yaml", &manifest_for("full")),
    ]);

    // Step 1: `full` writes v1 ("full"); summary builds from "full".
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(rows(dir.path(), "SELECT src FROM summary"), [["full"]]);

    // Step 2: `incr` writes v2 ("incr"); summary rebuilds with "incr".
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("incr")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(rows(dir.path(), "SELECT src FROM summary"), [["incr"]]);

    // Step 3: switch back to `full` writing the exact same v1 bytes as step 1 ->
    // `full` took over from `incr`, so `write_full`'s summary row MUST advance and
    // `summary` MUST rebuild back to "full".
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT src FROM summary"),
        [["full"]],
        "switching back to full after incr must rebuild downstream SQL even when bytes match step 1"
    );

    // Step 4: running `full` again with no other writer in between still skips `summary`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 4: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log4 = log(dir.path());
    assert_eq!(entry(&log4, "summary")["status"]["state"], "skipped");
}

#[test]
fn primary_list_not_found_preserves_later_active_backup_list_output() {
    let site = companies_site();
    site.pages(
        "/primary/X.csv",
        &[(200, "k,v\nX,1\n"), (304, ""), (304, "")],
    );
    site.pages(
        "/primary/Y.csv",
        &[(404, "gone"), (404, "gone"), (404, "gone")],
    );
    site.pages(
        "/backup/Y.csv",
        &[(200, "k,v\nY,backup_v1\n"), (304, ""), (500, "boom")],
    );
    let dir = folder(&[
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT k FROM read_csv_auto('build/shared/*.csv') ORDER BY k;",
        ),
        (
            "arcform.yaml",
            &format!(
                r#"name: p
db: build/p.duckdb
steps:
  - name: primary_list
    for_each: {{ values: [X, Y], key: pk, not_found: [404] }}
    steps:
      - name: fetch_primary
        op: http_fetch@1
        with:
          url: "{site}/primary/{{{{pk}}}}.csv"
          out: "build/shared/{{{{pk}}}}.csv"
  - name: backup_list
    for_each: {{ values: [Y], key: bk }}
    steps:
      - name: fetch_backup
        op: http_fetch@1
        with:
          url: "{site}/backup/{{{{bk}}}}.csv"
          out: "build/shared/{{{{bk}}}}.csv"
  - name: summary
    sql: summary.sql
"#,
                site = site.url
            ),
        ),
    ]);
    let y_path = dir.path().join("build/shared/Y.csv");

    // Run 1: Y is 404 in primary_list; backup_list fetches and owns build/shared/Y.csv.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(&y_path).unwrap(),
        "k,v\nY,backup_v1\n"
    );
    assert_eq!(rows(dir.path(), "SELECT k FROM summary"), [["X"], ["Y"]]);

    // Run 2: nothing changed (304s + same 404) -> primary_list must NOT spuriously advance
    // its summary row just because it seeded backup_list's Y.csv, so `summary` skips.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "summary")["status"]["state"],
        "skipped",
        "unchanged primary/backup run must not advance summary or rebuild downstream SQL"
    );

    // Run 3: Y is still 404 in primary_list, and backup_list's fetch fails with 500.
    // primary_list must NOT delete Y.csv owned by the active later backup_list, so
    // backup_list's last good output from run 1 survives its 500 failure.
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 3 should fail on backup_list 500");
    assert_eq!(
        std::fs::read_to_string(&y_path).unwrap(),
        "k,v\nY,backup_v1\n",
        "active later backup_list's good file must survive primary_list's not_found"
    );
}

#[test]
fn opposite_conditional_lists_switching_back_across_failed_run_rebuilds_downstream_sql() {
    let manifest_for = |mode: &str, fail_z: bool| {
        let fail_clause = if fail_z {
            r#"if [ "$ARC_ITEM_FULL_K" = "Z" ]; then exit 1; fi; "#
        } else {
            ""
        };
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X, Z], key: full_k }}
    steps:
      - name: write_full
        command: '{fail_clause}mkdir -p build/shared && printf "k,src\n%s,full\n" "$ARC_ITEM_FULL_K" > "build/shared/$ARC_ITEM_FULL_K_FILE.csv"'
        produces: ["build/shared/{{{{full_k}}}}.csv"]
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [X, Z], key: incr_k }}
    steps:
      - name: write_incr
        command: 'mkdir -p build/shared && printf "k,src\n%s,incr\n" "$ARC_ITEM_INCR_K" > "build/shared/$ARC_ITEM_INCR_K_FILE.csv"'
        produces: ["build/shared/{{{{incr_k}}}}.csv"]
  - name: summary
    sql: summary.sql
"#
        )
    };
    let dir = folder(&[
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT k, src FROM read_csv_auto('build/shared/*.csv') ORDER BY k;",
        ),
        ("arcform.yaml", &manifest_for("full", false)),
    ]);

    // Step 1: full writes X and Z ("full").
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT k, src FROM summary"),
        [["X", "full"], ["Z", "full"]]
    );

    // Step 2: incr writes X and Z ("incr").
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("incr", false)).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT k, src FROM summary"),
        [["X", "incr"], ["Z", "incr"]]
    );

    // Step 3: switch back to full, X succeeds and Z fails (pruning incr's records).
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full", true)).unwrap();
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "step 3 must fail on item Z");

    // Step 4: retry full and both items succeed with the same v1 bytes as step 1.
    // Even though nothing remained to seed from incr, overwritten_since from saved state
    // must advance write_full's summary row and rebuild summary to "full" for both items.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full", false)).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 4: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT k, src FROM summary"),
        [["X", "full"], ["Z", "full"]],
        "switching back to full across a failed intermediate run must rebuild downstream SQL"
    );
}

#[test]
fn opposite_conditional_lists_full_before_incr_defers_and_cleans_not_found_output() {
    let site = companies_site();
    site.pages(
        "/X.csv",
        &[
            (200, "k,v\nX,1\n"),
            (200, "k,v\nX,2\n"),
            (200, "k,v\nX,3\n"),
        ],
    );
    site.pages("/Y.csv", &[(200, "k,v\nY,1\n"), (404, "gone")]);
    let manifest_for = |mode: &str, vals: &[&str]| {
        let joined = vals
            .iter()
            .map(|v| format!("\"{v}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [{joined}], key: full_k, not_found: [404] }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/{{{{full_k}}}}.csv"
          out: "build/shared/{{{{full_k}}}}.csv"
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [{joined}], key: incr_k, not_found: [404] }}
    steps:
      - name: fetch_incr
        op: http_fetch@1
        with:
          url: "{site}/{{{{incr_k}}}}.csv"
          out: "build/shared/{{{{incr_k}}}}.csv"
  - name: summary
    sql: summary.sql
"#,
            site = site.url
        )
    };
    let dir = folder(&[
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT k FROM read_csv_auto('build/shared/*.csv') ORDER BY k;",
        ),
        ("arcform.yaml", &manifest_for("incr", &["X", "Y"])),
    ]);
    let y_path = dir.path().join("build/shared/Y.csv");

    // Step 1: `incr` (declared AFTER `full`) fetches X and Y.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(y_path.is_file());
    assert_eq!(rows(dir.path(), "SELECT k FROM summary"), [["X"], ["Y"]]);

    // Step 2: `full` runs FIRST with X=200 and Y=404 (defers cleanup while `incr` is
    // unevaluated), then `incr` answers `condition_no` -> deferred cleanup deletes Y.csv,
    // prunes `:list_outputs:incr`, and `summary` rebuilds with only X!
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("full", &["X", "Y"]),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !y_path.exists(),
        "Y.csv must be deleted once later conditional list incr is skipped"
    );
    assert_eq!(rows(dir.path(), "SELECT k FROM summary"), [["X"]]);
    let incr_record = rows(
        dir.path(),
        "SELECT artifact_hash FROM _arcform_state WHERE step_name = ':list_outputs:incr'",
    );
    assert!(
        !incr_record[0][0].contains("Y.csv"),
        "deferred cleanup must prune Y.csv from :list_outputs:incr: {:?}",
        incr_record
    );
}

#[test]
fn opposite_conditional_lists_full_before_incr_deferred_refusal_records_consistent_failure() {
    let site = companies_site();
    site.pages("/X.csv", &[(200, "k,v\nX,1\n"), (200, "k,v\nX,2\n")]);
    site.pages("/Y.csv", &[(200, "k,v\nY,1\n"), (404, "gone")]);
    let manifest_for = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
hooks:
  on_failure:
    name: record_fail
    command: 'printf "%s" "$ARC_FAILED_STEP" > build/failed_step.txt'
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X, Y], key: full_k, not_found: [404] }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/{{{{full_k}}}}.csv"
          out: "build/shared/{{{{full_k}}}}.csv"
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [X, Y], key: incr_k, not_found: [404] }}
    steps:
      - name: fetch_incr
        op: http_fetch@1
        with:
          url: "{site}/{{{{incr_k}}}}.csv"
          out: "build/shared/{{{{incr_k}}}}.csv"
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("incr"))]);
    let y_path = dir.path().join("build/shared/Y.csv");

    // Step 1: `incr` fetches X and Y.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(y_path.is_file());

    // Step 2: user edits Y.csv, then `full` runs with X=200 and Y=404 (deferred until
    // `incr` is skipped). When `incr` answers `condition_no`, deferred cleanup refuses to
    // delete the user-edited file and records `full` as failed across every artefact.
    std::fs::write(&y_path, "k,v\nY,user_edit\n").unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full")).unwrap();
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0), "deferred refusal must fail the run");
    assert_eq!(
        std::fs::read_to_string(&y_path).unwrap(),
        "k,v\nY,user_edit\n",
        "user-edited Y.csv must remain untouched on disk"
    );
    let run_log = log(dir.path());
    assert_eq!(
        entry(&run_log, "full")["status"]["state"],
        "failed",
        "run log must mark full as failed"
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT status FROM _arcform_state WHERE step_name = 'full'"
        ),
        [["failed"]],
        "DuckDB state row for full must be failed"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/failed_step.txt")).unwrap(),
        "full",
        "on_failure hook ARC_FAILED_STEP must name full"
    );
    let last_full_stream = stream_lines(dir.path())
        .into_iter()
        .rfind(|v| v.get("step").and_then(Value::as_str) == Some("full"))
        .expect("stream must contain full events");
    assert_eq!(
        last_full_stream["state"], "failed",
        "last stream event for full must be failed"
    );
}

#[test]
fn deferred_cleanup_preserves_intervening_backup_list_output_and_refused_dir_children() {
    // Part A: intervening active `backup` list writes Y.csv between `full` (404 ->
    // deferred on `incr`) and skipped `incr`; deferred cleanup must preserve `backup`'s
    // Y.csv and `:list_outputs:backup`.
    let site = companies_site();
    site.pages("/full/X.csv", &[(200, "k,v\nX,1\n")]);
    site.pages("/full/Y.csv", &[(404, "gone")]);
    site.pages("/backup/Y.csv", &[(200, "k,v\nY,from_backup\n")]);
    site.pages("/incr/X.csv", &[(200, "k,v\nX,1\n")]);
    site.pages("/incr/Y.csv", &[(200, "k,v\nY,from_incr\n")]);
    let manifest_for = |mode: &str, backup_vals: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X, Y], key: fk, not_found: [404] }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/full/{{{{fk}}}}.csv"
          out: "build/shared/{{{{fk}}}}.csv"
  - name: backup
    for_each: {{ values: [{backup_vals}], key: bk }}
    steps:
      - name: fetch_backup
        op: http_fetch@1
        with:
          url: "{site}/backup/{{{{bk}}}}"
          out: "build/shared/{{{{bk}}}}"
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [X, Y], key: ik, not_found: [404] }}
    steps:
      - name: fetch_incr
        op: http_fetch@1
        with:
          url: "{site}/incr/{{{{ik}}}}.csv"
          out: "build/shared/{{{{ik}}}}.csv"
"#,
            site = site.url
        )
    };
    site.page("/backup/Z.csv", 200, "k,v\nZ,1\n");
    let dir = folder(&[("arcform.yaml", &manifest_for("incr", "\"Z.csv\""))]);
    let y_path = dir.path().join("build/shared/Y.csv");

    // Run 1: incr owns Y.csv, backup writes Z.csv.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(&y_path).unwrap(),
        "k,v\nY,from_incr\n"
    );

    // Run 2: full gets Y=404 (defers on incr), backup writes Y.csv, then incr skips.
    // Deferred cleanup must see backup's active claim and leave Y.csv intact!
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for("full", "\"Z.csv\", \"Y.csv\""),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(&y_path).unwrap(),
        "k,v\nY,from_backup\n",
        "intervening active backup list output must survive deferred cleanup on incr skip"
    );

    // Part B: deferred cleanup with a refused directory (`build/dirs/Y`) must leave child
    // file `build/dirs/Y/a.csv` untouched so removing the user note lets the next run
    // clean up cleanly.
    let site2 = companies_site();
    site2.pages(
        "/X.csv",
        &[
            (200, "k,v\nX,1\n"),
            (200, "k,v\nX,2\n"),
            (200, "k,v\nX,3\n"),
        ],
    );
    site2.pages(
        "/Y.csv",
        &[(200, "k,v\nY,1\n"), (404, "gone"), (404, "gone")],
    );
    let dir_manifest = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X, Y], key: fk, not_found: [404] }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/{{{{fk}}}}.csv"
          out: "build/f/{{{{fk}}}}.csv"
      - name: make_file_f
        command: 'mkdir -p "build/dirs/$ARC_ITEM_FK_FILE" && echo ok > "build/dirs/$ARC_ITEM_FK_FILE/a.csv"'
        produces: ["build/dirs/{{{{fk}}}}/a.csv"]
      - name: mark_dir_f
        command: 'true'
        produces: ["build/dirs/{{{{fk}}}}/"]
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [X, Y], key: ik, not_found: [404] }}
    steps:
      - name: fetch_incr
        op: http_fetch@1
        with:
          url: "{site}/{{{{ik}}}}.csv"
          out: "build/f/{{{{ik}}}}.csv"
      - name: make_file_i
        command: 'mkdir -p "build/dirs/$ARC_ITEM_IK_FILE" && echo ok > "build/dirs/$ARC_ITEM_IK_FILE/a.csv"'
        produces: ["build/dirs/{{{{ik}}}}/a.csv"]
      - name: mark_dir_i
        command: 'true'
        produces: ["build/dirs/{{{{ik}}}}/"]
"#,
            site = site2.url
        )
    };
    let dir2 = folder(&[("arcform.yaml", &dir_manifest("incr"))]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "dir run 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let note = dir2.path().join("build/dirs/Y/note.txt");
    let child_a = dir2.path().join("build/dirs/Y/a.csv");
    std::fs::write(&note, "keep me\n").unwrap();

    // Run 2: full gets Y=404 -> deferred refusal on build/dirs/Y must NOT delete child a.csv.
    std::fs::write(dir2.path().join("arcform.yaml"), dir_manifest("full")).unwrap();
    let (code, _stdout, _stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "dirty deferred dir must be refused");
    assert!(note.is_file());
    assert!(
        child_a.is_file(),
        "child file inside a refused deferred directory must stay untouched"
    );

    // Run 3: user removes note.txt -> next full run cleans up build/dirs/Y cleanly!
    std::fs::remove_file(&note).unwrap();
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(
        code,
        Some(0),
        "dir run 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!dir2.path().join("build/dirs/Y").exists());
}

#[test]
fn conditional_list_overwritten_by_conditional_directory_step_rebuilds_downstream_sql() {
    let manifest_for = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X], key: fk }}
    steps:
      - name: write_full
        command: 'mkdir -p build/shared && printf "k,src\n%s,full\n" "$ARC_ITEM_FK" > "build/shared/$ARC_ITEM_FK_FILE.csv"'
        produces: ["build/shared/{{{{fk}}}}.csv"]
  - name: snapshot
    only_if: "SELECT '{mode}' = 'snapshot'"
    steps:
      - name: write_snap
        command: 'mkdir -p build/shared && printf "k,src\nX,snapshot\n" > build/shared/X.csv'
        produces: ["build/shared/"]
  - name: summary
    sql: summary.sql
"#
        )
    };
    let dir = folder(&[
        (
            "summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT src FROM read_csv_auto('build/shared/*.csv');",
        ),
        ("arcform.yaml", &manifest_for("full")),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(rows(dir.path(), "SELECT src FROM summary"), [["full"]]);

    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("snapshot")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 2: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(rows(dir.path(), "SELECT src FROM summary"), [["snapshot"]]);

    // Switching back to `full` with identical bytes must see `snapshot`'s newer Directory
    // write via `overwritten_since`, advance `write_full`, and rebuild `summary` to "full".
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 3: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT src FROM summary"),
        [["full"]],
        "conditional list overwritten by a non-list conditional Directory step must rebuild downstream SQL"
    );

    // Step 4: unchanged re-run of `full` must skip `summary`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 4: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let log4 = log(dir.path());
    assert_eq!(
        entry(&log4, "summary")["status"]["state"],
        "skipped",
        "unchanged conditional list rerun must not advance summary or rebuild downstream SQL"
    );
}

#[test]
fn two_earlier_lists_failing_deferred_cleanup_on_same_skip_both_record_failed() {
    let site = companies_site();
    site.pages("/a/X.csv", &[(200, "k,v\nX,1\n"), (200, "k,v\nX,2\n")]);
    site.pages("/a/Y.csv", &[(200, "k,v\nY,1\n"), (404, "gone")]);
    site.pages("/b/X.csv", &[(200, "k,v\nX,1\n"), (200, "k,v\nX,2\n")]);
    site.pages("/b/Y.csv", &[(200, "k,v\nY,1\n"), (404, "gone")]);
    let manifest_for = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full_a
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X, Y], key: ak, not_found: [404] }}
    steps:
      - name: fetch_a
        op: http_fetch@1
        with:
          url: "{site}/a/{{{{ak}}}}.csv"
          out: "build/a/{{{{ak}}}}.csv"
  - name: full_b
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X, Y], key: bk, not_found: [404] }}
    steps:
      - name: fetch_b
        op: http_fetch@1
        with:
          url: "{site}/b/{{{{bk}}}}.csv"
          out: "build/b/{{{{bk}}}}.csv"
  - name: incr_both
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [X, Y], key: ik, not_found: [404] }}
    steps:
      - name: fetch_ia
        op: http_fetch@1
        with:
          url: "{site}/a/{{{{ik}}}}.csv"
          out: "build/a/{{{{ik}}}}.csv"
      - name: fetch_ib
        op: http_fetch@1
        with:
          url: "{site}/b/{{{{ik}}}}.csv"
          out: "build/b/{{{{ik}}}}.csv"
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("incr"))]);
    let ya = dir.path().join("build/a/Y.csv");
    let yb = dir.path().join("build/b/Y.csv");

    // Step 1: `incr_both` creates both build/a/Y.csv and build/b/Y.csv.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(0),
        "step 1: stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(ya.is_file() && yb.is_file());

    // Step 2: user edits BOTH Y files, then runs `full_a` and `full_b` (both defer Y on
    // `incr_both`). When `incr_both` skips, BOTH `full_a` and `full_b` must be marked
    // failed in the run log, _arcform_state, and JSONL status stream.
    std::fs::write(&ya, "k,v\nY,user_a\n").unwrap();
    std::fs::write(&yb, "k,v\nY,user_b\n").unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full")).unwrap();
    let (code, _stdout, _stderr) = run(dir.path());
    assert_ne!(code, Some(0));
    assert_eq!(std::fs::read_to_string(&ya).unwrap(), "k,v\nY,user_a\n");
    assert_eq!(std::fs::read_to_string(&yb).unwrap(), "k,v\nY,user_b\n");

    let run_log = log(dir.path());
    let lines = stream_lines(dir.path());
    for blk in ["full_a", "full_b"] {
        assert_eq!(
            entry(&run_log, blk)["status"]["state"],
            "failed",
            "run log must mark {blk} failed"
        );
        assert_eq!(
            rows(
                dir.path(),
                &format!("SELECT status FROM _arcform_state WHERE step_name = '{blk}'")
            ),
            [["failed"]],
            "_arcform_state must mark {blk} failed"
        );
        let last_stream = lines
            .iter()
            .rfind(|v| v.get("step").and_then(Value::as_str) == Some(blk))
            .expect("stream event for block");
        assert_eq!(
            last_stream["state"], "failed",
            "last stream event for {blk} must be failed"
        );
    }
}

#[test]
fn deferred_verbatim_not_found_does_not_block_later_list_from_cleaning_it() {
    let site = companies_site();
    site.pages("/X.csv", &[(200, "k,v\nX,1\n"), (200, "k,v\nX,2\n")]);
    site.pages("/Y.csv", &[(404, "gone"), (404, "gone")]);
    site.pages("/i/Z.csv", &[(200, "k,v\nZ,1\n"), (200, "k,v\nZ,2\n")]);
    site.pages("/i/Y.csv", &[(200, "k,v\nY,1\n")]);
    let manifest_for = |incr_vals: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    for_each: {{ values: [X, Y], key: fk, not_found: [404] }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/{{{{fk}}}}.csv"
          out: "build/shared/{{{{fk}}}}.csv"
  - name: incr
    only_if: "SELECT true"
    for_each: {{ values: [{incr_vals}], key: ik, not_found: [404] }}
    steps:
      - name: fetch_incr
        op: http_fetch@1
        with:
          url: "{site}/i/{{{{ik}}}}"
          out: "build/shared/{{{{ik}}}}"
"#,
            site = site.url
        )
    };
    let dir = folder(&[("arcform.yaml", &manifest_for("\"Z.csv\", \"Y.csv\""))]);
    let y_path = dir.path().join("build/shared/Y.csv");

    // Run 1: full gets Y=404; incr fetches Z.csv and Y.csv, recording build/shared/Y.csv
    // verbatim in :list_outputs:incr.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(y_path.is_file());

    // Run 2: full still gets Y=404 (defers Y.csv waiting on incr); incr runs and drops
    // Y.csv from its list. Because incr already holds Y.csv verbatim, full must not retain
    // Y.csv in :list_outputs:full, so incr is free to delete Y.csv when it runs next.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("\"Z.csv\"")).unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !y_path.exists(),
        "later conditional list must delete dropped Y.csv when earlier list deferred it verbatim"
    );
}

#[test]
fn deferred_non_verbatim_parent_dir_retains_ownership_when_later_list_runs() {
    let site = companies_site();
    site.pages(
        "/X.csv",
        &[
            (200, "k,v\nX,1\n"),
            (200, "k,v\nX,2\n"),
            (200, "k,v\nX,3\n"),
        ],
    );
    site.pages(
        "/Y.csv",
        &[(200, "k,v\nY,1\n"), (404, "gone"), (404, "gone")],
    );
    let manifest_for = |run_full: bool, run_incr: bool, with_child_decl: bool, incr_vals: &str| {
        let extra_step = if with_child_decl {
            r#"
      - name: touch_child
        command: 'true'
        produces: ["build/{{sub}}/child.csv"]"#
        } else {
            ""
        };
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT {run_full}"
    for_each:
      key: fk
      not_found: [404]
      values:
        - {{ fk: "X", sub: "other" }}
        - {{ fk: "Y", sub: "shared" }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/{{{{fk}}}}.csv"
          out: "build/f/{{{{fk}}}}.csv"
      - name: make_dir
        command: 'mkdir -p "build/$ARC_ITEM_SUB_FILE" && echo y > "build/$ARC_ITEM_SUB_FILE/y.txt"'
        produces: ["build/{{{{sub}}}}/"]{extra_step}
  - name: incr
    only_if: "SELECT {run_incr}"
    for_each:
      key: ik
      values: [{incr_vals}]
    steps:
      - name: write_child
        command: 'mkdir -p "build/$ARC_ITEM_DIR_FILE" && echo c > "build/$ARC_ITEM_DIR_FILE/$ARC_ITEM_IK_FILE"'
        produces: ["build/{{{{dir}}}}/{{{{ik}}}}"]
"#,
            site = site.url
        )
    };
    let dir = folder(&[(
        "arcform.yaml",
        &manifest_for(true, false, false, r#"{ ik: "child.csv", dir: "shared" }"#),
    )]);
    let shared_dir = dir.path().join("build/shared");

    // Run 1: full creates and owns build/shared/ (containing y.txt).
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(shared_dir.join("y.txt").is_file());

    // Run 2: incr writes build/shared/child.csv (:list_outputs:incr owns child.csv only).
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for(false, true, false, r#"{ ik: "child.csv", dir: "shared" }"#),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(shared_dir.join("child.csv").is_file());

    // Run 3: both run; full seeds child.csv from incr, gets Y=404, and defers parent dir
    // build/shared/ against incr's child.csv (non-verbatim overlap -> must retain
    // build/shared/ in :list_outputs:full!). Then incr runs (dropping child.csv), and
    // because full retained build/shared/, incr leaves build/shared/child.csv intact.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for(true, true, true, r#"{ ik: "other.csv", dir: "incr_only" }"#),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(shared_dir.join("child.csv").is_file());
    assert!(shared_dir.join("y.txt").is_file());

    // Run 4: child.csv is gone and incr is skipped; full still gets Y=404. Because full
    // retained build/shared/ in :list_outputs:full across run 3, deferred cleanup deletes
    // build/shared/ cleanly on run 4!
    std::fs::remove_file(shared_dir.join("child.csv")).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for(
            true,
            false,
            true,
            r#"{ ik: "other.csv", dir: "incr_only" }"#,
        ),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 4: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !shared_dir.exists(),
        "non-verbatim deferred parent dir build/shared retained across run 3 must be deleted on run 4"
    );
}

#[test]
fn deferred_cleanup_protects_active_unowned_dir_and_cleans_its_stale_child() {
    let site = companies_site();
    site.pages("/X.csv", &[(200, "k,v\nX,1\n"), (200, "k,v\nX,2\n")]);
    site.pages("/Y.csv", &[(200, "k,v\nY,1\n"), (404, "gone")]);
    let manifest_for = |mode: &str, backup_vals: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    for_each: {{ values: [X, Y], key: fk, not_found: [404] }}
    steps:
      - name: fetch_full
        op: http_fetch@1
        with:
          url: "{site}/{{{{fk}}}}.csv"
          out: "build/f/{{{{fk}}}}.csv"
      - name: write_old_f
        command: 'mkdir -p "build/p_$ARC_ITEM_FK_FILE/sub" && echo old > "build/p_$ARC_ITEM_FK_FILE/sub/old.csv"'
        produces: ["build/p_{{{{fk}}}}/sub/old.csv"]
      - name: mark_dir_f
        command: 'true'
        produces: ["build/p_{{{{fk}}}}/"]
  - name: backup
    for_each:
      key: bk
      values: [{backup_vals}]
    steps:
      - name: write_backup
        command: 'mkdir -p "build/$ARC_ITEM_ROOT_FILE/sub" && echo keep > "build/$ARC_ITEM_ROOT_FILE/sub/keep.csv"'
        produces: ["build/{{{{root}}}}/sub/"]
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [X, Y], key: ik, not_found: [404] }}
    steps:
      - name: fetch_incr
        op: http_fetch@1
        with:
          url: "{site}/{{{{ik}}}}.csv"
          out: "build/f/{{{{ik}}}}.csv"
      - name: write_old_i
        command: 'mkdir -p "build/p_$ARC_ITEM_IK_FILE/sub" && echo old > "build/p_$ARC_ITEM_IK_FILE/sub/old.csv"'
        produces: ["build/p_{{{{ik}}}}/sub/old.csv"]
      - name: mark_dir_i
        command: 'true'
        produces: ["build/p_{{{{ik}}}}/"]
"#,
            site = site.url
        )
    };
    let dir = folder(&[(
        "arcform.yaml",
        &manifest_for("incr", r#"{ bk: "Z", root: "p_Z" }"#),
    )]);
    let old_y = dir.path().join("build/p_Y/sub/old.csv");
    let keep_y = dir.path().join("build/p_Y/sub/keep.csv");

    // Run 1: incr creates and owns build/p_Y/ (containing sub/) and build/p_Y/sub/old.csv.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(old_y.is_file());

    // Run 2: full gets Y=404 (defers both ancestor dir build/p_Y/ and child file
    // build/p_Y/sub/old.csv on incr), intervening backup declares the pre-existing unowned
    // dir build/p_Y/sub/ (list_active_unowned_dirs) and writes keep.csv, then incr skips.
    // Deferred cleanup must protect ancestor build/p_Y/ (so keep.csv survives and cleanup
    // does not fail) while still deleting stale child build/p_Y/sub/old.csv.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_for(
            "full",
            r#"{ bk: "Z", root: "p_Z" }, { bk: "Y", root: "p_Y" }"#,
        ),
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        keep_y.is_file(),
        "ancestor dir build/p_Y and backup's keep.csv inside active unowned dir build/p_Y/sub must survive deferred cleanup"
    );
    assert!(
        !old_y.exists(),
        "stale child build/p_Y/sub/old.csv inside active unowned dir must still be deleted"
    );
}

/// [`COMPANIES`] with a second step in the block that appends its item to `log.txt`, and
/// `settings` added to the list and `fetch` to the fetch.
fn logged_companies(site: &Site, values: &str, settings: &str, fetch: &str) -> String {
    format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: {values}, key: ticker, not_found: [404]{settings} }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
{fetch}
      - name: write
        command: echo "$ARC_ITEM_TICKER" >> log.txt
        depends_on: ["build/companies/{{{{ticker}}}}.csv"]
  - name: all_companies
    sql: all.sql
"#,
        site.url
    )
}

fn logged(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("log.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[track_caller]
fn run_ok(dir: &Path) {
    let (code, stdout, stderr) = run(dir);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
}

fn state_of(dir: &Path, step: &str) -> String {
    entry(&log(dir), step)["status"]["state"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn an_unchanged_item_is_asked_about_and_not_downloaded() {
    let site = companies_site();
    let manifest = logged_companies(&site, "[ACME, APEX, ZETA]", "", "");
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    run_ok(dir.path());
    assert_eq!(logged(dir.path()), ["ACME", "APEX", "ZETA"]);
    site.asked();
    site.sent();

    run_ok(dir.path());
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv", "/ZETA.csv"]);
    assert!(site.sent().is_empty());
    assert_eq!(logged(dir.path()), ["ACME", "APEX", "ZETA"]);
    assert_eq!(state_of(dir.path(), "write"), "skipped");
    assert_eq!(state_of(dir.path(), "all_companies"), "skipped");

    // Only the item whose source changed is downloaded and worked through again.
    site.page("/APEX.csv", 200, "ticker,price\nAPEX,21\n");
    run_ok(dir.path());
    assert_eq!(site.sent(), ["/APEX.csv"]);
    assert_eq!(logged(dir.path()), ["ACME", "APEX", "ZETA", "APEX"]);
    assert_eq!(state_of(dir.path(), "all_companies"), "success");
}

#[test]
fn what_follows_a_list_runs_only_when_it_changed() {
    let site = companies_site();
    let manifest = logged_companies(&site, "[ACME, APEX, ZETA]", "", "")
        + r#"  - name: one_company
    sql: one.sql
  - name: outcomes
    sql: outcomes.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("all.sql", ALL_COMPANIES_SQL),
        (
            "one.sql",
            "CREATE OR REPLACE TABLE one_company AS SELECT * FROM read_csv('build/companies/ACME.csv')",
        ),
        (
            "outcomes.sql",
            "CREATE OR REPLACE TABLE outcomes AS SELECT ticker, outcome, attempts FROM company_files_items",
        ),
    ]);
    run_ok(dir.path());
    run_ok(dir.path());
    for step in ["all_companies", "one_company", "outcomes"] {
        assert_eq!(state_of(dir.path(), step), "skipped", "{step}");
    }
    site.page("/APEX.csv", 200, "ticker,price\nAPEX,21\n");
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "all_companies"), "success");
    assert_eq!(state_of(dir.path(), "one_company"), "success");
    assert_eq!(state_of(dir.path(), "outcomes"), "skipped");
}

#[test]
fn a_delisted_company_leaves_the_table() {
    let site = companies_site();
    let manifest = logged_companies(
        &site,
        "[ACME, APEX, ZETA]",
        "",
        "        retry: { max_attempts: 3, backoff_sec: 0.01 }",
    );
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    run_ok(dir.path());
    site.asked();
    site.page("/APEX.csv", 404, "gone");
    run_ok(dir.path());
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv", "/ZETA.csv"]);
    assert!(!dir.path().join("build/companies/APEX.csv").exists());
    assert!(!dir.path().join("build/companies/APEX.csv.arcmeta").exists());
    assert_eq!(
        rows(dir.path(), "SELECT ticker FROM all_companies ORDER BY 1"),
        [["ACME"], ["ZETA"]]
    );
    let found = rows(
        dir.path(),
        "SELECT outcome, message FROM company_files_items WHERE ticker = 'APEX'",
    );
    assert_eq!(found[0][0], "not_found");
    assert!(found[0][1].contains("404"), "{found:?}");
}

#[test]
fn publishing_goes_on_without_a_company_that_has_gone_and_not_past_a_fault() {
    let site = companies_site();
    let manifest = logged_companies(&site, "[ACME, APEX, ZETA]", "", "")
        + "  - name: publish\n    command: cp build/companies/*.csv published/\n    depends_on: [all_companies]\n";
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("all.sql", ALL_COMPANIES_SQL),
        ("published/.keep", ""),
    ]);
    site.page("/APEX.csv", 500, "fault");
    let (code, _, _) = run(dir.path());
    assert_ne!(code, Some(0));
    assert!(!dir.path().join("published/ACME.csv").exists());
    site.page("/APEX.csv", 404, "gone");
    run_ok(dir.path());
    assert!(dir.path().join("published/ACME.csv").exists());
    assert!(!dir.path().join("published/APEX.csv").exists());
}

const GOOD_FOR_12H: &str = r#"        preconditions:
          - modified_after: { path: "build/companies/{{ticker}}.csv", period: 12h }"#;

#[test]
fn a_period_says_when_to_ask_even_about_a_company_that_has_gone() {
    let site = companies_site();
    site.page("/APEX.csv", 404, "gone");
    let pausing =
        |fetch: &str| logged_companies(&site, "[ACME, APEX, ZETA]", ", pause_sec: 5", fetch);
    let quick = logged_companies(&site, "[ACME, APEX, ZETA]", "", GOOD_FOR_12H);
    let dir = folder(&[("arcform.yaml", &quick), ("all.sql", ALL_COMPANIES_SQL)]);
    let items = "SELECT * FROM company_files_items ORDER BY ticker";
    run_ok(dir.path());
    let first = rows(dir.path(), items);
    site.asked();

    std::fs::write(dir.path().join("arcform.yaml"), pausing(GOOD_FOR_12H)).unwrap();
    let start = Instant::now();
    run_ok(dir.path());
    assert!(start.elapsed().as_secs_f64() < 5.0, "no item took a pause");
    assert!(site.asked().is_empty());
    // Each item reads as its last run left it, `asked_at` and `attempts` included.
    assert_eq!(rows(dir.path(), items), first);
    assert_eq!(state_of(dir.path(), "all_companies"), "skipped");

    // The answer is good for the question that was asked, and for nothing else.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        quick.replace(".csv\", out", ".csv?v=2\", out"),
    )
    .unwrap();
    for ticker in ["ACME", "APEX", "ZETA"] {
        site.page(&format!("/{ticker}.csv?v=2"), 200, "ticker,price\nX,1\n");
    }
    run_ok(dir.path());
    assert_eq!(site.asked().len(), 3);
    assert!(dir.path().join("build/companies/APEX.csv").exists());
}

#[test]
fn a_missing_company_is_asked_about_again_when_its_period_ends_or_404_counts_no_more() {
    let site = companies_site();
    site.page("/APEX.csv", 404, "gone");
    let short = GOOD_FOR_12H.replace("12h", "2s");
    let manifest = logged_companies(&site, "[ACME, APEX]", "", &short);
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    run_ok(dir.path());
    std::thread::sleep(std::time::Duration::from_millis(3100));
    site.asked();
    run_ok(dir.path());
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv"]);

    let long = logged_companies(&site, "[ACME, APEX]", "", GOOD_FOR_12H);
    std::fs::write(dir.path().join("arcform.yaml"), &long).unwrap();
    run_ok(dir.path());
    site.asked();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        long.replace("not_found: [404]", "not_found: [410]"),
    )
    .unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_ne!(code, Some(0));
    assert!(stderr.contains("1 of 2 items failed: APEX"), "{stderr}");
    assert_eq!(site.asked(), ["/APEX.csv"]);
}

#[test]
fn a_list_where_nothing_was_found_is_asked_about_again() {
    let site = Site::start();
    let manifest = logged_companies(&site, "[ACME, APEX]", "", GOOD_FOR_12H);
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    let (code, _, stderr) = run(dir.path());
    assert_ne!(code, Some(0));
    assert!(stderr.contains("none of the 2 items was found"), "{stderr}");
    site.page("/ACME.csv", 200, "ticker,price\nACME,10\n");
    site.page("/APEX.csv", 200, "ticker,price\nAPEX,20\n");
    run_ok(dir.path());
}

#[test]
fn a_pinned_item_is_never_asked_about_again() {
    use sha2::{Digest, Sha256};
    let site = companies_site();
    let values: Vec<String> = [("ACME", 10), ("APEX", 20)]
        .iter()
        .map(|(ticker, price)| {
            let body = format!("ticker,price\n{ticker},{price}\n");
            format!(
                "{{ ticker: {ticker}, sha: \"{:x}\" }}",
                Sha256::digest(body.as_bytes())
            )
        })
        .collect();
    let manifest = logged_companies(&site, &format!("[{}]", values.join(", ")), "", "")
        .replace("}}.csv\" }", "}}.csv\", sha256: \"{{sha}}\" }");
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    run_ok(dir.path());
    site.asked();
    run_ok(dir.path());
    assert!(site.asked().is_empty());
    assert_eq!(state_of(dir.path(), "fetch_company"), "skipped");

    // A file changed by hand no longer holds the pinned bytes.
    std::fs::write(dir.path().join("build/companies/ACME.csv"), "x\n1\n").unwrap();
    run_ok(dir.path());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/companies/ACME.csv")).unwrap(),
        "ticker,price\nACME,10\n"
    );
}

#[test]
fn a_failed_item_is_picked_up_next_time() {
    let site = companies_site();
    site.pages("/APEX.csv", &[(500, "x"), (200, "ticker,price\nAPEX,20\n")]);
    let manifest = logged_companies(&site, "[ACME, APEX, ZETA]", "", "");
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    let (code, _, _) = run(dir.path());
    assert_ne!(code, Some(0));
    assert_eq!(logged(dir.path()), ["ACME", "ZETA"]);
    site.sent();
    run_ok(dir.path());
    assert_eq!(site.sent(), ["/APEX.csv"]);
    assert_eq!(logged(dir.path()), ["ACME", "ZETA", "APEX"]);
}

#[test]
fn a_changed_step_runs_again_for_each_item_and_force_runs_everything() {
    let site = companies_site();
    let manifest = logged_companies(&site, "[ACME, APEX, ZETA]", "", "");
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    run_ok(dir.path());
    site.sent();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest.replace("echo \"$ARC", "echo \"2$ARC"),
    )
    .unwrap();
    run_ok(dir.path());
    assert!(site.sent().is_empty());
    assert_eq!(logged(dir.path())[3..], ["2ACME", "2APEX", "2ZETA"]);

    site.asked();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir.path())
        .args(["run", "--force"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(site.asked().len(), 3);
    assert_eq!(logged(dir.path()).len(), 9);
}

/// A step that arc can't see reading an earlier step's file still follows it, and goes on
/// being due when the run that changed the file stopped before reaching it.
#[test]
fn a_later_step_follows_an_earlier_one_it_doesnt_name() {
    let site = companies_site();
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: fetch
        op: http_fetch@1
        with: {{ url: "{}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
      - name: gate
        command: test ! -f stop
      - name: note
        command: echo "$ARC_ITEM_TICKER" >> log.txt
        depends_on: [settings.txt]
"#,
        site.url
    )
    // `gate` says what it reads, so it is passed over while nothing changed.
    .replace(
        "test ! -f stop",
        "test ! -f stop\n        depends_on: [settings.txt]",
    );
    let dir = folder(&[("arcform.yaml", &manifest), ("settings.txt", "1")]);
    run_ok(dir.path());
    run_ok(dir.path());
    assert_eq!(logged(dir.path()).len(), 2);

    site.page("/APEX.csv", 200, "ticker,price\nAPEX,21\n");
    std::fs::write(dir.path().join("stop"), "").unwrap();
    let (code, _, _) = run(dir.path());
    assert_ne!(code, Some(0));
    std::fs::remove_file(dir.path().join("stop")).unwrap();
    run_ok(dir.path());
    assert_eq!(logged(dir.path())[2..], ["APEX"]);
}

/// A command that doesn't say what it reads runs for each item on every run, as it does
/// outside a list.
#[test]
fn a_command_that_names_no_reads_runs_every_time() {
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: b
    for_each: { values: [x], key: k }
    steps:
      - name: note
        command: cat hidden.txt >> log.txt
"#;
    let dir = folder(&[("arcform.yaml", manifest), ("hidden.txt", "1\n")]);
    run_ok(dir.path());
    run_ok(dir.path());
    assert_eq!(logged(dir.path()).len(), 2);
}

#[test]
fn a_fetch_outside_a_list_still_isnt_asked_again() {
    let site = companies_site();
    let manifest = format!(
        "name: p\ndb: build/p.duckdb\nsteps:\n  - name: fetch\n    op: http_fetch@1\n    with: {{ url: \"{}/ACME.csv\", out: build/a.csv }}\n",
        site.url
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    run_ok(dir.path());
    site.asked();
    run_ok(dir.path());
    assert!(site.asked().is_empty());
    assert_eq!(
        entry(&log(dir.path()), "fetch")["status"],
        json!({"state": "skipped", "skip_reason": "hash_clean"})
    );
}

/// Two lists with opposite conditions fill one table. Neither trusts its own record of the
/// table once the other has filled it.
#[test]
fn a_list_fills_its_table_again_after_another_condition_filled_it() {
    let manifest_for = |mode: &str| {
        let list = |name: &str| {
            format!(
                r#"  - name: {name}
    only_if: "SELECT '{mode}' = '{name}'"
    for_each: {{ values: [x], key: k }}
    steps:
      - name: fill_{name}
        op: convert_charset@1
        with: {{ input: raw_{name}, output: "clean_{{{{k}}}}", column: txt }}
"#
            )
        };
        format!(
            "name: p\ndb: build/p.duckdb\nsteps:\n  - name: raw\n    sql: raw.sql\n{}{}",
            list("full"),
            list("incr")
        )
    };
    let dir = folder(&[
        (
            "raw.sql",
            "CREATE OR REPLACE TABLE raw_full AS SELECT 'full' AS txt; \
             CREATE OR REPLACE TABLE raw_incr AS SELECT 'incr' AS txt;",
        ),
        ("arcform.yaml", ""),
    ]);
    for (mode, state) in [
        ("full", "success"),
        ("full", "skipped"),
        ("incr", "success"),
        ("full", "success"),
        ("full", "skipped"),
    ] {
        std::fs::write(dir.path().join("arcform.yaml"), manifest_for(mode)).unwrap();
        run_ok(dir.path());
        assert_eq!(rows(dir.path(), "SELECT txt FROM clean_x"), [[mode]]);
        assert_eq!(state_of(dir.path(), &format!("fill_{mode}")), state);
    }
}

/// A list that stopped part-way may have filled some of a table that another list, with the
/// opposite condition, filled before it.
#[test]
fn a_list_fills_its_table_again_after_another_condition_stopped_part_way() {
    let manifest_for = |mode: &str| {
        let list = |name: &str| {
            format!(
                r#"  - name: {name}
    only_if: "SELECT '{mode}' = '{name}'"
    for_each: {{ values: [x, y], key: k }}
    steps:
      - name: gate_{name}
        command: test ! -f "stop_$ARC_ITEM_K" && echo ok > "build/{name}_$ARC_ITEM_K_FILE.gate"
        produces: ["build/{name}_{{{{k}}}}.gate"]
      - name: fill_{name}
        op: convert_charset@1
        with: {{ input: "raw_{name}_{{{{k}}}}", output: "clean_{{{{k}}}}", column: txt }}
"#
            )
        };
        format!(
            "name: p\ndb: build/p.duckdb\nsteps:\n  - name: raw\n    sql: raw.sql\n{}{}",
            list("incr"),
            list("full")
        )
    };
    let dir = folder(&[
        (
            "raw.sql",
            "CREATE OR REPLACE TABLE raw_full_x AS SELECT 'full' AS txt; \
             CREATE OR REPLACE TABLE raw_full_y AS SELECT 'full' AS txt; \
             CREATE OR REPLACE TABLE raw_incr_x AS SELECT 'incr' AS txt; \
             CREATE OR REPLACE TABLE raw_incr_y AS SELECT 1 AS other;",
        ),
        ("arcform.yaml", &manifest_for("full")),
        ("build/.keep", ""),
    ]);
    run_ok(dir.path());
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("incr")).unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_ne!(code, Some(0));
    assert!(stderr.contains("1 of 2 items failed: y"), "{stderr}");
    assert_eq!(rows(dir.path(), "SELECT txt FROM clean_x"), [["incr"]]);

    // `full` takes over, and stops before it has filled `clean_x`. It still owes that.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full")).unwrap();
    std::fs::write(dir.path().join("stop_x"), "").unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_ne!(code, Some(0));
    assert!(stderr.contains("1 of 2 items failed: x"), "{stderr}");
    std::fs::remove_file(dir.path().join("stop_x")).unwrap();
    run_ok(dir.path());
    assert_eq!(rows(dir.path(), "SELECT txt FROM clean_x"), [["full"]]);
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "fill_full"), "skipped");
}

#[test]
fn a_list_skipped_for_an_earlier_condition_runs_every_step_when_it_resumes() {
    let manifest_for = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: gate
    only_if: "SELECT '{mode}' = 'on'"
    steps:
      - name: src
        sql: src.sql
  - name: notes
    only_if: "SELECT count(*) > 0 FROM src"
    for_each: {{ values: [x], key: k }}
    steps:
      - name: note
        command: echo "$ARC_ITEM_K" >> log.txt
        depends_on: [settings.txt]
"#
        )
    };
    let dir = folder(&[
        ("src.sql", "CREATE OR REPLACE TABLE src AS SELECT 1 AS n;"),
        ("settings.txt", "1"),
        ("arcform.yaml", ""),
    ]);
    for (mode, lines) in [("on", 1), ("on", 1), ("off", 1), ("on", 2), ("on", 2)] {
        std::fs::write(dir.path().join("arcform.yaml"), manifest_for(mode)).unwrap();
        run_ok(dir.path());
        assert_eq!(logged(dir.path()).len(), lines, "{mode}");
    }
}

#[test]
fn when_a_source_was_asked_outlasts_a_run_that_stopped_part_way() {
    let site = companies_site();
    let quick = logged_companies(&site, "[ACME]", "", GOOD_FOR_12H);
    let slow = quick
        .replace("name: p\n", "name: p\ntimeout_sec: 4\n")
        .replace(
            "command: echo",
            "command: while [ ! -f go ]; do :; done; echo",
        );
    let dir = folder(&[("arcform.yaml", &slow), ("all.sql", ALL_COMPANIES_SQL)]);
    let (code, _, _) = run(dir.path());
    assert_ne!(code, Some(0));
    assert_eq!(site.asked(), ["/ACME.csv"]);
    std::fs::write(dir.path().join("arcform.yaml"), &quick).unwrap();
    run_ok(dir.path());
    assert!(site.asked().is_empty());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT asked_at IS NOT NULL FROM company_files_items"
        ),
        [["true"]]
    );
}

#[test]
fn a_step_that_fails_before_the_fetch_leaves_what_the_source_said() {
    let site = companies_site();
    site.page("/APEX.csv", 404, "gone");
    let manifest = logged_companies(&site, "[ACME, APEX]", "", GOOD_FOR_12H).replace(
        "      - name: fetch_company\n",
        r#"      - name: gate
        command: test ! -f stop && echo ok > "build/$ARC_ITEM_TICKER_FILE.gate"
        produces: ["build/{{ticker}}.gate"]
      - name: fetch_company
"#,
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("all.sql", ALL_COMPANIES_SQL),
        ("build/.keep", ""),
    ]);
    let items = "SELECT ticker, outcome, asked_at FROM company_files_items ORDER BY ticker";
    run_ok(dir.path());
    let first = rows(dir.path(), items);
    site.asked();
    std::fs::write(dir.path().join("stop"), "").unwrap();
    let (code, _, _) = run(dir.path());
    assert_ne!(code, Some(0));
    std::fs::remove_file(dir.path().join("stop")).unwrap();
    run_ok(dir.path());
    assert!(site.asked().is_empty());
    assert_eq!(rows(dir.path(), items), first);
}

/// With no precondition to vouch for a step, a read arc can't see is never taken as unchanged,
/// and a folder is read as one however it is written.
#[test]
fn a_step_follows_a_folder_written_without_a_slash_and_a_read_that_isnt_there() {
    let manifest = |reads: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: b
    for_each: {{ values: [x], key: k }}
    steps:
      - name: join
        command: cat data/raw/*.txt > "build/$ARC_ITEM_K_FILE.txt"
        depends_on: [{reads}]
        produces: ["build/{{{{k}}}}.txt"]
"#
        )
    };
    let dir = folder(&[
        ("data/raw/a.txt", "1\n"),
        ("arcform.yaml", &manifest("data/raw")),
        ("build/.keep", ""),
    ]);
    run_ok(dir.path());
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "join"), "skipped");
    std::fs::write(dir.path().join("data/raw/a.txt"), "2\n").unwrap();
    run_ok(dir.path());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/x.txt")).unwrap(),
        "2\n"
    );

    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest("data/raw, data/not_here.txt"),
    )
    .unwrap();
    run_ok(dir.path());
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "join"), "success");
}

/// A pause is there for the source's sake, so it follows an item whose `fresh` asked it.
#[test]
fn an_item_passed_over_by_asking_its_source_still_takes_the_pause() {
    let site = companies_site();
    let fresh =
        "        preconditions:\n          - fresh: { path: \"build/companies/{{ticker}}.csv\" }";
    let list = |settings: &str| logged_companies(&site, "[ACME, APEX]", settings, fresh);
    let dir = folder(&[("arcform.yaml", &list("")), ("all.sql", ALL_COMPANIES_SQL)]);
    run_ok(dir.path());
    site.asked();
    std::fs::write(dir.path().join("arcform.yaml"), list(", pause_sec: 3")).unwrap();
    let start = Instant::now();
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "fetch_company"), "skipped");
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv"]);
    assert!(start.elapsed().as_secs_f64() >= 3.0, "no pause was taken");
}

/// The other taker of a list's table may be a plain conditional block, which names one of the
/// tables the list fills.
#[test]
fn a_conditional_block_fills_its_table_again_after_a_list_stopped_part_way() {
    let manifest_for = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: raw
    sql: raw.sql
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [x, y], key: k }}
    steps:
      - name: fill_incr
        op: convert_charset@1
        with: {{ input: "raw_{{{{k}}}}", output: "clean_{{{{k}}}}", column: txt }}
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    steps:
      - name: fill_full
        sql: full.sql
"#
        )
    };
    let dir = folder(&[
        (
            "raw.sql",
            "CREATE OR REPLACE TABLE raw_x AS SELECT 'incr' AS txt; \
             CREATE OR REPLACE TABLE raw_y AS SELECT 1 AS other;",
        ),
        (
            "full.sql",
            "CREATE OR REPLACE TABLE clean_x AS SELECT 'full' AS txt;",
        ),
        ("arcform.yaml", &manifest_for("full")),
    ]);
    run_ok(dir.path());
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("incr")).unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_ne!(code, Some(0));
    assert!(stderr.contains("1 of 2 items failed: y"), "{stderr}");
    assert_eq!(rows(dir.path(), "SELECT txt FROM clean_x"), [["incr"]]);

    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full")).unwrap();
    run_ok(dir.path());
    assert_eq!(rows(dir.path(), "SELECT txt FROM clean_x"), [["full"]]);
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "fill_full"), "skipped");
}

/// The same two takers the other way about: the plain block fills one of the list's tables
/// and the run stops before it reaches the list.
#[test]
fn a_list_fills_its_table_again_after_a_conditional_block_filled_one_of_them() {
    let manifest_for = |mode: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: raw
    sql: raw.sql
  - name: full
    only_if: "SELECT '{mode}' = 'full'"
    steps:
      - name: fill_full
        sql: full.sql
      - name: stop
        sql: stop.sql
  - name: incr
    only_if: "SELECT '{mode}' = 'incr'"
    for_each: {{ values: [x, y], key: k }}
    steps:
      - name: fill_incr
        op: convert_charset@1
        with: {{ input: "raw_{{{{k}}}}", output: "clean_{{{{k}}}}", column: txt }}
"#
        )
    };
    let dir = folder(&[
        (
            "raw.sql",
            "CREATE OR REPLACE TABLE raw_x AS SELECT 'incr' AS txt; \
             CREATE OR REPLACE TABLE raw_y AS SELECT 'incr' AS txt;",
        ),
        (
            "full.sql",
            "CREATE OR REPLACE TABLE clean_x AS SELECT 'full' AS txt;",
        ),
        (
            "stop.sql",
            "CREATE OR REPLACE TABLE stopped AS SELECT error('stop') AS e;",
        ),
        ("arcform.yaml", &manifest_for("incr")),
    ]);
    run_ok(dir.path());
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("full")).unwrap();
    let (code, _, _) = run(dir.path());
    assert_ne!(code, Some(0));
    assert_eq!(rows(dir.path(), "SELECT txt FROM clean_x"), [["full"]]);

    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("incr")).unwrap();
    run_ok(dir.path());
    assert_eq!(rows(dir.path(), "SELECT txt FROM clean_x"), [["incr"]]);
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "fill_incr"), "skipped");
}

#[test]
fn a_period_holds_for_a_missing_item_after_a_step_that_leaves_no_file() {
    let site = companies_site();
    site.page("/APEX.csv", 404, "gone");
    let manifest = logged_companies(&site, "[ACME, APEX]", "", GOOD_FOR_12H).replace(
        "      - name: fetch_company\n",
        r#"      - name: gate
        command: test -f settings.txt
        depends_on: [settings.txt]
      - name: fetch_company
"#,
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("all.sql", ALL_COMPANIES_SQL),
        ("settings.txt", "1"),
    ]);
    run_ok(dir.path());
    site.asked();
    run_ok(dir.path());
    assert!(site.asked().is_empty());
    std::fs::write(dir.path().join("settings.txt"), "2").unwrap();
    run_ok(dir.path());
    assert_eq!(site.asked(), ["/ACME.csv", "/APEX.csv"]);
}

/// A command that declares nothing runs every time, and that alone is no reason to do the
/// rest of the item again.
#[test]
fn a_command_that_declares_nothing_doesnt_make_the_rest_of_the_item_due() {
    let site = companies_site();
    site.page("/APEX.csv", 404, "gone");
    let manifest = logged_companies(&site, "[ACME, APEX]", "", GOOD_FOR_12H).replace(
        "      - name: fetch_company\n",
        r#"      - name: make_room
        command: mkdir -p build/room && echo ran >> rooms.txt
      - name: fetch_company
"#,
    );
    let dir = folder(&[("arcform.yaml", &manifest), ("all.sql", ALL_COMPANIES_SQL)]);
    run_ok(dir.path());
    site.asked();
    run_ok(dir.path());
    let rooms = std::fs::read_to_string(dir.path().join("rooms.txt")).unwrap();
    assert_eq!(rooms.lines().count(), 4);
    assert!(site.asked().is_empty());
    assert_eq!(logged(dir.path()), ["ACME"]);
}

/// Two conditions may both hold when their blocks make different things, even where the
/// list's pattern covers the other block's name. Neither is a reason to run the other again.
#[test]
fn blocks_that_both_say_yes_and_share_nothing_settle() {
    let list = r#"  - name: parts
    only_if: "SELECT true"
    for_each: { values: [a, b], key: k }
    steps:
      - name: fill
        op: convert_charset@1
        with: { input: raw, output: "clean_{{k}}", column: txt }
"#;
    let plain = r#"  - name: total
    only_if: "SELECT true"
    steps:
      - name: sum
        sql: sum.sql
"#;
    for blocks in [[plain, list], [list, plain]] {
        let manifest = format!(
            "name: p\ndb: build/p.duckdb\nsteps:\n  - name: raw\n    sql: raw.sql\n{}",
            blocks.concat()
        );
        let dir = folder(&[
            (
                "raw.sql",
                "CREATE OR REPLACE TABLE raw AS SELECT 'x' AS txt;",
            ),
            (
                "sum.sql",
                "CREATE OR REPLACE TABLE clean_total AS SELECT 1 AS n;",
            ),
            ("arcform.yaml", &manifest),
        ]);
        run_ok(dir.path());
        for _ in 0..2 {
            run_ok(dir.path());
            assert_eq!(state_of(dir.path(), "sum"), "skipped");
            assert_eq!(state_of(dir.path(), "fill"), "skipped");
        }
    }
}

/// A command that runs every time and makes a table, which arc can't compare as it does a
/// file, makes the steps after it run again: nothing says what it left is the same.
#[test]
fn a_command_that_makes_something_arc_cant_compare_makes_later_steps_due() {
    let dir = folder(&[
        (
            "raw.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'x' AS txt;",
        ),
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: raw
    sql: raw.sql
  - name: parts
    for_each: { values: [a, b], key: k }
    steps:
      - name: load
        command: echo "$ARC_ITEM_K"
        produces: ["seen_{{k}}"]
      - name: fill
        op: convert_charset@1
        with: { input: raw, output: "clean_{{k}}", column: txt }
"#,
        ),
    ]);
    for _ in 0..2 {
        run_ok(dir.path());
        assert_eq!(state_of(dir.path(), "fill"), "success");
    }
}

// =========================================================================
// Task 8: An item's tables, stacked
// =========================================================================

fn stacked_companies_manifest(site: &Site, values: &str, extra_inner: &str, after: &str) -> String {
    format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: {values}, key: ticker, not_found: [404] }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{url}/{{{{ticker}}}}.csv", out: "build/companies/{{{{ticker}}}}.csv" }}
      - name: read_company
        sql: read_company.sql
{extra_inner}{after}"#,
        url = site.url
    )
}

const READ_COMPANY_SQL: &str =
    "CREATE OR REPLACE TABLE prices AS SELECT * FROM read_csv('build/companies/{{ticker}}.csv')";

#[test]
fn each_items_rows_land_in_one_table() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price,volume\n10,7\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    site.page("/ZETA.csv", 200, "price\n30\n");
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", "", "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, price, volume FROM prices ORDER BY 1"
        ),
        [
            ["ACME", "10", "7"],
            ["APEX", "20", "NULL"],
            ["ZETA", "30", "NULL"]
        ]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT column_name FROM (DESCRIBE prices) LIMIT 1"
        ),
        [["ticker"]]
    );
}

#[test]
fn a_column_that_changes_type_is_named() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\nn/a\n");
    site.page("/ZETA.csv", 200, "price\n30\n");
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", "", "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains(
            "block 'company_files': column 'price' of 'prices' is BIGINT for ACME and VARCHAR \
             for APEX; cast it in read_company so each item gives one type"
        ),
        "stderr:\n{stderr}"
    );
}

#[test]
fn a_clash_is_fixed_by_editing_the_step() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price,volume\n10,7\n");
    site.page("/APEX.csv", 200, "price\nn/a\n");
    site.page("/ZETA.csv", 200, "price\n30\n");
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", "", "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
    ]);

    // First run fails on BIGINT vs VARCHAR.
    let (code, _, _) = run(dir.path());
    assert_eq!(code, Some(1));

    // Cast price to VARCHAR in read_company -> next run succeeds with VARCHAR.
    std::fs::write(
        dir.path().join("read_company.sql"),
        "CREATE OR REPLACE TABLE prices AS \
         SELECT CAST(price AS VARCHAR) AS price, * EXCLUDE (price) \
         FROM read_csv('build/companies/{{ticker}}.csv')",
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT column_type FROM (DESCRIBE prices) WHERE column_name = 'price'"
        ),
        [["VARCHAR"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, price, volume FROM prices ORDER BY 1"
        ),
        [
            ["ACME", "10", "7"],
            ["APEX", "n/a", "NULL"],
            ["ZETA", "30", "NULL"]
        ]
    );

    // Dropping volume in read_company removes it from prices.
    std::fs::write(
        dir.path().join("read_company.sql"),
        "CREATE OR REPLACE TABLE prices AS \
         SELECT CAST(price AS VARCHAR) AS price \
         FROM read_csv('build/companies/{{ticker}}.csv')",
    )
    .unwrap();
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT column_name FROM (DESCRIBE prices) WHERE column_name = 'volume'"
        ),
        Vec::<Vec<String>>::new()
    );

    // Overnight change: all files start numeric (no cast), then all change to text without editing SQL.
    let site2 = Site::start();
    site2.page("/ACME.csv", 200, "price\n10\n");
    site2.page("/APEX.csv", 200, "price\n20\n");
    site2.page("/ZETA.csv", 200, "price\n30\n");
    let manifest2 = stacked_companies_manifest(&site2, "[ACME, APEX, ZETA]", "", "");
    let dir2 = folder(&[
        ("arcform.yaml", &manifest2),
        ("read_company.sql", READ_COMPANY_SQL),
    ]);
    run_ok(dir2.path());
    assert_eq!(
        rows(
            dir2.path(),
            "SELECT column_type FROM (DESCRIBE prices) WHERE column_name = 'price'"
        ),
        [["BIGINT"]]
    );
    site2.page("/ACME.csv", 200, "price\nten\n");
    site2.page("/APEX.csv", 200, "price\ntwenty\n");
    site2.page("/ZETA.csv", 200, "price\nthirty\n");
    run_ok(dir2.path());
    assert_eq!(
        rows(
            dir2.path(),
            "SELECT column_type FROM (DESCRIBE prices) WHERE column_name = 'price'"
        ),
        [["VARCHAR"]]
    );
    assert_eq!(
        rows(dir2.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "ten"], ["APEX", "twenty"], ["ZETA", "thirty"]]
    );
}

#[test]
fn types_come_through_whole() {
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: typed_list
    for_each: { values: [A, B], key: id }
    steps:
      - name: make_typed
        sql: make_typed.sql
"#;
    let sql = r#"CREATE OR REPLACE TABLE typed_out AS
SELECT
  123456789012345678901234567890::HUGEINT AS h,
  123.4567::DECIMAL(18,4) AS d,
  TIMESTAMPTZ '2026-01-02 03:04:05+00' AS ts,
  {'a': 1, 'b': '{{id}}'} AS st"#;
    let dir = folder(&[("arcform.yaml", manifest), ("make_typed.sql", sql)]);
    run_ok(dir.path());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT typeof(h), typeof(d), typeof(ts), typeof(st) FROM typed_out LIMIT 1"
        ),
        [[
            "HUGEINT",
            "DECIMAL(18,4)",
            "TIMESTAMP WITH TIME ZONE",
            "STRUCT(a INTEGER, b VARCHAR)"
        ]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT id, st.b FROM typed_out ORDER BY 1"),
        [["A", "A"], ["B", "B"]]
    );
}

#[test]
fn an_items_own_column_named_as_the_key() {
    // 1. Values equal to the item's key are kept once as the first column.
    let site = Site::start();
    site.page("/ACME.csv", 200, "price,ticker\n10,ACME\n");
    site.page("/APEX.csv", 200, "price,ticker\n20,APEX\n");
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX]", "", "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
    ]);
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT column_name FROM (DESCRIBE prices)"),
        [["ticker"], ["price"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"]]
    );

    // 2. A row whose `ticker` doesn't match the item's key fails naming the table and step.
    site.page("/APEX.csv", 200, "price,ticker\n20,WRONG\n");
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains(
            "'prices' already has a column 'ticker' that doesn't hold the item's key: \
             rename it in read_company"
        ),
        "stderr:\n{stderr}"
    );
}

#[test]
fn one_item_never_reads_another() {
    let site = Site::start();
    site.page("/A*B.csv", 200, "price\n10\n");
    site.page("/AxB.csv", 200, "price\n20\n");
    let manifest = stacked_companies_manifest(&site, r#"["A*B", "AxB"]"#, "", "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
    ]);
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1, 2"),
        [["A*B", "10"], ["AxB", "20"]]
    );
}

#[test]
fn a_value_is_only_filled_in_inside_quotes() {
    // 1. Unquoted `{{ticker}}` is refused before the run, naming the step.
    let bad_manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: read_company
        sql: read_company.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", bad_manifest),
        (
            "read_company.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT {{ticker}} AS t",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("step 'read_company'"),
        "expected refusal to name step 'read_company':\n{stderr}"
    );
    assert!(!has_log(dir.path()));

    // 2. A value holding `'` comes back whole from `SELECT '{{name}}'`.
    let good_manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each:
      key: ticker
      values:
        - { ticker: OB, name: "O'Brien's Co." }
    steps:
      - name: read_company
        sql: read_company.sql
"#;
    let dir2 = folder(&[
        ("arcform.yaml", good_manifest),
        (
            "read_company.sql",
            "CREATE OR REPLACE TABLE names AS SELECT '{{name}}' AS company_name",
        ),
    ]);
    run_ok(dir2.path());
    assert_eq!(
        rows(dir2.path(), "SELECT ticker, company_name FROM names"),
        [["OB", "O'Brien's Co."]]
    );
}

#[test]
fn an_item_cant_write_a_shared_table() {
    for (sql, target) in [
        ("CREATE TABLE main.x AS SELECT 1 AS n", "main.x"),
        ("INSERT INTO listed VALUES ('NEW')", "listed"),
    ] {
        let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: make_listed
    sql: make_listed.sql
  - name: company_files
    for_each: { table: listed, key: ticker }
    steps:
      - name: read_company
        sql: read_company.sql
"#;
        let dir = folder(&[
            ("arcform.yaml", manifest),
            (
                "make_listed.sql",
                "CREATE OR REPLACE TABLE listed AS SELECT 'ACME' AS ticker",
            ),
            ("read_company.sql", sql),
        ]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(
            code,
            Some(1),
            "sql={sql}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let expected = format!(
            "step 'read_company' writes '{target}', which each item shares: write a table \
             without a schema, and arc stacks them"
        );
        assert!(
            stderr.contains(&expected),
            "sql={sql}\nexpected `{expected}`:\n{stderr}"
        );
        assert!(!has_log(dir.path()));
    }
}

#[test]
fn an_item_never_reaches_last_runs_table() {
    let cases: &[(&str, &str)] = &[
        (
            "DROP TABLE IF EXISTS prices; CREATE TABLE prices AS SELECT 1 AS price",
            "use CREATE OR REPLACE TABLE",
        ),
        ("TRUNCATE TABLE prices", "read_company"),
        ("ALTER TABLE prices ADD COLUMN x INT", "read_company"),
        ("INSERT INTO prices VALUES (1)", "read_company"),
        ("UPDATE prices SET price = 2", "read_company"),
        ("DELETE FROM prices", "read_company"),
        (
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM prices",
            "read_company",
        ),
    ];
    for (sql, expect_substr) in cases {
        let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: read_company
        sql: read_company.sql
"#;
        let dir = folder(&[("arcform.yaml", manifest), ("read_company.sql", sql)]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(
            code,
            Some(1),
            "sql={sql}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("step 'read_company'") && stderr.contains(expect_substr),
            "sql={sql}\nexpected step 'read_company' and `{expect_substr}`:\n{stderr}"
        );
        assert!(!has_log(dir.path()));
    }

    // Also: a second step reading a table a third step makes (before the item has made it).
    let manifest_order = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: peek_early
        sql: peek_early.sql
      - name: read_company
        sql: read_company.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", manifest_order),
        (
            "peek_early.sql",
            "CREATE OR REPLACE TABLE peeked AS SELECT * FROM prices",
        ),
        (
            "read_company.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 1 AS price",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("peek_early") || stderr.contains("dependency order"),
        "stderr:\n{stderr}"
    );
    assert!(!has_log(dir.path()));
}

#[test]
fn an_operator_on_an_items_table_is_refused() {
    // 1. parquet_export reading an item's private table `prices` is refused by name.
    let bad = r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: read_company
        sql: read_company.sql
      - name: export_prices
        op: parquet_export@1
        with: { input: prices, dest: "build/{{ticker}}.parquet" }
"#;
    let dir = folder(&[
        ("arcform.yaml", bad),
        (
            "read_company.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 10 AS price",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("export_prices") && stderr.contains("parquet_export"),
        "stderr:\n{stderr}"
    );
    assert!(!has_log(dir.path()));

    // 2. parquet_export reading a table made OUTSIDE the block runs cleanly.
    let good = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: company_files
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: export_seed
        op: parquet_export@1
        with: { input: shared_ref, dest: "build/{{ticker}}.parquet" }
"#;
    let dir2 = folder(&[
        ("arcform.yaml", good),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE shared_ref AS SELECT 1 AS v",
        ),
    ]);
    run_ok(dir2.path());
    assert!(dir2.path().join("build/ACME.parquet").is_file());
    assert!(dir2.path().join("build/APEX.parquet").is_file());
}

#[test]
fn a_failed_check_ends_that_item_only() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    site.page("/ZETA.csv", 200, "price\n30\n");
    let check_step = r#"      - name: positive_price
        check: positive_price.sql
        risk: "non-positive price"
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", check_step, "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "positive_price.sql",
            "SELECT price FROM prices WHERE price <= 0",
        ),
    ]);

    // First good run populates `prices`.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );

    // Second run: APEX has bad price (-5); ACME and ZETA still succeed, block fails,
    // and published `prices` still holds the last good run's rows.
    site.page("/ACME.csv", 200, "price\n11\n");
    site.page("/APEX.csv", 200, "price\n-5\n");
    site.page("/ZETA.csv", 200, "price\n33\n");
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    assert_eq!(
        entry(&run_log, "company_files")["block_info"]["counts"],
        json!({"done": 2, "not_found": 0, "failed": 1, "not_run": 0})
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );
}

#[test]
fn a_warning_names_its_items() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n-5\n");
    site.page("/ZETA.csv", 200, "price\n30\n");
    let check_step = r#"      - name: positive_price
        check: positive_price.sql
        severity: warn
        risk: "non-positive price"
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", check_step, "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "positive_price.sql",
            "SELECT price FROM prices WHERE price <= 0",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "-5"], ["ZETA", "30"]]
    );
    let run_log = log(dir.path());
    assert_eq!(
        entry(&run_log, "company_files")["block_info"]["counts"],
        json!({"done": 3, "not_found": 0, "failed": 0, "not_run": 0})
    );
    let items = entry(&run_log, "company_files")["block_info"]["items"]
        .as_array()
        .unwrap();
    let apex = items.iter().find(|it| it["key"] == "APEX").unwrap();
    let apex_check = apex["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "positive_price")
        .unwrap();
    assert_eq!(apex_check["check"]["rows_returned"], 1);
    assert_eq!(apex_check["check"]["sample"], json!([["-5"]]));

    // The check's own entry aggregates all items that ran and shows APEX's sample.
    let check_entry = entry(&run_log, "positive_price");
    assert_eq!(check_entry["check"]["success"], false);
    assert_eq!(check_entry["check"]["severity"], "warn");
    assert_eq!(check_entry["check"]["rows_returned"], 1);
    assert_eq!(check_entry["check"]["sample"], json!([["-5"]]));
    assert_eq!(run_log["run"]["checks"]["warned"], 1);
}

#[test]
fn an_unchanged_items_check_isnt_run_or_called_passed() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    site.page("/ZETA.csv", 200, "price\n30\n");
    let check_step = r#"      - name: positive_price
        check: positive_price.sql
        risk: "non-positive price"
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", check_step, "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "positive_price.sql",
            "SELECT price FROM prices WHERE price <= 0",
        ),
    ]);

    // 1. Run 1: all three run and pass.
    run_ok(dir.path());
    let log1 = log(dir.path());
    assert_eq!(log1["run"]["checks"]["passed"], 1);
    site.sent();

    // 2. Run 2: nothing changed -> all three skip, check is skipped with hash_clean,
    // and run.checks.passed is 0.
    run_ok(dir.path());
    assert!(site.sent().is_empty());
    let log2 = log(dir.path());
    assert_eq!(entry(&log2, "read_company")["status"]["state"], "skipped");
    assert_eq!(entry(&log2, "positive_price")["status"]["state"], "skipped");
    assert_eq!(
        entry(&log2, "positive_price")["status"]["skip_reason"],
        "hash_clean"
    );
    assert!(entry(&log2, "positive_price").get("check").is_none());
    assert_eq!(log2["run"]["checks"]["passed"], 0);

    // 3. Editing the check's SQL runs read_company and the check for all three, and downloads nothing.
    std::fs::write(
        dir.path().join("positive_price.sql"),
        "SELECT price FROM prices WHERE price < 5",
    )
    .unwrap();
    site.sent();
    run_ok(dir.path());
    assert!(site.sent().is_empty(), "check edit must not re-download");
    let log3 = log(dir.path());
    assert_eq!(entry(&log3, "read_company")["status"]["state"], "success");
    assert_eq!(entry(&log3, "positive_price")["status"]["state"], "success");
    assert_eq!(log3["run"]["checks"]["passed"], 1);

    // 4. After a run where APEX warned, the next run checks APEX again and warns again.
    let warn_manifest = stacked_companies_manifest(
        &site,
        "[ACME, APEX, ZETA]",
        r#"      - name: positive_price
        check: positive_price.sql
        severity: warn
        risk: "non-positive price"
"#,
        "",
    );
    let site_w = Site::start();
    site_w.page("/ACME.csv", 200, "price\n10\n");
    site_w.page("/APEX.csv", 200, "price\n-5\n");
    site_w.page("/ZETA.csv", 200, "price\n30\n");
    let warn_manifest = warn_manifest.replace(&site.url, &site_w.url);
    let dir_w = folder(&[
        ("arcform.yaml", &warn_manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "positive_price.sql",
            "SELECT price FROM prices WHERE price <= 0",
        ),
    ]);
    run_ok(dir_w.path());
    let lw1 = log(dir_w.path());
    assert_eq!(lw1["run"]["checks"]["warned"], 1);
    site_w.sent();
    run_ok(dir_w.path());
    assert!(site_w.sent().is_empty());
    let lw2 = log(dir_w.path());
    assert_eq!(lw2["run"]["checks"]["warned"], 1);
    let items_w2 = entry(&lw2, "company_files")["block_info"]["items"]
        .as_array()
        .unwrap();
    let acme_check = items_w2.iter().find(|it| it["key"] == "ACME").unwrap()["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "positive_price")
        .unwrap();
    assert_eq!(acme_check["state"], "skipped");
    let apex_check = items_w2.iter().find(|it| it["key"] == "APEX").unwrap()["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["step"] == "positive_price")
        .unwrap();
    assert_eq!(apex_check["state"], "success");
    assert_eq!(apex_check["check"]["rows_returned"], 1);

    // 5. After a first run that failed before `prices` was published, the second gives the 3-row table.
    let site_f = Site::start();
    site_f.page("/ACME.csv", 200, "price\n10\n");
    site_f.page("/APEX.csv", 200, "price\n-5\n");
    site_f.page("/ZETA.csv", 200, "price\n30\n");
    let fail_manifest = stacked_companies_manifest(&site_f, "[ACME, APEX, ZETA]", check_step, "");
    let dir_f = folder(&[
        ("arcform.yaml", &fail_manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "positive_price.sql",
            "SELECT price FROM prices WHERE price <= 0",
        ),
    ]);
    let (code, _, _) = run(dir_f.path());
    assert_eq!(code, Some(2));
    site_f.page("/APEX.csv", 200, "price\n20\n");
    run_ok(dir_f.path());
    assert_eq!(
        rows(dir_f.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );
}

#[test]
fn a_run_that_was_stopped_leaves_no_half_item() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    site.page("/ZETA.csv", 200, "price\n30\n");

    let gate = r#"      - name: signal_apex
        command: 'if [ "$ARC_ITEM_TICKER" = "APEX" ] && [ -f kill_apex ]; then echo 1 > at_apex; fi'
      - name: hold_apex
        wait:
          for: { file: "go_{{ticker}}" }
          every_sec: 0.05
          at_most_sec: 30
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", gate, "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        ("go_ACME", "1"),
        ("go_APEX", "1"),
        ("go_ZETA", "1"),
    ]);

    // First good run populates `prices` with initial values.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );

    // Update all three items, arm the kill marker on APEX after read_company has already run
    // for APEX and before `keep_item` commits APEX into `_arcform_blocks`.
    site.page("/ACME.csv", 200, "price\n100\n");
    site.page("/APEX.csv", 200, "price\n200\n");
    site.page("/ZETA.csv", 200, "price\n300\n");
    std::fs::remove_file(dir.path().join("go_APEX")).unwrap();
    std::fs::write(dir.path().join("kill_apex"), "1").unwrap();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .arg("run")
        .current_dir(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn arc run");

    let marker = dir.path().join("at_apex");
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(marker.exists(), "child never reached APEX's post-SQL step");
    child.kill().expect("kill child arc run");
    let _ = child.wait();

    // `prices` is still completely unchanged (last good run's rows).
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );

    // Remove the kill trigger and restore `go_APEX`: next run skips ACME (already committed
    // in `_arcform_blocks`), re-runs APEX's SQL from scratch, runs ZETA, and publishes all three.
    std::fs::remove_file(dir.path().join("kill_apex")).unwrap();
    std::fs::write(dir.path().join("go_APEX"), "1").unwrap();
    site.sent();
    run_ok(dir.path());
    assert_eq!(site.sent(), ["/ZETA.csv"]);
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "100"], ["APEX", "200"], ["ZETA", "300"]]
    );
}

#[test]
fn a_table_from_a_connection_lands_with_its_item() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  ext:
    type: duckdb
    path: data/ext.duckdb
steps:
  - name: by_ticker
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: pull_one
        connection: ext
        sql: pull_one.sql
      - name: double_it
        sql: double_it.sql
"#,
        ),
        (
            "pull_one.sql",
            "CREATE OR REPLACE TABLE raw_one AS SELECT price FROM source_prices WHERE ticker = '{{ticker}}'",
        ),
        (
            "double_it.sql",
            "CREATE OR REPLACE TABLE doubled AS SELECT price * 2 AS price2 FROM raw_one",
        ),
    ]);

    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let ext = duckdb::Connection::open(dir.path().join("data/ext.duckdb")).unwrap();
    ext.execute_batch(
        "CREATE TABLE source_prices (ticker VARCHAR, price BIGINT);
         INSERT INTO source_prices VALUES ('ACME', 10), ('APEX', 25);",
    )
    .unwrap();
    drop(ext);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM raw_one ORDER BY 1"),
        [["ACME", "10"], ["APEX", "25"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price2 FROM doubled ORDER BY 1"),
        [["ACME", "20"], ["APEX", "50"]]
    );
}

#[test]
fn a_reader_of_the_stacked_table_skips_when_nothing_changed() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    let after = r#"  - name: total_prices
    sql: total.sql
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX]", "", after);
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "total.sql",
            "CREATE OR REPLACE TABLE totals AS SELECT sum(price) AS total FROM prices",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["30"]]);

    // Second run: nothing changed -> downstream reader skips.
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "total_prices"), "skipped");

    // Third run: APEX's price changes -> downstream reader runs and updates.
    site.page("/APEX.csv", 200, "price\n25\n");
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "total_prices"), "success");
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["35"]]);
}

#[test]
fn an_item_that_leaves_takes_its_rows() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    site.page("/ZETA.csv", 200, "price\n30\n");
    let after = r#"  - name: total_prices
    sql: total.sql
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", "", after);
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "total.sql",
            "CREATE OR REPLACE TABLE totals AS SELECT sum(price) AS total FROM prices",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["60"]]);

    // APEX returns 404 (not_found) and ZETA leaves the list.
    site.page("/APEX.csv", 404, "gone");
    let shorter = stacked_companies_manifest(&site, "[ACME, APEX]", "", after);
    std::fs::write(dir.path().join("arcform.yaml"), shorter).unwrap();
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["10"]]);
}

#[test]
fn internal_arcform_schemas_stay_hidden_from_table_describe() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    let manifest = stacked_companies_manifest(&site, "[ACME]", "", "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
    ]);
    run_ok(dir.path());

    // Asking for a nonexistent table lists only user tables, never `_arcform_blocks.*` or `_arcform_item.*`.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .args(["table", "describe", "no_such_table"])
        .current_dir(dir.path())
        .output()
        .expect("run arc table describe");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("_arcform_blocks") && !stderr.contains("_arcform_item"),
        "internal schemas leaked into table list:\n{stderr}"
    );
}

#[test]
fn secrets_in_list_sql_check_warnings_are_scrubbed() {
    let secret = "super-secret-sql-item-value-774411";
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - {{ ticker: "ACME", note: "{secret}" }}
    steps:
      - name: read_note
        sql: read_note.sql
      - name: check_note
        check: check_note.sql
        severity: warn
        risk: "note check"
"#
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (".env", &format!("API_KEY={secret}\n")),
        (
            "read_note.sql",
            "CREATE OR REPLACE TABLE notes AS SELECT '{{note}}' AS note",
        ),
        ("check_note.sql", "SELECT note FROM notes"),
    ]);
    run_ok(dir.path());
    let log_str = serde_json::to_string(&log(dir.path())).unwrap();
    assert!(
        !log_str.contains(secret),
        "secret leaked into run log:\n{log_str}"
    );
}

#[test]
fn partial_failure_after_first_item_sql_republishes_on_recovery() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    let after = r#"  - name: total_prices
    sql: total.sql
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX]", "", after);
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        (
            "total.sql",
            "CREATE OR REPLACE TABLE totals AS SELECT sum(price) AS total FROM prices",
        ),
    ]);

    // Run 1: both items succeed and publish to `main.prices`.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["30"]]);

    // Run 2: ACME updates (kept into `_arcform_blocks`), then APEX fails transiently before SQL.
    // `main.prices` must keep run 1's rows while the block fails.
    site.page("/ACME.csv", 200, "price\n15\n");
    site.page("/APEX.csv", 500, "server error");
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 2: stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"]]
    );

    // Run 3: APEX recovers with unchanged bytes. Both items' SQL steps skip as fresh,
    // yet `publish_tables` must still publish ACME's updated rows from `_arcform_blocks`.
    site.page("/APEX.csv", 200, "price\n20\n");
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "15"], ["APEX", "20"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["35"]]);

    // Run 4: genuinely unchanged re-run skips publishing and skips the downstream reader.
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "total_prices"), "skipped");
}

#[test]
fn an_items_view_reads_its_own_scratch_table_not_mains_previous_run() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX]", "", "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "read_company.sql",
            "CREATE OR REPLACE TABLE raw_one AS SELECT price FROM read_csv('build/companies/{{ticker}}.csv');\n\
             CREATE OR REPLACE VIEW doubled AS SELECT price * 2 AS price2 FROM raw_one;",
        ),
    ]);

    // Run 1: `main.raw_one` does not exist yet; `keep_item` must resolve `raw_one` inside
    // `_arcform_item` when reading `_arcform_item.doubled`.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM raw_one ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price2 FROM doubled ORDER BY 1"),
        [["ACME", "20"], ["APEX", "40"]]
    );

    // Run 2: `main.raw_one` now holds Run 1's stacked rows. Updating ACME must read
    // `_arcform_item.raw_one` (15 -> 30), not stale stacked rows from `main.raw_one`.
    site.page("/ACME.csv", 200, "price\n15\n");
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM raw_one ORDER BY 1"),
        [["ACME", "15"], ["APEX", "20"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price2 FROM doubled ORDER BY 1"),
        [["ACME", "30"], ["APEX", "40"]]
    );
}

#[test]
fn a_check_query_error_on_second_item_marks_check_failed_in_summary() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "wrong_col\n20\n");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: company_files
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
      - name: read_company
        sql: read_company.sql
      - name: check_price
        check: check_price.sql
        severity: warn
        risk: "negative price"
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "read_company.sql",
            "CREATE OR REPLACE TABLE raw_one AS SELECT * FROM read_csv('build/{{ticker}}.csv')",
        ),
        (
            "check_price.sql",
            "SELECT price FROM raw_one WHERE price < 0",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    assert_eq!(
        run_log["run"]["checks"]["failed"], 1,
        "errored check on item 2 must count as failed even with severity: warn:\n{run_log}"
    );
    assert_eq!(run_log["run"]["checks"]["passed"], 0);
    let check_step = entry(&run_log, "check_price");
    assert_eq!(check_step["status"]["state"], "failed");
    assert_eq!(check_step["check"]["success"], false);
    assert!(
        check_step["check"]["error"].is_string(),
        "check step must record the query error:\n{check_step}"
    );
}

#[test]
fn a_broken_precondition_on_a_list_sql_step_fails_the_item() {
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_one
        sql: make_one.sql
      - name: make_two
        sql: make_two.sql
        preconditions:
          - tool:
              name: definitely_no_such_tool_arcform_test
              version: "$ARC_TOOL --version"
"#;
    let dir = folder(&[
        ("arcform.yaml", manifest),
        (
            "make_one.sql",
            "CREATE OR REPLACE TABLE one AS SELECT 1 AS v",
        ),
        (
            "make_two.sql",
            "CREATE OR REPLACE TABLE two AS SELECT v * 2 AS v2 FROM one",
        ),
    ]);

    // Step 1 (`make_one`) is Due so `force_run_sql` is true for Step 2 (`make_two`).
    // Step 2's broken `tool:` precondition must still fail the item rather than being
    // bypassed by `force_run_sql`.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(state_of(dir.path(), "make_two"), "failed");
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, outcome, failed_step FROM items_items"
        ),
        [["ACME", "failed", "make_two"]]
    );

    // Also verify when the FIRST SQL step itself has the broken precondition.
    let first_broken = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_one
        sql: make_one.sql
        preconditions:
          - tool:
              name: definitely_no_such_tool_arcform_test
              version: "$ARC_TOOL --version"
"#;
    let dir2 = folder(&[
        ("arcform.yaml", first_broken),
        (
            "make_one.sql",
            "CREATE OR REPLACE TABLE one AS SELECT 1 AS v",
        ),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(state_of(dir2.path(), "make_one"), "failed");
    assert_eq!(
        rows(
            dir2.path(),
            "SELECT ticker, outcome, failed_step FROM items_items"
        ),
        [["ACME", "failed", "make_one"]]
    );
}

#[test]
fn copy_partition_by_directory_without_trailing_slash_is_tracked_and_cleaned() {
    let manifest_for = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: exports
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: export_one
        sql: export_one.sql
"#
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &manifest_for("ACME, APEX")),
        (
            "export_one.sql",
            "COPY (SELECT '{{ticker}}' AS k, 1 AS v) TO 'build/out/{{ticker}}' (FORMAT PARQUET, PARTITION_BY (k))",
        ),
    ]);

    run_ok(dir.path());
    assert!(dir.path().join("build/out/ACME").is_dir());
    assert!(dir.path().join("build/out/APEX").is_dir());

    // Removing ACME from the list must clean up its partitioned directory output.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("APEX")).unwrap();
    run_ok(dir.path());
    assert!(
        !dir.path().join("build/out/ACME").exists(),
        "removed item's PARTITION_BY directory should have been cleaned up"
    );
    assert!(dir.path().join("build/out/APEX").is_dir());
}

#[test]
fn a_non_pause_wait_between_list_sql_steps_rebuilds_the_sql_chain() {
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: make_a
        sql: make_a.sql
      - name: wait_ready
        wait:
          for: { file: "go_{{ticker}}" }
          every_sec: 0.02
          at_most_sec: 10
      - name: make_b
        sql: make_b.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", manifest),
        ("data_ACME.csv", "val\n10\n"),
        ("data_APEX.csv", "val\n20\n"),
        ("mult_ACME.csv", "m\n2\n"),
        ("mult_APEX.csv", "m\n3\n"),
        ("go_ACME", "ready\n"),
        ("go_APEX", "ready\n"),
        (
            "make_a.sql",
            "CREATE OR REPLACE TABLE a AS SELECT val FROM read_csv('data_{{ticker}}.csv')",
        ),
        (
            "make_b.sql",
            "CREATE OR REPLACE TABLE b AS \
             SELECT a.val * m.m AS scaled \
             FROM a CROSS JOIN read_csv('mult_{{ticker}}.csv') m",
        ),
    ]);

    // Run 1: both items build `a` and `b`.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, val FROM a ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, scaled FROM b ORDER BY 1"),
        [["ACME", "20"], ["APEX", "60"]]
    );

    // Run 2: remove `go_ACME` so ACME pauses on `wait_ready`, then a background thread
    // updates `mult_ACME.csv` and creates `go_ACME` while the wait is polling.
    // `make_a` must have re-run into `_arcform_item` before `wait_ready` so `make_b` reads
    // ACME's `_arcform_item.a` (1 row, not `main.a`'s 2 rows) and `main.a` retains ACME.
    std::fs::remove_file(dir.path().join("go_ACME")).unwrap();
    let root = dir.path().to_path_buf();
    let feeder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        std::fs::write(root.join("mult_ACME.csv"), "m\n5\n").unwrap();
        std::fs::write(root.join("go_ACME"), "ready\n").unwrap();
    });
    run_ok(dir.path());
    feeder.join().unwrap();

    assert_eq!(
        rows(dir.path(), "SELECT ticker, val FROM a ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"]],
        "main.a must retain both items' rows when make_b updates after a non-pause wait"
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, scaled FROM b ORDER BY 1"),
        [["ACME", "50"], ["APEX", "60"]],
        "make_b must read only this item's _arcform_item.a, not main.a's stacked rows"
    );
}

#[test]
fn bare_path_column_in_list_sql_does_not_misclassify_unrelated_data_literals() {
    // Case 1: bare `{{src_file}}` read alongside an unrelated `{{label}}` data literal
    // containing `/` and `%` (must not be path_safe-encoded or added to local_read_paths).
    let read_manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: "ACME", label: "50% / north", src_file: "in_acme.csv" }
        - { ticker: "APEX", label: "75% / south", src_file: "in_apex.csv" }
    steps:
      - name: read_one
        sql: read_one.sql
"#;
    let dir1 = folder(&[
        ("arcform.yaml", read_manifest),
        ("in_acme.csv", "val\n10\n"),
        ("in_apex.csv", "val\n20\n"),
        (
            "read_one.sql",
            "CREATE OR REPLACE TABLE tagged AS \
             SELECT '{{label}}' AS label, val FROM read_csv('{{src_file}}')",
        ),
    ]);
    run_ok(dir1.path());
    assert_eq!(
        rows(
            dir1.path(),
            "SELECT ticker, label, val FROM tagged ORDER BY 1"
        ),
        [["ACME", "50% / north", "10"], ["APEX", "75% / south", "20"]]
    );
    // Unchanged re-run must skip cleanly (proving `label` was not tracked as a missing file).
    run_ok(dir1.path());
    assert_eq!(state_of(dir1.path(), "read_one"), "skipped");

    // Case 2: bare `{{out_file}}` write alongside an unrelated `{{note}}` data literal
    // shared across items (must not be registered in local_write_paths or collide).
    let write_manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: "ACME", note: "shared", out_file: "out_acme.csv" }
        - { ticker: "APEX", note: "shared", out_file: "out_apex.csv" }
    steps:
      - name: export_one
        sql: export_one.sql
"#;
    let dir2 = folder(&[
        ("arcform.yaml", write_manifest),
        (
            "export_one.sql",
            "COPY (SELECT '{{note}}' AS note, '{{ticker}}' AS k) TO '{{out_file}}' (HEADER)",
        ),
    ]);
    run_ok(dir2.path());
    assert!(dir2.path().join("out_acme.csv").is_file());
    assert!(dir2.path().join("out_apex.csv").is_file());
    run_ok(dir2.path());
    assert_eq!(state_of(dir2.path(), "export_one"), "skipped");
}

#[test]
fn pipeline_timeout_after_first_item_check_passes_marks_check_failed() {
    let site = companies_site();
    site.pages("/ACME.csv", &[(200, "price\n10\n")]);
    site.stall("/APEX.csv");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
timeout_sec: 1.5
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: fetch_company
        op: http_fetch@1
        with: {{ url: "{site}/{{{{ticker}}}}.csv", out: "build/{{{{ticker}}}}.csv" }}
      - name: check_price
        check: check_price.sql
        severity: warn
        risk: "negative price"
"#,
        site = site.url
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "check_price.sql",
            "SELECT price FROM read_csv('build/{{ticker}}.csv') WHERE price < 0",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    assert_eq!(run_log["run"]["checks"]["failed"], 1, "log:\n{run_log}");
    assert_eq!(run_log["run"]["checks"]["passed"], 0, "log:\n{run_log}");
    let check_step = entry(&run_log, "check_price");
    assert_eq!(check_step["status"]["state"], "failed");
    assert_eq!(check_step["check"]["success"], false);
    assert!(
        check_step["check"]["error"].is_string(),
        "timed-out check must carry error text:\n{check_step}"
    );
}

#[test]
fn list_sql_creating_outside_or_other_list_table_is_refused_before_run() {
    // Case 1: outer step creates `summary`, list SQL step tries `CREATE OR REPLACE TABLE summary`.
    let outer_clash = r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: overwrite_summary
        sql: overwrite_summary.sql
"#;
    let dir1 = folder(&[
        ("arcform.yaml", outer_clash),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT 'outer' AS who",
        ),
        (
            "overwrite_summary.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT '{{ticker}}' AS who",
        ),
    ]);
    let (code, stdout, stderr) = run(dir1.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("summary"),
        "expected refusal naming 'summary':\n{stderr}"
    );
    assert!(
        !dir1.path().join("build/.arcform/runs").exists(),
        "static refusal must not start a run"
    );

    // Case 2: two unconditional `for_each` blocks both create SQL table `shared_t`.
    let two_lists = r#"name: p
db: build/p.duckdb
steps:
  - name: first
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_first
        sql: make_t.sql
  - name: second
    for_each: { values: [APEX], key: ticker }
    steps:
      - name: make_second
        sql: make_t.sql
"#;
    let dir2 = folder(&[
        ("arcform.yaml", two_lists),
        (
            "make_t.sql",
            "CREATE OR REPLACE TABLE shared_t AS SELECT '{{ticker}}' AS k",
        ),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("shared_t"),
        "expected refusal naming 'shared_t':\n{stderr}"
    );
    assert!(
        !dir2.path().join("build/.arcform/runs").exists(),
        "static refusal must not start a run"
    );

    // Case 3: two conditional `for_each` blocks creating `cond_t` are allowed when their
    // conditions are opposite, and refused at runtime when both evaluate to true.
    let cond_lists = |cond2: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: first
    only_if: "SELECT true"
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: make_first
        sql: make_c.sql
  - name: second
    only_if: "SELECT {cond2}"
    for_each: {{ values: [APEX], key: ticker }}
    steps:
      - name: make_second
        sql: make_c.sql
"#
        )
    };
    let dir3 = folder(&[
        ("arcform.yaml", &cond_lists("false")),
        (
            "make_c.sql",
            "CREATE OR REPLACE TABLE cond_t AS SELECT '{{ticker}}' AS k",
        ),
    ]);
    run_ok(dir3.path());
    assert_eq!(
        rows(dir3.path(), "SELECT ticker, k FROM cond_t"),
        [["ACME", "ACME"]]
    );

    let dir4 = folder(&[
        ("arcform.yaml", &cond_lists("true")),
        (
            "make_c.sql",
            "CREATE OR REPLACE TABLE cond_t AS SELECT '{{ticker}}' AS k",
        ),
    ]);
    let (code, stdout, stderr) = run(dir4.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("cond_t"),
        "expected runtime refusal naming 'cond_t':\n{stderr}"
    );
}

#[test]
fn interrupted_item_recovery_survives_fetch_failure_while_later_item_runs_sql() {
    let site = Site::start();
    site.page("/ACME.csv", 200, "price\n10\n");
    site.page("/APEX.csv", 200, "price\n20\n");
    site.page("/ZETA.csv", 200, "price\n30\n");

    let gate = r#"      - name: signal_apex
        command: 'if [ "$ARC_ITEM_TICKER" = "APEX" ] && [ -f kill_apex ]; then echo 1 > at_apex; fi'
      - name: hold_apex
        wait:
          for: { file: "go_{{ticker}}" }
          every_sec: 0.05
          at_most_sec: 30
"#;
    let manifest = stacked_companies_manifest(&site, "[ACME, APEX, ZETA]", gate, "");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("read_company.sql", READ_COMPANY_SQL),
        ("go_ACME", "1"),
        ("go_APEX", "1"),
        ("go_ZETA", "1"),
    ]);

    // Run 1: baseline values.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"], ["ZETA", "30"]]
    );

    // Run 2: update all three and kill during APEX after read_company succeeded but before
    // keep_item committed APEX into `_arcform_blocks`.
    site.page("/ACME.csv", 200, "price\n100\n");
    site.page("/APEX.csv", 200, "price\n200\n");
    site.page("/ZETA.csv", 200, "price\n300\n");
    std::fs::remove_file(dir.path().join("go_APEX")).unwrap();
    std::fs::write(dir.path().join("kill_apex"), "1").unwrap();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .arg("run")
        .current_dir(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn arc run");

    let marker = dir.path().join("at_apex");
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(marker.exists(), "child never reached APEX's post-SQL step");
    child.kill().expect("kill child arc run");
    let _ = child.wait();

    // Run 3: APEX fails its fetch (500) before SQL runs, while ZETA runs its SQL and commits.
    // The recovery obligation for APEX must survive ZETA overwriting/clearing the inflight marker.
    std::fs::remove_file(dir.path().join("kill_apex")).unwrap();
    std::fs::write(dir.path().join("go_APEX"), "1").unwrap();
    site.page("/APEX.csv", 500, "transient error");
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "run 3: stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 4: APEX recovers returning the same bytes Run 2 already fetched (`200`).
    // APEX's SQL must still re-run and publish `200`, not silently keep Run 1's `20`.
    site.page("/APEX.csv", 200, "price\n200\n");
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "100"], ["APEX", "200"], ["ZETA", "300"]]
    );
}

#[test]
fn an_items_view_over_a_declared_connection_and_getenv_stacks_into_main() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  ext:
    type: duckdb
    path: data/ext.duckdb
steps:
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: view_one
        sql: view_one.sql
  - name: total
    sql: total.sql
"#,
        ),
        (
            "view_one.sql",
            "CREATE OR REPLACE VIEW ext_prices AS \
             SELECT price, getenv('ARC_ITEM_TICKER') AS env_ticker \
             FROM ext.source_prices \
             WHERE ticker = '{{ticker}}'",
        ),
        (
            "total.sql",
            "CREATE OR REPLACE TABLE totals AS SELECT sum(price) AS total FROM ext_prices",
        ),
    ]);

    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let ext = duckdb::Connection::open(dir.path().join("data/ext.duckdb")).unwrap();
    ext.execute_batch(
        "CREATE TABLE source_prices (ticker VARCHAR, price BIGINT);
         INSERT INTO source_prices VALUES ('ACME', 10), ('APEX', 25);",
    )
    .unwrap();
    drop(ext);

    run_ok(dir.path());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, price, env_ticker FROM ext_prices ORDER BY 1"
        ),
        [["ACME", "10", "ACME"], ["APEX", "25", "APEX"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["35"]]);

    // A second unchanged run must skip both the inner view step and the downstream step:
    // the list's view definition must not leak out of `_arcform_item` into connection planning.
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "view_one"), "skipped");
    assert_eq!(state_of(dir.path(), "total"), "skipped");
}

#[test]
fn an_items_view_using_in_file_attach_and_variable_stacks_into_main() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: load_view
        sql: load_view.sql
      - name: use_table
        sql: use_table.sql
"#,
        ),
        (
            "load_view.sql",
            "ATTACH 'data/ext.duckdb' AS inline_ext (READ_ONLY);
             SET VARIABLE factor = 10;
             CREATE OR REPLACE VIEW inline_prices AS
               SELECT price * getvariable('factor') AS scaled
               FROM inline_ext.source_prices
               WHERE ticker = '{{ticker}}'",
        ),
        (
            "use_table.sql",
            "CREATE OR REPLACE TABLE doubled AS
               SELECT scaled * 2 AS d FROM inline_prices;
             CREATE VIEW IF NOT EXISTS inline_prices AS
               SELECT 999 AS scaled;",
        ),
    ]);

    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let ext = duckdb::Connection::open(dir.path().join("data/ext.duckdb")).unwrap();
    ext.execute_batch(
        "CREATE TABLE source_prices (ticker VARCHAR, price BIGINT);
         INSERT INTO source_prices VALUES ('ACME', 10), ('APEX', 25);",
    )
    .unwrap();
    drop(ext);

    run_ok(dir.path());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, scaled FROM inline_prices ORDER BY 1"
        ),
        [["ACME", "100"], ["APEX", "250"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, d FROM doubled ORDER BY 1"),
        [["ACME", "200"], ["APEX", "500"]]
    );
}

#[test]
fn an_items_view_respects_step_timeout_and_pipeline_timeout() {
    // 1) Per-step `timeout_sec` aborts only the slow item's view materialisation while
    //    the fast item still succeeds and stacks.
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: jobs
    for_each: { values: [fast, slow], key: k }
    steps:
      - name: calc
        sql: calc.sql
        timeout_sec: 1
"#,
        ),
        (
            "calc.sql",
            "CREATE OR REPLACE VIEW v AS
               SELECT count(*) AS n
               FROM range(CASE WHEN '{{k}}' = 'slow' THEN 100000000 ELSE 5 END) a
               CROSS JOIN range(CASE WHEN '{{k}}' = 'slow' THEN 1000 ELSE 1 END) b",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.to_lowercase().contains("timed out") || stderr.to_lowercase().contains("timeout"),
        "expected step timeout message, got: {stderr}"
    );
    let l = log(dir.path());
    assert_eq!(
        entry(&l, "jobs")["block_info"]["counts"],
        json!({"done": 1, "not_found": 0, "failed": 1, "not_run": 0})
    );
    // `fast` succeeded and was staged, while `slow` timed out so `main.v` is not published yet.
    assert_eq!(
        rows(
            dir.path(),
            "SELECT count(*) FROM duckdb_tables() WHERE schema_name = 'main' AND table_name = 'v'"
        ),
        [["0"]]
    );

    // 2) Top-level `timeout_sec` aborts the pipeline during view materialisation and
    //    surfaces a pipeline timeout rather than a block failure.
    let dir2 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
timeout_sec: 1
steps:
  - name: jobs
    for_each: { values: [slow, after], key: k }
    steps:
      - name: calc
        sql: calc.sql
"#,
        ),
        (
            "calc.sql",
            "CREATE OR REPLACE VIEW v AS
               SELECT count(*) AS n
               FROM range(100000000) a
               CROSS JOIN range(1000) b
               WHERE '{{k}}' = 'slow'",
        ),
    ]);

    let (code2, stdout2, stderr2) = run(dir2.path());
    assert_ne!(code2, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert!(
        stderr2.to_lowercase().contains("timeout") || stderr2.to_lowercase().contains("timed out"),
        "expected pipeline timeout message, got: {stderr2}"
    );
    let l2 = log(dir2.path());
    assert_eq!(
        entry(&l2, "jobs")["block_info"]["counts"],
        json!({"done": 0, "not_found": 0, "failed": 0, "not_run": 2})
    );
}

#[test]
fn an_items_replaced_relation_credits_the_final_creating_step() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: seed_prices
        sql: seed_prices.sql
      - name: replace_prices
        sql: replace_prices.sql
"#,
        ),
        (
            "seed_prices.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 10 AS price;",
        ),
        (
            "replace_prices.sql",
            "DROP TABLE prices;
             CREATE OR REPLACE VIEW prices AS SELECT 20 AS price, 'OTHER' AS ticker;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("replace_prices"),
        "expected final creating step 'replace_prices' in error, got: {stderr}"
    );
}

#[test]
fn an_items_view_can_be_dropped_replaced_or_renamed_by_a_later_step() {
    // 1) Step 1 creates a file-backed view (materialised in-process as a view over a
    //    scratch table); step 2 reads it and runs `DROP VIEW`. Only step 2's table stacks.
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: stage
        sql: stage.sql
      - name: finish
        sql: finish.sql
"#,
        ),
        ("data/ACME.csv", "price\n10\n"),
        ("data/APEX.csv", "price\n25\n"),
        (
            "stage.sql",
            "CREATE OR REPLACE VIEW stage_v AS \
             SELECT price FROM read_csv('data/{{ticker}}.csv', header=true);",
        ),
        (
            "finish.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT price * 2 AS price2 FROM stage_v; \
             DROP VIEW stage_v;",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price2 FROM prices ORDER BY 1"),
        [["ACME", "20"], ["APEX", "50"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT count(*) FROM duckdb_tables() \
             WHERE schema_name = 'main' AND (table_name = 'stage_v' OR table_name LIKE '__arc_%')"
        ),
        [["0"]]
    );

    // 2) Step 1 creates a connection-backed view; step 2 replaces it with
    //    `CREATE OR REPLACE VIEW`; step 3 renames it with `ALTER VIEW ... RENAME TO`.
    let dir2 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  ext:
    type: duckdb
    path: data/ext.duckdb
steps:
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: seed_view
        sql: seed_view.sql
      - name: replace_view
        sql: replace_view.sql
      - name: rename_view
        sql: rename_view.sql
"#,
        ),
        (
            "seed_view.sql",
            "CREATE OR REPLACE VIEW ext_v AS \
             SELECT price FROM ext.source_prices WHERE ticker = '{{ticker}}';",
        ),
        (
            "replace_view.sql",
            "CREATE OR REPLACE VIEW ext_v AS \
             SELECT price * 10 AS price FROM ext.source_prices WHERE ticker = '{{ticker}}';",
        ),
        ("rename_view.sql", "ALTER VIEW ext_v RENAME TO renamed_v;"),
    ]);

    std::fs::create_dir_all(dir2.path().join("data")).unwrap();
    let ext = duckdb::Connection::open(dir2.path().join("data/ext.duckdb")).unwrap();
    ext.execute_batch(
        "CREATE TABLE source_prices (ticker VARCHAR, price BIGINT);
         INSERT INTO source_prices VALUES ('ACME', 10), ('APEX', 25);",
    )
    .unwrap();
    drop(ext);

    run_ok(dir2.path());
    assert_eq!(
        rows(
            dir2.path(),
            "SELECT ticker, price FROM renamed_v ORDER BY 1"
        ),
        [["ACME", "100"], ["APEX", "250"]]
    );
    assert_eq!(
        rows(
            dir2.path(),
            "SELECT count(*) FROM duckdb_tables() WHERE schema_name = 'main' AND table_name = 'ext_v'"
        ),
        [["0"]]
    );
}

#[test]
fn an_items_live_view_over_local_tables_reflects_later_step_mutations() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: make_raw_and_view
        sql: make_raw_and_view.sql
      - name: append_raw
        sql: append_raw.sql
"#,
        ),
        ("data/ACME.csv", "price\n10\n"),
        ("data/APEX.csv", "price\n20\n"),
        (
            "make_raw_and_view.sql",
            "CREATE OR REPLACE TABLE raw AS \
               SELECT price FROM read_csv('data/{{ticker}}.csv', header=true); \
             CREATE OR REPLACE VIEW csv_snapshot AS \
               SELECT price FROM read_csv('data/{{ticker}}.csv', header=true); \
             CREATE OR REPLACE VIEW summary AS SELECT sum(price) AS total FROM raw;",
        ),
        (
            "append_raw.sql",
            "INSERT INTO raw VALUES (5); \
             CREATE OR REPLACE TABLE seen_by_step2 AS SELECT total FROM summary;",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, total FROM seen_by_step2 ORDER BY 1"
        ),
        [["ACME", "15"], ["APEX", "25"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, total FROM summary ORDER BY 1"),
        [["ACME", "15"], ["APEX", "25"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, price FROM csv_snapshot ORDER BY 1"
        ),
        [["ACME", "10"], ["APEX", "20"]]
    );
}

#[test]
fn an_items_retried_if_not_exists_view_still_materialises_on_retry() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: flaky_view
        sql: flaky_view.sql
        retry:
          max_attempts: 2
          backoff: fixed
          delay_sec: 0
"#,
        ),
        (
            "flaky_view.sql",
            "CREATE OR REPLACE TEMP TABLE _flag AS \
               SELECT count(*) AS n FROM glob('build/attempt_{{ticker}}.csv'); \
             COPY (SELECT 1 AS x) TO 'build/attempt_{{ticker}}.csv' (HEADER, FORMAT CSV); \
             CREATE VIEW IF NOT EXISTS retried_v AS \
               SELECT CASE WHEN (SELECT n FROM _flag) = 0 \
                 THEN error('boom') \
                 ELSE getenv('ARC_ITEM_TICKER') \
               END AS env_ticker;",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, env_ticker FROM retried_v ORDER BY 1"
        ),
        [["ACME", "ACME"]]
    );
}

#[test]
fn an_items_view_calling_a_session_macro_materialises_while_pure_macro_view_stays_live() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  ext:
    type: duckdb
    path: data/ext.duckdb
steps:
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: define_macros_and_views
        sql: define_macros_and_views.sql
      - name: mutate_raw
        sql: mutate_raw.sql
"#,
        ),
        (
            "define_macros_and_views.sql",
            "SET VARIABLE factor = 10; \
             CREATE OR REPLACE TABLE raw AS SELECT 2 AS price; \
             CREATE OR REPLACE MACRO pure_double(x) AS x * 2; \
             CREATE OR REPLACE MACRO scaled(x) AS x * getvariable('factor'); \
             CREATE OR REPLACE MACRO ext_prices() AS TABLE \
               SELECT price FROM ext.source_prices WHERE ticker = '{{ticker}}'; \
             CREATE OR REPLACE VIEW v_scaled AS SELECT scaled(price) AS p FROM raw; \
             CREATE OR REPLACE VIEW v_ext AS SELECT price FROM ext_prices(); \
             CREATE OR REPLACE VIEW v_live_pure AS SELECT sum(pure_double(price)) AS total FROM raw;",
        ),
        (
            "mutate_raw.sql",
            "INSERT INTO raw VALUES (3); \
             CREATE OR REPLACE TABLE seen_live AS SELECT total FROM v_live_pure;",
        ),
    ]);

    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let ext = duckdb::Connection::open(dir.path().join("data/ext.duckdb")).unwrap();
    ext.execute_batch(
        "CREATE TABLE source_prices (ticker VARCHAR, price BIGINT);
         INSERT INTO source_prices VALUES ('ACME', 10), ('APEX', 25);",
    )
    .unwrap();
    drop(ext);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, p FROM v_scaled ORDER BY 1"),
        [["ACME", "20"], ["APEX", "20"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM v_ext ORDER BY 1"),
        [["ACME", "10"], ["APEX", "25"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, total FROM seen_live ORDER BY 1"),
        [["ACME", "10"], ["APEX", "10"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, total FROM v_live_pure ORDER BY 1"
        ),
        [["ACME", "10"], ["APEX", "10"]]
    );
}

#[test]
fn an_items_view_calling_a_main_session_macro_materialises_while_pure_main_macro_stays_live() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: define_main_macros
    sql: define_main_macros.sql
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: make_views
        sql: make_views.sql
      - name: mutate_raw
        sql: mutate_raw.sql
"#,
        ),
        (
            "define_main_macros.sql",
            "CREATE OR REPLACE MACRO main_pure(x) AS x * 2; \
             CREATE OR REPLACE MACRO main_scaled(x) AS x * getvariable('factor');",
        ),
        (
            "make_views.sql",
            "SET VARIABLE factor = 10; \
             CREATE OR REPLACE TABLE raw AS SELECT 2 AS price; \
             CREATE OR REPLACE VIEW v_main_scaled AS SELECT main_scaled(price) AS p FROM raw; \
             CREATE OR REPLACE VIEW v_main_pure AS SELECT sum(main_pure(price)) AS total FROM raw;",
        ),
        (
            "mutate_raw.sql",
            "INSERT INTO raw VALUES (3); \
             CREATE OR REPLACE TABLE seen_live AS SELECT total FROM v_main_pure;",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, p FROM v_main_scaled ORDER BY 1"),
        [["ACME", "20"], ["APEX", "20"]]
    );
    assert_eq!(
        rows(dir.path(), "SELECT ticker, total FROM seen_live ORDER BY 1"),
        [["ACME", "10"], ["APEX", "10"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, total FROM v_main_pure ORDER BY 1"
        ),
        [["ACME", "10"], ["APEX", "10"]]
    );

    // Edit only `make_views.sql` so `define_main_macros` is skipped on run 2 while the
    // list still discovers `main_scaled` from the Protocol database.
    std::fs::write(
        dir.path().join("make_views.sql"),
        "SET VARIABLE factor = 100; \
         CREATE OR REPLACE TABLE raw AS SELECT 2 AS price; \
         CREATE OR REPLACE VIEW v_main_scaled AS SELECT main_scaled(price) AS p FROM raw; \
         CREATE OR REPLACE VIEW v_main_pure AS SELECT sum(main_pure(price)) AS total FROM raw;",
    )
    .unwrap();
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "define_main_macros"), "skipped");
    assert_eq!(
        rows(dir.path(), "SELECT ticker, p FROM v_main_scaled ORDER BY 1"),
        [["ACME", "200"], ["APEX", "200"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, total FROM v_main_pure ORDER BY 1"
        ),
        [["ACME", "10"], ["APEX", "10"]]
    );
}

#[test]
fn an_operator_table_colliding_with_a_same_list_sql_table_is_refused_before_item_one() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: { values: [a, b], key: id }
    steps:
      - name: make_sql
        sql: make_sql.sql
      - name: convert_op
        op: convert_charset@1
        with:
          input: raw
          output: "out_{{id}}"
          column: txt
          from: utf-8
          to: utf-8
"#,
        ),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'hello' AS txt;",
        ),
        (
            "make_sql.sql",
            "CREATE OR REPLACE TABLE out_a AS SELECT '{{id}}' AS v;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("convert_op") && stderr.contains("make_sql") && stderr.contains("out_a"),
        "expected collision error naming both steps and table, got:\n{stderr}"
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT count(*) FROM duckdb_tables() \
             WHERE schema_name = 'main' AND table_name IN ('out_a', 'out_b')"
        ),
        [["0"]]
    );
}

#[test]
fn an_operator_reading_a_same_list_sql_table_via_placeholder_is_refused_before_item_one() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [a, b], key: id }
    steps:
      - name: make_sql
        sql: make_sql.sql
      - name: export_op
        op: parquet_export@1
        with:
          input: "tbl_{{id}}"
          dest: "build/{{id}}.parquet"
"#,
        ),
        (
            "make_sql.sql",
            "CREATE OR REPLACE TABLE tbl_a AS SELECT '{{id}}' AS v;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("export_op") && stderr.contains("make_sql") && stderr.contains("tbl_a"),
        "expected refusal naming operator step, SQL step, and table, got:\n{stderr}"
    );
    assert!(!dir.path().join("build/a.parquet").exists());
    assert!(!dir.path().join("build/b.parquet").exists());
}

#[test]
fn an_items_view_reading_a_main_session_view_materialises_in_process() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: define_main_view
    sql: define_main_view.sql
  - name: companies
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: read_main_view
        sql: read_main_view.sql
      - name: mutate_raw
        sql: mutate_raw.sql
"#,
        ),
        (
            "define_main_view.sql",
            "CREATE OR REPLACE VIEW main_env AS \
             SELECT getenv('ARC_ITEM_TICKER') AS env_ticker;",
        ),
        (
            "read_main_view.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 10 AS price; \
             CREATE OR REPLACE VIEW captured_env AS SELECT env_ticker FROM main_env; \
             CREATE OR REPLACE VIEW live_total AS SELECT sum(price) AS total FROM raw;",
        ),
        ("mutate_raw.sql", "INSERT INTO raw VALUES (5);"),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, env_ticker FROM captured_env ORDER BY 1"
        ),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, total FROM live_total ORDER BY 1"
        ),
        [["ACME", "15"], ["APEX", "15"]]
    );
}

#[test]
fn a_list_sql_step_reading_an_uppercase_static_glob_and_file_reruns_when_they_change() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: companies
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: load_refs
        sql: load_refs.sql
"#,
        ),
        ("data/REF_01.csv", "n\n10\n"),
        ("data/Ref.csv", "bonus\n5\n"),
        (
            "load_refs.sql",
            "CREATE OR REPLACE TABLE totals AS \
             SELECT (SELECT sum(n) FROM read_csv('data/REF_*.csv', header=true)) \
                  + (SELECT sum(bonus) FROM read_csv('data/Ref.csv', header=true)) AS total \
             WHERE '{{ticker}}' = 'ACME';",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, total FROM totals ORDER BY 1"),
        [["ACME", "15"]]
    );

    // Unchanged run skips.
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "load_refs"), "skipped");

    // Adding a second matching uppercase glob file must trigger a rerun and update `totals`.
    std::fs::write(dir.path().join("data/REF_02.csv"), "n\n20\n").unwrap();
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "load_refs"), "success");
    assert_eq!(
        rows(dir.path(), "SELECT ticker, total FROM totals ORDER BY 1"),
        [["ACME", "35"]]
    );

    // Modifying the static mixed-case file must also trigger a rerun.
    std::fs::write(dir.path().join("data/Ref.csv"), "bonus\n7\n").unwrap();
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "load_refs"), "success");
    assert_eq!(
        rows(dir.path(), "SELECT ticker, total FROM totals ORDER BY 1"),
        [["ACME", "37"]]
    );
}

#[test]
fn switching_for_each_key_to_another_varchar_column_preserves_stacked_rows() {
    let manifest_for = |key: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: securities
    for_each:
      key: {key}
      values:
        - {{ ticker: ACME, isin: US0000000001, price: 10 }}
        - {{ ticker: APEX, isin: US0000000002, price: 25 }}
    steps:
      - name: load_sec
        sql: load_sec.sql
"#
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &manifest_for("ticker")),
        (
            "load_sec.sql",
            "CREATE OR REPLACE TABLE quotes AS \
             SELECT '{{ticker}}' AS ticker, '{{isin}}' AS isin, CAST('{{price}}' AS BIGINT) AS price;",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT column_name FROM (DESCRIBE quotes)"),
        [["ticker"], ["isin"], ["price"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, isin, price FROM quotes ORDER BY 1"
        ),
        [
            ["ACME", "US0000000001", "10"],
            ["APEX", "US0000000002", "25"]
        ]
    );

    // Switch `for_each.key` from `ticker` to `isin` (both VARCHAR columns present in
    // `quotes`): the new key must produce a distinct staging shape so all rows survive
    // with `isin` as the first column.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for("isin")).unwrap();
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT column_name FROM (DESCRIBE quotes)"),
        [["isin"], ["ticker"], ["price"]]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT isin, ticker, price FROM quotes ORDER BY 1"
        ),
        [
            ["US0000000001", "ACME", "10"],
            ["US0000000002", "APEX", "25"]
        ]
    );
}

#[test]
fn list_sql_refuses_schema_escapes_reserved_tables_scratch_qualified_writes_and_view_rename_clash()
{
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: make_outside
    sql: make_outside.sql
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: load_one
        sql: load_one.sql
"#;
    let outside_sql = "CREATE OR REPLACE TABLE shared_out AS SELECT 1 AS v;";

    let cases = [
        (
            "set_search_path",
            "SET search_path = 'main'; CREATE OR REPLACE TABLE prices AS SELECT '{{ticker}}' AS k;",
        ),
        (
            "use_main",
            "USE main; CREATE OR REPLACE TABLE prices AS SELECT '{{ticker}}' AS k;",
        ),
        (
            "reserved_state_table",
            "CREATE OR REPLACE TABLE _arcform_state AS SELECT 1 AS x;",
        ),
        (
            "reserved_runs_table",
            "CREATE OR REPLACE TABLE _arcform_runs AS SELECT 1 AS x;",
        ),
        (
            "qualified_scratch_table",
            "CREATE OR REPLACE TABLE main.__arc_work AS SELECT 1 AS x;",
        ),
        (
            "alter_view_rename_to_outside",
            "CREATE OR REPLACE VIEW stage_v AS SELECT 1 AS v;\n\
             ALTER VIEW stage_v RENAME TO shared_out;",
        ),
    ];

    for (label, sql) in cases {
        let dir = folder(&[
            ("arcform.yaml", manifest),
            ("make_outside.sql", outside_sql),
            ("load_one.sql", sql),
        ]);
        let (code, stdout, stderr) = run(dir.path());
        assert_ne!(
            code,
            Some(0),
            "case '{label}' should be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    // Unrelated session settings (`SET VARIABLE`) remain allowed inside list SQL.
    let ok_dir = folder(&[
        ("arcform.yaml", manifest),
        ("make_outside.sql", outside_sql),
        (
            "load_one.sql",
            "SET VARIABLE mult = 3;\n\
             CREATE OR REPLACE TABLE prices AS SELECT getvariable('mult') AS m;",
        ),
    ]);
    run_ok(ok_dir.path());
    assert_eq!(
        rows(ok_dir.path(), "SELECT ticker, m FROM prices ORDER BY 1"),
        [["ACME", "3"], ["APEX", "3"]]
    );
}

#[test]
fn list_sql_refuses_generated_sql_violating_list_isolation_before_execution() {
    // 1. SQL generated by an earlier top-level step before the list starts.
    let top_manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: gen_sql
    command: "printf 'CREATE OR REPLACE TABLE main.prices AS SELECT 1 AS v;' > load_one.sql"
    produces: [load_one.sql]
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: load_one
        sql: load_one.sql
"#;
    let dir1 = folder(&[("arcform.yaml", top_manifest)]);
    let (code, stdout, stderr) = run(dir1.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        rows(
            dir1.path(),
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'main' AND table_name = 'prices'"
        )
        .is_empty(),
        "generated list SQL must be refused before creating main.prices"
    );

    // 2. SQL rewritten by an earlier command step inside the same item.
    let inner_manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: rewrite_sql
        command: "printf \"SET search_path = 'main'; CREATE OR REPLACE TABLE prices AS SELECT 1 AS v;\" > load_one.sql"
      - name: load_one
        sql: load_one.sql
"#;
    let dir2 = folder(&[
        ("arcform.yaml", inner_manifest),
        (
            "load_one.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 0 AS v;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        rows(
            dir2.path(),
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'main' AND table_name = 'prices'"
        )
        .is_empty(),
        "item-rewritten list SQL must be refused before executing in DuckDB"
    );
}

#[test]
fn list_sql_invalidates_when_trailing_update_removed_or_block_renamed() {
    let manifest_two_steps = |block_name: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: {block_name}
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: make_prices
        sql: make_prices.sql
      - name: bump_prices
        sql: bump_prices.sql
"#
        )
    };
    let manifest_one_step = |block_name: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: {block_name}
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: make_prices
        sql: make_prices.sql
"#
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &manifest_two_steps("load_v1")),
        (
            "make_prices.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 1 AS price;",
        ),
        ("bump_prices.sql", "UPDATE prices SET price = 2;"),
    ]);

    // Run 1: both steps run; published price is 2.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "2"], ["APEX", "2"]]
    );

    // Run 2: remove trailing UPDATE step -> `make_prices` must rebuild and publish 1.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_one_step("load_v1"),
    )
    .unwrap();
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "make_prices"), "success");
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "1"], ["APEX", "1"]]
    );

    // Run 3: rename the owning block while keeping inner step name `make_prices` -> must
    // rebuild staging under `load_v2` rather than skipping and omitting items.
    std::fs::write(
        dir.path().join("arcform.yaml"),
        manifest_one_step("load_v2"),
    )
    .unwrap();
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "make_prices"), "success");
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "1"], ["APEX", "1"]]
    );
}

#[test]
fn list_sql_tracks_rename_and_temp_lifetimes_and_refuses_wait_reading_private_table() {
    // 1. Renaming a table retires its old name so a subsequent DELETE is refused.
    let dir1 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: load_one
        sql: load_one.sql
"#,
        ),
        (
            "load_one.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 1 AS v;\n\
             ALTER TABLE prices RENAME TO archived;\n\
             DELETE FROM prices;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir1.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // 2. A TEMP table expires when step 1 exits, so step 2 mutating it is refused.
    let dir2 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_tmp
        sql: make_tmp.sql
      - name: mutate_tmp
        sql: mutate_tmp.sql
"#,
        ),
        ("make_tmp.sql", "CREATE TEMP TABLE tmp_t AS SELECT 1 AS v;"),
        ("mutate_tmp.sql", "DELETE FROM tmp_t;"),
    ]);
    let (code, stdout, stderr) = run(dir2.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // 3. A wait step inside a list whose query reads a same-list SQL table is refused.
    let dir3 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_prices
        sql: make_prices.sql
      - name: wait_prices
        wait:
          for: { query: "SELECT count(*) > 0 FROM prices" }
          every_sec: 0.05
          at_most_sec: 2
"#,
        ),
        (
            "make_prices.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 1 AS v;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir3.path());
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("wait_prices") && stderr.contains("prices"),
        "expected refusal naming wait step and private table, got:\n{stderr}"
    );
}

#[test]
fn list_sql_tracks_static_glob_alongside_item_read_and_preserves_non_path_literals() {
    // 1. Static glob `data/*.csv` alongside item read `data/{{ticker}}.csv` must still
    // invalidate unchanged items when another file matching `data/*.csv` is added.
    let dir1 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: combine
        sql: combine.sql
"#,
        ),
        ("data/ACME.csv", "v\n10\n"),
        (
            "combine.sql",
            "CREATE OR REPLACE TABLE out_t AS \
             SELECT (SELECT sum(v) FROM read_csv('data/{{ticker}}.csv', header=true)) AS own, \
                    (SELECT sum(v) FROM read_csv('data/*.csv', header=true)) AS all_v;",
        ),
    ]);
    run_ok(dir1.path());
    assert_eq!(
        rows(dir1.path(), "SELECT ticker, own, all_v FROM out_t"),
        [["ACME", "10", "10"]]
    );
    std::fs::write(dir1.path().join("data/OTHER.csv"), "v\n25\n").unwrap();
    run_ok(dir1.path());
    assert_eq!(state_of(dir1.path(), "combine"), "success");
    assert_eq!(
        rows(dir1.path(), "SELECT ticker, own, all_v FROM out_t"),
        [["ACME", "10", "35"]]
    );

    // 2. Non-path data literal preserves raw item value while file path uses path_safe.
    let dir2 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: one, src_file: "A*B.csv" }
    steps:
      - name: load_one
        sql: load_one.sql
"#,
        ),
        ("data/A%2AB.csv", "v\n42\n"),
        (
            "load_one.sql",
            "CREATE OR REPLACE TABLE loaded AS \
             SELECT '{{src_file}}' AS source_name, v \
             FROM read_csv('data/{{src_file}}', header=true);",
        ),
    ]);
    run_ok(dir2.path());
    assert_eq!(
        rows(dir2.path(), "SELECT id, source_name, v FROM loaded"),
        [["one", "A*B.csv", "42"]]
    );
}

#[test]
fn list_sql_reruns_on_indirect_main_view_getenv_and_republishes_dropped_main_table() {
    let manifest_for = |acme_rate: u32| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: define_rate_view
    sql: define_rate_view.sql
  - name: items
    for_each:
      key: ticker
      values:
        - {{ ticker: ACME, rate: {acme_rate} }}
        - {{ ticker: APEX, rate: 20 }}
    steps:
      - name: calc_rate
        sql: calc_rate.sql
  - name: total_rates
    sql: total_rates.sql
"#
        )
    };
    let dir = folder(&[
        ("arcform.yaml", &manifest_for(10)),
        (
            "define_rate_view.sql",
            "CREATE OR REPLACE VIEW main_rate AS \
             SELECT CAST(getenv('ARC_ITEM_RATE') AS BIGINT) AS rate;",
        ),
        (
            "calc_rate.sql",
            "CREATE OR REPLACE TABLE rates AS SELECT rate FROM main_rate;",
        ),
        (
            "total_rates.sql",
            "CREATE OR REPLACE TABLE totals AS SELECT sum(rate) AS total FROM rates;",
        ),
    ]);

    // Run 1: initial build.
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, rate FROM rates ORDER BY 1"),
        [["ACME", "10"], ["APEX", "20"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["30"]]);

    // Run 2: change `rate` on ACME -> indirect `getenv('ARC_ITEM_RATE')` via `main_rate`
    // must trigger ACME to rerun even though `calc_rate.sql` does not mention `getenv`.
    std::fs::write(dir.path().join("arcform.yaml"), manifest_for(15)).unwrap();
    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, rate FROM rates ORDER BY 1"),
        [["ACME", "15"], ["APEX", "20"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["35"]]);

    // Run 3: drop `main.rates` externally while `_arcform_blocks` and state remain intact.
    // The unchanged rerun must detect the missing published table, republish it from
    // `_arcform_blocks`, and rebuild downstream `total_rates`.
    let conn = duckdb::Connection::open(dir.path().join("build/p.duckdb")).unwrap();
    conn.execute_batch("DROP TABLE main.rates; DROP TABLE main.totals;")
        .unwrap();
    drop(conn);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, rate FROM rates ORDER BY 1"),
        [["ACME", "15"], ["APEX", "20"]]
    );
    assert_eq!(rows(dir.path(), "SELECT total FROM totals"), [["35"]]);
}

#[test]
fn list_sql_refuses_static_read_path_escaping_protocol_folder() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::write(outer.path().join("outside.csv"), "v\n1\n").unwrap();
    let proto_dir = outer.path().join("proto");
    std::fs::create_dir_all(&proto_dir).unwrap();
    std::fs::write(
        proto_dir.join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: read_outside
        sql: read_outside.sql
"#,
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("read_outside.sql"),
        "CREATE OR REPLACE TABLE leaked AS SELECT * FROM read_csv('../outside.csv', header=true);",
    )
    .unwrap();

    let (code, stdout, stderr) = run(&proto_dir);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("leaves the Protocol's folder"),
        "expected path escape refusal, got:\n{stderr}"
    );
}

#[test]
fn list_check_aligns_aggregate_samples_and_list_tables_preserve_updated_column_order() {
    // 1. Aggregate check samples align columns by name when item tables differ in column order.
    let check_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: make_tbl
        sql: make_tbl.sql
      - name: flag_rows
        check: flag_rows.sql
        severity: warn
        risk: "flagged rows"
"#,
        ),
        ("data/ACME.csv", "a,b\n1,2\n"),
        ("data/APEX.csv", "b,c,a\n20,30,10\n"),
        (
            "make_tbl.sql",
            "CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('data/{{ticker}}.csv', header=true);",
        ),
        ("flag_rows.sql", "SELECT * FROM t"),
    ]);
    run_ok(check_dir.path());
    let run_log = log(check_dir.path());
    let check_step = entry(&run_log, "flag_rows");
    assert_eq!(check_step["check"]["rows_returned"], 2);
    assert_eq!(
        check_step["check"]["sample_columns"],
        serde_json::json!(["a", "b", "c"])
    );
    assert_eq!(
        check_step["check"]["sample"],
        serde_json::json!([["1", "2", null], ["10", "20", "30"]])
    );

    // 2. Column order updates when query order changes or items are reordered.
    let order_manifest = |values: &str| {
        format!(
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [{values}], key: ticker }}
    steps:
      - name: make_tbl
        sql: make_tbl.sql
"#
        )
    };
    let order_dir = folder(&[
        ("arcform.yaml", &order_manifest("ACME, APEX")),
        ("data/ACME.csv", "a,b\n1,2\n"),
        ("data/APEX.csv", "b,a\n20,10\n"),
        (
            "make_tbl.sql",
            "CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('data/{{ticker}}.csv', header=true);",
        ),
    ]);
    run_ok(order_dir.path());
    assert_eq!(
        rows(order_dir.path(), "SELECT column_name FROM (DESCRIBE t)"),
        [["ticker"], ["a"], ["b"]]
    );

    // Reorder items so APEX is first (unchanged items skip SQL, yet `publish_tables` must
    // publish APEX's `b, a` column order).
    std::fs::write(
        order_dir.path().join("arcform.yaml"),
        order_manifest("APEX, ACME"),
    )
    .unwrap();
    run_ok(order_dir.path());
    assert_eq!(
        rows(order_dir.path(), "SELECT column_name FROM (DESCRIBE t)"),
        [["ticker"], ["b"], ["a"]]
    );

    // Edit SQL to explicitly project `a, b` for all items -> column order updates to `ticker, a, b`.
    std::fs::write(
        order_dir.path().join("make_tbl.sql"),
        "CREATE OR REPLACE TABLE t AS SELECT a, b FROM read_csv('data/{{ticker}}.csv', header=true);",
    )
    .unwrap();
    run_ok(order_dir.path());
    assert_eq!(
        rows(order_dir.path(), "SELECT column_name FROM (DESCRIBE t)"),
        [["ticker"], ["a"], ["b"]]
    );
}

#[test]
fn live_view_in_keep_item_honours_timeout_and_drop_then_ine_view_materialises() {
    // 1. Live view followed by an INSERT step is interrupted by `timeout_sec` during `keep_item`.
    let timeout_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_slow_view
        sql: make_slow_view.sql
        timeout_sec: 0.4
      - name: add_row
        sql: add_row.sql
"#,
        ),
        (
            "make_slow_view.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 1 AS v;\n\
             CREATE OR REPLACE VIEW slow_v AS \
             SELECT count(*) AS n \
             FROM raw, range(50000) a, range(50000) b;",
        ),
        ("add_row.sql", "INSERT INTO raw VALUES (2);"),
    ]);
    let start = std::time::Instant::now();
    let (code, stdout, stderr) = run(timeout_dir.path());
    let elapsed = start.elapsed();
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "live view in keep_item should time out promptly, took {elapsed:?}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("timed out") || stderr.contains("timeout"),
        "expected timeout error, got:\n{stderr}"
    );

    // 2. Step 2 dropping a pre-existing view and recreating it with `CREATE VIEW IF NOT EXISTS`
    // reading `getenv('ARC_ITEM_TICKER')` still materialises the replacement cleanly.
    let ine_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: step_one
        sql: step_one.sql
      - name: step_two
        sql: step_two.sql
      - name: step_three
        sql: step_three.sql
"#,
        ),
        (
            "step_one.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 1 AS v;\n\
             CREATE OR REPLACE VIEW env_v AS SELECT 'old' AS who;",
        ),
        (
            "step_two.sql",
            "DROP VIEW env_v;\n\
             CREATE VIEW IF NOT EXISTS env_v AS SELECT getenv('ARC_ITEM_TICKER') AS who;",
        ),
        ("step_three.sql", "INSERT INTO raw VALUES (2);"),
    ]);
    run_ok(ine_dir.path());
    assert_eq!(
        rows(ine_dir.path(), "SELECT ticker, who FROM env_v ORDER BY 1"),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );
}

#[test]
fn generated_list_sql_validates_item_paths_on_second_item_too() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::write(outer.path().join("secret.csv"), "v\n999\n").unwrap();
    let proto = outer.path().join("proto");
    std::fs::create_dir_all(proto.join("data")).unwrap();
    std::fs::write(proto.join("data/ok.csv"), "v\n10\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outer.path().join("secret.csv"),
        proto.join("data/escape.csv"),
    )
    .unwrap();
    #[cfg(not(unix))]
    return;

    std::fs::write(
        proto.join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: id
      values:
        - { id: one, src: ok.csv }
        - { id: two, src: escape.csv }
    steps:
      - name: gen_sql
        command: "printf \"CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('data/{{src}}', header=true);\" > load.sql"
      - name: load_one
        sql: load.sql
"#,
    )
    .unwrap();

    let (code, stdout, stderr) = run(&proto);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("leaves the Protocol's folder"),
        "item 2's escaping symlink must be refused on digest-match fast path, got:\n{stderr}"
    );
}

#[test]
fn fast_sql_step_timeout_is_not_consumed_by_later_slow_step_before_keep_item() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: fast_sql
        sql: fast_sql.sql
        timeout_sec: 2.0
      - name: slow_wait
        wait: { for: { sec: 2.5 } }
      - name: after_wait
        command: "true"
"#,
        ),
        (
            "fast_sql.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT 42 AS price;",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, price FROM prices ORDER BY 1"),
        [["ACME", "42"]]
    );
}

#[test]
fn temp_only_and_dropped_staging_list_sql_do_not_collide_and_skip_when_unchanged() {
    // 1. TEMP table sharing a name with an outside table succeeds and skips on rerun.
    let dir1 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_outer
    sql: make_outer.sql
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: export_one
        sql: export_one.sql
"#,
        ),
        (
            "make_outer.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT 1 AS v;",
        ),
        (
            "export_one.sql",
            "CREATE TEMP TABLE summary AS SELECT '{{ticker}}' AS k, 10 AS v;\n\
             COPY summary TO 'build/{{ticker}}.csv' (HEADER, DELIMITER ',');",
        ),
    ]);
    run_ok(dir1.path());
    assert!(dir1.path().join("build/ACME.csv").exists());
    assert!(dir1.path().join("build/APEX.csv").exists());
    run_ok(dir1.path());
    assert_eq!(
        state_of(dir1.path(), "export_one"),
        "skipped",
        "TEMP-only list SQL must skip on unchanged rerun"
    );

    // 2. Persistent table created, exported, and dropped in the same item skips on rerun.
    let dir2 = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: make_stage
        sql: make_stage.sql
      - name: export_and_drop
        sql: export_and_drop.sql
"#,
        ),
        (
            "make_stage.sql",
            "CREATE OR REPLACE TABLE stage AS SELECT '{{ticker}}' AS k, 7 AS v;",
        ),
        (
            "export_and_drop.sql",
            "COPY stage TO 'build/{{ticker}}.csv' (HEADER, DELIMITER ',');\n\
             DROP TABLE stage;",
        ),
    ]);
    run_ok(dir2.path());
    assert!(dir2.path().join("build/ACME.csv").exists());
    run_ok(dir2.path());
    assert_eq!(
        state_of(dir2.path(), "make_stage"),
        "skipped",
        "create-copy-drop list SQL must skip on unchanged rerun"
    );
    assert_eq!(state_of(dir2.path(), "export_and_drop"), "skipped");
}

#[test]
fn list_sql_reads_declared_external_duckdb_connection_outside_protocol_folder() {
    let ext_dir = tempfile::tempdir().unwrap();
    let ext_db = ext_dir.path().join("crm.duckdb");
    let conn = duckdb::Connection::open(&ext_db).unwrap();
    conn.execute_batch(
        "CREATE TABLE customers (ticker VARCHAR, tier VARCHAR);
         INSERT INTO customers VALUES ('ACME', 'gold'), ('APEX', 'silver');",
    )
    .unwrap();
    drop(conn);

    let ext_path = ext_db.to_string_lossy().replace('\\', "/");
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
connections:
  crm:
    type: duckdb
    path: "{ext_path}"
steps:
  - name: items
    for_each: {{ values: [ACME, APEX], key: ticker }}
    steps:
      - name: load_tier
        sql: load_tier.sql
"#
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "load_tier.sql",
            "CREATE OR REPLACE TABLE tiers AS \
             SELECT tier FROM crm.customers WHERE ticker = '{{ticker}}';",
        ),
    ]);

    run_ok(dir.path());
    assert_eq!(
        rows(dir.path(), "SELECT ticker, tier FROM tiers ORDER BY 1"),
        [["ACME", "gold"], ["APEX", "silver"]]
    );
}

#[test]
fn list_sql_attach_encodes_traversal_refuses_escaping_symlink_and_allows_local_db() {
    let outer = tempfile::tempdir().unwrap();
    let secret_db = outer.path().join("private.duckdb");
    let conn = duckdb::Connection::open(&secret_db).unwrap();
    conn.execute_batch("CREATE TABLE secret AS SELECT 'leaked' AS val;")
        .unwrap();
    drop(conn);

    // 1. Ordinary in-folder ATTACH succeeds per item.
    let proto_ok = outer.path().join("proto_ok");
    std::fs::create_dir_all(proto_ok.join("data")).unwrap();
    let ok_db = proto_ok.join("data/ACME.duckdb");
    let conn = duckdb::Connection::open(&ok_db).unwrap();
    conn.execute_batch("CREATE TABLE secret AS SELECT 'owned' AS val;")
        .unwrap();
    drop(conn);
    std::fs::write(
        proto_ok.join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: name }
    steps:
      - name: read_attached
        sql: read_attached.sql
"#,
    )
    .unwrap();
    std::fs::write(
        proto_ok.join("read_attached.sql"),
        "ATTACH 'data/{{name}}.duckdb' AS src (READ_ONLY);\n\
         CREATE OR REPLACE TABLE copied AS SELECT val FROM src.secret;\n\
         DETACH src;",
    )
    .unwrap();
    run_ok(&proto_ok);
    assert_eq!(
        rows(&proto_ok, "SELECT name, val FROM copied"),
        [["ACME", "owned"]]
    );

    // 2. Traversal value `../../private` is percent-encoded so outside DB is never read.
    let proto_trav = outer.path().join("proto_trav");
    std::fs::create_dir_all(proto_trav.join("data")).unwrap();
    std::fs::write(
        proto_trav.join("arcform.yaml"),
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: ["../../private"], key: name }
    steps:
      - name: read_attached
        sql: read_attached.sql
"#,
    )
    .unwrap();
    std::fs::write(
        proto_trav.join("read_attached.sql"),
        "ATTACH 'data/{{name}}.duckdb' AS src (READ_ONLY);\n\
         CREATE OR REPLACE TABLE copied AS SELECT val FROM src.secret;\n\
         DETACH src;",
    )
    .unwrap();
    let (code, stdout, stderr) = run(&proto_trav);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // 3. In-folder symlink pointing to outside DB is refused before DuckDB runs.
    #[cfg(unix)]
    {
        let proto_link = outer.path().join("proto_link");
        std::fs::create_dir_all(proto_link.join("data")).unwrap();
        std::os::unix::fs::symlink(&secret_db, proto_link.join("data/escape.duckdb")).unwrap();
        std::fs::write(
            proto_link.join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [escape], key: name }
    steps:
      - name: read_attached
        sql: read_attached.sql
"#,
        )
        .unwrap();
        std::fs::write(
            proto_link.join("read_attached.sql"),
            "ATTACH OR REPLACE 'data/{{name}}.duckdb' AS src (READ_ONLY);\n\
             CREATE OR REPLACE TABLE copied AS SELECT val FROM src.secret;\n\
             DETACH src;",
        )
        .unwrap();
        let (code, stdout, stderr) = run(&proto_link);
        assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(
            stderr.contains("leaves the Protocol's folder"),
            "expected symlink escape refusal for ATTACH, got:\n{stderr}"
        );
    }
}

#[test]
fn renamed_temp_table_in_list_sql_stays_temporary_and_skips_on_unchanged_rerun() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: temp_rename_export
        sql: temp_rename_export.sql
"#,
        ),
        (
            "temp_rename_export.sql",
            "CREATE TEMP TABLE a AS SELECT '{{ticker}}' AS k, 1 AS v;\n\
             ALTER TABLE a RENAME TO b;\n\
             COPY b TO 'build/{{ticker}}.csv' (HEADER, DELIMITER ',');",
        ),
    ]);

    run_ok(dir.path());
    assert!(dir.path().join("build/ACME.csv").exists());
    assert!(dir.path().join("build/APEX.csv").exists());

    // Unchanged rerun must skip because `b` was a renamed TEMP table (not staged).
    run_ok(dir.path());
    assert_eq!(state_of(dir.path(), "temp_rename_export"), "skipped");
}

#[test]
fn list_sql_refuses_static_sniff_and_import_database_outside_folder_and_preserves_reader_options() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::write(outer.path().join("outside.csv"), "a,b\n1,2\n").unwrap();
    std::fs::create_dir_all(outer.path().join("outside_db")).unwrap();

    // 1. Static `sniff_csv('../outside.csv')`, `IMPORT DATABASE '../outside_db'`,
    // concatenated `'../' || 'outside.csv'`, cast `'../outside.csv'::VARCHAR`, `file://` URLs,
    // and quoted `"read_csv"` / `"files"` calls are all refused before DuckDB runs.
    let outside_csv_url = format!(
        "file://{}",
        outer.path().join("outside.csv").to_string_lossy()
    );
    let file_url_sql =
        format!("CREATE OR REPLACE TABLE s AS SELECT * FROM read_csv('{outside_csv_url}');");
    let file_url_from_sql =
        format!("CREATE OR REPLACE TABLE s AS SELECT * FROM '{outside_csv_url}';");
    for (label, sql) in [
        (
            "sniff_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM sniff_csv('../outside.csv');",
        ),
        ("import_outside", "IMPORT DATABASE '../outside_db';"),
        (
            "concat_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM read_csv('../' || 'outside.csv');",
        ),
        (
            "cast_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM read_csv('../outside.csv'::VARCHAR);",
        ),
        ("file_url_reader", file_url_sql.as_str()),
        ("file_url_from", file_url_from_sql.as_str()),
        (
            "quoted_reader",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM \"read_csv\"('../outside.csv');",
        ),
        (
            "quoted_named_arg",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM read_csv(\"files\" = '../outside.csv');",
        ),
        (
            "aliased_concat_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM read_csv('../' || 'outside.csv') AS r;",
        ),
        (
            "aliased_sniff_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM sniff_csv('../outside.csv') AS s;",
        ),
        (
            "aliased_glob_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM glob('../outside/*.csv') AS g;",
        ),
        (
            "join_on_comma_glob_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM (SELECT 1 AS id) a JOIN (SELECT 1 AS id) b ON a.id = b.id, glob('../' || 'outside*.csv');",
        ),
        (
            "join_on_comma_paren_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM (SELECT 1 AS id) a JOIN (SELECT 1 AS id) b ON a.id = b.id, ('../outside.csv');",
        ),
        (
            "pivot_suffix_comma_glob_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM (SELECT 'a' AS k, 1 AS v) raw PIVOT (sum(v) FOR k IN ('a')) AS p, glob('../outside*.csv');",
        ),
        (
            "double_paren_glob_concat_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM ((glob('../' || 'outside*.csv')));",
        ),
        (
            "double_paren_comma_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM (((SELECT 1 AS a), '../outside.csv'));",
        ),
        (
            "named_first_concat_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM read_csv(header = true, '../' || 'outside.csv');",
        ),
        (
            "named_first_sniff_outside",
            "CREATE OR REPLACE TABLE s AS SELECT * FROM sniff_csv(sample_size = 10, '../outside.csv');",
        ),
    ] {
        let proto = outer.path().join(label);
        std::fs::create_dir_all(&proto).unwrap();
        std::fs::write(
            proto.join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        sql: s.sql
"#,
        )
        .unwrap();
        std::fs::write(proto.join("s.sql"), sql).unwrap();
        let (code, stdout, stderr) = run(&proto);
        assert_ne!(
            code,
            Some(0),
            "case '{label}' should be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("leaves the Protocol's folder"),
            "case '{label}' expected root escape refusal, got:\n{stderr}"
        );
    }

    // 1a. Computed/parenthesised `COPY ... TO (<expr>)` (including under `PREPARE ... AS`)
    // and prepared qualified writes / remote publishes are refused inside lists.
    for (label, sql, expected_substr) in [
        (
            "copy_paren_outside",
            "COPY (SELECT 1) TO ('../outside.csv');",
            "computed file path",
        ),
        (
            "copy_concat_outside",
            "COPY (SELECT 1) TO ('../' || 'outside.csv');",
            "computed file path",
        ),
        (
            "copy_getvariable_outside",
            "SET VARIABLE p = '../outside.csv';\nCOPY (SELECT 1) TO (getvariable('p'));",
            "computed file path",
        ),
        (
            "prepare_copy_paren_outside",
            "PREPARE p AS COPY (SELECT 1) TO ('../outside.csv');\nEXECUTE p;",
            "computed file path",
        ),
        (
            "prepare_copy_concat_outside",
            "PREPARE p AS COPY (SELECT 1) TO ('../' || 'outside.csv');\nEXECUTE p;",
            "computed file path",
        ),
        (
            "prepare_copy_param_outside",
            "PREPARE p AS COPY (SELECT 1) TO $1;\nEXECUTE p('../outside.csv');",
            "computed file path",
        ),
        (
            "prepare_qualified_main_write",
            "PREPARE p AS CREATE OR REPLACE TABLE main.leaked AS SELECT 1 AS v;\nEXECUTE p;",
            "main.leaked",
        ),
        (
            "prepare_remote_publish",
            "PREPARE p AS COPY (SELECT 1) TO 's3://bucket/out.csv';\nEXECUTE p;",
            "publishes",
        ),
        (
            "prepare_search_path_escape",
            "PREPARE p AS SET search_path = 'main';\nEXECUTE p;",
            "search_path",
        ),
        (
            "prepare_create_then_delete_uncreated",
            "PREPARE p AS CREATE OR REPLACE TABLE prices AS SELECT 1 AS v;\nDELETE FROM prices;",
            "uses PREPARE with table DDL",
        ),
        (
            "prepare_create_nbsp_then_delete",
            "PREPARE p AS CREATE\u{00a0}OR REPLACE TABLE prices AS SELECT 1 AS v;\nDELETE FROM prices;",
            "uses PREPARE with table DDL",
        ),
        (
            "alter_missing_scratch_rename_then_delete",
            "ALTER TABLE IF EXISTS __arc_missing RENAME TO prices;\nDELETE FROM prices;",
            "changes '__arc_missing'",
        ),
        (
            "alter_missing_scratch_rename_then_drop",
            "ALTER TABLE IF EXISTS __arc_missing RENAME TO prices;\nDROP TABLE prices;",
            "changes '__arc_missing'",
        ),
        (
            "prepare_create_then_execute_and_insert",
            "PREPARE p AS CREATE OR REPLACE TABLE prices AS SELECT 1 AS v;\nEXECUTE p;\nINSERT INTO prices VALUES (2);",
            "uses PREPARE with table DDL",
        ),
        (
            "prepare_drop_table",
            "PREPARE p AS DROP TABLE prices;",
            "uses PREPARE with table DDL",
        ),
        (
            "explain_analyze_prepare_create_then_delete",
            "EXPLAIN ANALYZE PREPARE p AS CREATE OR REPLACE TABLE prices AS SELECT 1 AS v;\nDELETE FROM prices;",
            "uses PREPARE with table DDL",
        ),
        (
            "explain_analyze_rename_then_delete",
            "CREATE OR REPLACE TABLE prices AS SELECT 1 AS v;\nEXPLAIN ANALYZE ALTER TABLE prices RENAME TO archived;\nDELETE FROM prices;",
            "changes 'prices'",
        ),
        (
            "multi_drop_scratch_rename_then_delete",
            "CREATE TABLE a AS SELECT 1 AS v;\nCREATE TABLE __arc_work AS SELECT 1 AS v;\nDROP TABLE a, __arc_work;\nALTER TABLE IF EXISTS __arc_work RENAME TO prices;\nDELETE FROM prices;",
            "changes '__arc_work'",
        ),
        (
            "quoted_main_dot_table_does_not_authorize_delete",
            "CREATE TABLE \"main.prices\" AS SELECT 1 AS v;\nDELETE FROM prices;",
            "changes 'prices'",
        ),
    ] {
        let proto = outer.path().join(label);
        std::fs::create_dir_all(&proto).unwrap();
        std::fs::write(
            proto.join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        sql: s.sql
"#,
        )
        .unwrap();
        std::fs::write(proto.join("s.sql"), sql).unwrap();
        let (code, stdout, stderr) = run(&proto);
        assert_ne!(
            code,
            Some(0),
            "case '{label}' should be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains(expected_substr),
            "case '{label}' expected '{expected_substr}', got:\n{stderr}"
        );
    }

    // 1a-explain-temp. `EXPLAIN ANALYZE CREATE TEMP TABLE tmp_t` expires when step 1 exits,
    // so step 2's `DELETE FROM tmp_t` must be refused instead of treating `tmp_t` as persistent.
    let explain_temp_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "EXPLAIN ANALYZE CREATE TEMP TABLE tmp_t AS SELECT 1 AS v;",
        ),
        ("s2.sql", "DELETE FROM tmp_t;"),
    ]);
    let (code, stdout, stderr) = run(explain_temp_dir.path());
    assert_ne!(
        code,
        Some(0),
        "step 2 DELETE after step 1 EXPLAIN ANALYZE CREATE TEMP TABLE must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("changes 'tmp_t'"),
        "expected uncreated-table refusal for expired EXPLAIN ANALYZE TEMP table, got:\n{stderr}"
    );

    // 1a-prepare-shared. A `PREPARE`d `CREATE TEMP TABLE` or `ALTER TABLE ... RENAME TO`
    // is refused explicitly as prepared table DDL inside a list, preventing a subsequent
    // `DROP TABLE` from reaching `main.shared_out`.
    for (label, sql, expected_substr) in [
        (
            "prepare_temp_then_drop_outside",
            "PREPARE p AS CREATE TEMP TABLE shared_out AS SELECT 2 AS v;\nDROP TABLE shared_out;",
            "uses PREPARE with table DDL",
        ),
        (
            "prepare_rename_temp_then_drop_outside",
            "CREATE TEMP TABLE a AS SELECT 1 AS v;\nPREPARE p AS ALTER TABLE a RENAME TO shared_out;\nDROP TABLE shared_out;",
            "uses PREPARE with table DDL",
        ),
        (
            "quoted_main_dot_temp_then_drop_outside",
            "CREATE TEMP TABLE \"main.shared_out\" AS SELECT 1 AS v;\nDROP TABLE shared_out;",
            "writes 'shared_out', which each item shares",
        ),
    ] {
        let dir = folder(&[
            (
                "arcform.yaml",
                r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        sql: s.sql
"#,
            ),
            ("setup.sql", "CREATE TABLE shared_out AS SELECT 1 AS v;"),
            ("s.sql", sql),
        ]);
        let (code, stdout, stderr) = run(dir.path());
        assert_ne!(
            code,
            Some(0),
            "case '{label}' should be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains(expected_substr),
            "case '{label}' expected '{expected_substr}', got:\n{stderr}"
        );
    }

    // 1a-shadow-rename. Shadowing `CREATE TEMP TABLE a` renamed to `shared_out` renames
    // `temp.a` (expiring on step 1 exit), so step 2's `DROP TABLE shared_out` must be refused.
    let shadow_rename_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        ("setup.sql", "CREATE TABLE shared_out AS SELECT 1 AS v;"),
        (
            "s1.sql",
            "CREATE TABLE a AS SELECT 1 AS v;\n\
             CREATE TEMP TABLE a AS SELECT 2 AS v;\n\
             ALTER TABLE a RENAME TO shared_out;",
        ),
        ("s2.sql", "DROP TABLE shared_out;"),
    ]);
    let (code, stdout, stderr) = run(shadow_rename_dir.path());
    assert_ne!(
        code,
        Some(0),
        "step 2 DROP TABLE shared_out after shadowing TEMP rename must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("writes 'shared_out', which each item shares"),
        "expected shared table refusal for shadowing temp rename, got:\n{stderr}"
    );

    // 1a-drop-recreate-view. Dropping a pre-existing table `b` and recreating it as a
    // session-dependent `CREATE VIEW IF NOT EXISTS b` materialises `b` inside the step.
    let drop_recreate_view_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, BETA], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE TABLE b AS SELECT 2 AS n;\n\
             CREATE VIEW v1 AS SELECT 1 AS n;\n\
             DROP VIEW v1;",
        ),
        (
            "s2.sql",
            "DROP TABLE b;\n\
             CREATE VIEW IF NOT EXISTS b AS SELECT getenv('ARC_ITEM_TICKER') AS env_ticker;",
        ),
    ]);
    run_ok(drop_recreate_view_dir.path());
    assert_eq!(
        rows(
            drop_recreate_view_dir.path(),
            "SELECT ticker, env_ticker FROM b ORDER BY ticker"
        ),
        [["ACME", "ACME"], ["BETA", "BETA"]]
    );

    // 1a-symlink. Unmodeled in-folder `UNPIVOT` and `PIVOT_LONGER` pointing through a symlink
    // outside the Protocol folder are refused before DuckDB runs.
    #[cfg(unix)]
    for (label, sql) in [
        (
            "unpivot_symlink",
            "CREATE OR REPLACE TABLE s AS UNPIVOT 'data/escape.csv' INCLUDE NULLS ON a, b;",
        ),
        (
            "pivot_longer_symlink",
            "CREATE OR REPLACE TABLE s AS PIVOT_LONGER 'data/escape.csv' INCLUDE NULLS ON a, b;",
        ),
    ] {
        let proto = outer.path().join(label);
        std::fs::create_dir_all(proto.join("data")).unwrap();
        std::os::unix::fs::symlink(
            outer.path().join("outside.csv"),
            proto.join("data/escape.csv"),
        )
        .unwrap();
        std::fs::write(
            proto.join("arcform.yaml"),
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s
        sql: s.sql
"#,
        )
        .unwrap();
        std::fs::write(proto.join("s.sql"), sql).unwrap();
        let (code, stdout, stderr) = run(&proto);
        assert_ne!(
            code,
            Some(0),
            "case '{label}' should be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("leaves the Protocol's folder"),
            "case '{label}' expected root escape refusal, got:\n{stderr}"
        );
    }

    // 1c. A check file holding `PREPARE p AS SELECT 1` is still refused as not a query
    // (preserving check-shape refusal under DuckDB framing).
    let prepared_check_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: chk
    check: chk.sql
    risk: "test check"
"#,
        ),
        ("chk.sql", "PREPARE p AS SELECT 1 AS v;"),
    ]);
    let (code, stdout, stderr) = run(prepared_check_dir.path());
    assert_ne!(
        code,
        Some(0),
        "PREPARE check must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("not a query"),
        "expected non-query check refusal for PREPARE, got:\n{stderr}"
    );

    // 1b. Ordinary `VALUES` rows, `SIMILAR TO` patterns, `SET VARIABLE ... TO`, `JOIN ... ON`
    // string predicates, and multi-CTE column lists run cleanly without false path refusals,
    // and aliased `read_csv('data/{{ticker}}.csv') AS r` encodes slashes in item values to
    // match the item's local file.
    let values_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: ["BRK/B"], key: ticker }
    steps:
      - name: load_values
        sql: load_values.sql
"#,
        ),
        ("data/BRK%2FB.csv", "price\n42\n"),
        (
            "load_values.sql",
            "SET VARIABLE prefix TO '/api/v1';\n\
             PREPARE q AS SELECT 1 AS v;\n\
             EXECUTE q;\n\
             CREATE TABLE __arc_work AS SELECT 1 AS v;\n\
             ALTER TABLE __arc_work RENAME TO renamed_work;\n\
             DELETE FROM renamed_work WHERE v = 0;\n\
             CREATE OR REPLACE TABLE labels (tag VARCHAR, n INT);\n\
             INSERT INTO labels VALUES ('a', 1), ('/b', 2), ('/{{ticker}}', 3);\n\
             CREATE OR REPLACE TABLE prices AS \
             WITH a AS (SELECT 1 AS k), read_rows(k, p) AS (SELECT 1, r.price FROM read_csv('data/{{ticker}}.csv', header=true) AS r) \
             SELECT r.p FROM a, read_rows AS r JOIN labels AS l ON l.tag = '/b' WHERE '/api/v1' SIMILAR TO '/api/.*';",
        ),
    ]);
    run_ok(values_dir.path());
    assert_eq!(
        rows(
            values_dir.path(),
            "SELECT ticker, tag, n FROM labels ORDER BY n"
        ),
        [
            ["BRK/B", "a", "1"],
            ["BRK/B", "/b", "2"],
            ["BRK/B", "/BRK/B", "3"],
        ]
    );
    assert_eq!(
        rows(values_dir.path(), "SELECT ticker, p FROM prices"),
        [["BRK/B", "42"]]
    );

    // 2. Non-path `read_csv` options (`nullstr = ['NA', '{{na}}']`, `dateformat => '{{fmt}}'`)
    // stay raw and skip cleanly on an unchanged rerun.
    let ok_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each:
      key: ticker
      values:
        - { ticker: ACME, na: "N/A", fmt: "%Y/%m/%d" }
    steps:
      - name: load_csv
        sql: load_csv.sql
"#,
        ),
        ("data/ACME.csv", "dt,val\n2026/01/15,N/A\n"),
        (
            "load_csv.sql",
            "CREATE OR REPLACE TABLE parsed AS \
             SELECT dt, val, src_file FROM read_csv('data/{{ticker}}.csv', header=true, \
             filename = 'src_file', nullstr = ['NONE', '{{na}}'], dateformat => '{{fmt}}');",
        ),
    ]);
    run_ok(ok_dir.path());
    assert_eq!(
        rows(
            ok_dir.path(),
            "SELECT ticker, CAST(dt AS VARCHAR), coalesce(val, '<null>') FROM parsed"
        ),
        [["ACME", "2026-01-15", "<null>"]]
    );
    run_ok(ok_dir.path());
    assert_eq!(
        state_of(ok_dir.path(), "load_csv"),
        "skipped",
        "non-path reader options including `filename = '...'` must not create spurious missing local_read_paths"
    );

    // 3. Concatenated reader path (`'data/' || '{{ticker}}' || '/prices.csv'`) runs and skips.
    let concat_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: load_concat
        sql: load_concat.sql
"#,
        ),
        ("data/ACME/prices.csv", "p\n99\n"),
        (
            "load_concat.sql",
            "CREATE OR REPLACE TABLE prices AS \
             SELECT p FROM read_csv('data/' || '{{ticker}}' || '/prices.csv', header=true);",
        ),
    ]);
    run_ok(concat_dir.path());
    assert_eq!(
        rows(concat_dir.path(), "SELECT ticker, p FROM prices"),
        [["ACME", "99"]]
    );
    run_ok(concat_dir.path());
    assert_eq!(state_of(concat_dir.path(), "load_concat"), "skipped");

    // Editing the underlying concatenated file must re-run the step and publish the new value.
    std::fs::write(concat_dir.path().join("data/ACME/prices.csv"), "p\n123\n").unwrap();
    run_ok(concat_dir.path());
    assert_eq!(state_of(concat_dir.path(), "load_concat"), "success");
    assert_eq!(
        rows(concat_dir.path(), "SELECT ticker, p FROM prices"),
        [["ACME", "123"]]
    );
}

#[test]
fn list_sql_scoped_drop_refuses_persistent_drop_of_temp_shadowed_outside_table() {
    let bad_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
"#,
        ),
        (
            "setup.sql",
            "CREATE OR REPLACE TABLE shared_out AS SELECT 1 AS v;",
        ),
        (
            "s1.sql",
            "CREATE TEMP TABLE shared_out AS SELECT 2 AS v;\n\
             DROP PERSISTENT TABLE shared_out;\n\
             CREATE OR REPLACE TABLE out_t AS SELECT 1 AS v;",
        ),
    ]);
    let (code, stdout, stderr) = run(bad_dir.path());
    assert_ne!(
        code,
        Some(0),
        "DROP PERSISTENT TABLE on a TEMP-shadowed outside table must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("writes 'shared_out', which each item shares"),
        "expected shared-table refusal, got:\n{stderr}"
    );

    // Run setup alone first, then try a runtime-generated SQL file doing the same escape so
    // we also verify `main.shared_out` stays intact on disk.
    let runtime_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: gen_sql
        command: 'printf "CREATE TEMP TABLE shared_out AS SELECT 2 AS v;\nDROP PERSISTENT TABLE shared_out;\n" > s1.sql'
      - name: s1
        sql: s1.sql
"#,
        ),
        (
            "setup.sql",
            "CREATE OR REPLACE TABLE shared_out AS SELECT 1 AS v;",
        ),
        ("s1.sql", "CREATE OR REPLACE TABLE out_t AS SELECT 1 AS v;"),
    ]);
    let (code, stdout, stderr) = run(runtime_dir.path());
    assert_ne!(
        code,
        Some(0),
        "runtime DROP PERSISTENT TABLE escape must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("writes 'shared_out', which each item shares"),
        "expected shared-table refusal, got:\n{stderr}"
    );
    assert_eq!(
        rows(runtime_dir.path(), "SELECT v FROM main.shared_out"),
        [["1"]],
        "main.shared_out must remain intact when DROP PERSISTENT TABLE is refused"
    );

    // Valid unqualified `DROP TABLE shared_out` drops only the shadowing TEMP table and
    // leaves `main.shared_out` intact.
    let ok_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: setup
    sql: setup.sql
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
"#,
        ),
        (
            "setup.sql",
            "CREATE OR REPLACE TABLE shared_out AS SELECT 1 AS v;",
        ),
        (
            "s1.sql",
            "CREATE TEMP TABLE shared_out AS SELECT 2 AS v;\n\
             DROP TABLE shared_out;\n\
             CREATE OR REPLACE TABLE out_t AS SELECT v FROM shared_out;",
        ),
    ]);
    run_ok(ok_dir.path());
    assert_eq!(
        rows(ok_dir.path(), "SELECT v FROM main.shared_out"),
        [["1"]]
    );
    assert_eq!(
        rows(ok_dir.path(), "SELECT ticker, v FROM out_t"),
        [["ACME", "1"]]
    );
}

#[cfg(unix)]
#[test]
fn list_sql_runtime_fast_path_rechecks_static_read_path_for_symlinks() {
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.csv");
    std::fs::write(&secret, "val\n999\n").unwrap();

    // `data/ref.csv` starts as a normal in-folder file so preflight passes, then an earlier
    // step inside the item replaces it with a symlink pointing outside the Protocol folder
    // before the unchanged SQL file runs on the digest-match fast path.
    let cmd = format!(
        "rm -f data/ref.csv && ln -s '{}' data/ref.csv",
        secret.display()
    );
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: {{ values: [ACME], key: ticker }}
    steps:
      - name: plant_link
        command: "{cmd}"
      - name: load_ref
        sql: load_ref.sql
"#
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("data/ref.csv", "val\n1\n"),
        (
            "load_ref.sql",
            "CREATE OR REPLACE TABLE out_t AS \
             SELECT '{{ticker}}' AS k, val FROM read_csv('data/ref.csv', header=true);",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "runtime symlink swap on static read_csv path must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("leaves the Protocol's folder"),
        "expected path-escape refusal, got:\n{stderr}"
    );

    // Legitimate staged top-level `inputs:` reads (which stage an external file via symlink
    // under the Protocol folder) remain allowed at both block preflight and runtime fast path.
    let staged_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
inputs:
  ref_data:
    path: inputs/ref.csv
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: load_staged
        sql: load_staged.sql
"#,
        ),
        (
            "load_staged.sql",
            "CREATE OR REPLACE TABLE staged_out AS \
             SELECT '{{ticker}}' AS k, val FROM read_csv('inputs/ref.csv', header=true);",
        ),
    ]);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(staged_dir.path())
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(["run", "--input", &format!("ref_data={}", secret.display())])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "staged top-level input must remain allowed in list SQL:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rows(staged_dir.path(), "SELECT ticker, k, val FROM staged_out"),
        [["ACME", "ACME", "999"]]
    );
}

#[test]
fn list_sql_view_failure_in_keep_item_attributes_outcome_consistently_to_producer() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: make_bad_view
        sql: make_bad_view.sql
      - name: make_ok_table
        sql: make_ok_table.sql
"#,
        ),
        (
            "make_bad_view.sql",
            "CREATE OR REPLACE VIEW bad_v AS SELECT CAST('nope' AS INT) AS n;",
        ),
        (
            "make_ok_table.sql",
            "CREATE OR REPLACE TABLE ok_t AS SELECT 1 AS v;",
        ),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_ne!(
        code,
        Some(0),
        "bad view evaluation in keep_item must fail the run:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let run_log = log(dir.path());
    assert_eq!(
        entry(&run_log, "make_bad_view")["status"]["state"],
        "failed",
        "steps[] must mark producer step failed: {run_log}"
    );
    let block_entry = entry(&run_log, "items");
    let item_steps = block_entry["block_info"]["items"][0]["steps"]
        .as_array()
        .expect("item steps");
    let bad_view_item_step = item_steps
        .iter()
        .find(|s| s["step"] == "make_bad_view")
        .expect("make_bad_view in item steps");
    assert_eq!(
        bad_view_item_step["state"], "failed",
        "items[].steps[] must mark producer step failed: {block_entry}"
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT ticker, outcome, failed_step FROM items_items"
        ),
        [["ACME", "failed", "make_bad_view"]],
        "<block>_items.failed_step must name producer step"
    );

    let stream = stream_lines(dir.path());
    let bad_view_stream_end = stream
        .iter()
        .rfind(|ev| ev["step"] == "make_bad_view" && ev["state"].is_string())
        .expect("step summary event for make_bad_view");
    assert_eq!(
        bad_view_stream_end["state"], "failed",
        "status stream must mark producer step failed: {bad_view_stream_end}"
    );

    // Also confirm switching a previously-published table to `CREATE TEMP TABLE` still
    // refuses a later step reading it instead of silently reading last run's `main.staging`.
    let temp_stale_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE OR REPLACE TABLE staging AS SELECT 1 AS v;",
        ),
        (
            "s2.sql",
            "CREATE OR REPLACE TABLE out_t AS SELECT v FROM staging;",
        ),
    ]);
    run_ok(temp_stale_dir.path());
    std::fs::write(
        temp_stale_dir.path().join("s1.sql"),
        "CREATE TEMP TABLE staging AS SELECT 2 AS v;",
    )
    .unwrap();
    let (code, stdout, stderr) = run(temp_stale_dir.path());
    assert_ne!(
        code,
        Some(0),
        "reading expired TEMP-only table must be refused:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("reads 'staging' before the item has made it"),
        "expected read-before-create refusal, got:\n{stderr}"
    );
}

#[test]
fn list_sql_session_dependent_scratch_views_materialise_across_steps_and_callers() {
    // (a) Step 1 creates a session-dependent `__arc_tmp` view; step 2 renames it to `out_v`.
    let rename_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE VIEW __arc_tmp AS SELECT getenv('ARC_ITEM_TICKER') AS k;",
        ),
        ("s2.sql", "ALTER VIEW __arc_tmp RENAME TO out_v;"),
    ]);
    run_ok(rename_dir.path());
    assert_eq!(
        rows(
            rename_dir.path(),
            "SELECT ticker, k FROM out_v ORDER BY ticker"
        ),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );

    // (b) Step 1 creates session-dependent scratch views (using `getenv` and `SET VARIABLE`)
    // plus a pure scratch view, with non-scratch views reading each, followed by step 2
    // mutating `raw` (so `classify_session == true`). Session-dependent scratch views
    // materialise in step 1 while the pure scratch view stays live for step 2's insert,
    // and unrenamed `__arc_*` views are never published to `main`.
    let caller_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE TABLE raw AS SELECT 1 AS x;\n\
             SET VARIABLE factor = 10;\n\
             CREATE VIEW __arc_env AS SELECT getenv('ARC_ITEM_TICKER') AS k;\n\
             CREATE VIEW __arc_scaled AS SELECT x * getvariable('factor') AS y FROM raw;\n\
             CREATE VIEW __arc_pure AS SELECT x FROM raw;\n\
             CREATE VIEW out_env AS SELECT k FROM __arc_env;\n\
             CREATE VIEW out_scaled AS SELECT y FROM __arc_scaled;\n\
             CREATE VIEW out_pure AS SELECT x FROM __arc_pure;",
        ),
        ("s2.sql", "INSERT INTO raw VALUES (2);"),
    ]);
    run_ok(caller_dir.path());
    assert_eq!(
        rows(
            caller_dir.path(),
            "SELECT ticker, k FROM out_env ORDER BY ticker"
        ),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );
    assert_eq!(
        rows(
            caller_dir.path(),
            "SELECT ticker, y FROM out_scaled ORDER BY ticker"
        ),
        [["ACME", "10"], ["APEX", "10"]]
    );
    assert_eq!(
        rows(
            caller_dir.path(),
            "SELECT ticker, x FROM out_pure ORDER BY ticker, x"
        ),
        [["ACME", "1"], ["ACME", "2"], ["APEX", "1"], ["APEX", "2"],]
    );
    assert_eq!(
        rows(
            caller_dir.path(),
            "SELECT count(*) FROM duckdb_tables() \
             WHERE schema_name = 'main' AND table_name LIKE '__arc_%'"
        ),
        [["0"]],
        "scratch views must never be published into main"
    );

    // (c) A single-step list with a leftover dangling `__arc_v` scratch view (whose source
    // table was dropped after materialising `out`) succeeds without trying to evaluate `__arc_v`.
    let dangling_scratch_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE TABLE raw AS SELECT 1 AS x;\n\
             CREATE VIEW __arc_v AS SELECT x FROM raw;\n\
             CREATE TABLE out AS SELECT * FROM __arc_v;\n\
             DROP TABLE raw;",
        ),
    ]);
    run_ok(dangling_scratch_dir.path());
    assert_eq!(
        rows(dangling_scratch_dir.path(), "SELECT ticker, x FROM out"),
        [["ACME", "1"]]
    );
}

#[test]
fn list_sql_alter_renames_and_temp_shadow_drops_preserve_view_materialisation() {
    // 1. Same-step `ALTER TABLE a RENAME TO b` keeps `b` as a table when `CREATE VIEW IF NOT
    //    EXISTS b` follows, and lets `CREATE VIEW IF NOT EXISTS a` materialise its session value.
    //    Temp-first `DROP VIEW`/`DROP TABLE` leaves the underlying persistent view/table intact.
    let single_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE TABLE a AS SELECT 1 AS x;\n\
             ALTER TABLE a RENAME TO b;\n\
             CREATE VIEW IF NOT EXISTS b AS SELECT 2 AS x;\n\
             CREATE VIEW IF NOT EXISTS a AS SELECT getenv('ARC_ITEM_TICKER') AS k;\n\
             CREATE VIEW v AS SELECT getenv('ARC_ITEM_TICKER') AS k;\n\
             CREATE TEMP VIEW v AS SELECT 'tmp' AS k;\n\
             DROP VIEW v;\n\
             CREATE TABLE t AS SELECT 1 AS x;\n\
             CREATE TEMP TABLE t AS SELECT 2 AS x;\n\
             DROP TABLE t;\n\
             CREATE VIEW IF NOT EXISTS t AS SELECT 3 AS x;",
        ),
    ]);
    run_ok(single_dir.path());
    assert_eq!(
        rows(single_dir.path(), "SELECT ticker, x FROM b ORDER BY ticker"),
        [["ACME", "1"], ["APEX", "1"]]
    );
    assert_eq!(
        rows(single_dir.path(), "SELECT ticker, k FROM a ORDER BY ticker"),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );
    assert_eq!(
        rows(single_dir.path(), "SELECT ticker, k FROM v ORDER BY ticker"),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );
    assert_eq!(
        rows(single_dir.path(), "SELECT ticker, x FROM t ORDER BY ticker"),
        [["ACME", "1"], ["APEX", "1"]]
    );

    // 2. Across two steps: step 1 creates `a`, step 2 renames `a` to `b` and creates a
    //    session-dependent `CREATE VIEW IF NOT EXISTS a` which must be materialised despite
    //    `a` having existed before step 2.
    let two_step_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        ("s1.sql", "CREATE VIEW a AS SELECT 1 AS x;"),
        (
            "s2.sql",
            "ALTER VIEW a RENAME TO b;\n\
             CREATE VIEW IF NOT EXISTS b AS SELECT 99 AS x;\n\
             CREATE VIEW IF NOT EXISTS a AS SELECT getenv('ARC_ITEM_TICKER') AS k;",
        ),
    ]);
    run_ok(two_step_dir.path());
    assert_eq!(
        rows(
            two_step_dir.path(),
            "SELECT ticker, x FROM b ORDER BY ticker"
        ),
        [["ACME", "1"], ["APEX", "1"]]
    );
    assert_eq!(
        rows(
            two_step_dir.path(),
            "SELECT ticker, k FROM a ORDER BY ticker"
        ),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );

    // 3. A pure view joining a mutated local table with a materialised session-dependent
    //    view (`cfg`) must stay live so it sees rows inserted by a later step (`s2`).
    let live_join_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE TABLE raw AS SELECT 1 AS x;\n\
             CREATE VIEW cfg AS SELECT getenv('ARC_ITEM_TICKER') AS k;\n\
             CREATE VIEW out AS SELECT raw.x, cfg.k FROM raw CROSS JOIN cfg;",
        ),
        ("s2.sql", "INSERT INTO raw VALUES (2);"),
    ]);
    run_ok(live_join_dir.path());
    assert_eq!(
        rows(
            live_join_dir.path(),
            "SELECT ticker, x, k FROM out ORDER BY ticker, x"
        ),
        [
            ["ACME", "1", "ACME"],
            ["ACME", "2", "ACME"],
            ["APEX", "1", "APEX"],
            ["APEX", "2", "APEX"],
        ]
    );

    // 4. Renaming a session-dependent non-scratch view to `__arc_*` in the same step
    //    propagates its session taint to subsequent views reading that `__arc_*` name even
    //    when a later step mutates local tables without referencing `__arc_*`.
    let rename_to_scratch_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE TABLE raw AS SELECT 1 AS x;\n\
             CREATE VIEW v_env AS SELECT getenv('ARC_ITEM_TICKER') AS k;\n\
             ALTER VIEW v_env RENAME TO __arc_env;\n\
             CREATE VIEW out_env AS SELECT k FROM __arc_env;",
        ),
        ("s2.sql", "INSERT INTO raw VALUES (2);"),
    ]);
    run_ok(rename_to_scratch_dir.path());
    assert_eq!(
        rows(
            rename_to_scratch_dir.path(),
            "SELECT ticker, k FROM out_env ORDER BY ticker"
        ),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );

    // 5. An earlier command step overwriting an existing placeholder `s2.sql` on disk to
    //    reference `__arc_tmp` before `s1` runs is observed by `later_steps_may_use_scratch`
    //    so `s1` materialises `__arc_tmp` before `s2` renames it to `out_v`.
    let rewrite_s2_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: gen_sql
        command: 'printf "ALTER VIEW __arc_tmp RENAME TO out_v;\n" > s2.sql'
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE VIEW __arc_tmp AS SELECT getenv('ARC_ITEM_TICKER') AS k;",
        ),
        ("s2.sql", "CREATE TABLE placeholder AS SELECT 1 AS x;"),
    ]);
    run_ok(rewrite_s2_dir.path());
    assert_eq!(
        rows(
            rewrite_s2_dir.path(),
            "SELECT ticker, k FROM out_v ORDER BY ticker"
        ),
        [["ACME", "ACME"], ["APEX", "APEX"]]
    );

    // 6. An earlier command step creating or overwriting `s2.sql` with `INSERT INTO raw`
    //    is observed by `has_later_table_mutator` on item 1 too (both when `s2.sql` was
    //    absent before the run and when it held a read-only `SELECT 1;` placeholder), so
    //    `s1`'s pure view `out` stays live and publishes both rows for every item.
    for initial_s2 in [None, Some("SELECT 1;")] {
        let mut files = vec![
            (
                "arcform.yaml",
                r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME, APEX], key: ticker }
    steps:
      - name: gen_sql
        command: 'printf "INSERT INTO raw VALUES (2);\n" > s2.sql'
      - name: s1
        sql: s1.sql
      - name: s2
        sql: s2.sql
"#,
            ),
            (
                "s1.sql",
                "CREATE TABLE raw AS SELECT 1 AS x;\n\
                 CREATE VIEW out AS SELECT x FROM raw;",
            ),
        ];
        if let Some(s2) = initial_s2 {
            files.push(("s2.sql", s2));
        }
        let dir = folder(&files);
        run_ok(dir.path());
        assert_eq!(
            rows(dir.path(), "SELECT ticker, x FROM out ORDER BY ticker, x"),
            [["ACME", "1"], ["ACME", "2"], ["APEX", "1"], ["APEX", "2"],],
            "initial_s2={initial_s2:?}"
        );
    }

    // 7. Uppercase `__ARC_*` scratch tables and dangling `__ARC_*` views are skipped
    //    case-insensitively during stacking, and runtime-generated list SQL cannot
    //    collide with a table produced by a same-list operator/command step.
    let upper_scratch_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: items
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: s1
        sql: s1.sql
"#,
        ),
        (
            "s1.sql",
            "CREATE TABLE raw AS SELECT 1 AS x;\n\
             CREATE TABLE \"__ARC_WORK\" AS SELECT x FROM raw;\n\
             CREATE VIEW \"__ARC_V\" AS SELECT x FROM raw;\n\
             CREATE TABLE out AS SELECT x FROM \"__ARC_WORK\";\n\
             DROP TABLE raw;",
        ),
    ]);
    run_ok(upper_scratch_dir.path());
    assert_eq!(
        rows(upper_scratch_dir.path(), "SELECT ticker, x FROM out"),
        [["ACME", "1"]]
    );
    assert_eq!(
        rows(
            upper_scratch_dir.path(),
            "SELECT count(*) FROM duckdb_tables() \
             WHERE schema_name = 'main' AND lower(table_name) LIKE '__arc_%'"
        ),
        [["0"]]
    );

    let op_collision_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed
    sql: seed.sql
  - name: items
    for_each: { values: [a], key: id }
    steps:
      - name: load_op
        op: convert_charset@1
        with:
          input: raw
          output: "out_{{id}}"
          column: txt
          from: utf-8
      - name: gen_sql
        command: 'printf "CREATE OR REPLACE TABLE out_a AS SELECT ''overwrite'' AS txt;\n" > make_sql.sql'
      - name: make_sql
        sql: make_sql.sql
"#,
        ),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'orig' AS txt;",
        ),
        (
            "make_sql.sql",
            "CREATE OR REPLACE TABLE safe_t AS SELECT 1 AS v;",
        ),
    ]);
    let (code, stdout, stderr) = run(op_collision_dir.path());
    assert_ne!(
        code,
        Some(0),
        "runtime-generated SQL colliding with same-list operator table must fail:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("collides with another step or block"),
        "expected collision refusal, got:\n{stderr}"
    );
    assert_eq!(
        rows(op_collision_dir.path(), "SELECT txt FROM main.out_a"),
        [["orig"]],
        "same-list operator table main.out_a must not be overwritten by colliding SQL step"
    );

    // 8. When a conditional `only_if:` list block generates different tables across items
    //    (item 1 writes `t_a`, item 2 rewrites the SQL file to write `t_b`), `t_a` stays
    //    tracked in `sql_table_producers` and `progress.yes_blocks` so a later conditional
    //    block that also answers yes and writes `t_a` is refused.
    let cond_runtime_collision_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: first_list
    only_if: "SELECT true"
    for_each: { values: [a, b], key: id }
    steps:
      - name: gen_sql
        command: 'printf "CREATE OR REPLACE TABLE t_%s AS SELECT 1 AS v;\n" "$ARC_ITEM_ID" > make_t.sql'
      - name: make_t
        sql: make_t.sql
  - name: second_cond
    only_if: "SELECT true"
    steps:
      - name: clash_t
        sql: clash_t.sql
"#,
        ),
        (
            "make_t.sql",
            "CREATE OR REPLACE TABLE placeholder_t AS SELECT 1 AS v;",
        ),
        (
            "clash_t.sql",
            "CREATE OR REPLACE TABLE t_a AS SELECT 2 AS v;",
        ),
    ]);
    let (code, stdout, stderr) = run(cond_runtime_collision_dir.path());
    assert_ne!(
        code,
        Some(0),
        "second conditional block colliding with item 1's runtime-generated table t_a must fail:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("t_a"),
        "expected collision error naming t_a, got:\n{stderr}"
    );
}
