//! End to end: a block of steps runs only when its `only_if` condition says yes, skips its
//! steps and downstream consumers when it says no, and writes the `b6/1` run log.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::common;
use common::blocks::{entry, folder, has_log, log, rows, run};

/// One `arc` command in `dir` with extra arguments and environment variables.
fn arc_cmd(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn arc");
    (
        out.status.code(),
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

/// One `arc run` with `--param` pairs.
fn run_params(dir: &Path, params: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut args: Vec<String> = vec!["run".to_string()];
    for (k, v) in params {
        args.push("--param".to_string());
        args.push(format!("{k}={v}"));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    arc_cmd(dir, &refs, &[])
}

/// The asset entry named `name` of a run log's `assets`.
fn asset<'a>(log: &'a Value, name: &str) -> &'a Value {
    log["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == name)
        .unwrap_or_else(|| panic!("no asset {name} in {log}"))
}

/// The conditional prices Protocol used across condition-skip and check tests.
fn prices_protocol() -> tempfile::TempDir {
    folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  n:
    type: int
    default: "3"
steps:
  - name: seed
    sql: seed.sql
  - name: if_prices
    only_if: "SELECT count(*) > 0 FROM new_prices"
    steps:
      - name: prices
        sql: prices.sql
      - name: prices_ok
        check: prices_ok.sql
        risk: negative prices would be published
  - name: report
    sql: report.sql
  - name: headline
    sql: headline.sql
"#,
        ),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE new_prices AS \
             SELECT i AS id, i * 10 AS price FROM range(CAST(getenv('ARC_PARAM_N') AS INT)) t(i);",
        ),
        (
            "prices.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM new_prices;",
        ),
        ("prices_ok.sql", "SELECT * FROM prices WHERE price < 0;"),
        (
            "report.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM prices;",
        ),
        (
            "headline.sql",
            "CREATE OR REPLACE TABLE headline AS SELECT n * 2 AS doubled FROM summary;",
        ),
    ])
}

#[test]
fn a_no_skips_the_block_and_what_uses_it() {
    let dir = prices_protocol();

    // Run 1: n=3 -> condition says yes, every step runs.
    let (code, stdout, stderr) = run_params(dir.path(), &[("n", "3")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let log1 = log(dir.path());
    assert_eq!(log1["contract_version"], "b6/1");
    assert_eq!(entry(&log1, "if_prices")["kind"], "block");
    assert_eq!(
        entry(&log1, "if_prices")["block_info"]["condition"]["answer"],
        true
    );
    assert_eq!(entry(&log1, "prices")["block"], "if_prices");
    assert_eq!(entry(&log1, "prices_ok")["block"], "if_prices");
    assert_eq!(log1["run"]["checks"]["passed"], 1);
    assert!(log1["run"]["checks"].get("not_run").is_none());
    assert!(asset(&log1, "prices").get("from_earlier_run").is_none());
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM prices"), [["3"]]);
    assert_eq!(rows(dir.path(), "SELECT doubled FROM headline"), [["6"]]);

    // Run 2: n=0 -> condition says no, block and downstream chain skip, earlier rows stay.
    let (code, stdout, stderr) = run_params(dir.path(), &[("n", "0")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let log2 = log(dir.path());
    assert_eq!(
        entry(&log2, "if_prices")["block_info"]["condition"]["answer"],
        false
    );
    assert_eq!(entry(&log2, "if_prices")["status"]["state"], "skipped");
    assert_eq!(
        entry(&log2, "if_prices")["status"]["skip_reason"],
        "condition_no"
    );
    assert_eq!(
        entry(&log2, "prices")["status"]["skip_reason"],
        "condition_no"
    );
    assert_eq!(
        entry(&log2, "report")["status"]["skip_reason"],
        "upstream_skipped"
    );
    assert_eq!(
        entry(&log2, "headline")["status"]["skip_reason"],
        "upstream_skipped"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM prices"), [["3"]]);
    assert!(asset(&log2, "prices")["from_earlier_run"].is_string());
    assert!(asset(&log2, "summary")["from_earlier_run"].is_string());
    assert!(asset(&log2, "headline")["from_earlier_run"].is_string());

    // Run 3: n=2 -> condition says yes again; block's last answer was no, so its steps run.
    let (code, stdout, stderr) = run_params(dir.path(), &[("n", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let log3 = log(dir.path());
    assert_eq!(
        entry(&log3, "if_prices")["block_info"]["condition"]["answer"],
        true
    );
    assert_eq!(entry(&log3, "prices")["status"]["state"], "success");
    assert_eq!(entry(&log3, "report")["status"]["state"], "success");
    assert_eq!(entry(&log3, "headline")["status"]["state"], "success");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM prices"), [["2"]]);
    assert_eq!(rows(dir.path(), "SELECT doubled FROM headline"), [["4"]]);
    assert!(asset(&log3, "prices").get("from_earlier_run").is_none());
}

#[test]
fn a_check_that_was_skipped_isnt_recorded_as_passed() {
    let dir = prices_protocol();
    let (code, _, stderr) = run_params(dir.path(), &[("n", "3")]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, _, stderr) = run_params(dir.path(), &[("n", "0")]);
    assert_eq!(code, Some(0), "{stderr}");
    let run_log = log(dir.path());

    assert_eq!(entry(&run_log, "prices_ok")["status"]["state"], "skipped");
    assert_eq!(
        entry(&run_log, "prices_ok")["status"]["skip_reason"],
        "condition_no"
    );
    assert!(entry(&run_log, "prices_ok").get("check").is_none());
    assert_eq!(run_log["run"]["checks"]["passed"], 0);
    assert_eq!(run_log["run"]["checks"]["not_run"], 1);

    // `arc runs show --json` reports the same not_run count.
    let (show_code, show_out, show_err) = arc_cmd(dir.path(), &["runs", "show", "--json"], &[]);
    assert_eq!(show_code, Some(0), "{show_err}");
    let shown: Value = serde_json::from_str(&show_out).unwrap();
    assert_eq!(shown["checks_summary"]["passed"], 0);
    assert_eq!(shown["checks_summary"]["not_run"], 1);
    assert_eq!(shown["checks"].as_array().unwrap().len(), 0);
}

#[test]
fn an_unclear_answer_fails_the_block() {
    let cases = [
        ("SELECT true WHERE false", "it gave no row"),
        ("SELECT unnest([true, false])", "it gave 2 rows"),
        ("SELECT NULL::BOOLEAN", "it gave an empty value"),
        ("SELECT 3", "it gave 3"),
    ];
    for (query, expected_tail) in cases {
        let manifest = format!(
            "name: p\ndb: build/p.duckdb\nsteps:\n  - name: if_prices\n    only_if: \"{query}\"\n    steps:\n      - name: prices\n        sql: prices.sql\n"
        );
        let dir = folder(&[
            ("arcform.yaml", &manifest),
            (
                "prices.sql",
                "CREATE OR REPLACE TABLE prices AS SELECT 1 AS n;",
            ),
        ]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(
            code,
            Some(1),
            "query `{query}`:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let expected =
            format!("block 'if_prices': only_if must answer yes or no in one row; {expected_tail}");
        assert!(
            stderr.contains(&expected),
            "query `{query}`: expected `{expected}` in:\n{stderr}"
        );
        // Nothing in the block ran.
        let run_log = log(dir.path());
        assert_eq!(entry(&run_log, "if_prices")["status"]["state"], "failed");
        assert!(
            entry(&run_log, "if_prices")["block_info"]["condition"]["answer"].is_null(),
            "{run_log}"
        );
        assert_eq!(entry(&run_log, "prices")["attempts"], 0);
        assert_eq!(entry(&run_log, "prices")["status"]["state"], "skipped");
    }
}

#[test]
fn a_conditions_sql_is_checked_before_the_run() {
    // Only SQL in the Protocol is `only_if` over a `command` step: an unvetted extension
    // install in `only_if` is refused before any step runs.
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
steps:
  - name: gate
    only_if: "INSTALL x FROM community; SELECT true"
    steps:
      - name: ran_marker
        command: "touch build/ran.txt"
"#,
    )]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("x") && stderr.contains("community"),
        "expected extension refusal naming x/community:\n{stderr}"
    );
    assert!(!dir.path().join("build/ran.txt").exists());
    assert!(!has_log(dir.path()));

    // An engine arc can't run is also refused when the only SQL is `only_if`.
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
engine: custom
db: build/p.duckdb
steps:
  - name: gate
    only_if: "SELECT true"
    steps:
      - name: ran_marker
        command: "touch build/ran.txt"
"#,
    )]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("arc cannot run SQL on this engine"),
        "{stderr}"
    );
    assert!(!dir.path().join("build/ran.txt").exists());
    assert!(!has_log(dir.path()));
}

#[test]
fn a_condition_only_reads() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: gate
    only_if: "CREATE TABLE x AS SELECT 1"
    steps:
      - name: s
        sql: s.sql
"#,
        ),
        ("s.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;"),
    ]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("not a query") && stderr.contains("only_if"),
        "{stderr}"
    );
    assert!(!has_log(dir.path()));
}

/// Two opposite conditional blocks making table `t` (with a check in each), followed by
/// `use_t` and a local `ducklake_write` step `out`.
fn opposite_table_protocol(
    api_cond: &str,
    file_cond: &str,
    api_check_sql: &str,
) -> tempfile::TempDir {
    let manifest = format!(
        r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: api
steps:
  - name: from_api
    only_if: "{api_cond}"
    steps:
      - name: make_api
        sql: make_api.sql
      - name: check_api
        check: check_api.sql
        risk: api rows invalid
  - name: from_file
    only_if: "{file_cond}"
    steps:
      - name: make_file
        sql: make_file.sql
      - name: check_file
        check: check_file.sql
        risk: file rows invalid
  - name: use_t
    sql: use_t.sql
  - name: export_t
    op: parquet_export@1
    with:
      input: t
      dest: build/t_out.parquet
  - name: out
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/test.ducklake
      data_path: lake/
      local_catalog: build/lake/test.ducklake
      tables:
        - table: demo.t
          from: build/t_out.parquet
          descriptor: t.datapackage.json
          readable_copy: demo/t.parquet
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: ARC_TEST_COND_LAKE_KEY_ID
          secret: ARC_TEST_COND_LAKE_SECRET
          account_id: ARC_TEST_COND_LAKE_ACCOUNT_ID
"#
    );
    folder(&[
        ("arcform.yaml", &manifest),
        (
            "make_api.sql",
            "CREATE OR REPLACE TABLE t AS SELECT 'api' AS src, 1 AS val;",
        ),
        ("check_api.sql", api_check_sql),
        (
            "make_file.sql",
            "CREATE OR REPLACE TABLE t AS SELECT 'file' AS src, 2 AS val;",
        ),
        ("check_file.sql", "SELECT * FROM t WHERE val < 0;"),
        (
            "use_t.sql",
            "CREATE OR REPLACE TABLE used AS SELECT src, val * 10 AS scaled FROM t;",
        ),
        (
            "t.datapackage.json",
            r#"{
  "name": "t",
  "description": "Test table.",
  "resources": [
    {
      "name": "t",
      "path": "build/t_out.parquet",
      "format": "parquet",
      "schema": {
        "fields": [
          { "name": "src", "type": "string", "description": "Source." },
          { "name": "val", "type": "integer", "description": "Value." }
        ],
        "primaryKey": ["src"]
      }
    }
  ]
}"#,
        ),
    ])
}

#[test]
fn two_opposite_blocks_make_one_table() {
    let dir = opposite_table_protocol(
        "SELECT getenv('ARC_PARAM_MODE') = 'api'",
        "SELECT getenv('ARC_PARAM_MODE') = 'file'",
        "SELECT * FROM t WHERE val < 0;",
    );

    // Run 1: api
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "api")]);
    assert_eq!(code, Some(0), "run 1 stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT src, val FROM t"), [["api", "1"]]);
    assert_eq!(
        rows(dir.path(), "SELECT src, scaled FROM used"),
        [["api", "10"]]
    );
    let log1 = log(dir.path());
    assert_eq!(asset(&log1, "t")["produced_by"], "make_api");
    assert!(asset(&log1, "t").get("from_earlier_run").is_none());

    // Run 2: file
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "file")]);
    assert_eq!(code, Some(0), "run 2 stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT src, val FROM t"), [["file", "2"]]);
    assert_eq!(
        rows(dir.path(), "SELECT src, scaled FROM used"),
        [["file", "20"]]
    );
    let log2 = log(dir.path());
    assert_eq!(asset(&log2, "t")["produced_by"], "make_file");
    assert!(asset(&log2, "t").get("from_earlier_run").is_none());

    // Run 3: back to api -> must rebuild t and used since last answer was no.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "api")]);
    assert_eq!(code, Some(0), "run 3 stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT src, val FROM t"), [["api", "1"]]);
    assert_eq!(
        rows(dir.path(), "SELECT src, scaled FROM used"),
        [["api", "10"]]
    );
    let log3 = log(dir.path());
    assert_eq!(asset(&log3, "t")["produced_by"], "make_api");
    assert!(asset(&log3, "t").get("from_earlier_run").is_none());

    // Run 4: api again -> use_t skips with hash_clean.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "api")]);
    assert_eq!(code, Some(0), "run 4 stdout:\n{stdout}\nstderr:\n{stderr}");
    let log4 = log(dir.path());
    assert_eq!(
        entry(&log4, "make_api")["status"]["skip_reason"],
        "hash_clean"
    );
    assert_eq!(entry(&log4, "use_t")["status"]["state"], "skipped");
    assert_eq!(entry(&log4, "use_t")["status"]["skip_reason"], "hash_clean");
    assert_eq!(asset(&log4, "t")["produced_by"], "make_api");
    assert!(asset(&log4, "t").get("from_earlier_run").is_none());

    // Same holds for two opposite conditional blocks writing `build/t.parquet`.
    let file_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: api
steps:
  - name: from_api
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'api'"
    steps:
      - name: make_api
        sql: make_api.sql
      - name: check_api
        check: check_api.sql
        risk: api parquet invalid
  - name: from_file
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'file'"
    steps:
      - name: make_file
        sql: make_file.sql
      - name: check_file
        check: check_file.sql
        risk: file parquet invalid
  - name: use_t
    sql: use_t.sql
"#,
        ),
        (
            "make_api.sql",
            "COPY (SELECT 'api' AS src, 1 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        ),
        (
            "check_api.sql",
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        ),
        (
            "make_file.sql",
            "COPY (SELECT 'file' AS src, 2 AS val) TO 'build/t.parquet' (FORMAT parquet);",
        ),
        (
            "check_file.sql",
            "SELECT * FROM read_parquet('build/t.parquet') WHERE val < 0;",
        ),
        (
            "use_t.sql",
            "CREATE OR REPLACE TABLE used AS SELECT src, val * 10 AS scaled FROM read_parquet('build/t.parquet');",
        ),
    ]);

    for (mode, expected_src, expected_scaled, producer) in [
        ("api", "api", "10", "make_api"),
        ("file", "file", "20", "make_file"),
        ("api", "api", "10", "make_api"),
    ] {
        let (code, stdout, stderr) = run_params(file_dir.path(), &[("mode", mode)]);
        assert_eq!(
            code,
            Some(0),
            "file mode={mode}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            rows(file_dir.path(), "SELECT src, scaled FROM used"),
            [[expected_src, expected_scaled]]
        );
        let l = log(file_dir.path());
        assert_eq!(asset(&l, "build/t.parquet")["produced_by"], producer);
        assert!(
            asset(&l, "build/t.parquet")
                .get("from_earlier_run")
                .is_none()
        );
    }
    let (code, stdout, stderr) = run_params(file_dir.path(), &[("mode", "api")]);
    assert_eq!(
        code,
        Some(0),
        "file run 4 stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let l4 = log(file_dir.path());
    assert_eq!(entry(&l4, "use_t")["status"]["skip_reason"], "hash_clean");
}

