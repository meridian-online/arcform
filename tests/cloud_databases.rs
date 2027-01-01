//! Live BigQuery and Databricks tests, run by hand against a real project or workspace
//! rather than in CI.
//!
//! For BigQuery, export `ARC_TEST_BIGQUERY_PROJECT`, `ARC_TEST_BIGQUERY_DATASET`, and
//! `GOOGLE_APPLICATION_CREDENTIALS` (path to a service-account JSON file), then run:
//!
//! ```sh
//! cargo test --test cloud_databases -- --ignored bigquery
//! ```
//!
//! For Databricks, export `ARC_TEST_DATABRICKS_HOST`, `ARC_TEST_DATABRICKS_WAREHOUSE`,
//! `ARC_TEST_DATABRICKS_CATALOG` (a catalogue the tests may make and drop schemas in) and
//! `ARC_TEST_DATABRICKS_TOKEN`, then run:
//!
//! ```sh
//! cargo test --test cloud_databases -- --ignored databricks
//! ```

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const ARC_BIN: &str = env!("CARGO_BIN_EXE_arc");

fn required_env(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| panic!("set {name} in the environment before running cloud tests"))
}

fn redact_project(text: &str, project: &str) -> String {
    text.replace(project, "<project>")
}

struct CmdOut {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl CmdOut {
    fn ok(&self, project: &str) {
        assert_eq!(
            self.code,
            Some(0),
            "command failed (exit {:?})\nstdout:\n{}\nstderr:\n{}",
            self.code,
            redact_project(&self.stdout, project),
            redact_project(&self.stderr, project)
        );
    }

    fn json(&self, project: &str) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "invalid JSON ({e}):\nstdout:\n{}\nstderr:\n{}",
                redact_project(&self.stdout, project),
                redact_project(&self.stderr, project)
            )
        })
    }
}

fn run_arc(dir: &Path, args: &[&str], env: &[(&str, &str)], stdin_data: Option<&str>) -> CmdOut {
    let mut cmd = Command::new(ARC_BIN);
    cmd.current_dir(dir)
        .args(args)
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS")
        .env_remove("GOOGLE_CLOUD_PROJECT")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn arc");
    if let Some(data) = stdin_data {
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(data.as_bytes())
            .expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait arc");
    CmdOut {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Runs a BigQuery DDL/DML statement via an in-memory DuckDB connection using a scoped
/// BigQuery secret (never setting `GOOGLE_APPLICATION_CREDENTIALS`).
fn bq_helper_exec(project: &str, dataset: &str, sa_path: &str, sql: &str) {
    let conn = duckdb::Connection::open_in_memory().expect("open duckdb");
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    conn.execute_batch(&format!(
        "INSTALL bigquery FROM community; \
         LOAD bigquery; \
         CREATE TEMP SECRET __test_bq (TYPE bigquery, SCOPE {}, SERVICE_ACCOUNT_PATH {}); \
         ATTACH {} AS bq (TYPE bigquery);",
        lit(&format!("bq://{project}")),
        lit(sa_path),
        lit(&format!("project={project} dataset={dataset}"))
    ))
    .unwrap_or_else(|e| {
        panic!(
            "helper attach failed: {}",
            redact_project(&e.to_string(), project)
        )
    });
    conn.execute_batch(&format!("CALL bigquery_execute('bq', {});", lit(sql)))
        .unwrap_or_else(|e| {
            panic!(
                "helper execute failed: {}",
                redact_project(&e.to_string(), project)
            )
        });
}

/// Reads recent job IDs from `bigquery_jobs` on `project` via a scoped DuckDB secret.
fn recent_bq_job_ids(project: &str, sa_path: &str) -> Vec<String> {
    let conn = duckdb::Connection::open_in_memory().expect("open duckdb");
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    conn.execute_batch(&format!(
        "LOAD bigquery; \
         CREATE TEMP SECRET __test_jobs (TYPE bigquery, SCOPE {}, SERVICE_ACCOUNT_PATH {}); \
         ATTACH {} AS bq (TYPE bigquery, READ_ONLY);",
        lit(&format!("bq://{project}")),
        lit(sa_path),
        lit(&format!("project={project}"))
    ))
    .unwrap_or_else(|e| {
        panic!(
            "jobs attach failed: {}",
            redact_project(&e.to_string(), project)
        )
    });
    let mut stmt = conn
        .prepare("SELECT job_id::VARCHAR FROM bigquery_jobs('bq', maxResults := 20)")
        .expect("prepare bigquery_jobs");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("query bigquery_jobs")
        .map(|r| r.expect("job_id row"))
        .collect()
}

/// Queries `(id, label)` rows from a table in `project.dataset`, ordered by `id`.
fn read_id_label_rows(
    project: &str,
    dataset: &str,
    table: &str,
    sa_path: &str,
) -> Vec<(i64, String)> {
    let conn = duckdb::Connection::open_in_memory().expect("open duckdb");
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    conn.execute_batch(&format!(
        "LOAD bigquery; \
         CREATE TEMP SECRET __test_read (TYPE bigquery, SCOPE {}, SERVICE_ACCOUNT_PATH {}); \
         ATTACH {} AS bq (TYPE bigquery, READ_ONLY);",
        lit(&format!("bq://{project}")),
        lit(sa_path),
        lit(&format!("project={project} dataset={dataset}"))
    ))
    .unwrap_or_else(|e| {
        panic!(
            "read attach failed: {}",
            redact_project(&e.to_string(), project)
        )
    });
    let mut stmt = conn
        .prepare(&format!(
            "SELECT id::BIGINT, label::VARCHAR FROM bq.\"{dataset}\".\"{table}\" ORDER BY id"
        ))
        .expect("prepare read");
    stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })
    .expect("query read")
    .map(|r| r.expect("row"))
    .collect()
}

/// Drops temporary BigQuery tables and views on exit even when a test assertion fails.
struct Cleanup {
    project: String,
    dataset: String,
    sa_path: String,
    tables: Vec<String>,
    views: Vec<String>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let mut stmts = Vec::new();
        for view in &self.views {
            stmts.push(format!(
                "DROP VIEW IF EXISTS `{}`.`{}`.`{}`;",
                self.project, self.dataset, view
            ));
        }
        for table in &self.tables {
            stmts.push(format!(
                "DROP TABLE IF EXISTS `{}`.`{}`.`{}`;",
                self.project, self.dataset, table
            ));
        }
        if !stmts.is_empty() {
            let _ = std::panic::catch_unwind(|| {
                bq_helper_exec(
                    &self.project,
                    &self.dataset,
                    &self.sa_path,
                    &stmts.join(" "),
                );
            });
        }
    }
}

