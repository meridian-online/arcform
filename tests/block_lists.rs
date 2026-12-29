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
fn sql_inside_a_list_is_still_refused() {
    let manifest = r#"name: p
db: build/p.duckdb
steps:
  - name: b
    for_each: { values: [ACME], key: ticker }
    steps:
      - name: load
        sql: load.sql
"#;
    let dir = folder(&[
        ("arcform.yaml", manifest),
        ("load.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n"),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("block 'b': this version of arc can't run SQL inside a list yet"),
        "stderr:\n{stderr}"
    );
    assert!(!has_log(dir.path()));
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
        - {{ ticker: ACME, note: "{secret}" }}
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
}