#[test]
fn a_switch_that_failed_partway_is_noticed() {
    let dir = opposite_table_protocol(
        "SELECT getenv('ARC_PARAM_MODE') = 'api'",
        "SELECT getenv('ARC_PARAM_MODE') = 'file'",
        // Always fails when `from_api` runs, AFTER `make_api` already overwrote `t`.
        "SELECT * FROM t WHERE src = 'api';",
    );

    // Run 1: file succeeds.
    let (code, _, stderr) = run_params(dir.path(), &[("mode", "file")]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(rows(dir.path(), "SELECT src FROM t"), [["file"]]);
    assert_eq!(rows(dir.path(), "SELECT src FROM used"), [["file"]]);

    // Run 2: api makes `t` with api rows, then fails its check; `from_file` is never asked.
    let (code, _, stderr) = run_params(dir.path(), &[("mode", "api")]);
    assert_eq!(code, Some(2), "{stderr}");
    assert_eq!(rows(dir.path(), "SELECT src FROM t"), [["api"]]);
    let fail_log = log(dir.path());
    assert_eq!(entry(&fail_log, "from_file")["attempts"], 0);

    // Run 3: back to file -> notices `make_api` ran since `make_file`, so `make_file`
    // rebuilds `t` and `use_t` rebuilds `used` with file rows.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "file")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT src FROM t"), [["file"]]);
    assert_eq!(rows(dir.path(), "SELECT src FROM used"), [["file"]]);
}

#[test]
fn two_blocks_that_both_say_yes_are_stopped() {
    let dir = opposite_table_protocol(
        "SELECT true",
        "SELECT true",
        "SELECT * FROM t WHERE val < 0;",
    );
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains(
            "blocks 'from_api' and 'from_file' both said yes, and both make 't': make their conditions opposites"
        ),
        "{stderr}"
    );
    // `t` holds the first block's rows, and nothing was published.
    assert_eq!(rows(dir.path(), "SELECT src, val FROM t"), [["api", "1"]]);
    assert!(!dir.path().join("build/lake/test.ducklake").exists());

    // Two conditional blocks writing `build/t.parquet` loads, while two steps outside
    // conditional blocks writing `build/t.parquet` are refused at load as today.
    let outside = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: a
    sql: a.sql
    produces: [build/t.parquet]
  - name: b
    sql: b.sql
    produces: [build/t.parquet]
"#,
        ),
        (
            "a.sql",
            "COPY (SELECT 1 AS n) TO 'build/t.parquet' (FORMAT parquet);",
        ),
        (
            "b.sql",
            "COPY (SELECT 2 AS n) TO 'build/t.parquet' (FORMAT parquet);",
        ),
    ]);
    let (code, _, stderr) = run(outside.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("written by more than one step"), "{stderr}");
}

#[test]
fn a_check_of_something_else_is_refused() {
    // 1. Check reading `other` alone inside conditional block `b`.
    let alone = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_other
    sql: other.sql
  - name: b
    only_if: "SELECT true"
    steps:
      - name: make_t
        sql: t.sql
      - name: c
        check: c.sql
        risk: bad other
"#,
        ),
        (
            "other.sql",
            "CREATE OR REPLACE TABLE other AS SELECT 1 AS n;",
        ),
        ("t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;"),
        ("c.sql", "SELECT * FROM other WHERE n < 0;"),
    ]);
    let expected = "check 'c' reads 'other', which block 'b' doesn't make, so the block's condition would decide whether it is tested: move the check after the block";
    let (code, _, stderr) = run(alone.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(expected),
        "expected `{expected}`:\n{stderr}"
    );

    // 2. Check reading `other` beside `t` (which `b` makes) is also refused.
    std::fs::write(
        alone.path().join("c.sql"),
        "SELECT t.n FROM t JOIN other ON t.n = other.n WHERE t.n < 0;",
    )
    .unwrap();
    let (code, _, stderr) = run(alone.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(expected),
        "expected `{expected}`:\n{stderr}"
    );

    // 3. Moved after the block, `c` is recorded as not run when the block is skipped.
    let after = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_other
    sql: other.sql
  - name: b
    only_if: "SELECT false"
    steps:
      - name: make_t
        sql: t.sql
  - name: c
    check: c.sql
    risk: bad joined rows
"#,
        ),
        (
            "other.sql",
            "CREATE OR REPLACE TABLE other AS SELECT 1 AS n;",
        ),
        ("t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;"),
        (
            "c.sql",
            "SELECT t.n FROM t JOIN other ON t.n = other.n WHERE t.n < 0;",
        ),
    ]);
    let (code, stdout, stderr) = run(after.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(after.path());
    assert_eq!(entry(&l, "c")["status"]["state"], "skipped");
    assert_eq!(entry(&l, "c")["status"]["skip_reason"], "upstream_skipped");
    assert!(entry(&l, "c").get("check").is_none());
    assert_eq!(l["run"]["checks"]["passed"], 0);
    assert_eq!(l["run"]["checks"]["not_run"], 1);
}

#[test]
fn an_output_of_a_skipped_block_isnt_this_runs() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  run_it:
    type: string
    default: "no"
outputs:
  - build/always.parquet
  - build/p.parquet
steps:
  - name: make_always
    sql: always.sql
  - name: maybe
    only_if: "SELECT getenv('ARC_PARAM_RUN_IT') = 'yes'"
    steps:
      - name: make_p
        sql: p.sql
"#,
        ),
        (
            "always.sql",
            "COPY (SELECT 1 AS a) TO 'build/always.parquet' (FORMAT parquet);",
        ),
        (
            "p.sql",
            "COPY (SELECT 2 AS b) TO 'build/p.parquet' (FORMAT parquet);",
        ),
    ]);

    // 1. First run: condition says no, `build/p.parquet` doesn't even exist on disk -> exit 0.
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_it", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(l1["outputs"][0]["path"], "build/always.parquet");
    assert!(l1["outputs"][0].get("not_made").is_none());
    assert_eq!(l1["outputs"][0]["files"].as_array().unwrap().len(), 1);
    assert_eq!(l1["outputs"][1]["path"], "build/p.parquet");
    assert_eq!(l1["outputs"][1]["not_made"], true);
    assert_eq!(l1["outputs"][1]["files"], serde_json::json!([]));

    // 2. Run with yes -> creates `build/p.parquet` on disk.
    let (code, _, stderr) = run_params(dir.path(), &[("run_it", "yes")]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(dir.path().join("build/p.parquet").is_file());
    let l2 = log(dir.path());
    assert!(l2["outputs"][1].get("not_made").is_none());
    assert_eq!(l2["outputs"][1]["files"].as_array().unwrap().len(), 1);

    // 3. Run with no again, while old `build/p.parquet` is STILL on disk -> still not_made
    //    and files: [] (not hashed as this run's work). The hosted runner's own suite
    //    (`runner/tests/run.sh`: `skips_an_output_whose_block_said_no`) exercises
    //    `runner/entrypoint.sh` end to end against a skipped output.
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_it", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(l3["outputs"][1]["path"], "build/p.parquet");
    assert_eq!(l3["outputs"][1]["not_made"], true);
    assert_eq!(l3["outputs"][1]["files"], serde_json::json!([]));
}

#[test]
fn a_childs_skipped_output_isnt_handed_over() {
    let dir = folder(&[
        (
            "child/arcform.yaml",
            r#"name: child
db: build/child.duckdb
params:
  make:
    type: string
    default: "yes"
outputs:
  - build/out.parquet
steps:
  - name: maybe_make
    only_if: "SELECT getenv('ARC_PARAM_MAKE') = 'yes'"
    steps:
      - name: write_out
        sql: write_out.sql
"#,
        ),
        (
            "child/write_out.sql",
            "COPY (SELECT 1 AS n) TO 'build/out.parquet' (FORMAT parquet);",
        ),
        (
            "parent/arcform.yaml",
            r#"name: parent
db: build/parent.duckdb
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child
      params:
        make: "yes"
      outputs:
        build/out.parquet: build/from_child.parquet
"#,
        ),
    ]);

    let parent = dir.path().join("parent");
    // First run with make=yes succeeds and hands back build/from_child.parquet.
    let (code, stdout, stderr) = run(&parent);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(parent.join("build/from_child.parquet").is_file());
    // Leave an earlier copy in the child workspace too, and remove parent copy so we can
    // verify no earlier copy is handed over when the child's condition says no.
    std::fs::remove_file(parent.join("build/from_child.parquet")).unwrap();

    // Switch parent to pass make=no to the child: child succeeds with not_made=true,
    // parent MUST fail naming both the output and the skipped block, and hand over nothing.
    std::fs::write(
        parent.join("arcform.yaml"),
        r#"name: parent
db: build/parent.duckdb
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child
      params:
        make: "no"
      outputs:
        build/out.parquet: build/from_child.parquet
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent);
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("build/out.parquet") && stderr.contains("maybe_make"),
        "expected output and block name in stderr:\n{stderr}"
    );
    assert!(!parent.join("build/from_child.parquet").exists());
}

#[test]
fn the_version_tag_says_whether_a_block_is_there() {
    // Without a block (with a check and a declared output): b5/1, and none of the new keys
    // appear anywhere in the JSON.
    let plain = folder(&[
        (
            "arcform.yaml",
            r#"name: plain
db: build/p.duckdb
outputs:
  - build/out.parquet
steps:
  - name: make
    sql: make.sql
  - name: ok
    check: ok.sql
    risk: bad data
"#,
        ),
        (
            "make.sql",
            "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;\n\
             COPY t TO 'build/out.parquet' (FORMAT parquet);",
        ),
        ("ok.sql", "SELECT * FROM t WHERE n < 0;"),
    ]);
    let (code, stdout, stderr) = run(plain.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let plain_log = log(plain.path());
    assert_eq!(plain_log["contract_version"], "b5/1");

    fn contains_key(value: &Value, forbidden: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(forbidden) || map.values().any(|v| contains_key(v, forbidden))
            }
            Value::Array(items) => items.iter().any(|v| contains_key(v, forbidden)),
            _ => false,
        }
    }
    for key in [
        "block",
        "block_info",
        "not_made",
        "from_earlier_run",
        "not_run",
    ] {
        assert!(
            !contains_key(&plain_log, key),
            "b5/1 log must not contain key `{key}`:\n{plain_log}"
        );
    }

    // With a block: b6/1.
    let blocked = prices_protocol();
    let (code, stdout, stderr) = run_params(blocked.path(), &[("n", "3")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let blocked_log = log(blocked.path());
    assert_eq!(blocked_log["contract_version"], "b6/1");
}

#[test]
fn condition_secret_is_scrubbed_from_run_log() {
    let secret = "super-secret-cond-value-42";
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
dotenv: [.env]
steps:
  - name: gate
    only_if: "SELECT 'super-secret-cond-value-42' = 'super-secret-cond-value-42'"
    steps:
      - name: s
        sql: s.sql
"#,
        ),
        (".env", &format!("API_KEY={secret}\n")),
        ("s.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;"),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let run_log = log(dir.path());
    let text = serde_json::to_string(&run_log).unwrap();
    assert!(
        !text.contains(secret),
        "secret leaked into run log:\n{text}"
    );
    assert!(text.contains("***REDACTED***"), "{text}");
}

#[test]
fn a_create_and_insert_inside_one_conditional_block_skips_when_unchanged() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: load_block
    only_if: "SELECT true"
    steps:
      - name: create_t
        sql: create_t.sql
      - name: append_t
        sql: append_t.sql
"#,
        ),
        (
            "create_t.sql",
            "CREATE TABLE IF NOT EXISTS t AS SELECT 1 AS n;",
        ),
        ("append_t.sql", "INSERT INTO t VALUES (2);"),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 1 stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), [["2"]]);

    // Second unchanged yes run: neither step is overwritten by another conditional block,
    // so both skip with hash_clean and the INSERT does not append duplicate rows.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "run 2 stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "create_t")["status"]["skip_reason"],
        "hash_clean"
    );
    assert_eq!(
        entry(&l2, "append_t")["status"]["skip_reason"],
        "hash_clean"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), [["2"]]);
}

#[test]
fn alter_index_and_captured_output_after_skipped_block_are_upstream_skipped() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: maybe
    only_if: "SELECT false"
    steps:
      - name: make_t
        sql: make_t.sql
      - name: emit_tag
        command: "printf 'v1'"
        output: tag
  - name: alter_t
    sql: alter_t.sql
  - name: index_t
    sql: index_t.sql
  - name: use_tag
    command: "printf '%s' \"$ARC_PARAM_TAG\" > build/tag.txt"
"#,
        ),
        ("make_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        (
            "alter_t.sql",
            "ALTER TABLE t ADD COLUMN extra INT DEFAULT 0;",
        ),
        ("index_t.sql", "CREATE INDEX idx_t_id ON t(id);"),
    ]);

    // First run (table `t` does not exist and `tag` was never captured): all three
    // downstream steps must be skipped as `upstream_skipped` rather than failing.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    for step in ["alter_t", "index_t", "use_tag"] {
        assert_eq!(
            entry(&l, step)["status"]["state"],
            "skipped",
            "{step} should be skipped: {l}"
        );
        assert_eq!(
            entry(&l, step)["status"]["skip_reason"],
            "upstream_skipped",
            "{step} should be upstream_skipped: {l}"
        );
    }
    assert!(!dir.path().join("build/tag.txt").exists());
}

#[test]
fn a_check_in_a_conditional_block_can_read_its_partitioned_directory_with_a_glob() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: export_parts
    only_if: "SELECT true"
    steps:
      - name: write_parts
        sql: write_parts.sql
      - name: check_parts
        check: check_parts.sql
        risk: negative partitioned value
"#,
        ),
        (
            "write_parts.sql",
            "COPY (SELECT 2026 AS y, 10 AS v) TO 'build/parts' (FORMAT parquet, PARTITION_BY (y), OVERWRITE_OR_IGNORE);",
        ),
        (
            "check_parts.sql",
            "SELECT * FROM read_parquet('build/parts/**/*.parquet') WHERE v < 0;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    assert_eq!(l["run"]["checks"]["passed"], 1);
    assert_eq!(entry(&l, "check_parts")["status"]["state"], "success");
}

#[test]
fn failed_check_inside_conditional_block_is_named_by_child_run_and_report() {
    let dir = folder(&[
        (
            "child/arcform.yaml",
            r#"name: child
db: build/child.duckdb
steps:
  - name: gate
    only_if: "SELECT true"
    steps:
      - name: make_t
        sql: make_t.sql
      - name: no_negatives
        check: no_negatives.sql
        risk: negative balance in child table
"#,
        ),
        (
            "child/make_t.sql",
            "CREATE OR REPLACE TABLE t AS SELECT -1 AS bal;",
        ),
        ("child/no_negatives.sql", "SELECT * FROM t WHERE bal < 0;"),
        (
            "child/report.md",
            "# Child Report\n\nRows: {{ tables.t.row_count }}\n",
        ),
        (
            "parent/arcform.yaml",
            r#"name: parent
db: build/parent.duckdb
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child
"#,
        ),
    ]);

    // Running child directly fails on `no_negatives`, and `arc report check` reports the
    // check's name, row count, and risk (not just the enclosing block name).
    let (code, stdout, stderr) = run(&dir.path().join("child"));
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let (report_code, report_stdout, report_stderr) =
        arc_cmd(&dir.path().join("child"), &["report", "check"], &[]);
    assert_ne!(report_code, Some(0));
    let report_out = format!("{report_stdout}\n{report_stderr}");
    assert!(
        report_out.contains("no_negatives")
            && report_out.contains("1 rows returned")
            && report_out.contains("negative balance in child table"),
        "expected inner check detail in report refusal, got:\n{report_out}"
    );

    // Running parent records `child_run.failed_step == "no_negatives"` (not "gate").
    let (code, stdout, stderr) = run(&dir.path().join("parent"));
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(&dir.path().join("parent"));
    assert_eq!(
        entry(&l, "run_child")["child_run"]["failed_step"],
        "no_negatives",
        "{l}"
    );
}

#[test]
fn two_conditional_blocks_inserting_into_hook_table_both_run_and_skip_cleanly() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_audit
    sql: init_audit.sql
steps:
  - name: branch_a
    only_if: "SELECT true"
    steps:
      - name: add_a
        sql: add_a.sql
  - name: branch_b
    only_if: "SELECT true"
    steps:
      - name: add_b
        sql: add_b.sql
"#,
        ),
        (
            "init_audit.sql",
            "CREATE TABLE IF NOT EXISTS audit (tag VARCHAR);",
        ),
        ("add_a.sql", "INSERT INTO audit VALUES ('a');"),
        ("add_b.sql", "INSERT INTO audit VALUES ('b');"),
    ]);

    // First run: both blocks say yes and insert into `audit` without colliding as makers.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        rows(dir.path(), "SELECT count(*) FROM audit"),
        vec![vec!["2"]]
    );

    // Second unchanged run: neither marks the other overwritten, so both skip cleanly.
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    assert_eq!(entry(&l, "add_a")["status"]["state"], "skipped", "{l}");
    assert_eq!(entry(&l, "add_b")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        rows(dir.path(), "SELECT count(*) FROM audit"),
        vec![vec!["2"]]
    );
}

#[test]
fn conditional_block_making_or_changing_outer_step_table_is_refused_at_load() {
    let replace = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: base
    sql: base.sql
  - name: override_t
    only_if: "SELECT true"
    steps:
      - name: replace_t
        sql: replace_t.sql
"#,
        ),
        ("base.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        (
            "replace_t.sql",
            "CREATE OR REPLACE TABLE t AS SELECT 2 AS id;",
        ),
    ]);
    let (code, _, stderr) = run(replace.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("override_t") && stderr.contains("base") && stderr.contains("'t'"),
        "expected block, outer step, and table in refusal, got:\n{stderr}"
    );

    let mutate = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: base
    sql: base.sql
  - name: extra
    only_if: "SELECT true"
    steps:
      - name: add_extra
        sql: add_extra.sql