fn newest_run_record(dir: &Path) -> Value {
    let runs_dir = dir.join("build/.arcform/runs");
    let mut files: Vec<_> = std::fs::read_dir(&runs_dir)
        .expect("runs dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    let newest = files.pop().expect("at least one run log");
    let text = std::fs::read_to_string(newest).expect("read run log");
    serde_json::from_str(&text).expect("parse run log")
}

#[test]
#[ignore = "not run by CI: needs a real BigQuery project (ARC_TEST_BIGQUERY_PROJECT, ARC_TEST_BIGQUERY_DATASET, GOOGLE_APPLICATION_CREDENTIALS)"]
fn bigquery_is_browsed_joined_and_written() {
    let project = required_env("ARC_TEST_BIGQUERY_PROJECT");
    let dataset = required_env("ARC_TEST_BIGQUERY_DATASET");
    let sa_path = required_env("GOOGLE_APPLICATION_CREDENTIALS");
    let sa_json = std::fs::read_to_string(&sa_path).expect("read service account JSON");

    let nonce = format!(
        "{}_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        std::process::id()
    );
    let view_name = format!("arc_test_view_{nonce}");
    let write_table = format!("arc_test_write_{nonce}");
    let rollback_table = format!("arc_test_rollback_{nonce}");

    let _cleanup = Cleanup {
        project: project.clone(),
        dataset: dataset.clone(),
        sa_path: sa_path.clone(),
        tables: vec![write_table.clone(), rollback_table.clone()],
        views: vec![view_name.clone()],
    };

    // Create a view and a NOT NULL destination table in the test dataset.
    bq_helper_exec(
        &project,
        &dataset,
        &sa_path,
        &format!(
            "CREATE OR REPLACE VIEW `{project}`.`{dataset}`.`{view_name}` AS \
             SELECT 1 AS id, 'alpha' AS label UNION ALL SELECT 2, 'beta' UNION ALL SELECT 3, 'gamma'; \
             CREATE OR REPLACE TABLE `{project}`.`{dataset}`.`{rollback_table}` \
             (id INT64 NOT NULL, label STRING NOT NULL); \
             INSERT INTO `{project}`.`{dataset}`.`{rollback_table}` VALUES (1, 'old1'), (2, 'old2');"
        ),
    );

    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path();

    // -----------------------------------------------------------------------
    // 1. List and describe `bigquery-public-data.samples.shakespeare`
    // -----------------------------------------------------------------------
    let pub_conn_json = json!({
        "type": "bigquery",
        "database": "bigquery-public-data",
        "schema": "samples",
        "options": { "billing_project": project },
        "credentials": { "service_account_path": "BQ_SA_PATH" }
    })
    .to_string();
    let listed = run_arc(
        dir,
        &[
            "database",
            "tables",
            "--connection-json",
            &pub_conn_json,
            "--json",
        ],
        &[("BQ_SA_PATH", &sa_path)],
        None,
    );
    listed.ok(&project);
    let listed_json = listed.json(&project);
    let shakespeare_entry = listed_json["tables"]
        .as_array()
        .expect("tables array")
        .iter()
        .find(|t| t["name"] == "shakespeare")
        .unwrap_or_else(|| panic!("expected shakespeare in tables list: {listed_json}"));
    assert!(
        shakespeare_entry["estimated_rows"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "expected positive estimated_rows for shakespeare: {shakespeare_entry}"
    );

    let described = run_arc(
        dir,
        &[
            "database",
            "describe",
            "samples.shakespeare",
            "--connection-json",
            &pub_conn_json,
            "--json",
        ],
        &[("BQ_SA_PATH", &sa_path)],
        None,
    );
    described.ok(&project);
    let desc_json = described.json(&project);
    let col_names: Vec<&str> = desc_json["columns"]
        .as_array()
        .expect("columns array")
        .iter()
        .map(|c| c["name"].as_str().expect("column name"))
        .collect();
    assert_eq!(
        col_names,
        vec!["word", "word_count", "corpus", "corpus_date"],
        "unexpected shakespeare columns: {desc_json}"
    );

    // -----------------------------------------------------------------------
    // 2. Estimate on a full read of shakespeare (> 0) and byte_limit = 1
    //    (refused before running; bigquery_jobs shows no new query)
    // -----------------------------------------------------------------------
    let mut serve = Command::new(ARC_BIN)
        .current_dir(dir)
        .args(["database", "serve"])
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS")
        .env_remove("GOOGLE_CLOUD_PROJECT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn database serve");
    let mut serve_in = serve.stdin.take().expect("serve stdin");
    let mut serve_out = BufReader::new(serve.stdout.take().expect("serve stdout"));
    let mut read_reply = || -> Value {
        let mut line = String::new();
        serve_out.read_line(&mut line).expect("read serve line");
        serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("bad serve JSON ({e}): {}", redact_project(&line, &project)))
    };

    writeln!(
        serve_in,
        "{}",
        json!({
            "connections": {
                "pub_bq": {
                    "type": "bigquery",
                    "database": "bigquery-public-data",
                    "schema": "samples",
                    "options": { "billing_project": project },
                    "credentials": { "service_account_json": "BQ_SA_JSON" }
                }
            },
            "secrets": { "BQ_SA_JSON": sa_json }
        })
    )
    .expect("write opening");
    serve_in.flush().expect("flush opening");
    let ready = read_reply();
    assert_eq!(ready["ready"], json!(true), "serve not ready: {ready}");

    let shakespeare_sql = "SELECT * FROM `bigquery-public-data.samples.shakespeare`";
    writeln!(
        serve_in,
        "{}",
        json!({ "id": 1, "do": "estimate", "sql": shakespeare_sql })
    )
    .expect("write estimate");
    serve_in.flush().expect("flush estimate");
    let est_reply = read_reply();
    let est_bytes = est_reply["ok"]["bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("expected bytes estimate, got {est_reply}"));
    assert!(est_bytes > 0, "expected bytes > 0, got {est_bytes}");

    let jobs_before = recent_bq_job_ids(&project, &sa_path);
    let over_dir = dir.join("over_limit");
    writeln!(
        serve_in,
        "{}",
        json!({
            "id": 2,
            "do": "query",
            "in": "database",
            "sql": shakespeare_sql,
            "into": over_dir.to_str().unwrap(),
            "bytes": 1,
            "seconds": 30
        })
    )
    .expect("write over-limit query");
    serve_in.flush().expect("flush over-limit query");
    let over_reply = read_reply();
    assert_eq!(
        over_reply["error"]["code"],
        json!("byte_limit"),
        "expected byte_limit error, got {over_reply}"
    );
    let jobs_after = recent_bq_job_ids(&project, &sa_path);
    assert_eq!(
        jobs_before, jobs_after,
        "byte_limit refusal must not start a BigQuery query job"
    );
    drop(serve_in);
    let status = serve.wait().expect("wait serve");
    assert!(status.success(), "serve exited with {status}");

    // -----------------------------------------------------------------------
    // 3. Sample a BigQuery view
    // -----------------------------------------------------------------------
    let test_conn_json = json!({
        "type": "bigquery",
        "database": project,
        "schema": dataset,
        "credentials": { "service_account_path": "BQ_SA_PATH" }
    })
    .to_string();
    let view_sample_dir = dir.join("view_sample");
    let sampled = run_arc(
        dir,
        &[
            "database",
            "sample",
            &format!("{dataset}.{view_name}"),
            "--connection-json",
            &test_conn_json,
            "--into",
            view_sample_dir.to_str().unwrap(),
            "--seconds",
            "30",
            "--json",
        ],
        &[("BQ_SA_PATH", &sa_path)],
        None,
    );
    sampled.ok(&project);
    let sample_json = sampled.json(&project);
    assert_eq!(sample_json["method"], json!("limit"), "{sample_json}");
    assert_eq!(sample_json["files"][0]["rows"], json!(3), "{sample_json}");

    // Query the same BigQuery view through `arc database query --in duckdb`: the byte cap
    // dry-runs it and the DuckDB-mode view rewrite sends it via `bigquery_query(...)`.
    let view_duckdb_dir = dir.join("view_duckdb_query");
    let view_duckdb = run_arc(
        dir,
        &[
            "database",
            "query",
            &format!("SELECT id, label FROM db.{dataset}.{view_name} WHERE id >= 2 ORDER BY id"),
            "--in",
            "duckdb",
            "--connection-json",
            &test_conn_json,
            "--into",
            view_duckdb_dir.to_str().unwrap(),
            "--seconds",
            "30",
            "--json",
        ],
        &[("BQ_SA_PATH", &sa_path)],
        None,
    );
    view_duckdb.ok(&project);
    let view_duckdb_json = view_duckdb.json(&project);
    assert_eq!(
        view_duckdb_json["method"],
        json!("duckdb"),
        "{view_duckdb_json}"
    );
    assert_eq!(
        view_duckdb_json["files"][0]["rows"],
        json!(2),
        "{view_duckdb_json}"
    );

    // -----------------------------------------------------------------------
    // 4. Join `bigquery-public-data.samples.shakespeare` to a local table,
    //    AND read a BigQuery view directly in DuckDB SQL (recording run-log note)
    // -----------------------------------------------------------------------
    let proto_dir = dir.join("proto");
    std::fs::create_dir_all(proto_dir.join("models")).expect("mkdir models");
    std::fs::write(
        proto_dir.join("arcform.yaml"),
        format!(
            concat!(
                "name: bq_cloud_test\n",
                "connections:\n",
                "  pub_bq:\n",
                "    type: bigquery\n",
                "    database: bigquery-public-data\n",
                "    schema: samples\n",
                "    options:\n",
                "      billing_project: {project}\n",
                "    credentials:\n",
                "      service_account_path: BQ_SA_PATH\n",
                "  test_bq:\n",
                "    type: bigquery\n",
                "    database: {project}\n",
                "    schema: {dataset}\n",
                "    read_only: false\n",
                "    credentials:\n",
                "      service_account_json: BQ_SA_JSON\n",
                "steps:\n",
                "  - name: wanted_words\n",
                "    sql: models/01_wanted_words.sql\n",
                "  - name: joined_shakespeare\n",
                "    sql: models/02_joined.sql\n",
                "  - name: from_view\n",
                "    sql: models/03_from_view.sql\n",
                "  - name: check_view_positive\n",
                "    check: models/03b_check_view.sql\n",
                "    risk: BigQuery view must have no non-positive ids\n",
                "  - name: local_rows\n",
                "    sql: models/04_local_rows.sql\n",
                "  - name: send_replace\n",
                "    op: database_write@1\n",
                "    with:\n",
                "      table: local_rows\n",
                "      connection: test_bq\n",
                "      into: {dataset}.{write_table}\n",
                "      mode: replace\n",
            ),
            project = project,
            dataset = dataset,
            write_table = write_table,
        ),
    )
    .expect("write manifest");
    std::fs::write(
        proto_dir.join("models/01_wanted_words.sql"),
        "CREATE OR REPLACE TABLE wanted_words AS \
         SELECT 'hamlet' AS corpus, 'the' AS word \
         UNION ALL SELECT 'sonnets', 'love';\n",
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("models/02_joined.sql"),
        "CREATE OR REPLACE TABLE joined_shakespeare AS \
         SELECT s.corpus, s.word, s.word_count \
         FROM pub_bq.samples.shakespeare s \
         JOIN wanted_words w ON s.corpus = w.corpus AND s.word = w.word;\n",
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("models/03_from_view.sql"),
        format!(
            "CREATE OR REPLACE TABLE from_view AS \
             SELECT id, label FROM test_bq.{dataset}.{view_name} WHERE id >= 2;\n"
        ),
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("models/03b_check_view.sql"),
        format!("SELECT id FROM test_bq.{dataset}.{view_name} WHERE id <= 0;\n"),
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("models/04_local_rows.sql"),
        "CREATE OR REPLACE TABLE local_rows AS \
         SELECT 1::BIGINT AS id, 'one' AS label \
         UNION ALL SELECT 2::BIGINT, 'two';\n",
    )
    .unwrap();

    let run1 = run_arc(
        &proto_dir,
        &["run"],
        &[("BQ_SA_PATH", &sa_path), ("BQ_SA_JSON", &sa_json)],
        None,
    );
    run1.ok(&project);

    // Check joined rows landed locally.
    let joined_q = run_arc(
        &proto_dir,
        &[
            "sql",
            "query",
            "SELECT count(*) AS n FROM joined_shakespeare",
        ],
        &[],
        None,
    );
    joined_q.ok(&project);
    let joined_n = joined_q.json(&project)["results"][0]["rows"][0][0]
        .as_i64()
        .expect("joined count");
    assert!(joined_n >= 1, "expected joined rows >= 1, got {joined_n}");

    // Check view read landed filtered rows AND recorded the run-log note.
    let view_q = run_arc(
        &proto_dir,
        &[
            "sql",
            "query",
            "SELECT id, label FROM from_view ORDER BY id",
        ],
        &[],
        None,
    );
    view_q.ok(&project);
    assert_eq!(
        view_q.json(&project)["results"][0]["rows"],
        json!([[2, "beta"], [3, "gamma"]])
    );
    let record1 = newest_run_record(&proto_dir);
    let from_view_step = record1["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "from_view")
        .expect("from_view step in run log");
    let notes = from_view_step["notes"]
        .as_array()
        .expect("from_view notes in run log");
    assert!(
        notes.iter().any(|n| {
            n.as_str()
                .is_some_and(|s| s.contains(&view_name) && s.contains("not applied in BigQuery"))
        }),
        "expected BigQuery view filter note, got {notes:?}"
    );
    let check_view_step = record1["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "check_view_positive")
        .expect("check_view_positive step in run log");
    assert_eq!(check_view_step["check"]["success"], json!(true));
    let check_notes = check_view_step["notes"]
        .as_array()
        .expect("check_view_positive notes in run log");
    assert!(
        check_notes.iter().any(|n| {
            n.as_str()
                .is_some_and(|s| s.contains(&view_name) && s.contains("not applied in BigQuery"))
        }),
        "expected BigQuery view filter note on check step, got {check_notes:?}"
    );

    // Check `replace` run 1 created the table with 2 rows.
    let write_step1 = record1["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "send_replace")
        .expect("send_replace step");
    assert_eq!(write_step1["report"]["created"], json!(true));
    assert_eq!(write_step1["report"]["inserted"], json!(2));
    assert_eq!(
        read_id_label_rows(&project, &dataset, &write_table, &sa_path),
        vec![(1, "one".into()), (2, "two".into())]
    );

    // -----------------------------------------------------------------------
    // 5. `replace` refills existing table with 3 new rows (deleted: 2, inserted: 3)
    // -----------------------------------------------------------------------
    std::fs::write(
        proto_dir.join("models/04_local_rows.sql"),
        "CREATE OR REPLACE TABLE local_rows AS \
         SELECT 1::BIGINT AS id, 'one-v2' AS label \
         UNION ALL SELECT 2::BIGINT, 'two-v2' \
         UNION ALL SELECT 3::BIGINT, 'three-v2';\n",
    )
    .unwrap();
    let run2 = run_arc(
        &proto_dir,
        &["run"],
        &[("BQ_SA_PATH", &sa_path), ("BQ_SA_JSON", &sa_json)],
        None,
    );
    run2.ok(&project);
    let record2 = newest_run_record(&proto_dir);
    let write_step2 = record2["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "send_replace")
        .unwrap();
    assert_eq!(write_step2["report"]["created"], json!(false));
    assert_eq!(write_step2["report"]["deleted"], json!(2));
    assert_eq!(write_step2["report"]["inserted"], json!(3));
    assert_eq!(
        read_id_label_rows(&project, &dataset, &write_table, &sa_path),
        vec![
            (1, "one-v2".into()),
            (2, "two-v2".into()),
            (3, "three-v2".into()),
        ]
    );

    // -----------------------------------------------------------------------
    // 6. `add_new` twice: adds new rows once and leaves existing rows alone
    // -----------------------------------------------------------------------
    std::fs::write(
        proto_dir.join("arcform.yaml"),
        format!(
            concat!(
                "name: bq_cloud_test\n",
                "connections:\n",
                "  test_bq:\n",
                "    type: bigquery\n",
                "    database: {project}\n",
                "    schema: {dataset}\n",
                "    read_only: false\n",
                "    credentials:\n",
                "      service_account_json: BQ_SA_JSON\n",
                "steps:\n",
                "  - name: local_rows\n",
                "    sql: models/04_local_rows.sql\n",
                "  - name: send_add\n",
                "    op: database_write@1\n",
                "    with:\n",
                "      table: local_rows\n",
                "      connection: test_bq\n",
                "      into: {dataset}.{write_table}\n",
                "      mode: add_new\n",
                "      key: [id]\n",
                "      existing: true\n",
            ),
            project = project,
            dataset = dataset,
            write_table = write_table,
        ),
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("models/04_local_rows.sql"),
        "CREATE OR REPLACE TABLE local_rows AS \
         SELECT 2::BIGINT AS id, 'should-not-overwrite' AS label \
         UNION ALL SELECT 4::BIGINT, 'four';\n",
    )
    .unwrap();
    let run3 = run_arc(&proto_dir, &["run"], &[("BQ_SA_JSON", &sa_json)], None);
    run3.ok(&project);
    let record3 = newest_run_record(&proto_dir);
    let add1 = record3["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "send_add")
        .unwrap();
    assert_eq!(add1["report"]["inserted"], json!(1));
    assert_eq!(add1["report"]["already_present"], json!(1));
    assert_eq!(
        read_id_label_rows(&project, &dataset, &write_table, &sa_path),
        vec![
            (1, "one-v2".into()),
            (2, "two-v2".into()),
            (3, "three-v2".into()),
            (4, "four".into()),
        ]
    );

    // Run add_new a second time: 0 inserted, 2 already present.
    let run4 = run_arc(&proto_dir, &["run"], &[("BQ_SA_JSON", &sa_json)], None);
    run4.ok(&project);
    let record4 = newest_run_record(&proto_dir);
    let add2 = record4["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "send_add")
        .unwrap();
    assert_eq!(add2["report"]["inserted"], json!(0));
    assert_eq!(add2["report"]["already_present"], json!(2));

    // -----------------------------------------------------------------------
    // 7. A failure part way inside `replace` leaves the old rows untouched
    // -----------------------------------------------------------------------
    std::fs::write(
        proto_dir.join("arcform.yaml"),
        format!(
            concat!(
                "name: bq_cloud_test\n",
                "connections:\n",
                "  test_bq:\n",
                "    type: bigquery\n",
                "    database: {project}\n",
                "    schema: {dataset}\n",
                "    read_only: false\n",
                "    credentials:\n",
                "      service_account_json: BQ_SA_JSON\n",
                "steps:\n",
                "  - name: bad_rows\n",
                "    sql: models/05_bad_rows.sql\n",
                "  - name: send_rollback\n",
                "    op: database_write@1\n",
                "    with:\n",
                "      table: bad_rows\n",
                "      connection: test_bq\n",
                "      into: {dataset}.{rollback_table}\n",
                "      mode: replace\n",
                "      existing: true\n",
            ),
            project = project,
            dataset = dataset,
            rollback_table = rollback_table,
        ),
    )
    .unwrap();
    std::fs::write(
        proto_dir.join("models/05_bad_rows.sql"),
        "CREATE OR REPLACE TABLE bad_rows AS \
         SELECT 1::BIGINT AS id, 'new1' AS label \
         UNION ALL SELECT 2::BIGINT, NULL::VARCHAR;\n",
    )
    .unwrap();
    let run5 = run_arc(&proto_dir, &["run"], &[("BQ_SA_JSON", &sa_json)], None);
    assert_ne!(
        run5.code,
        Some(0),
        "expected replace with NULL into NOT NULL column to fail"
    );
    assert_eq!(
        read_id_label_rows(&project, &dataset, &rollback_table, &sa_path),
        vec![(1, "old1".into()), (2, "old2".into())],
        "failed replace must leave old rows untouched"
    );
}

// ---------------------------------------------------------------------------
// Databricks
// ---------------------------------------------------------------------------

/// A Databricks workspace the tests may write to, and a schema of this test's own in it,
/// dropped with all it holds when the test ends, whether or not it passed.
struct Workspace {
    host: String,
    warehouse: String,
    catalogue: String,
    token: String,
    schema: String,
    conn: duckdb::Connection,
}

impl Workspace {
    fn with_schema(purpose: &str) -> Self {
        let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
        let workspace = Self {
            host: required_env("ARC_TEST_DATABRICKS_HOST"),
            warehouse: required_env("ARC_TEST_DATABRICKS_WAREHOUSE"),
            catalogue: required_env("ARC_TEST_DATABRICKS_CATALOG"),
            token: required_env("ARC_TEST_DATABRICKS_TOKEN"),
            schema: format!(
                "arc_test_{purpose}_{}_{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                std::process::id()
            ),
            conn: duckdb::Connection::open_in_memory().expect("open duckdb"),
        };
        workspace.local(&format!(
            "INSTALL databricks FROM community; LOAD databricks; \
             CREATE TEMP SECRET s (TYPE databricks, HOST {}, WAREHOUSE_ID {}, TOKEN {}); \
             ATTACH {} AS dbx (TYPE databricks, SECRET s);",
            lit(&workspace.host),
            lit(&workspace.warehouse),
            lit(&workspace.token),
            lit(&workspace.catalogue)
        ));
        workspace.exec(&format!("CREATE SCHEMA {}", workspace.schema));
        workspace
    }

    /// `text` with nothing in it that says which workspace this is.
    fn redact(&self, text: &str) -> String {
        [&self.token, &self.host, &self.warehouse]
            .iter()
            .fold(text.to_string(), |text, value| {
                text.replace(value.as_str(), "<redacted>")
            })
    }

    fn local(&self, sql: &str) {
        self.conn
            .execute_batch(sql)
            .unwrap_or_else(|e| panic!("{}", self.redact(&e.to_string())));
    }

    /// Run one statement in the workspace, `{s}` in it standing for this test's schema.
    fn exec(&self, sql: &str) {
        let sql = sql.replace("{s}", &format!("{}.{}", self.catalogue, self.schema));
        self.local(&format!(
            "CALL databricks_execute('dbx', '{}');",
            sql.replace('\'', "''")
        ));
    }

    /// The rows of a query, each as text, its columns joined by `|`.
    fn rows(&self, sql: &str) -> Vec<String> {
        let sql = sql.replace("{s}", &format!("{}.{}", self.catalogue, self.schema));
        self.local(&format!(
            "CREATE OR REPLACE TEMP TABLE answer AS \
             SELECT concat_ws('|', *COLUMNS(*)) AS line FROM databricks_query('dbx', '{}');",
            sql.replace('\'', "''")
        ));
        self.conn
            .prepare("SELECT line FROM answer ORDER BY line")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// A connection to `catalogue`, as JSON, which is YAML too.
    fn connection(&self, catalogue: &str, schema: &str, read_only: bool) -> Value {
        json!({
            "type": "databricks",
            "host": self.host,
            "database": catalogue,
            "schema": schema,
            "read_only": read_only,
            "options": { "warehouse_id": self.warehouse },
            "credentials": { "token": "DBX_TOKEN" }
        })
    }

    fn arc(&self, dir: &Path, args: &[&str]) -> CmdOut {
        let mut out = run_arc(dir, args, &[("DBX_TOKEN", &self.token)], None);
        for text in [&out.stdout, &out.stderr] {
            assert!(!text.contains(&self.token), "arc printed the access token");
        }
        out.stdout = self.redact(&out.stdout);
        out.stderr = self.redact(&out.stderr);
        out
    }

    fn arc_json(&self, dir: &Path, args: &[&str]) -> Value {
        let out = self.arc(dir, args);
        out.ok("");
        out.json("")
    }

    /// `arc database <args>` on a connection, with a limit a warehouse that has to start
    /// first still meets.
    fn database(&self, dir: &Path, connection: &Value, args: &[&str]) -> Value {
        let connection = connection.to_string();
        let mut all = vec!["database"];
        all.extend(args);
        all.extend(["--connection-json", &connection, "--json"]);
        self.arc_json(dir, &all)
    }

    /// Write a Protocol of `steps`, each a name and its settings as YAML, with a
    /// read-only connection to the samples every workspace has and one to write to.
    fn protocol(&self, dir: &Path, steps: &[(&str, &str)], models: &[(&str, &str)]) {
        std::fs::create_dir_all(dir.join("models")).unwrap();
        let mut yaml = format!(
            "name: dbx_cloud_test\nconnections:\n  samples: {}\n  dbx: {}\n  guarded: {}\nsteps:\n",
            self.connection("samples", "nyctaxi", true),
            self.connection(&self.catalogue, &self.schema, false),
            self.connection(&self.catalogue, &self.schema, true),
        );
        for (name, settings) in steps {
            yaml.push_str(&format!("  - name: {name}\n"));
            for line in settings.lines() {
                yaml.push_str(&format!("    {line}\n"));
            }
        }
        std::fs::write(dir.join("arcform.yaml"), yaml).unwrap();
        for (name, sql) in models {
            let sql = sql.replace("{s}", &self.schema);
            std::fs::write(dir.join("models").join(format!("{name}.sql")), sql).unwrap();
        }
    }

    /// Run the Protocol, which succeeds, and give what its step `name` reports.
    fn run_step(&self, dir: &Path, name: &str) -> Value {
        self.arc(dir, &["run"]).ok("");
        let record = newest_run_record(dir);
        record["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["name"] == name)
            .unwrap_or_else(|| panic!("no step {name}"))["report"]
            .clone()
    }

    /// The tables the schema holds, which no write leaves a staging table among.
    fn staging_tables(&self) -> Vec<String> {
        self.rows("SHOW TABLES IN {s}")
            .into_iter()
            .filter(|line| line.contains("_arcform_stage_"))
            .collect()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self.conn.execute_batch(&format!(
            "CALL databricks_execute('dbx', 'DROP SCHEMA IF EXISTS {}.{} CASCADE');",
            self.catalogue, self.schema
        ));
    }
}

const SEND: &str = "op: database_write@1\nwith:\n  table: local_rows\n  connection: dbx\n  into: ";

#[test]
#[ignore = "not run by CI: needs a real Databricks workspace (ARC_TEST_DATABRICKS_HOST, ARC_TEST_DATABRICKS_WAREHOUSE, ARC_TEST_DATABRICKS_CATALOG, ARC_TEST_DATABRICKS_TOKEN)"]
fn databricks_is_browsed_joined_and_written() {
    let workspace = Workspace::with_schema("browse");
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    workspace.exec(
        "CREATE TABLE {s}.sellers (id BIGINT NOT NULL, name STRING, \
         CONSTRAINT sellers_pk PRIMARY KEY (id))",
    );
    workspace.exec("INSERT INTO {s}.sellers VALUES (1, 'it\\'s \\\\ one'), (2, 'two'), (3, 'x')");
    workspace.exec(
        "CREATE TABLE {s}.sales (n BIGINT GENERATED ALWAYS AS IDENTITY, seller BIGINT, \
         amount DECIMAL(18,2), CONSTRAINT sales_fk FOREIGN KEY (seller) REFERENCES {s}.sellers (id))",
    );
    workspace.exec("INSERT INTO {s}.sales (seller, amount) VALUES (1, 1.50), (2, 2.25)");
    workspace.exec("CREATE VIEW {s}.seller_names AS SELECT id, name AS label FROM {s}.sellers");

    // 1. List and describe, in the samples catalogue and in one with keys.
    let samples = workspace.connection("samples", "nyctaxi", true);
    let listed = workspace.database(dir, &samples, &["tables"]);
    assert!(
        listed["tables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|table| table["name"] == "trips" && table["schema"] == "nyctaxi"),
        "{listed}"
    );
    let trips = workspace.database(dir, &samples, &["describe", "NycTaxi.Trips"]);
    let columns: Vec<(&str, &str)> = trips["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["type"].as_str().unwrap()))
        .collect();
    assert!(columns.contains(&("trip_distance", "double")), "{trips}");
    assert!(
        columns.contains(&("tpep_pickup_datetime", "timestamp")),
        "{trips}"
    );

    let own = workspace.connection(&workspace.catalogue, &workspace.schema, true);
    let sales = workspace.database(dir, &own, &["describe", "sales"]);
    assert_eq!(
        sales["foreign_keys"][0]["columns"],
        json!(["seller"]),
        "{sales}"
    );
    let sellers = workspace.database(dir, &own, &["describe", "sellers"]);
    assert_eq!(sellers["primary_key"], json!(["id"]), "{sellers}");
    assert_eq!(sellers["columns"][0]["nullable"], json!(false), "{sellers}");
    assert_eq!(
        sellers["referenced_by"][0]["references"],
        json!(["id"]),
        "{sellers}"
    );

    // 2. Sample a table with the parent rows its keys name, a large table and a view.
    let sample = |connection: &Value, table: &str, into: &str| {
        let into = dir.join(into);
        workspace.database(
            dir,
            connection,
            &[
                "sample",
                table,
                "--into",
                into.to_str().unwrap(),
                "--rows",
                "50",
                "--seconds",
                "60",
            ],
        )
    };
    let sampled = sample(&own, "sales", "sales");
    let parents = sampled["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| !file["parents_of"].is_null())
        .unwrap_or_else(|| panic!("no parents: {sampled}"));
    assert_eq!(parents["rows"], json!(2), "{sampled}");
    let sampled = sample(&samples, "trips", "trips");
    assert_eq!(sampled["method"], json!("tablesample"), "{sampled}");
    assert_eq!(sampled["files"][0]["rows"], json!(50), "{sampled}");
    let sampled = sample(&own, "seller_names", "view");
    assert_eq!(sampled["method"], json!("limit"), "{sampled}");
    assert_eq!(sampled["files"][0]["rows"], json!(3), "{sampled}");

    // 3. Query it in its own SQL and in DuckDB's.
    let ask = |sql: &str, place: &str| {
        let into = dir.join("asked");
        workspace.database(
            dir,
            &own,
            &[
                "query",
                sql,
                "--in",
                place,
                "--into",
                into.to_str().unwrap(),
                "--seconds",
                "60",
            ],
        )
    };
    let answer = ask(
        "WITH a AS (SELECT * FROM seller_names) SELECT * FROM a WHERE label = 'it\\'s \\\\ one'",
        "database",
    );
    assert_eq!(answer["files"][0]["rows"], json!(1), "{answer}");
    let answer = ask(
        &format!(
            "SELECT * FROM db.{}.seller_names WHERE id >= 2",
            workspace.schema
        ),
        "duckdb",
    );
    assert_eq!(answer["files"][0]["rows"], json!(2), "{answer}");

    // 4. Nothing read-only writes, though `databricks_query` would: Databricks ends the
    //    raw string at its second quote, so this is an INSERT to it and a query to arc.
    let bypass = format!(
        "WITH x AS (SELECT r'\\') SELECT ') INSERT INTO {}.{}.sellers SELECT 9, 'z' --'",
        workspace.catalogue, workspace.schema
    );
    let connection = own.to_string();
    let refused = workspace.arc(
        dir,
        &[
            "database",
            "query",
            &bypass,
            "--into",
            dir.join("bypass").to_str().unwrap(),
            "--connection-json",
            &connection,
            "--seconds",
            "60",
        ],
    );
    assert_ne!(refused.code, Some(0), "{}", refused.stdout);
    let guarded = dir.join("guarded");
    workspace.protocol(
        &guarded,
        &[("written", "sql: models/written.sql\nconnection: guarded")],
        &[("written", &bypass)],
    );
    let refused = workspace.arc(&guarded, &["run"]);
    assert_ne!(refused.code, Some(0), "{}", refused.stderr);
    assert_eq!(
        workspace.rows("SELECT count(*) FROM {s}.sellers"),
        ["3"],
        "a read-only connection wrote a row"
    );

    // 5. Join to a local table, pass a query through, read a view, and make a table.
    let project = dir.join("project");
    let send = format!("{SEND}{}.Sent\n  mode: replace", workspace.schema);
    let steps = [
        ("wanted", "sql: models/wanted.sql"),
        ("joined", "sql: models/joined.sql"),
        ("busiest", "sql: models/busiest.sql\nconnection: samples"),
        ("from_view", "sql: models/from_view.sql"),
        ("local_rows", "sql: models/local_rows.sql"),
        ("send", send.as_str()),
    ];
    let typed = |rows: &str| {
        format!(
            "CREATE OR REPLACE TABLE local_rows AS SELECT id::BIGINT AS id, label, \
             (id / 4)::DECIMAL(18,4) AS part, TIMESTAMP '2026-01-02 03:04:05.678' AS at, \
             [id, NULL] AS list, {{'a': label}} AS nested FROM (VALUES {rows}) v(id, label);"
        )
    };
    workspace.protocol(
        &project,
        &steps,
        &[
            (
                "wanted",
                "CREATE OR REPLACE TABLE wanted AS SELECT 10001 AS zip;",
            ),
            (
                "joined",
                "CREATE OR REPLACE TABLE joined AS SELECT count(*) AS n \
                 FROM samples.nyctaxi.trips t JOIN wanted w ON t.pickup_zip = w.zip;",
            ),
            (
                "busiest",
                "WITH z AS (SELECT pickup_zip, count(*) AS n FROM trips GROUP BY ALL) \
                 SELECT * FROM z ORDER BY n DESC LIMIT 5;",
            ),
            (
                "from_view",
                "CREATE OR REPLACE TABLE from_view AS \
                 SELECT * FROM dbx.{s}.seller_names WHERE id >= 2;",
            ),
            ("local_rows", &typed("(1, 'it''s \\ one'), (2, '')")),
        ],
    );
    let report = workspace.run_step(&project, "send");
    assert_eq!(report["created"], json!(true), "{report}");
    assert_eq!(report["inserted"], json!(2), "{report}");
    let counted = workspace.arc_json(
        &project,
        &[
            "sql",
            "query",
            "SELECT (SELECT n > 0 FROM joined), (SELECT count(*) FROM busiest), \
             (SELECT count(*) FROM from_view)",
        ],
    );
    assert_eq!(counted["results"][0]["rows"], json!([[true, 5, 2]]));
    assert_eq!(
        workspace.rows("SELECT id, label, part, at, to_json(list), nested.a FROM {s}.sent"),
        [
            "1|it's \\ one|0.2500|2026-01-02 03:04:05.678|[1,null]|it's \\ one",
            "2||0.5000|2026-01-02 03:04:05.678|[2,null]|",
        ]
    );

    // 6. Replace its rows, with a new column this time.
    workspace.protocol(
        &project,
        &steps,
        &[(
            "local_rows",
            &typed("(1, 'one'), (2, 'two'), (3, 'three')").replace("label,", "label, 7 AS extra,"),
        )],
    );
    let report = workspace.run_step(&project, "send");
    assert_eq!(report["created"], json!(false), "{report}");
    assert_eq!(report["deleted"], json!(2), "{report}");
    assert_eq!(report["inserted"], json!(3), "{report}");
    assert_eq!(report["added_columns"], json!(["extra"]), "{report}");
    assert_eq!(
        workspace.rows("SELECT id, label, extra FROM {s}.sent"),
        ["1|one|7", "2|two|7", "3|three|7"]
    );

    // 7. Add new rows twice, to a table whose key ignores case: the second adds none.
    workspace.exec(
        "CREATE TABLE {s}.coded (code STRING COLLATE UTF8_LCASE NOT NULL, n INT, \
         made BIGINT GENERATED ALWAYS AS IDENTITY)",
    );
    workspace.exec("INSERT INTO {s}.coded (code, n) VALUES ('ab', 1)");
    let add = format!(
        "{SEND}{}.coded\n  mode: add_new\n  key: [code]\n  existing: true",
        workspace.schema
    );
    workspace.protocol(
        &project,
        &[("local_rows", "sql: models/local_rows.sql"), ("add", &add)],
        &[(
            "local_rows",
            "CREATE OR REPLACE TABLE local_rows AS \
             SELECT * FROM (VALUES ('AB', 5), ('cd', 6)) v(code, n);",
        )],
    );
    for (inserted, already) in [(1, 1), (0, 2)] {
        let report = workspace.run_step(&project, "add");
        assert_eq!(report["inserted"], json!(inserted), "{report}");
        assert_eq!(report["already_present"], json!(already), "{report}");
    }
    assert_eq!(
        workspace.rows("SELECT code, n FROM {s}.coded"),
        ["ab|1", "cd|6"]
    );
    assert_eq!(workspace.staging_tables(), Vec::<String>::new());
}

#[test]
#[ignore = "not run by CI: needs a real Databricks workspace (ARC_TEST_DATABRICKS_HOST, ARC_TEST_DATABRICKS_WAREHOUSE, ARC_TEST_DATABRICKS_CATALOG, ARC_TEST_DATABRICKS_TOKEN)"]
fn databricks_keeps_its_rows_when_a_write_fails() {
    let workspace = Workspace::with_schema("failed");
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    workspace.exec("CREATE TABLE {s}.kept (id BIGINT NOT NULL, label STRING NOT NULL)");
    workspace.exec("INSERT INTO {s}.kept VALUES (1, 'old1'), (2, 'old2')");
    workspace.exec("CREATE TABLE {s}.folded (id STRING COLLATE UTF8_LCASE, label STRING)");

    let replace = format!(
        "{SEND}{}.kept\n  mode: replace\n  existing: true",
        workspace.schema
    );
    let add = format!(
        "{SEND}{}.folded\n  mode: add_new\n  key: [id]\n  existing: true",
        workspace.schema
    );
    // What fails, the write, its rows, and what arc says.
    for (send, rows, said) in [
        // Databricks refuses the statement that applies the staging table.
        (
            &replace,
            "SELECT 1 AS id, 'new1' AS label UNION ALL SELECT 2, NULL",
            "was undone",
        ),
        // DuckDB's extension sends at most 12 MB of rows in one statement. The first two
        // rows are more, so one is sent before the third, too long for any, stops the load.
        (
            &replace,
            "SELECT id, repeat('x', 1000000 * CASE id WHEN 3 THEN 13 ELSE 7 END) AS label \
             FROM range(1, 4) r(id)",
            "larger than dbx_insert_max_statement_bytes",
        ),
        // Two keys to DuckDB are one to the table.
        (
            &add,
            "SELECT 'a' AS id, 'x' AS label UNION ALL SELECT 'A', 'y'",
            "appear more than once",
        ),
    ] {
        let sql = format!("CREATE OR REPLACE TABLE local_rows AS {rows};");
        workspace.protocol(
            dir,
            &[("local_rows", "sql: models/local_rows.sql"), ("send", send)],
            &[("local_rows", &sql)],
        );
        let run = workspace.arc(dir, &["run"]);
        assert_ne!(run.code, Some(0), "{}", run.stderr);
        assert!(run.stderr.contains(said), "{said}: {}", run.stderr);
        assert_eq!(
            workspace.rows("SELECT id, label FROM {s}.kept"),
            ["1|old1", "2|old2"]
        );
        assert_eq!(workspace.rows("SELECT count(*) FROM {s}.folded"), ["0"]);
        assert_eq!(workspace.staging_tables(), Vec::<String>::new());
    }
}
