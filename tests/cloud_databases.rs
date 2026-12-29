//! Live BigQuery tests, run by hand against a real project rather than in CI.
//!
//! For BigQuery, export `ARC_TEST_BIGQUERY_PROJECT`, `ARC_TEST_BIGQUERY_DATASET`, and
//! `GOOGLE_APPLICATION_CREDENTIALS` (path to a service-account JSON file), then run:
//!
//! ```sh
//! cargo test --test cloud_databases -- --ignored bigquery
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