"#,
        ),
        ("base.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        ("add_extra.sql", "INSERT INTO t VALUES (2);"),
    ]);
    let (code, _, stderr) = run(mutate.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("extra") && stderr.contains("base") && stderr.contains("'t'"),
        "expected block, outer step, and table in refusal, got:\n{stderr}"
    );
}

#[test]
fn on_failure_hook_receives_block_name_and_exit_code_1_when_block_fails() {
    // Unclear condition answer.
    let unclear = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_failure:
    name: record_fail
    command: "printf '%s:%s' \"$ARC_FAILED_STEP\" \"$ARC_EXIT_CODE\" > build/hook.txt"
steps:
  - name: if_prices
    only_if: "SELECT true WHERE false"
    steps:
      - name: make_t
        sql: make_t.sql
"#,
        ),
        ("make_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
    ]);
    let (code, _, stderr) = run(unclear.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(unclear.path().join("build/hook.txt")).unwrap(),
        "if_prices:1"
    );

    // Two conditional blocks both saying yes for the same table.
    let both_yes = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_failure:
    name: record_fail
    command: "printf '%s:%s' \"$ARC_FAILED_STEP\" \"$ARC_EXIT_CODE\" > build/hook.txt"
steps:
  - name: from_api
    only_if: "SELECT true"
    steps:
      - name: api_t
        sql: api_t.sql
  - name: from_file
    only_if: "SELECT true"
    steps:
      - name: file_t
        sql: file_t.sql
"#,
        ),
        ("api_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        ("file_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 2 AS id;"),
    ]);
    let (code, _, stderr) = run(both_yes.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(both_yes.path().join("build/hook.txt")).unwrap(),
        "from_file:1"
    );
}

#[test]
fn two_opposite_blocks_capturing_the_same_output_feed_downstream_and_skip_when_both_no() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: api
  api_val:
    type: string
    default: api-1
steps:
  - name: from_api
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'api'"
    steps:
      - name: emit_api
        command: "printf '%s' \"$ARC_PARAM_API_VAL\""
        output: tag
  - name: from_file
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'file'"
    steps:
      - name: emit_file
        command: "printf 'file-1'"
        output: tag
  - name: write_tag
    command: "mkdir -p build && printf '%s' \"$ARC_PARAM_TAG\" > build/tag.txt"
    produces: [build/tag.txt]
    preconditions:
      - modified_after: { path: build/tag.txt, period: 24h }
"#,
    )]);

    // 1. First block says yes, second says no: write_tag runs and gets `api-1`.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "api"), ("api_val", "api-1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/tag.txt")).unwrap(),
        "api-1"
    );

    // 2. First block says yes again with a changed value: write_tag notices and updates.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "api"), ("api_val", "api-2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/tag.txt")).unwrap(),
        "api-2"
    );

    // 3. Second block says yes, first says no: write_tag runs and gets `file-1`.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "file")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/tag.txt")).unwrap(),
        "file-1"
    );

    // 4. Both blocks say no: write_tag is upstream_skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "none")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    assert_eq!(entry(&l, "write_tag")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "write_tag")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );
}

#[test]
fn check_after_skipped_block_is_upstream_skipped_even_when_a_later_step_inserts_into_t() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_block
    only_if: "SELECT false"
    steps:
      - name: make_t
        sql: make_t.sql
  - name: check_t
    check: check_t.sql
    risk: bad row in t
  - name: add_t
    sql: add_t.sql
"#,
        ),
        ("make_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        ("check_t.sql", "SELECT * FROM t WHERE id < 0;"),
        ("add_t.sql", "INSERT INTO t VALUES (2);"),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    assert_eq!(entry(&l, "check_t")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "check_t")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );
    assert_eq!(entry(&l, "add_t")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "add_t")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );
    assert_eq!(l["run"]["checks"]["not_run"], 1, "{l}");
    assert_eq!(l["run"]["checks"]["passed"], 0, "{l}");
}

#[test]
fn arc_test_with_file_fixture_for_step_inside_conditional_block_runs_inner_check() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: gate
    only_if: "SELECT true"
    steps:
      - name: fetch_t
        op: http_fetch@1
        with:
          url: https://example.com/t.csv
          out: build/t.csv
      - name: check_t
        check: check_t.sql
        risk: negative value in fetched file
"#,
        ),
        (
            "check_t.sql",
            "SELECT * FROM read_csv('build/t.csv', header = true) WHERE val < 0;",
        ),
        ("testdata/t.csv", "id,val\n1,10\n2,20\n"),
        (
            "tests.yaml",
            r#"- name: clean_rows
  risk: conditional block check rejects valid fetched rows
  fixtures:
    fetch_t: testdata/t.csv
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test"], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
}

#[test]
fn condition_in_protocol_without_checks_reads_protocols_own_measures_table() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_measures
    sql: make_measures.sql
  - name: gate
    only_if: "SELECT count(*) > 0 FROM measures"
    steps:
      - name: ran
        sql: ran.sql
"#,
        ),
        (
            "make_measures.sql",
            "CREATE OR REPLACE TABLE measures AS SELECT 42 AS val;",
        ),
        (
            "ran.sql",
            "CREATE OR REPLACE TABLE out_t AS SELECT 1 AS ok;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    assert_eq!(entry(&l, "gate")["status"]["state"], "success", "{l}");
    assert_eq!(entry(&l, "ran")["status"]["state"], "success", "{l}");
    assert_eq!(rows(dir.path(), "SELECT ok FROM out_t"), vec![vec!["1"]]);
}

#[test]
fn condition_in_protocol_with_check_keeps_reserved_measures_and_ordinary_table_apart() {
    let make_dir = || {
        folder(&[
            (
                "arcform.yaml",
                r#"name: p
db: build/p.duckdb
params:
  run_a:
    type: string
    default: "yes"
  run_b:
    type: string
    default: "yes"
steps:
  - name: make_base
    sql: make_base.sql
  - name: check_base
    check: check_base.sql
    risk: base has negative ids
  - name: gate_a
    only_if: "SELECT getenv('ARC_PARAM_RUN_A') = 'yes'"
    steps:
      - name: make_a
        sql: make_a.sql
  - name: gate_b
    only_if: "SELECT getenv('ARC_PARAM_RUN_B') = 'yes'"
    steps:
      - name: make_b
        sql: make_b.sql
  - name: gate_both
    only_if: "SELECT EXISTS (SELECT 1 FROM measures WHERE name = 'table:a.row_count' AND value > 0) AND EXISTS (SELECT 1 FROM b)"
    steps:
      - name: after
        sql: after.sql
"#,
            ),
            (
                "make_base.sql",
                "CREATE OR REPLACE TABLE base AS SELECT 1 AS id;",
            ),
            ("check_base.sql", "SELECT * FROM base WHERE id < 0;"),
            ("make_a.sql", "CREATE OR REPLACE TABLE a AS SELECT 1 AS id;"),
            ("make_b.sql", "CREATE OR REPLACE TABLE b AS SELECT 1 AS id;"),
            (
                "after.sql",
                "CREATE OR REPLACE TABLE out_t AS SELECT 1 AS ok;",
            ),
        ])
    };

    // 1. Both upstream blocks run: `gate_both` reads both `measures` and `b` and runs `after`.
    let dir_yes = make_dir();
    let (code, stdout, stderr) = run(dir_yes.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir_yes.path());
    assert_eq!(entry(&l, "gate_both")["status"]["state"], "success", "{l}");
    assert_eq!(entry(&l, "after")["status"]["state"], "success", "{l}");
    assert_eq!(
        rows(dir_yes.path(), "SELECT ok FROM out_t"),
        vec![vec!["1"]]
    );

    // 2. The measure's upstream block says no: `gate_both` is `upstream_skipped` via
    // `reads_measures` rather than running against an empty row in `measures`.
    let dir_no_a = make_dir();
    let (code, stdout, stderr) = run_params(dir_no_a.path(), &[("run_a", "no"), ("run_b", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir_no_a.path());
    assert_eq!(entry(&l, "gate_both")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "gate_both")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );
    assert_eq!(entry(&l, "after")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "after")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );

    // 3. The ordinary table's upstream block says no while `a`'s measure ran: `b` stayed
    // in `gate_both`'s asset reads, so `gate_both` is `upstream_skipped` instead of failing
    // on a missing table `b`.
    let dir_no_b = make_dir();
    let (code, stdout, stderr) = run_params(dir_no_b.path(), &[("run_a", "yes"), ("run_b", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir_no_b.path());
    assert_eq!(entry(&l, "gate_both")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "gate_both")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );
    assert_eq!(entry(&l, "after")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "after")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );
}

#[test]
fn arc_test_fails_when_an_inline_check_is_skipped_by_a_no_condition() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  run_it:
    type: string
    default: "yes"
steps:
  - name: gate
    only_if: "SELECT getenv('ARC_PARAM_RUN_IT') = 'yes'"
    steps:
      - name: make_t
        sql: make_t.sql
"#,
        ),
        ("make_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        (
            "tests.yaml",
            r#"- name: skipped_inline_check
  risk: inline check silently skipped when block says no
  params:
    run_it: "no"
  checks:
    - SELECT * FROM t WHERE id < 0
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test"], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("check 1 did not run") && combined.contains("gate"),
        "expected skipped inline check naming block 'gate', got:\n{combined}"
    );
}

#[test]
fn check_reading_measure_from_skipped_block_is_upstream_skipped_and_not_run() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: gate
    only_if: "SELECT false"
    steps:
      - name: make_t
        sql: make_t.sql
      - name: m
        measure: m.sql
  - name: check_m
    check: check_m.sql
    risk: total dropped below threshold
"#,
        ),
        ("make_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        ("m.sql", "SELECT count(*) AS total FROM t;"),
        (
            "check_m.sql",
            "SELECT * FROM measures WHERE name = 'm.total' AND value < 100;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    assert_eq!(entry(&l, "check_m")["status"]["state"], "skipped", "{l}");
    assert_eq!(
        entry(&l, "check_m")["status"]["skip_reason"],
        "upstream_skipped",
        "{l}"
    );
    assert_eq!(l["run"]["checks"]["not_run"], 1, "{l}");
    assert_eq!(l["run"]["checks"]["passed"], 0, "{l}");
}

#[test]
fn check_and_condition_not_reading_measures_are_not_skipped_for_matching_string_literal() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_loads
    sql: make_loads.sql
  - name: gate
    only_if: "SELECT false"
    steps:
      - name: make_t
        sql: make_t.sql
      - name: orders
        measure: orders.sql
  - name: check_loads
    check: check_loads.sql
    risk: negative amount in loads
  - name: after_gate
    only_if: "SELECT count(*) > 0 FROM loads WHERE source = 'orders.csv'"
    steps:
      - name: after_step
        sql: after_step.sql
"#,
        ),
        (
            "make_loads.sql",
            "CREATE OR REPLACE TABLE loads AS SELECT 'orders.csv' AS source, 10 AS amount;",
        ),
        ("make_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
        ("orders.sql", "SELECT count(*) AS n FROM t;"),
        (
            "check_loads.sql",
            "SELECT * FROM loads WHERE source = 'orders.csv' AND amount < 0;",
        ),
        (
            "after_step.sql",
            "CREATE OR REPLACE TABLE ran_after AS SELECT 1 AS ok;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    assert_eq!(
        entry(&l, "check_loads")["status"]["state"],
        "success",
        "{l}"
    );
    assert_eq!(l["run"]["checks"]["passed"], 1, "{l}");
    assert!(
        l["run"]["checks"].get("not_run").is_none(),
        "non-measures check must not be counted in not_run: {l}"
    );
    assert_eq!(entry(&l, "after_step")["status"]["state"], "success", "{l}");
    assert_eq!(
        rows(dir.path(), "SELECT ok FROM ran_after"),
        vec![vec!["1"]]
    );
}

#[test]
fn arc_test_with_inline_check_reports_earlier_step_failure_not_skipped_check() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: broken
    sql: broken.sql
"#,
        ),
        (
            "broken.sql",
            "CREATE OR REPLACE TABLE t AS SELECT CAST('not_a_number' AS INT) AS id;",
        ),
        (
            "tests.yaml",
            r#"- name: broken_step_before_check
  risk: step fails before inline check
  checks:
    - SELECT * FROM t WHERE id < 0
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test"], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("expected the run to succeed; it failed with:")
            && combined.contains("not_a_number"),
        "expected step failure message, got:\n{combined}"
    );
    assert!(
        !combined.contains("did not run"),
        "unreached inline check must not mask step failure:\n{combined}"
    );
}

#[test]
fn arc_test_with_fixtured_fetch_in_yes_block_still_runs_loader_and_catches_check_failure() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: api
steps:
  - name: from_api
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'api'"
    steps:
      - name: fetch_api
        op: http_fetch@1
        with:
          url: https://example.com/raw.csv
          out: build/raw.csv
  - name: from_file
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'file'"
    steps:
      - name: make_file
        sql: make_file.sql
  - name: load
    sql: load.sql
  - name: positive_prices
    check: positive_prices.sql
    risk: non-positive price published
"#,
        ),
        (
            "make_file.sql",
            "COPY (SELECT 1 AS id, 99 AS price) TO 'build/raw.csv' (HEADER, DELIMITER ',');",
        ),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM read_csv('build/raw.csv', header = true);",
        ),
        (
            "positive_prices.sql",
            "SELECT * FROM prices WHERE price <= 0;",
        ),
        ("testdata/good.csv", "id,price\n1,10\n"),
        ("testdata/bad.csv", "id,price\n1,-5\n"),
        (
            "tests.yaml",
            r#"- name: good_rows
  risk: loader must run over fixtured file from yes block
  params:
    mode: api
  fixtures:
    fetch_api: testdata/good.csv
  checks:
    - SELECT * FROM prices WHERE price != 10
- name: bad_rows
  risk: protocol check must fail on negative price in fixtured file
  params:
    mode: api
  fixtures:
    fetch_api: testdata/bad.csv
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test", "good_rows"], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test", "bad_rows"], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("positive_prices") && combined.contains("non-positive price published"),
        "expected failing Protocol check on fixtured file, got:\n{combined}"
    );
}

#[test]
fn hook_table_with_skipped_conditional_insert_still_runs_downstream_reader_and_check() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  add:
    type: string
    default: "no"
hooks:
  on_init:
    name: init_raw
    sql: init_raw.sql
steps:
  - name: maybe_add
    only_if: "SELECT getenv('ARC_PARAM_ADD') = 'yes'"
    steps:
      - name: add_row
        sql: add_row.sql
  - name: report
    sql: report.sql
  - name: check_raw
    check: check_raw.sql
    risk: negative value in raw
"#,
        ),
        (
            "init_raw.sql",
            "CREATE TABLE IF NOT EXISTS raw (id INT); DELETE FROM raw; INSERT INTO raw VALUES (1);",
        ),
        ("add_row.sql", "INSERT INTO raw VALUES (2);"),
        (
            "report.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM raw;",
        ),
        ("check_raw.sql", "SELECT * FROM raw WHERE id < 0;"),
    ]);

    // Run 1 (no): on a fresh DB, add_row skips as condition_no while report and check_raw
    // still run against the hook-created `raw` table.
    let (code, stdout, stderr) = run_params(dir.path(), &[("add", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(entry(&l1, "add_row")["status"]["state"], "skipped", "{l1}");
    assert_eq!(
        entry(&l1, "add_row")["status"]["skip_reason"],
        "condition_no",
        "{l1}"
    );
    assert_eq!(entry(&l1, "report")["status"]["state"], "success", "{l1}");
    assert_eq!(
        entry(&l1, "check_raw")["status"]["state"],
        "success",
        "{l1}"
    );
    assert_eq!(l1["run"]["checks"]["passed"], 1, "{l1}");
    assert!(l1["run"]["checks"].get("not_run").is_none(), "{l1}");
    assert_eq!(rows(dir.path(), "SELECT n FROM summary"), vec![vec!["1"]]);

    // Run 2 (yes): add_row runs and records a state row.
    let (code, stdout, stderr) = run_params(dir.path(), &[("add", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT n FROM summary"), vec![vec!["2"]]);

    // Run 3 (no): on_init rebuilds `raw`, add_row skips as condition_no, check_raw runs,
    // and `raw` must NOT carry `from_earlier_run` because no creator of `raw` was skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("add", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "add_row")["status"]["skip_reason"],
        "condition_no",
        "{l3}"
    );
    assert_ne!(
        entry(&l3, "report")["status"]["skip_reason"],
        "upstream_skipped",
        "{l3}"
    );
    assert_eq!(
        entry(&l3, "check_raw")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(l3["run"]["checks"]["passed"], 1, "{l3}");
    assert!(l3["run"]["checks"].get("not_run").is_none(), "{l3}");
    assert!(
        asset(&l3, "raw").get("from_earlier_run").is_none(),
        "hook-rebuilt table must not be marked from_earlier_run: {l3}"
    );
}

#[test]
fn upstream_skipped_block_reruns_its_inner_steps_when_it_resumes() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  run_a:
    type: string
    default: "yes"
steps:
  - name: block_a
    only_if: "SELECT getenv('ARC_PARAM_RUN_A') = 'yes'"
    steps:
      - name: make_a
        sql: make_a.sql
  - name: block_b
    only_if: "SELECT count(*) > 0 FROM a"
    steps:
      - name: make_b
        sql: make_b.sql
"#,
        ),
        ("make_a.sql", "CREATE OR REPLACE TABLE a AS SELECT 1 AS id;"),
        (
            "make_b.sql",
            "CREATE OR REPLACE TABLE b AS SELECT 42 AS val;",
        ),
    ]);

    // Run 1 (yes): both blocks run.
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_a", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(entry(&l1, "make_b")["status"]["state"], "success", "{l1}");

    // Run 2 (no): block_a says no, so block_b and make_b are upstream_skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_a", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "block_b")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );
    assert_eq!(
        entry(&l2, "make_b")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );

    // Run 3 (yes again): block_b resumes after being skipped, so make_b must run rather
    // than skipping as hash_clean even though make_b does not directly read `a`.
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_a", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(entry(&l3, "block_b")["status"]["state"], "success", "{l3}");
    assert_eq!(entry(&l3, "make_b")["status"]["state"], "success", "{l3}");
}

#[test]
fn skipped_directory_output_without_trailing_slash_records_directory_kind() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: maybe
    only_if: "SELECT false"
    steps:
      - name: write_part
        sql: write_part.sql
outputs:
  - build/parts
"#,
        ),
        (
            "write_part.sql",
            "COPY (SELECT 1 AS id) TO 'build/parts/a.parquet' (FORMAT parquet);",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    let outputs = l["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 1, "{l}");
    assert_eq!(outputs[0]["path"], "build/parts", "{l}");
    assert_eq!(outputs[0]["kind"], "directory", "{l}");
    assert_eq!(outputs[0]["not_made"], true, "{l}");
    assert_eq!(outputs[0]["files"].as_array().unwrap().len(), 0, "{l}");
}

#[test]
fn runtime_sql_error_in_condition_names_the_block_in_error_log_and_hook() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_failure:
    name: record_fail
    command: "printf '%s:%s' \"$ARC_FAILED_STEP\" \"$ARC_EXIT_CODE\" > build/hook.txt"
steps:
  - name: bad_gate
    only_if: "SELECT CAST('not_a_number' AS INT) > 0"
    steps:
      - name: make_t
        sql: make_t.sql
"#,
        ),
        ("make_t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id;"),
    ]);

    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("step 'bad_gate' failed") && !stderr.contains("step '' failed"),
        "expected block name in stderr, got:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("build/hook.txt")).unwrap(),
        "bad_gate:1"
    );
    let l = log(dir.path());
    assert!(
        l["run"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("step 'bad_gate' failed"),
        "{l}"
    );
    assert!(
        entry(&l, "bad_gate")["status"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("step 'bad_gate' failed"),
        "{l}"
    );
}

#[test]
fn arc_test_keeps_emptied_conditional_block_condition_for_skip_and_two_yes_checks() {
    // 1. Two opposite blocks where the fixtured block says no too (`mode: none`): loader
    //    must be upstream_skipped rather than running against the placed fixture, and
    //    when both blocks say yes (`mode: both`), the two-yes collision must still fire.
    let two_blocks = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: api
steps:
  - name: from_api
    only_if: "SELECT getenv('ARC_PARAM_MODE') IN ('api', 'both')"
    steps:
      - name: fetch_api
        op: http_fetch@1
        with:
          url: https://example.com/raw.csv
          out: build/raw.csv
  - name: from_file
    only_if: "SELECT getenv('ARC_PARAM_MODE') IN ('file', 'both')"
    steps:
      - name: make_file
        sql: make_file.sql
  - name: load
    sql: load.sql
"#,
        ),
        (
            "make_file.sql",
            "COPY (SELECT 1 AS id, 99 AS price) TO 'build/raw.csv' (HEADER, DELIMITER ',');",
        ),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM read_csv('build/raw.csv', header = true);",
        ),
        ("testdata/good.csv", "id,price\n1,10\n"),
        (
            "tests.yaml",
            r#"- name: both_no_skips_loader
  risk: loader must skip when both blocks say no even with a fixture
  params:
    mode: none
  fixtures:
    fetch_api: testdata/good.csv
  checks:
    - SELECT * FROM prices WHERE price < 0
- name: both_yes_fails_collision
  risk: two-yes collision must still fail when one block is fixtured
  params:
    mode: both
  fixtures:
    fetch_api: testdata/good.csv
  expect:
    fails_with: both said yes
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(two_blocks.path(), &["test", "both_no_skips_loader"], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("check 1 did not run") && combined.contains("from_api"),
        "expected skipped inline check naming from_api, got:\n{combined}"
    );

    let (code, stdout, stderr) = arc_cmd(
        two_blocks.path(),
        &["test", "both_yes_fails_collision"],
        &[],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // 2. Single conditional block emptied by a fixture whose condition says no: downstream
    //    loader must be upstream_skipped rather than running against the fixture.
    let single_block = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: "no"
steps:
  - name: only_api
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'yes'"
    steps:
      - name: fetch_api
        op: http_fetch@1
        with:
          url: https://example.com/raw.csv
          out: build/raw.csv
  - name: load
    sql: load.sql
"#,
        ),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM read_csv('build/raw.csv', header = true);",
        ),
        ("testdata/good.csv", "id,price\n1,10\n"),
        (
            "tests.yaml",
            r#"- name: single_no_skips_loader
  risk: loader must skip when sole fixtured block says no
  params:
    mode: "no"
  fixtures:
    fetch_api: testdata/good.csv
  checks:
    - SELECT * FROM prices WHERE price < 0
"#,
        ),
    ]);
    let (code, stdout, stderr) = arc_cmd(
        single_block.path(),
        &["test", "single_no_skips_loader"],
        &[],
    );
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("check 1 did not run") && combined.contains("only_api"),
        "expected skipped inline check naming only_api, got:\n{combined}"
    );
}

#[test]
fn skipped_table_with_same_name_as_file_output_does_not_mark_output_not_made() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: write_file
    command: "printf 'ok\n' > results"
  - name: maybe_table
    only_if: "SELECT false"
    steps:
      - name: make_table
        sql: make_table.sql
outputs:
  - results
"#,
        ),
        (
            "make_table.sql",
            "CREATE OR REPLACE TABLE results AS SELECT 1 AS id;",
        ),
    ]);

    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l = log(dir.path());
    let outputs = l["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 1, "{l}");
    assert_eq!(outputs[0]["path"], "results", "{l}");
    assert_eq!(outputs[0]["kind"], "file", "{l}");
    assert!(outputs[0].get("not_made").is_none(), "{l}");
    assert_eq!(outputs[0]["files"].as_array().unwrap().len(), 1, "{l}");
}

#[test]
fn arc_test_refuses_emptied_fixtured_conditional_block_with_remote_only_if() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: remote_gate
    only_if: "SELECT count(*) > 0 FROM read_csv('https://example.com/check.csv')"
    steps:
      - name: fetch_api
        op: http_fetch@1
        with:
          url: https://example.com/raw.csv
          out: build/raw.csv
  - name: load
    sql: load.sql
"#,
        ),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM read_csv('build/raw.csv', header = true);",
        ),
        ("testdata/good.csv", "id,price\n1,10\n"),
        (
            "tests.yaml",
            r#"- name: remote_condition_refused
  risk: remote only_if must still be refused when all inner steps are fixtured
  fixtures:
    fetch_api: testdata/good.csv
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test"], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("block 'remote_gate' reads https://example.com/check.csv")
            && combined.contains("which a test cannot reach"),
        "expected plan-time remote URL refusal for retained emptied block, got:\n{combined}"
    );

    let conn_dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  app_db:
    type: postgres
    host: 127.0.0.1
steps:
  - name: remote_gate
    only_if: "SELECT count(*) > 0 FROM app_db.public.orders"
    steps:
      - name: fetch_api
        op: http_fetch@1
        with:
          url: https://example.com/raw.csv
          out: build/raw.csv
  - name: load
    sql: load.sql
"#,
        ),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE prices AS SELECT * FROM read_csv('build/raw.csv', header = true);",
        ),
        ("testdata/good.csv", "id,price\n1,10\n"),
        (
            "tests.yaml",
            r#"- name: remote_conn_condition_refused
  risk: remote connection only_if must still be refused when all inner steps are fixtured
  fixtures:
    fetch_api: testdata/good.csv
"#,
        ),
    ]);
    let (code, stdout, stderr) = arc_cmd(conn_dir.path(), &["test"], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("a fixture cannot stand in for a block's list or condition")
            && combined.contains("remote_gate"),
        "expected plan-time remote connection refusal for retained emptied block, got:\n{combined}"
    );
}

#[test]
fn arc_test_refuses_conditional_outer_asset_write_even_when_outer_fetch_is_fixtured() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: fetch_raw
    op: http_fetch@1
    with:
      url: https://example.com/raw.csv
      out: build/raw.csv
  - name: maybe_override
    only_if: "SELECT false"
    steps:
      - name: overwrite_raw
        sql: overwrite_raw.sql
"#,
        ),
        (
            "overwrite_raw.sql",
            "COPY (SELECT 1 AS id) TO 'build/raw.csv' (HEADER, DELIMITER ',');",
        ),
        ("testdata/raw.csv", "id\n1\n"),
        (
            "tests.yaml",
            r#"- name: outer_conflict_refused
  risk: conditional block writing same file as outer fetch must be refused in arc test
  fixtures:
    fetch_raw: testdata/raw.csv
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test"], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("maybe_override")
            && combined.contains("fetch_raw")
            && combined.contains("build/raw.csv"),
        "expected plan-time refusal naming block, outer step, and file, got:\n{combined}"
    );
}

#[test]
fn conditional_block_writing_local_connection_table_supports_inner_check_and_skips_downstream() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  run_crm:
    type: string
    default: "no"
connections:
  crm:
    type: duckdb
    path: build/crm.duckdb
    read_only: false
steps:
  - name: if_crm
    only_if: "SELECT getenv('ARC_PARAM_RUN_CRM') = 'yes'"
    steps:
      - name: make_prices
        sql: make_prices.sql
      - name: check_prices
        check: check_prices.sql
        risk: non-positive crm price
  - name: read_prices
    sql: read_prices.sql
"#,
        ),
        (
            "make_prices.sql",
            "CREATE OR REPLACE TABLE crm.prices AS SELECT 1 AS id, 10 AS price;",
        ),
        (
            "check_prices.sql",
            "SELECT * FROM crm.prices WHERE price <= 0;",
        ),
        (
            "read_prices.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM crm.prices;",
        ),
    ]);
    // Create the local DuckDB file for the writable connection before the first run.
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    let _crm_conn = duckdb::Connection::open(dir.path().join("build/crm.duckdb")).unwrap();
    drop(_crm_conn);

    // Run 1 (no): make_prices and check_prices skip as condition_no, and read_prices skips
    // as upstream_skipped (rather than failing on missing crm.prices).
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_crm", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(
        entry(&l1, "check_prices")["status"]["skip_reason"],
        "condition_no",
        "{l1}"
    );
    assert_eq!(
        entry(&l1, "read_prices")["status"]["skip_reason"],
        "upstream_skipped",
        "{l1}"
    );
    assert_eq!(l1["run"]["checks"]["not_run"], 1, "{l1}");

    // Run 2 (yes): check_prices inside if_crm is allowed (not refused as reading outer),
    // runs and passes, and read_prices builds summary.
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_crm", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "check_prices")["status"]["state"],
        "success",
        "{l2}"
    );
    assert_eq!(
        entry(&l2, "read_prices")["status"]["state"],
        "success",
        "{l2}"
    );
    assert_eq!(l2["run"]["checks"]["passed"], 1, "{l2}");
    assert_eq!(rows(dir.path(), "SELECT n FROM summary"), vec![vec!["1"]]);
}

#[test]
fn downstream_step_reading_and_writing_same_local_connection_is_upstream_skipped() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  run_crm:
    type: string
    default: "no"
connections:
  crm:
    type: duckdb
    path: build/crm.duckdb
    read_only: false
steps:
  - name: if_crm
    only_if: "SELECT getenv('ARC_PARAM_RUN_CRM') = 'yes'"
    steps:
      - name: make_prices
        sql: make_prices.sql
  - name: summarise_in_crm
    sql: summarise_in_crm.sql
  - name: independent_in_crm
    sql: independent_in_crm.sql
"#,
        ),
        (
            "make_prices.sql",
            "CREATE OR REPLACE TABLE crm.prices AS SELECT 1 AS id, 10 AS price;",
        ),
        (
            "summarise_in_crm.sql",
            "CREATE OR REPLACE TABLE crm.summary AS SELECT count(*) AS n FROM crm.prices;",
        ),
        (
            "independent_in_crm.sql",
            "CREATE OR REPLACE TABLE crm.independent AS SELECT count(*) AS n FROM crm.base;",
        ),
    ]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    let crm_conn = duckdb::Connection::open(dir.path().join("build/crm.duckdb")).unwrap();
    crm_conn
        .execute_batch("CREATE TABLE base AS SELECT 1 AS id;")
        .unwrap();
    drop(crm_conn);

    // Condition false on a first run: summarise_in_crm writes to crm.summary while reading
    // crm.prices (from the skipped block), so it must be upstream_skipped rather than failing.
    // independent_in_crm reads only crm.base (not made by the block), so it still runs.
    let (code, stdout, stderr) = run_params(dir.path(), &[("run_crm", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(
        entry(&l1, "summarise_in_crm")["status"]["skip_reason"],
        "upstream_skipped",
        "{l1}"
    );
    assert_eq!(
        entry(&l1, "independent_in_crm")["status"]["state"],
        "success",
        "{l1}"
    );
}

#[test]
fn conditional_block_check_over_view_of_local_connection_table_runs_and_passes() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  crm:
    type: duckdb
    path: build/crm.duckdb
    read_only: false
steps:
  - name: if_crm
    only_if: "SELECT true"
    steps:
      - name: make_prices
        sql: make_prices.sql
      - name: make_view
        sql: make_view.sql
      - name: check_view
        check: check_view.sql
        risk: non-positive crm price via view
"#,
        ),
        (
            "make_prices.sql",
            "CREATE OR REPLACE TABLE crm.prices AS SELECT 1 AS id, 10 AS price;",
        ),
        (
            "make_view.sql",
            "CREATE OR REPLACE VIEW prices_v AS SELECT id, price FROM crm.prices;",
        ),
        ("check_view.sql", "SELECT * FROM prices_v WHERE price <= 0;"),
    ]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    let _crm_conn = duckdb::Connection::open(dir.path().join("build/crm.duckdb")).unwrap();
    drop(_crm_conn);

    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(
        entry(&l1, "check_view")["status"]["state"],
        "success",
        "{l1}"
    );
    assert_eq!(l1["run"]["checks"]["passed"], 1, "{l1}");
}

#[test]
fn output_rebuilt_by_on_init_hook_and_only_changed_by_skipped_block_is_not_marked_not_made() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_crm
    command: "mkdir -p build && cp seed.duckdb build/crm.duckdb"
connections:
  crm:
    type: duckdb
    path: build/crm.duckdb
    read_only: false
outputs:
  - build/crm.duckdb
steps:
  - name: if_crm
    only_if: "SELECT false"
    steps:
      - name: add_prices
        sql: add_prices.sql
"#,
        ),
        (
            "add_prices.sql",
            "CREATE OR REPLACE TABLE crm.prices AS SELECT 1 AS id, 10 AS price;",
        ),
    ]);
    let seed = duckdb::Connection::open(dir.path().join("seed.duckdb")).unwrap();
    seed.execute_batch("CREATE TABLE base AS SELECT 1 AS id;")
        .unwrap();
    drop(seed);

    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    let outputs = l1["outputs"].as_array().expect("outputs array");
    let crm_out = outputs
        .iter()
        .find(|o| o["path"] == "build/crm.duckdb")
        .unwrap_or_else(|| panic!("missing build/crm.duckdb output in {l1}"));
    assert!(
        crm_out.get("not_made").is_none() || crm_out["not_made"] == false,
        "output built by on_init hook must not be marked not_made: {crm_out}"
    );
    let files = crm_out["files"].as_array().expect("files array");
    assert_eq!(files.len(), 1, "expected hashed file entry in {crm_out}");
    assert!(
        files[0]["bytes"].as_u64().unwrap_or(0) > 0,
        "expected non-zero size in {crm_out}"
    );
    assert!(
        files[0]["sha256"].as_str().is_some_and(|h| !h.is_empty()),
        "expected sha256 in {crm_out}"
    );
}

#[test]
fn declared_folder_output_with_other_step_file_and_skipped_block_file_is_hashed_not_skipped() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  add_extra:
    type: string
    default: "no"
outputs:
  - build/site
steps:
  - name: build_index
    command: "mkdir -p build/site && printf '<h1>ok</h1>' > build/site/index.html"
  - name: maybe_extra
    only_if: "SELECT getenv('ARC_PARAM_ADD_EXTRA') = 'yes'"
    steps:
      - name: write_extra
        sql: write_extra.sql
"#,
        ),
        (
            "write_extra.sql",
            "COPY (SELECT 1 AS id) TO 'build/site/extra.parquet' (FORMAT PARQUET);",
        ),
    ]);

    // Run 1 (no): build_index wrote build/site/index.html, while write_extra was skipped.
    // The declared folder output must NOT be marked not_made and must hash index.html.
    let (code, stdout, stderr) = run_params(dir.path(), &[("add_extra", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    let site_out = l1["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/site")
        .unwrap_or_else(|| panic!("missing build/site output in {l1}"));
    assert!(
        site_out.get("not_made").is_none() || site_out["not_made"] == false,
        "folder populated by build_index must not be marked not_made: {site_out}"
    );
    let files = site_out["files"].as_array().expect("files array");
    assert_eq!(files.len(), 1, "expected index.html hashed in {site_out}");
    assert_eq!(files[0]["path"], "build/site/index.html", "{site_out}");
    assert!(
        files[0]["sha256"].as_str().is_some_and(|h| !h.is_empty()),
        "{site_out}"
    );

    // Run 2 (yes): both index.html and extra.parquet are hashed.
    let (code, stdout, stderr) = run_params(dir.path(), &[("add_extra", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    let site_out2 = l2["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/site")
        .unwrap_or_else(|| panic!("missing build/site output in {l2}"));
    let paths2: Vec<&str> = site_out2["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        paths2,
        vec!["build/site/extra.parquet", "build/site/index.html"],
        "{site_out2}"
    );

    // Run 3 (no after yes): build/site/extra.parquet is still on disk from run 2, while
    // build/site/index.html belongs to build_index. The folder must still be hashed (not
    // not_made), listing index.html and omitting the leftover extra.parquet.
    let (code, stdout, stderr) = run_params(dir.path(), &[("add_extra", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    let site_out3 = l3["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/site")
        .unwrap_or_else(|| panic!("missing build/site output in {l3}"));
    assert!(
        site_out3.get("not_made").is_none() || site_out3["not_made"] == false,
        "folder populated by build_index must not be marked not_made: {site_out3}"
    );
    let paths3: Vec<&str> = site_out3["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        paths3,
        vec!["build/site/index.html"],
        "leftover skipped extra.parquet must be omitted on run 3: {site_out3}"
    );
}

#[test]
fn declared_folder_output_with_skipped_inner_file_and_arcmeta_sidecar_is_marked_not_made() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  fetch_raw:
    type: string
    default: "yes"
outputs:
  - build/raw
steps:
  - name: maybe_fetch
    only_if: "SELECT getenv('ARC_PARAM_FETCH_RAW') = 'yes'"
    steps:
      - name: write_raw
        command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv && printf 'fetched_at: 2026-01-01\\n' > build/raw/a.csv.arcmeta"
        produces:
          - build/raw/a.csv
"#,
    )]);

    // Run 1 (yes): leaves build/raw/a.csv and its .arcmeta sidecar on disk.
    let (code, stdout, stderr) = run_params(dir.path(), &[("fetch_raw", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    let raw_out1 = l1["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw")
        .unwrap_or_else(|| panic!("missing build/raw output in {l1}"));
    assert!(
        raw_out1.get("not_made").is_none() || raw_out1["not_made"] == false,
        "{raw_out1}"
    );

    // Run 2 (no): write_raw is skipped; build/raw holds only a.csv and a.csv.arcmeta from
    // run 1, so the declared folder must be recorded as not_made: true with files: [].
    let (code, stdout, stderr) = run_params(dir.path(), &[("fetch_raw", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    let raw_out2 = l2["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw")
        .unwrap_or_else(|| panic!("missing build/raw output in {l2}"));
    assert_eq!(raw_out2["not_made"], true, "{raw_out2}");
    assert_eq!(
        raw_out2["files"].as_array().expect("files array").len(),
        0,
        "{raw_out2}"
    );
}

#[test]
fn conditional_block_database_write_to_local_connection_supports_inner_check_and_skips_reader() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  send_crm:
    type: string
    default: "no"
connections:
  crm:
    type: duckdb
    path: build/crm.duckdb
    read_only: false
steps:
  - name: stage_prices
    sql: stage_prices.sql
  - name: if_crm
    only_if: "SELECT getenv('ARC_PARAM_SEND_CRM') = 'yes'"
    steps:
      - name: write_prices
        op: database_write@1
        with:
          table: staged_prices
          connection: crm
          into: prices
          mode: replace
      - name: check_prices
        check: check_prices.sql
        risk: non-positive crm price
  - name: read_prices
    sql: read_prices.sql
"#,
        ),
        (
            "stage_prices.sql",
            "CREATE OR REPLACE TABLE staged_prices AS SELECT 1 AS id, 10 AS price;",
        ),
        (
            "check_prices.sql",
            "SELECT * FROM crm.prices WHERE price <= 0;",
        ),
        (
            "read_prices.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM crm.prices;",
        ),
    ]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    let _crm_conn = duckdb::Connection::open(dir.path().join("build/crm.duckdb")).unwrap();
    drop(_crm_conn);

    // Run 1 (no): write_prices and check_prices skip as condition_no, and read_prices skips
    // as upstream_skipped (rather than failing on missing crm.prices).
    let (code, stdout, stderr) = run_params(dir.path(), &[("send_crm", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(
        entry(&l1, "check_prices")["status"]["skip_reason"],
        "condition_no",
        "{l1}"
    );
    assert_eq!(
        entry(&l1, "read_prices")["status"]["skip_reason"],
        "upstream_skipped",
        "{l1}"
    );
    assert_eq!(l1["run"]["checks"]["not_run"], 1, "{l1}");

    // Run 2 (yes): check_prices inside if_crm is allowed, runs and passes, and read_prices
    // builds summary from crm.prices.
    let (code, stdout, stderr) = run_params(dir.path(), &[("send_crm", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "check_prices")["status"]["state"],
        "success",
        "{l2}"
    );
    assert_eq!(
        entry(&l2, "read_prices")["status"]["state"],
        "success",
        "{l2}"
    );
    assert_eq!(l2["run"]["checks"]["passed"], 1, "{l2}");
    assert_eq!(rows(dir.path(), "SELECT n FROM summary"), vec![vec!["1"]]);
}

#[test]
fn glob_reader_and_inner_glob_check_match_file_created_in_conditional_block() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  make_part:
    type: string
    default: "no"
  val:
    type: string
    default: "1"
steps:
  - name: if_part
    only_if: "SELECT getenv('ARC_PARAM_MAKE_PART') = 'yes'"
    steps:
      - name: write_part
        sql: write_part.sql
      - name: check_parts
        check: check_parts.sql
        risk: non-positive id in written parquet
  - name: read_parts
    sql: read_parts.sql
"#,
        ),
        (
            "write_part.sql",
            "COPY (SELECT CAST(getenv('ARC_PARAM_VAL') AS INT) AS id) TO 'build/raw/a.parquet' (FORMAT PARQUET);",
        ),
        (
            "check_parts.sql",
            "SELECT * FROM read_parquet('build/raw/*.parquet') WHERE id <= 0;",
        ),
        (
            "read_parts.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT sum(id) AS total FROM read_parquet('build/raw/*.parquet');",
        ),
    ]);

    // Run 1 (no): check_parts skips condition_no and read_parts skips upstream_skipped
    // rather than failing on an unmatched glob.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_part", "no"), ("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(
        entry(&l1, "check_parts")["status"]["skip_reason"],
        "condition_no",
        "{l1}"
    );
    assert_eq!(
        entry(&l1, "read_parts")["status"]["skip_reason"],
        "upstream_skipped",
        "{l1}"
    );
    assert_eq!(l1["run"]["checks"]["not_run"], 1, "{l1}");

    // Run 2 (yes, val=1): inner glob check is allowed and passes; downstream glob reader runs.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_part", "yes"), ("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "check_parts")["status"]["state"],
        "success",
        "{l2}"
    );
    assert_eq!(
        entry(&l2, "read_parts")["status"]["state"],
        "success",
        "{l2}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT total FROM summary"),
        vec![vec!["1"]]
    );

    // Run 3 (no): read_parts is upstream_skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_part", "no"), ("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "read_parts")["status"]["skip_reason"],
        "upstream_skipped",
        "{l3}"
    );

    // Run 4 (yes, val=2): block resumes and rewrites build/raw/a.parquet with id=2;
    // read_parts must re-run (not skip as hash_clean) and update summary to 2.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_part", "yes"), ("val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l4 = log(dir.path());
    assert_eq!(
        entry(&l4, "read_parts")["status"]["state"],
        "success",
        "{l4}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT total FROM summary"),
        vec![vec!["2"]]
    );
}

#[test]
fn arc_test_skips_downstream_mutator_when_fixtured_conditional_block_says_no() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  warehouse:
    type: postgres
    host: db.example.com
    database: app
steps:
  - name: maybe_make
    only_if: "SELECT false"
    steps:
      - name: make_t
        sql: make_t.sql
  - name: append_t
    sql: append_t.sql
"#,
        ),
        (
            "make_t.sql",
            "CREATE OR REPLACE TABLE t AS SELECT id FROM warehouse.t;",
        ),
        // Fails at runtime if executed; only changes `t` (no reads), so the test passes
        // iff `append_t` is upstream_skipped because `maybe_make` said no.
        (
            "append_t.sql",
            "INSERT INTO t VALUES (CAST('boom' AS INTEGER));",
        ),
        ("testdata/t.csv", "id\n1\n"),
        (
            "tests.yaml",
            r#"- name: mutator_skipped_when_block_says_no
  risk: downstream mutator must skip when fixtured conditional block says no
  fixtures:
    make_t: testdata/t.csv
"#,
        ),
    ]);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test"], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
}

#[test]
fn arc_test_accepts_conditional_block_with_database_write_and_inner_check() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  send_crm:
    type: string
    default: "no"
connections:
  crm:
    type: duckdb
    path: build/crm.duckdb
    read_only: false
steps:
  - name: stage_prices
    sql: stage_prices.sql
  - name: if_crm
    only_if: "SELECT getenv('ARC_PARAM_SEND_CRM') = 'yes'"
    steps:
      - name: write_prices
        op: database_write@1
        with:
          table: staged_prices
          connection: crm
          into: prices
          mode: replace
      - name: check_prices
        check: check_prices.sql
        risk: non-positive crm price
  - name: read_prices
    sql: read_prices.sql
"#,
        ),
        (
            "stage_prices.sql",
            "CREATE OR REPLACE TABLE staged_prices AS SELECT 1 AS id, 10 AS price;",
        ),
        (
            "check_prices.sql",
            "SELECT * FROM crm.prices WHERE price <= 0;",
        ),
        (
            "read_prices.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM crm.prices;",
        ),
        (
            "tests.yaml",
            r#"- name: no_send_skips_crm_block
  risk: conditional block with database_write and inner check must not be refused in arc test
  params:
    send_crm: "no"
  checks:
    - SELECT * FROM staged_prices WHERE price <= 0
"#,
        ),
    ]);
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    let _crm_conn = duckdb::Connection::open(dir.path().join("build/crm.duckdb")).unwrap();
    drop(_crm_conn);

    let (code, stdout, stderr) = arc_cmd(dir.path(), &["test"], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
}

#[test]
fn glob_reader_still_runs_when_other_matching_files_exist_alongside_skipped_block_file() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: seed_base
    command: "mkdir -p data && printf 'id\\n1\\n' > data/base.csv"
  - name: maybe_extra
    only_if: "SELECT false"
    steps:
      - name: write_extra
        sql: write_extra.sql
  - name: load_all
    sql: load_all.sql
"#,
        ),
        (
            "write_extra.sql",
            "COPY (SELECT 2 AS id) TO 'data/extra.csv' (HEADER, DELIMITER ',');",
        ),
        (
            "load_all.sql",
            "CREATE OR REPLACE TABLE all_ids AS SELECT count(*) AS n FROM read_csv_auto('data/*.csv');",
        ),
    ]);

    // maybe_extra says no, but data/base.csv exists on disk outside what write_extra makes,
    // so load_all must still run (not be upstream_skipped) and read data/base.csv.
    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(entry(&l1, "load_all")["status"]["state"], "success", "{l1}");
    assert_eq!(rows(dir.path(), "SELECT n FROM all_ids"), vec![vec!["1"]]);
}

#[test]
fn conditional_block_inner_glob_check_is_refused_when_outer_step_also_writes_matching_file() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: write_outer
    sql: write_outer.sql
  - name: if_extra
    only_if: "SELECT true"
    steps:
      - name: write_inner
        sql: write_inner.sql
      - name: check_all
        check: check_all.sql
        risk: negative id in raw files
"#,
        ),
        (
            "write_outer.sql",
            "COPY (SELECT 1 AS id) TO 'build/raw/outer.parquet' (FORMAT PARQUET);",
        ),
        (
            "write_inner.sql",
            "COPY (SELECT 2 AS id) TO 'build/raw/inner.parquet' (FORMAT PARQUET);",
        ),
        (
            "check_all.sql",
            "SELECT * FROM read_parquet('build/raw/*.parquet') WHERE id <= 0;",
        ),
    ]);

    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("check_all") && combined.contains("if_extra"),
        "expected refusal for inner glob check covering outer file, got:\n{combined}"
    );
}

#[test]
fn folder_output_keeps_files_from_active_folder_or_file_maker_even_when_skipped_block_overlaps() {
    // 1. Active folder maker (`produces: [build/raw/]`) alongside a skipped block creating
    //    `build/raw/a.csv` inside that folder: `a.csv` written by the active folder maker
    //    must still be hashed in the declared output.
    let dir_folder = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
outputs:
  - build/raw
steps:
  - name: skipped_file_block
    only_if: "SELECT false"
    steps:
      - name: write_single
        command: "mkdir -p build/raw && printf 'from_single\\n' > build/raw/a.csv"
        produces:
          - build/raw/a.csv
  - name: active_folder_block
    only_if: "SELECT true"
    steps:
      - name: write_folder
        command: "mkdir -p build/raw && printf 'from_folder\\n' > build/raw/a.csv"
        produces:
          - build/raw/
"#,
    )]);
    let (code, stdout, stderr) = run_params(dir_folder.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir_folder.path());
    let raw_out1 = l1["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw")
        .unwrap_or_else(|| panic!("missing build/raw output in {l1}"));
    let paths1: Vec<&str> = raw_out1["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        paths1,
        vec!["build/raw/a.csv"],
        "active folder maker's a.csv must be kept: {raw_out1}"
    );

    // 2. Skipped glob maker (`produces: [build/raw/*.csv]`) alongside an active block
    //    making `build/raw/a.csv`: `a.csv` must be kept while a leftover `old.csv` from a
    //    prior glob run is omitted.
    let dir_glob = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: glob
outputs:
  - build/raw
steps:
  - name: glob_block
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'glob'"
    steps:
      - name: write_glob
        command: "mkdir -p build/raw && printf 'old\\n' > build/raw/old.csv"
        produces:
          - build/raw/*.csv
  - name: file_block
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'file'"
    steps:
      - name: write_file
        command: "mkdir -p build/raw && printf 'active\\n' > build/raw/a.csv"
        produces:
          - build/raw/a.csv
"#,
    )]);
    let (code, stdout, stderr) = run_params(dir_glob.path(), &[("mode", "glob")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let (code, stdout, stderr) = run_params(dir_glob.path(), &[("mode", "file")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir_glob.path());
    let raw_out2 = l2["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw")
        .unwrap_or_else(|| panic!("missing build/raw output in {l2}"));
    let paths2: Vec<&str> = raw_out2["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        paths2,
        vec!["build/raw/a.csv"],
        "active a.csv must be kept and leftover old.csv omitted: {raw_out2}"
    );
}

#[test]
fn declared_file_output_matched_by_skipped_glob_producer_is_not_made_when_absent_or_leftover() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  make_files:
    type: string
    default: "no"
outputs:
  - build/raw/a.csv
steps:
  - name: if_files
    only_if: "SELECT getenv('ARC_PARAM_MAKE_FILES') = 'yes'"
    steps:
      - name: write_glob
        command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv"
        produces:
          - build/raw/*.csv
"#,
    )]);

    // Run 1 (no): build/raw/a.csv is absent; skipped glob producer accounts for it, so the
    // run succeeds with not_made: true and files: [].
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    let out1 = l1["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw/a.csv")
        .unwrap_or_else(|| panic!("missing output in {l1}"));
    assert_eq!(out1["not_made"], true, "{out1}");
    assert_eq!(out1["files"].as_array().unwrap().len(), 0, "{out1}");

    // Run 2 (yes): build/raw/a.csv is created and hashed.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    let out2 = l2["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw/a.csv")
        .unwrap_or_else(|| panic!("missing output in {l2}"));
    assert!(
        out2.get("not_made").is_none() || out2["not_made"] == false,
        "{out2}"
    );
    assert_eq!(out2["files"].as_array().unwrap().len(), 1, "{out2}");

    // Run 3 (no after yes): build/raw/a.csv is still on disk from run 2, and must STILL be
    // recorded as not_made: true with files: [] rather than hashing the stale copy.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    let out3 = l3["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw/a.csv")
        .unwrap_or_else(|| panic!("missing output in {l3}"));
    assert_eq!(out3["not_made"], true, "{out3}");
    assert_eq!(out3["files"].as_array().unwrap().len(), 0, "{out3}");

    // Same no -> yes -> no sequence when the skipped step uses a trailing `/**` glob:
    // the declared single file must still be `not_made: true`, `kind: "file"`, `files: []`.
    let dir_ds = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  make_files:
    type: string
    default: "no"
outputs:
  - build/raw/a.csv
steps:
  - name: if_files
    only_if: "SELECT getenv('ARC_PARAM_MAKE_FILES') = 'yes'"
    steps:
      - name: write_glob
        command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv"
        produces:
          - build/raw/**
"#,
    )]);
    let (code, stdout, stderr) = run_params(dir_ds.path(), &[("make_files", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let ds1 = log(dir_ds.path());
    let ds_out1 = ds1["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw/a.csv")
        .unwrap_or_else(|| panic!("missing output in {ds1}"));
    assert_eq!(ds_out1["not_made"], true, "{ds_out1}");
    assert_eq!(ds_out1["kind"], "file", "{ds_out1}");
    assert_eq!(ds_out1["files"].as_array().unwrap().len(), 0, "{ds_out1}");

    let (code, stdout, stderr) = run_params(dir_ds.path(), &[("make_files", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let (code, stdout, stderr) = run_params(dir_ds.path(), &[("make_files", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let ds3 = log(dir_ds.path());
    let ds_out3 = ds3["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/raw/a.csv")
        .unwrap_or_else(|| panic!("missing output in {ds3}"));
    assert_eq!(ds_out3["not_made"], true, "{ds_out3}");
    assert_eq!(ds_out3["kind"], "file", "{ds_out3}");
    assert_eq!(ds_out3["files"].as_array().unwrap().len(), 0, "{ds_out3}");
}

#[test]
fn double_star_glob_in_skipped_block_acts_as_inner_creator_for_declared_folder_output() {
    // 1. Active step declaring build/site/index.html alongside a skipped block with
    //    `produces: [build/site/**]`: after a yes run leaves extra.csv, a no run must keep
    //    index.html and omit leftover extra.csv.
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  add_extra:
    type: string
    default: "yes"
outputs:
  - build/site
steps:
  - name: write_index
    command: "mkdir -p build/site && printf '<h1>ok</h1>' > build/site/index.html"
    produces:
      - build/site/index.html
  - name: maybe_extra
    only_if: "SELECT getenv('ARC_PARAM_ADD_EXTRA') = 'yes'"
    steps:
      - name: write_extra
        command: "mkdir -p build/site && printf 'x\\n1\\n' > build/site/extra.csv"
        produces:
          - build/site/**
"#,
    )]);
    let (code, stdout, stderr) = run_params(dir.path(), &[("add_extra", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let (code, stdout, stderr) = run_params(dir.path(), &[("add_extra", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    let site_out = l2["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/site")
        .unwrap_or_else(|| panic!("missing build/site output in {l2}"));
    assert!(
        site_out.get("not_made").is_none() || site_out["not_made"] == false,
        "{site_out}"
    );
    let paths: Vec<&str> = site_out["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        paths,
        vec!["build/site/index.html"],
        "index.html must be kept and leftover extra.csv omitted: {site_out}"
    );

    // 2. Undeclared build/site/index.html alongside a skipped subfolder glob
    //    `produces: [build/site/extra/**]`: index.html is listed and leftover extra/old.csv
    //    is omitted.
    let dir_sub = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  add_extra:
    type: string
    default: "yes"
outputs:
  - build/site
steps:
  - name: write_index
    command: "mkdir -p build/site && printf '<h1>ok</h1>' > build/site/index.html"
  - name: maybe_extra
    only_if: "SELECT getenv('ARC_PARAM_ADD_EXTRA') = 'yes'"
    steps:
      - name: write_extra
        command: "mkdir -p build/site/extra && printf 'x\\n1\\n' > build/site/extra/old.csv"
        produces:
          - build/site/extra/**
"#,
    )]);
    let (code, stdout, stderr) = run_params(dir_sub.path(), &[("add_extra", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let (code, stdout, stderr) = run_params(dir_sub.path(), &[("add_extra", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l_sub = log(dir_sub.path());
    let sub_out = l_sub["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/site")
        .unwrap_or_else(|| panic!("missing build/site output in {l_sub}"));
    let sub_paths: Vec<&str> = sub_out["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        sub_paths,
        vec!["build/site/index.html"],
        "undeclared index.html must be kept and leftover extra/old.csv omitted: {sub_out}"
    );
}

#[test]
fn glob_producer_in_conditional_block_supports_inner_file_check_and_skips_downstream_file_reader() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  make_files:
    type: string
    default: "no"
  val:
    type: string
    default: "1"
steps:
  - name: if_files
    only_if: "SELECT getenv('ARC_PARAM_MAKE_FILES') = 'yes'"
    steps:
      - name: write_glob
        command: "mkdir -p build/raw && printf 'id\\n%s\\n' \"$ARC_PARAM_VAL\" > build/raw/a.csv"
        produces:
          - build/raw/*.csv
      - name: check_a
        check: check_a.sql
        risk: non-positive id in build/raw/a.csv
  - name: read_a
    sql: read_a.sql
"#,
        ),
        (
            "check_a.sql",
            "SELECT * FROM read_csv_auto('build/raw/a.csv') WHERE id <= 0;",
        ),
        (
            "read_a.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT sum(id) AS total FROM read_csv_auto('build/raw/a.csv');",
        ),
    ]);

    // Run 1 (no): check_a is allowed at load and skips condition_no; read_a skips
    // upstream_skipped rather than failing on missing build/raw/a.csv.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "no"), ("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(
        entry(&l1, "check_a")["status"]["skip_reason"],
        "condition_no",
        "{l1}"
    );
    assert_eq!(
        entry(&l1, "read_a")["status"]["skip_reason"],
        "upstream_skipped",
        "{l1}"
    );
    assert_eq!(l1["run"]["checks"]["not_run"], 1, "{l1}");

    // Run 2 (yes, val=1): check_a runs and passes; read_a loads build/raw/a.csv.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "yes"), ("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(entry(&l2, "check_a")["status"]["state"], "success", "{l2}");
    assert_eq!(entry(&l2, "read_a")["status"]["state"], "success", "{l2}");
    assert_eq!(l2["run"]["checks"]["passed"], 1, "{l2}");
    assert_eq!(
        rows(dir.path(), "SELECT total FROM summary"),
        vec![vec!["1"]]
    );

    // Run 3 (no): read_a is upstream_skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "no"), ("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "read_a")["status"]["skip_reason"],
        "upstream_skipped",
        "{l3}"
    );

    // Run 4 (yes, val=2): write_glob rewrites build/raw/a.csv with id=2; read_a must
    // re-run and load total=2.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "yes"), ("val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l4 = log(dir.path());
    assert_eq!(entry(&l4, "read_a")["status"]["state"], "success", "{l4}");
    assert_eq!(
        rows(dir.path(), "SELECT total FROM summary"),
        vec![vec!["2"]]
    );

    // Run 5 (yes, val=2 again): ungated write_glob rewrites identical bytes; read_a skips
    // as hash_clean via upstream_unchanged.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_files", "yes"), ("val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l5 = log(dir.path());
    assert_eq!(
        entry(&l5, "read_a")["status"]["skip_reason"],
        "hash_clean",
        "{l5}"
    );
}

#[test]
fn glob_reader_runs_when_active_file_block_overlaps_skipped_glob_block_and_skips_when_both_no() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: file
steps:
  - name: glob_block
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'glob'"
    steps:
      - name: write_glob
        command: "mkdir -p build/raw && printf 'id\\n10\\n' > build/raw/g.csv"
        produces:
          - build/raw/*.csv
  - name: file_block
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'file'"
    steps:
      - name: write_file
        command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv"
        produces:
          - build/raw/a.csv
  - name: read_all
    sql: read_all.sql
"#,
        ),
        (
            "read_all.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM read_csv_auto('build/raw/*.csv');",
        ),
    ]);

    // mode = file: glob_block says no, file_block says yes -> read_all must run and succeed.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "file")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(entry(&l1, "read_all")["status"]["state"], "success", "{l1}");
    assert_eq!(rows(dir.path(), "SELECT n FROM summary"), vec![vec!["1"]]);

    // mode = none: both blocks say no -> read_all must be upstream_skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "none")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "read_all")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );
}

#[test]
fn folder_output_omits_leftovers_from_skipped_whole_folder_maker_when_active_file_maker_runs() {
    let dir = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: api
outputs:
  - build/parts
steps:
  - name: from_api
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'api'"
    steps:
      - name: write_api_parts
        command: "mkdir -p build/parts && printf 'api\\n' > build/parts/api_part.csv"
        produces:
          - build/parts/
  - name: from_file
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'file'"
    steps:
      - name: write_file_part
        command: "mkdir -p build/parts && printf 'file\\n' > build/parts/all.csv"
        produces:
          - build/parts/all.csv
"#,
    )]);

    // Run 1 (api): creates build/parts/api_part.csv via whole-folder producer `build/parts/`.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "api")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 2 (file): from_api is skipped (leaving api_part.csv on disk), while from_file
    // writes build/parts/all.csv. The declared output must keep all.csv and omit the
    // leftover api_part.csv from the skipped whole-folder maker.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "file")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    let parts_out = l2["outputs"]
        .as_array()
        .expect("outputs array")
        .iter()
        .find(|o| o["path"] == "build/parts")
        .unwrap_or_else(|| panic!("missing build/parts output in {l2}"));
    assert!(
        parts_out.get("not_made").is_none() || parts_out["not_made"] == false,
        "{parts_out}"
    );
    let paths: Vec<&str> = parts_out["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        paths,
        vec!["build/parts/all.csv"],
        "leftover api_part.csv from skipped whole-folder maker must be omitted: {parts_out}"
    );
}

#[test]
fn run_protocol_hands_back_only_child_record_files_omitting_leftover_from_failed_yes_run() {
    let dir = folder(&[
        (
            "child/arcform.yaml",
            r#"name: child
db: build/child.duckdb
params:
  add_extra:
    type: string
    default: "no"
  fail_after:
    type: string
    default: "no"
  title:
    type: string
    default: "ok"
outputs:
  - build/site
steps:
  - name: build_index
    command: "mkdir -p build/site && printf '<h1>%s</h1>' \"$ARC_PARAM_TITLE\" > build/site/index.html"
  - name: maybe_extra
    only_if: "SELECT getenv('ARC_PARAM_ADD_EXTRA') = 'yes'"
    steps:
      - name: write_extra
        sql: write_extra.sql
  - name: gate
    only_if: "SELECT getenv('ARC_PARAM_FAIL_AFTER') = 'yes'"
    steps:
      - name: boom
        command: "exit 1"
"#,
        ),
        (
            "child/write_extra.sql",
            "COPY (SELECT 1 AS id) TO 'build/site/extra.parquet' (FORMAT PARQUET);",
        ),
        (
            "parent/arcform.yaml",
            r#"name: parent
db: build/parent.duckdb
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child
      params:
        add_extra: "yes"
        fail_after: "yes"
      outputs:
        build/site: build/child_site/
"#,
        ),
    ]);

    let parent = dir.path().join("parent");
    // Run 1 (yes + fail_after=yes): child writes build/site/index.html and extra.parquet,
    // then fails before hand-back so extra.parquet stays in the child's persistent workspace.
    let (code, stdout, stderr) = run(&parent);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Run 2 (no + fail_after=no): child succeeds and omits leftover extra.parquet from its
    // record; parent must receive index.html and NOT the leftover extra.parquet.
    std::fs::write(
        parent.join("arcform.yaml"),
        r#"name: parent
db: build/parent.duckdb
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child
      params:
        add_extra: "no"
        fail_after: "no"
      outputs:
        build/site: build/child_site/
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        parent.join("build/child_site/index.html").is_file(),
        "expected index.html handed back to parent"
    );
    assert_eq!(
        std::fs::read_to_string(parent.join("build/child_site/index.html")).unwrap(),
        "<h1>ok</h1>"
    );
    assert!(
        !parent.join("build/child_site/extra.parquet").exists(),
        "leftover extra.parquet from failed run must not be handed back to parent"
    );

    // Run 3 (rewrite index.html in place with a shell redirect, then fail): parent's
    // previously handed-back build/child_site/index.html must keep run 2's content
    // (proving it is not hard-linked to the child's workspace file).
    std::fs::write(
        parent.join("arcform.yaml"),
        r#"name: parent
db: build/parent.duckdb
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child
      params:
        add_extra: "no"
        fail_after: "yes"
        title: "broken"
      outputs:
        build/site: build/child_site/
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run(&parent);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(parent.join("build/child_site/index.html")).unwrap(),
        "<h1>ok</h1>",
        "failed child run must not mutate parent's handed-back index.html in place"
    );
}

#[test]
fn conditional_block_glob_check_and_file_check_are_refused_when_unconditional_outer_step_overlaps()
{
    // 1. Block declares `produces: [build/raw/*.csv]` and inner check reads `build/raw/*.csv`,
    //    while an ordinary outer step writes `build/raw/outer.csv`.
    let dir_glob = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: write_outer
    command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/outer.csv"
    produces:
      - build/raw/outer.csv
  - name: if_extra
    only_if: "SELECT true"
    steps:
      - name: write_inner
        command: "mkdir -p build/raw && printf 'id\\n2\\n' > build/raw/inner.csv"
        produces:
          - build/raw/*.csv
      - name: check_glob
        check: check_glob.sql
        risk: negative id in raw csvs
"#,
        ),
        (
            "check_glob.sql",
            "SELECT * FROM read_csv_auto('build/raw/*.csv') WHERE id <= 0;",
        ),
    ]);
    let (code, stdout, stderr) = run_params(dir_glob.path(), &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("check_glob") && combined.contains("if_extra"),
        "expected refusal for glob check overlapping outer step, got:\n{combined}"
    );

    // 2. Same block glob, inner check reads exact file `build/raw/outer.csv` made outside.
    let dir_file = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: write_outer
    command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/outer.csv"
    produces:
      - build/raw/outer.csv
  - name: if_extra
    only_if: "SELECT true"
    steps:
      - name: write_inner
        command: "mkdir -p build/raw && printf 'id\\n2\\n' > build/raw/inner.csv"
        produces:
          - build/raw/*.csv
      - name: check_outer_file
        check: check_outer_file.sql
        risk: negative id in outer csv
"#,
        ),
        (
            "check_outer_file.sql",
            "SELECT * FROM read_csv_auto('build/raw/outer.csv') WHERE id <= 0;",
        ),
    ]);
    let (code, stdout, stderr) = run_params(dir_file.path(), &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("check_outer_file") && combined.contains("if_extra"),
        "expected refusal for exact file check overlapping outer step, got:\n{combined}"
    );
}

#[test]
fn skipped_subfolder_and_partitioned_subfolder_drive_upstream_skips_for_folder_and_recursive_glob_reads()
 {
    // 1. Skipped `produces: [build/raw/sub/]` with downstream `depends_on: [build/raw/]`
    //    across yes -> no: on the no run, leftover files under build/raw/sub/ are still
    //    accounted for by the skipped step, so the downstream step is upstream_skipped.
    let dir_sub = folder(&[(
        "arcform.yaml",
        r#"name: p
db: build/p.duckdb
params:
  make_sub:
    type: string
    default: "yes"
steps:
  - name: if_sub
    only_if: "SELECT getenv('ARC_PARAM_MAKE_SUB') = 'yes'"
    steps:
      - name: write_sub
        command: "mkdir -p build/raw/sub && printf 'id\\n1\\n' > build/raw/sub/a.csv"
        produces:
          - build/raw/sub/
  - name: consume_raw
    command: "cat build/raw/sub/a.csv > build/seen.txt"
    depends_on:
      - build/raw/
    produces:
      - build/seen.txt
"#,
    )]);
    let (code, stdout, stderr) = run_params(dir_sub.path(), &[("make_sub", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let (code, stdout, stderr) = run_params(dir_sub.path(), &[("make_sub", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir_sub.path());
    assert_eq!(
        entry(&l2, "consume_raw")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );

    // 2. Partitioned subfolder `build/parts/prices` created by COPY ... PARTITION_BY inside
    //    a conditional block, with an inner check and downstream reader using
    //    `build/parts/**/*.parquet`: skips cleanly on no (first run), and runs & passes on yes.
    let dir_part = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  make_parts:
    type: string
    default: "no"
steps:
  - name: if_parts
    only_if: "SELECT getenv('ARC_PARAM_MAKE_PARTS') = 'yes'"
    steps:
      - name: write_parts
        sql: write_parts.sql
      - name: check_parts
        check: check_parts.sql
        risk: non-positive price in partitioned subfolder
  - name: read_parts
    sql: read_parts.sql
"#,
        ),
        (
            "write_parts.sql",
            "COPY (SELECT 'us' AS region, 10 AS price) TO 'build/parts/prices' (FORMAT PARQUET, PARTITION_BY (region), OVERWRITE_OR_IGNORE);",
        ),
        (
            "check_parts.sql",
            "SELECT * FROM read_parquet('build/parts/**/*.parquet') WHERE price <= 0;",
        ),
        (
            "read_parts.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM read_parquet('build/parts/**/*.parquet');",
        ),
    ]);
    let (code, stdout, stderr) = run_params(dir_part.path(), &[("make_parts", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let lp1 = log(dir_part.path());
    assert_eq!(
        entry(&lp1, "check_parts")["status"]["skip_reason"],
        "condition_no",
        "{lp1}"
    );
    assert_eq!(
        entry(&lp1, "read_parts")["status"]["skip_reason"],
        "upstream_skipped",
        "{lp1}"
    );

    let (code, stdout, stderr) = run_params(dir_part.path(), &[("make_parts", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let lp2 = log(dir_part.path());
    assert_eq!(
        entry(&lp2, "check_parts")["status"]["state"],
        "success",
        "{lp2}"
    );
    assert_eq!(
        entry(&lp2, "read_parts")["status"]["state"],
        "success",
        "{lp2}"
    );
    assert_eq!(
        rows(dir_part.path(), "SELECT n FROM summary"),
        vec![vec!["1"]]
    );
}

#[test]
fn two_opposite_blocks_making_same_file_each_allow_inner_check() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  branch:
    type: string
    default: a
steps:
  - name: block_a
    only_if: "SELECT getenv('ARC_PARAM_BRANCH') = 'a'"
    steps:
      - name: write_a
        command: "mkdir -p build && printf 'id\\n1\\n' > build/raw.csv"
        produces:
          - build/raw.csv
      - name: check_a
        check: check_raw.sql
        risk: non-positive id in branch a raw.csv
  - name: block_b
    only_if: "SELECT getenv('ARC_PARAM_BRANCH') = 'b'"
    steps:
      - name: write_b
        command: "mkdir -p build && printf 'id\\n2\\n' > build/raw.csv"
        produces:
          - build/raw.csv
      - name: check_b
        check: check_raw.sql
        risk: non-positive id in branch b raw.csv
"#,
        ),
        (
            "check_raw.sql",
            "SELECT * FROM read_csv_auto('build/raw.csv') WHERE id <= 0;",
        ),
    ]);

    let (code, stdout, stderr) = run_params(dir.path(), &[("branch", "a")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(entry(&l1, "check_a")["status"]["state"], "success", "{l1}");
    assert_eq!(
        entry(&l1, "check_b")["status"]["skip_reason"],
        "condition_no",
        "{l1}"
    );
}

#[test]
fn two_yes_blocks_spelling_same_file_differently_collide_and_opposite_reader_still_runs() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: both
steps:
  - name: block_a
    only_if: "SELECT getenv('ARC_PARAM_MODE') IN ('a', 'both')"
    steps:
      - name: write_a
        command: "mkdir -p build && printf 'id\\n1\\n' > ./build/out.csv"
        produces:
          - ./build/out.csv
  - name: block_b
    only_if: "SELECT getenv('ARC_PARAM_MODE') IN ('b', 'both')"
    steps:
      - name: write_b
        command: "mkdir -p build && printf 'id\\n2\\n' > build/out.csv"
        produces:
          - build/out.csv
  - name: read_out
    sql: read_out.sql
"#,
        ),
        (
            "read_out.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT id FROM read_csv_auto('build/out.csv');",
        ),
    ]);

    // mode = both: ./build/out.csv and build/out.csv normalise to the same file, so the
    // second block must fail before running.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "both")]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("block_a")
            && combined.contains("block_b")
            && combined.contains("both said yes"),
        "expected two-yes collision naming both blocks, got:\n{combined}"
    );

    // mode = a: block_a writes ./build/out.csv and block_b skips; read_out (reading
    // build/out.csv) must still run rather than skipping as upstream_skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "a")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(entry(&l1, "read_out")["status"]["state"], "success", "{l1}");
    assert_eq!(rows(dir.path(), "SELECT id FROM summary"), vec![vec!["1"]]);

    // Unconditional SQL step writing `./build/out.csv` and conditional block SQL step
    // writing `build/out.csv` must be refused at load by refuse_conditional_outer_asset_writes.
    let dir_outer = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: outer_write
    sql: outer_write.sql
  - name: maybe_write
    only_if: "SELECT false"
    steps:
      - name: inner_write
        sql: inner_write.sql
"#,
        ),
        (
            "outer_write.sql",
            "COPY (SELECT 1 AS id) TO './build/out.csv' (HEADER, DELIMITER ',');",
        ),
        (
            "inner_write.sql",
            "COPY (SELECT 2 AS id) TO 'build/out.csv' (HEADER, DELIMITER ',');",
        ),
    ]);
    let (code, stdout, stderr) = run_params(dir_outer.path(), &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("maybe_write") && combined.contains("outer_write"),
        "expected outer-write refusal for differently spelled same file, got:\n{combined}"
    );
}

#[test]
fn absolute_glob_reader_skips_after_yes_then_no_and_runs_when_other_file_present() {
    let ext = tempfile::tempdir().unwrap();
    let ext_dir = std::fs::canonicalize(ext.path()).unwrap();
    let file_a = ext_dir.join("a.csv");
    let glob_pat = ext_dir.join("*.csv");
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  make_a:
    type: string
    default: "yes"
steps:
  - name: if_a
    only_if: "SELECT getenv('ARC_PARAM_MAKE_A') = 'yes'"
    steps:
      - name: write_a
        sql: write_a.sql
  - name: read_glob
    sql: read_glob.sql
"#,
        ),
        (
            "write_a.sql",
            &format!(
                "COPY (SELECT 1 AS id) TO '{}' (HEADER, DELIMITER ',');",
                file_a.display()
            ),
        ),
        (
            "read_glob.sql",
            &format!(
                "CREATE OR REPLACE TABLE summary AS SELECT count(*) AS n FROM read_csv_auto('{}');",
                glob_pat.display()
            ),
        ),
    ]);

    // Run 1 (yes): creates <ext_dir>/a.csv and runs read_glob.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_a", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT n FROM summary"), vec![vec!["1"]]);

    // Run 2 (no): <ext_dir>/a.csv is still on disk from run 1, and read_glob must be
    // upstream_skipped because only the skipped block's file matches.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_a", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "read_glob")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );

    // Run 3 (no, with another file <ext_dir>/other.csv present): read_glob must run.
    std::fs::write(ext_dir.join("other.csv"), "id\n2\n").unwrap();
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_a", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "read_glob")["status"]["state"],
        "success",
        "{l3}"
    );
}

#[test]
fn opposite_sql_blocks_with_different_file_spellings_rerun_reader_and_log_active_producer() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  mode:
    type: string
    default: b
steps:
  - name: block_a
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'a'"
    steps:
      - name: write_a
        sql: write_a.sql
  - name: block_b
    only_if: "SELECT getenv('ARC_PARAM_MODE') = 'b'"
    steps:
      - name: write_b
        sql: write_b.sql
  - name: read_out
    sql: read_out.sql
"#,
        ),
        (
            "write_a.sql",
            "COPY (SELECT 1 AS id) TO './build/out.csv' (HEADER, DELIMITER ',');",
        ),
        (
            "write_b.sql",
            "COPY (SELECT 2 AS id) TO 'build/out.csv' (HEADER, DELIMITER ',');",
        ),
        (
            "read_out.sql",
            "CREATE OR REPLACE TABLE summary AS SELECT id FROM read_csv_auto('build/out.csv');",
        ),
    ]);

    // Run 1 (b): write_b creates build/out.csv with id=2; read_out loads 2.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "b")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT id FROM summary"), vec![vec!["2"]]);

    // Run 2 (a): write_a creates ./build/out.csv with id=1. Downstream staleness must
    // link write_a to read_out (not skip read_out as hash_clean), summary must hold 1,
    // and the run log must record build/out.csv with produced_by = write_a and no
    // from_earlier_run.
    let (code, stdout, stderr) = run_params(dir.path(), &[("mode", "a")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(entry(&l2, "read_out")["status"]["state"], "success", "{l2}");
    assert_eq!(rows(dir.path(), "SELECT id FROM summary"), vec![vec!["1"]]);
    let out_asset = asset(&l2, "build/out.csv");
    assert_eq!(out_asset["produced_by"], "write_a", "{out_asset}");
    assert!(
        out_asset.get("from_earlier_run").is_none(),
        "active write_a must not carry from_earlier_run: {out_asset}"
    );
}

#[test]
fn outer_table_and_conditional_directory_of_same_name_load_and_run() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
steps:
  - name: make_sales
    sql: make_sales.sql
  - name: export_block
    only_if: "SELECT true"
    steps:
      - name: export_sales
        sql: export_sales.sql
  - name: make_other_block
    only_if: "SELECT true"
    steps:
      - name: make_orders
        sql: make_orders.sql
  - name: export_other_block
    only_if: "SELECT true"
    steps:
      - name: export_orders
        sql: export_orders.sql
"#,
        ),
        (
            "make_sales.sql",
            "CREATE OR REPLACE TABLE sales AS SELECT 'east' AS region, 1 AS amt;",
        ),
        (
            "export_sales.sql",
            "COPY sales TO './sales' (FORMAT parquet, PARTITION_BY (region), OVERWRITE_OR_IGNORE);",
        ),
        (
            "make_orders.sql",
            "CREATE OR REPLACE TABLE orders AS SELECT 'west' AS region, 2 AS amt;",
        ),
        (
            "export_orders.sql",
            "COPY orders TO './orders' (FORMAT parquet, PARTITION_BY (region), OVERWRITE_OR_IGNORE);",
        ),
    ]);

    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("sales").is_dir());
    assert!(dir.path().join("orders").is_dir());
    let l = log(dir.path());
    let assets = l["assets"].as_array().unwrap();
    assert!(
        assets
            .iter()
            .any(|a| a["name"] == "sales" && a["kind"] == "table"),
        "{l}"
    );
    assert!(
        assets
            .iter()
            .any(|a| a["name"] == "sales" && a["kind"] == "directory"),
        "{l}"
    );
}

#[test]
fn conditional_block_skips_downstream_local_connection_insert_across_path_spellings() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  side:
    type: duckdb
    path: ./build/side.db
    read_only: false
params:
  make_side:
    type: string
    default: no
steps:
  - name: side_block
    only_if: "SELECT getenv('ARC_PARAM_MAKE_SIDE') = 'yes'"
    steps:
      - name: init_side
        command: "mkdir -p build && rm -f build/side.db && duckdb build/side.db \"CREATE TABLE t (id INT);\""
        produces: [build/side.db]
        preconditions:
          - tool:
              name: duckdb
              version: "$ARC_TOOL --version"
  - name: insert_side
    sql: insert_side.sql
"#,
        ),
        ("insert_side.sql", "INSERT INTO side.t VALUES (1);"),
    ]);

    let side_count = || -> String {
        let out = std::process::Command::new("duckdb")
            .args([
                "-csv",
                "-noheader",
                dir.path().join("build/side.db").to_str().unwrap(),
                "SELECT count(*) FROM t;",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // Run 1 (yes): creates build/side.db and inserts into side.t via path ./build/side.db.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_side", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l1 = log(dir.path());
    assert_eq!(
        entry(&l1, "insert_side")["status"]["state"],
        "success",
        "{l1}"
    );
    assert_eq!(side_count(), "1");

    // Run 2 (no): even with build/side.db still on disk from run 1, insert_side must be
    // upstream_skipped across the path spelling difference.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_side", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "init_side")["status"]["skip_reason"],
        "condition_no",
        "{l2}"
    );
    assert_eq!(
        entry(&l2, "insert_side")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );

    // Run 3 (yes again): init_side recreates build/side.db with an empty table t, so
    // insert_side must re-run (not skip as hash_clean) and repopulate side.t.
    let (code, stdout, stderr) = run_params(dir.path(), &[("make_side", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "insert_side")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(side_count(), "1");
}

#[test]
fn conditional_block_local_connection_table_rebuild_reruns_downstream_insert_on_resume() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  side:
    type: duckdb
    path: build/side.db
    read_only: false
params:
  rebuild:
    type: string
    default: yes
steps:
  - name: table_block
    only_if: "SELECT getenv('ARC_PARAM_REBUILD') = 'yes'"
    steps:
      - name: build_t
        sql: build_t.sql
      - name: build_local
        sql: build_local.sql
  - name: insert_t
    sql: insert_t.sql
  - name: insert_local
    sql: insert_local.sql
"#,
        ),
        (
            "build_t.sql",
            "CREATE OR REPLACE TABLE side.t AS SELECT 1 AS id;",
        ),
        (
            "build_local.sql",
            "CREATE OR REPLACE TABLE local_t AS SELECT 1 AS id;",
        ),
        ("insert_t.sql", "INSERT INTO side.t VALUES (2);"),
        ("insert_local.sql", "INSERT INTO local_t VALUES (2);"),
    ]);

    let side_count = || -> String {
        let out = std::process::Command::new("duckdb")
            .args([
                "-csv",
                "-noheader",
                dir.path().join("build/side.db").to_str().unwrap(),
                "SELECT count(*) FROM t;",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // Run 1 (yes): creates side.t and local_t with 1 row each, then inserts row 2 (total 2).
    let (code, stdout, stderr) = run_params(dir.path(), &[("rebuild", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(side_count(), "2");
    assert_eq!(
        rows(dir.path(), "SELECT count(*) FROM local_t"),
        vec![vec!["2"]]
    );

    // Run 2 (no): inner steps are condition_no, both inserts are upstream_skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("rebuild", "no")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "insert_t")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );
    assert_eq!(
        entry(&l2, "insert_local")["status"]["skip_reason"],
        "upstream_skipped",
        "{l2}"
    );

    // Run 3 (yes): block resumes and rebuilds side.t and local_t, so both inserts must
    // re-run and bring each table back to 2 rows.
    let (code, stdout, stderr) = run_params(dir.path(), &[("rebuild", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(entry(&l3, "insert_t")["status"]["state"], "success", "{l3}");
    assert_eq!(
        entry(&l3, "insert_local")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(side_count(), "2");
    assert_eq!(
        rows(dir.path(), "SELECT count(*) FROM local_t"),
        vec![vec!["2"]]
    );

    // Run 4 (warm yes): build_local is clean, so insert_local skips as hash_clean and does
    // not add duplicate rows (still 2 rows).
    let (code, stdout, stderr) = run_params(dir.path(), &[("rebuild", "yes")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l4 = log(dir.path());
    assert_eq!(
        entry(&l4, "insert_local")["status"]["skip_reason"],
        "hash_clean",
        "{l4}"
    );
    assert_eq!(
        rows(dir.path(), "SELECT count(*) FROM local_t"),
        vec![vec!["2"]]
    );
}

#[test]
fn ungated_command_producing_constant_file_under_different_spelling_skips_appending_reader() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_t
    sql: init_t.sql
params:
  val:
    type: string
    default: "1"
steps:
  - name: emit_csv
    command: "mkdir -p build && printf 'id\\n%s\\n' \"$ARC_PARAM_VAL\" > build/out.csv"
    produces: [./build/out.csv]
  - name: append_t
    sql: append_t.sql
"#,
        ),
        ("init_t.sql", "CREATE TABLE IF NOT EXISTS t (id INT);"),
        (
            "append_t.sql",
            "INSERT INTO t SELECT id FROM read_csv_auto('build/out.csv');",
        ),
    ]);

    // Run 1: emits ./build/out.csv and appends 1 row to t.
    let (code, stdout, stderr) = run_params(dir.path(), &[("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Run 2: ungated emit_csv re-runs and writes identical bytes; append_t reads
    // build/out.csv, hashes its bytes, and stays hash_clean so t still has 1 row.
    let (code, stdout, stderr) = run_params(dir.path(), &[("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "append_t")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Upgrade compatibility: replace append_t's `input_hash` with the plain empty content
    // hash arc 0.3.0 wrote (when `./build/out.csv` and `build/out.csv` were not linked),
    // re-run unchanged, and confirm append_t stays hash_clean (still 1 row).
    let empty_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let status = std::process::Command::new("duckdb")
        .args([
            dir.path().join("build/p.duckdb").to_str().unwrap(),
            &format!(
                "UPDATE _arcform_state SET input_hash = '{empty_hash}' WHERE step_name = 'append_t';"
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let (code, stdout, stderr) = run_params(dir.path(), &[("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "append_t")["status"]["skip_reason"],
        "hash_clean",
        "{l3}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Deleting build/out.csv before an unchanged re-run must still leave append_t
    // hash_clean once emit_csv restores identical bytes (propagated, not directly stale).
    std::fs::remove_file(dir.path().join("build/out.csv")).unwrap();
    let (code, stdout, stderr) = run_params(dir.path(), &[("val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l_del = log(dir.path());
    assert_eq!(
        entry(&l_del, "append_t")["status"]["skip_reason"],
        "hash_clean",
        "{l_del}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Changing the file after the 0.3.0-shaped row still re-runs append_t.
    let (code, stdout, stderr) = run_params(dir.path(), &[("val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l4 = log(dir.path());
    assert_eq!(entry(&l4, "append_t")["status"]["state"], "success", "{l4}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);
}

#[test]
fn local_connection_create_if_not_exists_does_not_duplicate_downstream_insert_on_rerun() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  side:
    type: duckdb
    path: build/side.db
    read_only: false
steps:
  - name: make_t
    sql: make_t.sql
  - name: insert_t
    sql: insert_t.sql
"#,
        ),
        ("make_t.sql", "CREATE TABLE IF NOT EXISTS side.t (id INT);"),
        ("insert_t.sql", "INSERT INTO side.t VALUES (1);"),
    ]);

    let side_count = || -> String {
        let out = std::process::Command::new("duckdb")
            .args([
                "-csv",
                "-noheader",
                dir.path().join("build/side.db").to_str().unwrap(),
                "SELECT count(*) FROM t;",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // Run 1: creates side.t and inserts 1 row.
    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(side_count(), "1");

    // Run 2 (nothing changed): even though make_t's whole-file hash changed after insert_t,
    // CREATE TABLE IF NOT EXISTS does not replace side.t, so insert_t stays hash_clean and
    // does not append a duplicate row.
    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "insert_t")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(side_count(), "1");
}

#[test]
fn two_ungated_commands_feeding_one_glob_skip_appending_reader_until_bytes_change() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_t
    sql: init_t.sql
params:
  b_val:
    type: string
    default: "2"
steps:
  - name: emit_a
    command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv"
    produces: [build/raw/a.csv]
  - name: emit_b
    command: "mkdir -p build/raw && printf 'id\\n%s\\n' \"$ARC_PARAM_B_VAL\" > build/raw/b.csv"
    produces: [build/raw/b.csv]
  - name: append_glob
    sql: append_glob.sql
"#,
        ),
        ("init_t.sql", "CREATE TABLE IF NOT EXISTS t (id INT);"),
        (
            "append_glob.sql",
            "INSERT INTO t SELECT id FROM read_csv_auto('build/raw/*.csv');",
        ),
    ]);

    // Run 1: emits a.csv (1) and b.csv (2), appends 2 rows to t.
    let (code, stdout, stderr) = run_params(dir.path(), &[("b_val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);

    // Run 2 (unchanged): both ungated commands rewrite identical bytes; append_glob stays
    // hash_clean and t still has 2 rows.
    let (code, stdout, stderr) = run_params(dir.path(), &[("b_val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "append_glob")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);

    // Run 3 (b.csv bytes change): append_glob re-runs and appends the 2 updated rows (total 4).
    let (code, stdout, stderr) = run_params(dir.path(), &[("b_val", "3")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "append_glob")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["4"]]);

    // Upgrade compatibility: replace append_glob's `input_hash` with the plain empty
    // content hash arc 0.3.0 wrote (when partial file producers were not linked to globs),
    // re-run unchanged, and confirm append_glob still skips as hash_clean without adding
    // duplicate rows.
    let empty_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let status = std::process::Command::new("duckdb")
        .args([
            dir.path().join("build/p.duckdb").to_str().unwrap(),
            &format!(
                "UPDATE _arcform_state SET input_hash = '{empty_hash}' WHERE step_name = 'append_glob';"
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let (code, stdout, stderr) = run_params(dir.path(), &[("b_val", "3")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l4 = log(dir.path());
    assert_eq!(
        entry(&l4, "append_glob")["status"]["skip_reason"],
        "hash_clean",
        "{l4}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["4"]]);

    // Changing a file after the 0.3.0-shaped row still re-runs append_glob.
    let (code, stdout, stderr) = run_params(dir.path(), &[("b_val", "4")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l5 = log(dir.path());
    assert_eq!(
        entry(&l5, "append_glob")["status"]["state"],
        "success",
        "{l5}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["6"]]);
}

#[test]
fn exact_glob_producer_plus_partial_file_producer_skips_appending_reader_until_bytes_change() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
params:
  extra_val:
    type: string
    default: "2"
steps:
  - name: init_t
    sql: init_t.sql
  - name: emit_glob
    command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv"
    produces: [build/raw/*.csv]
  - name: emit_extra
    command: "mkdir -p build/raw && printf 'id\\n%s\\n' \"$ARC_PARAM_EXTRA_VAL\" > build/raw/extra.csv"
    produces: [build/raw/extra.csv]
  - name: append_glob
    sql: append_glob.sql
"#,
        ),
        ("init_t.sql", "CREATE TABLE IF NOT EXISTS t (id INT);"),
        (
            "append_glob.sql",
            "INSERT INTO t SELECT id FROM read_csv_auto('build/raw/*.csv');",
        ),
    ]);

    // Run 1: emits a.csv (1) and extra.csv (2), appends 2 rows to t.
    let (code, stdout, stderr) = run_params(dir.path(), &[("extra_val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);

    // Run 2 (unchanged): both ungated commands rewrite identical bytes; append_glob stays
    // hash_clean and t still has 2 rows.
    let (code, stdout, stderr) = run_params(dir.path(), &[("extra_val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "append_glob")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);

    // Run 3 (extra.csv bytes change): append_glob re-runs and appends 2 updated rows (total 4).
    let (code, stdout, stderr) = run_params(dir.path(), &[("extra_val", "3")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "append_glob")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["4"]]);
}

#[test]
fn folder_producer_without_trailing_slash_reader_skips_unchanged_and_reruns_on_change() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_t
    sql: init_t.sql
params:
  ver:
    type: string
    default: "1"
steps:
  - name: make_dir
    command: "mkdir -p build/raw && printf 'id\\n%s\\n' \"$ARC_PARAM_VER\" > build/raw/a.csv"
    produces: [build/raw/]
    preconditions:
      - command: "test -f build/raw/a.csv"
  - name: sql_reader
    sql: sql_reader.sql
    depends_on: [build/raw]
  - name: cmd_reader
    command: "cat build/raw/a.csv > build/copied.txt"
    depends_on: [build/raw]
    produces: [build/copied.txt]
    preconditions:
      - command: "test -f build/copied.txt"
"#,
        ),
        ("init_t.sql", "CREATE TABLE IF NOT EXISTS t (id INT);"),
        ("sql_reader.sql", "INSERT INTO t VALUES (1);"),
    ]);

    // Run 1: makes build/raw/ (ver=1), runs sql_reader (1 row) and cmd_reader (copied.txt=1).
    let (code, stdout, stderr) = run_params(dir.path(), &[("ver", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);
    assert!(
        std::fs::read_to_string(dir.path().join("build/copied.txt"))
            .unwrap()
            .contains('1')
    );

    // Run 2 (unchanged): make_dir skips, sql_reader stays hash_clean (still 1 row, not 2),
    // and cmd_reader stays skipped.
    let (code, stdout, stderr) = run_params(dir.path(), &[("ver", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "sql_reader")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Run 3 (ver=2): make_dir rewrites build/raw/a.csv, so cmd_reader (and sql_reader)
    // must re-run rather than skipping on stale input.
    let (code, stdout, stderr) = run_params(dir.path(), &[("ver", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "cmd_reader")["status"]["state"],
        "success",
        "{l3}"
    );
    assert!(
        std::fs::read_to_string(dir.path().join("build/copied.txt"))
            .unwrap()
            .contains('2')
    );
}

#[test]
fn folder_producer_plus_partial_file_producer_skips_appending_glob_reader_until_bytes_change() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_t
    sql: init_t.sql
params:
  extra_val:
    type: string
    default: "2"
steps:
  - name: emit_extra
    command: "mkdir -p build/raw && printf 'id\\n%s\\n' \"$ARC_PARAM_EXTRA_VAL\" > build/raw/extra.csv"
    produces: [build/raw/extra.csv]
  - name: emit_dir
    command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv"
    produces: [build/raw/]
    preconditions:
      - command: "test -f build/raw/a.csv"
  - name: append_glob
    sql: append_glob.sql
"#,
        ),
        ("init_t.sql", "CREATE TABLE IF NOT EXISTS t (id INT);"),
        (
            "append_glob.sql",
            "INSERT INTO t SELECT id FROM read_csv_auto('build/raw/*.csv');",
        ),
    ]);

    // Run 1: emits build/raw/a.csv (1) and build/raw/extra.csv (2), appends 2 rows.
    let (code, stdout, stderr) = run_params(dir.path(), &[("extra_val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);

    // Run 2 (unchanged): emit_dir stays clean, ungated emit_extra rewrites identical bytes,
    // and append_glob stays hash_clean (still 2 rows).
    let (code, stdout, stderr) = run_params(dir.path(), &[("extra_val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "append_glob")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);

    // Run 3 (extra.csv bytes change): append_glob re-runs and appends 2 updated rows (total 4).
    let (code, stdout, stderr) = run_params(dir.path(), &[("extra_val", "3")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "append_glob")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["4"]]);

    // Upgrade soundness: if append_glob carries an unmarked 0.3.0 `input_hash` covering
    // only `ran\x1femit_dir` (which never hashed `extra.csv`) and `emit_extra` changes
    // `extra.csv` on the next run, append_glob MUST re-run rather than silently serving
    // stale data (total 6 rows).
    let emit_dir_ran_out = std::process::Command::new("duckdb")
        .args([
            "-csv",
            "-noheader",
            dir.path().join("build/p.duckdb").to_str().unwrap(),
            "SELECT last_run_at FROM _arcform_state WHERE step_name = 'emit_dir';",
        ])
        .output()
        .unwrap();
    assert!(emit_dir_ran_out.status.success());
    let emit_dir_ran = String::from_utf8(emit_dir_ran_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    let legacy_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(format!("ran\u{1f}emit_dir\u{1f}{emit_dir_ran}\n").as_bytes());
        format!("{:x}", h.finalize())
    };
    let status = std::process::Command::new("duckdb")
        .args([
            dir.path().join("build/p.duckdb").to_str().unwrap(),
            &format!(
                "UPDATE _arcform_state SET input_hash = '{legacy_hash}' WHERE step_name = 'append_glob';"
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let (code, stdout, stderr) = run_params(dir.path(), &[("extra_val", "4")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l4 = log(dir.path());
    assert_eq!(
        entry(&l4, "append_glob")["status"]["state"],
        "success",
        "{l4}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["6"]]);
}

#[test]
fn bare_folder_reader_with_ungated_peer_file_matches_legacy_0_3_0_input_hash() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_t
    sql: init_t.sql
params:
  other_val:
    type: string
    default: "1"
steps:
  - name: make_dir
    command: "mkdir -p build/raw && printf 'id\\n1\\n' > build/raw/a.csv"
    produces: [build/raw/]
    preconditions:
      - command: "test -f build/raw/a.csv"
  - name: emit_other
    command: "mkdir -p build && printf 'id\\n%s\\n' \"$ARC_PARAM_OTHER_VAL\" > build/other.csv"
    produces: [build/other.csv]
  - name: append_both
    sql: append_both.sql
    depends_on: [build/raw]
"#,
        ),
        ("init_t.sql", "CREATE TABLE IF NOT EXISTS t (id INT);"),
        (
            "append_both.sql",
            "INSERT INTO t SELECT id FROM read_csv_auto('build/other.csv');",
        ),
    ]);

    let (code, stdout, stderr) = run_params(dir.path(), &[("other_val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Write the unmarked arc 0.3.0 hash (`ran\x1fmake_dir` + `read\x1fbuild/other.csv`).
    let make_dir_ran_out = std::process::Command::new("duckdb")
        .args([
            "-csv",
            "-noheader",
            dir.path().join("build/p.duckdb").to_str().unwrap(),
            "SELECT last_run_at FROM _arcform_state WHERE step_name = 'make_dir';",
        ])
        .output()
        .unwrap();
    assert!(make_dir_ran_out.status.success());
    let make_dir_ran = String::from_utf8(make_dir_ran_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    let other_digest = {
        use sha2::{Digest, Sha256};
        let bytes = std::fs::read(dir.path().join("build/other.csv")).unwrap();
        let mut h = Sha256::new();
        h.update(&bytes);
        format!("{:x}", h.finalize())
    };
    let legacy_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(
            format!(
                "ran\u{1f}make_dir\u{1f}{make_dir_ran}\nread\u{1f}build/other.csv\u{1f}{other_digest}\n"
            )
            .as_bytes(),
        );
        format!("{:x}", h.finalize())
    };
    let status = std::process::Command::new("duckdb")
        .args([
            dir.path().join("build/p.duckdb").to_str().unwrap(),
            &format!(
                "UPDATE _arcform_state SET input_hash = '{legacy_hash}' WHERE step_name = 'append_both';"
            ),
        ])
        .status()
        .unwrap();
    assert!(status.success());

    // Unchanged run with unmarked 0.3.0 hash stays hash_clean (still 1 row).
    let (code, stdout, stderr) = run_params(dir.path(), &[("other_val", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "append_both")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Changing build/other.csv still re-runs append_both (2 rows).
    let (code, stdout, stderr) = run_params(dir.path(), &[("other_val", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "append_both")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);
}

#[test]
fn ungated_folder_producer_writing_constant_bytes_skips_appending_folder_reader() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
hooks:
  on_init:
    name: init_t
    sql: init_t.sql
params:
  ver:
    type: string
    default: "1"
steps:
  - name: emit_dir
    command: "mkdir -p build/raw && printf 'id\\n%s\\n' \"$ARC_PARAM_VER\" > build/raw/a.csv"
    produces: [build/raw/]
  - name: append_dir
    sql: append_dir.sql
    depends_on: [build/raw/]
"#,
        ),
        ("init_t.sql", "CREATE TABLE IF NOT EXISTS t (id INT);"),
        ("append_dir.sql", "INSERT INTO t VALUES (1);"),
    ]);

    // Run 1: emits build/raw/ (ver=1), appends 1 row.
    let (code, stdout, stderr) = run_params(dir.path(), &[("ver", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Run 2 (unchanged): ungated emit_dir rewrites identical bytes; append_dir hashes the
    // folder contents and stays hash_clean (still 1 row).
    let (code, stdout, stderr) = run_params(dir.path(), &[("ver", "1")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(
        entry(&l2, "append_dir")["status"]["skip_reason"],
        "hash_clean",
        "{l2}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["1"]]);

    // Run 3 (ver=2): folder contents change, so append_dir re-runs (2 rows).
    let (code, stdout, stderr) = run_params(dir.path(), &[("ver", "2")]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l3 = log(dir.path());
    assert_eq!(
        entry(&l3, "append_dir")["status"]["state"],
        "success",
        "{l3}"
    );
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM t"), vec![vec!["2"]]);
}

#[test]
fn local_connection_split_drop_and_create_reruns_downstream_insert_on_rerun() {
    let dir = folder(&[
        (
            "arcform.yaml",
            r#"name: p
db: build/p.duckdb
connections:
  side:
    type: duckdb
    path: build/side.db
    read_only: false
steps:
  - name: drop_t
    sql: drop_t.sql
  - name: create_t
    sql: create_t.sql
  - name: insert_t
    sql: insert_t.sql
"#,
        ),
        ("drop_t.sql", "DROP TABLE IF EXISTS side.t;"),
        ("create_t.sql", "CREATE TABLE side.t (id INT);"),
        ("insert_t.sql", "INSERT INTO side.t VALUES (1);"),
    ]);

    let side_count = || -> String {
        let out = std::process::Command::new("duckdb")
            .args([
                "-csv",
                "-noheader",
                dir.path().join("build/side.db").to_str().unwrap(),
                "SELECT count(*) FROM t;",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // Run 1: drops (if exists), creates side.t, inserts 1 row.
    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(side_count(), "1");

    // Run 2: drop_t and create_t re-run because side.db changed after insert_t; create_t
    // counts as replacing side.t, so insert_t re-runs and side.t still holds 1 row.
    let (code, stdout, stderr) = run_params(dir.path(), &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let l2 = log(dir.path());
    assert_eq!(entry(&l2, "insert_t")["status"]["state"], "success", "{l2}");
    assert_eq!(side_count(), "1");
}
