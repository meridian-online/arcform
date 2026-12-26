//! Steps that read a connection: the prelude, its secrets and when such a step is stale.

use super::*;

#[test]
fn a_run_whose_tokens_read_asks_no_tokenizer_probe() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(dir.path(), ONE_SQL_STEP, &[("s.sql", "SELECT 1;")]);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
    assert_eq!(*engine.probed.borrow(), 0);
}

// A DuckDB Protocol with no `connections:` runs as it did before connections: no
// prelude, no variable, no file and the step's own SQL, byte for byte, for a SQL step
// and a hook. (Checks and measures take the same `ConnectionSession`.)
#[test]
fn a_protocol_with_no_connection_gets_no_prelude_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let step_sql = "-- keep me\nCREATE TABLE a AS SELECT 1 AS n;\n";
    setup_project(
        dir.path(),
        "name: t\n\
             hooks:\n  on_exit:\n    name: bye\n    sql: bye.sql\n\
             steps:\n\
             \x20 - name: s\n    sql: s.sql\n",
        &[("s.sql", step_sql), ("bye.sql", "SELECT 1;")],
    );
    let engine = MockEngine::new();
    run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
    let calls = engine.calls.borrow();
    let sql: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql {
                sql_content,
                prelude,
                connection_env,
                temp_file_vars,
                env,
                ..
            } => Some((sql_content, prelude, connection_env, temp_file_vars, env)),
            _ => None,
        })
        .collect();
    assert_eq!(sql.len(), 2, "{calls:?}");
    assert_eq!(sql[0].0, step_sql);
    for (_, prelude, vars, files, env) in sql {
        assert_eq!(prelude, &None);
        assert!(vars.is_empty() && files.is_empty());
        assert!(env.keys().all(|k| k.starts_with("ARC_")), "{env:?}");
    }
}

/// A Protocol with a Postgres connection `app_db`, its credentials in `.env`, and a step
/// `recent_orders` that reads `orders` on it.
const APP_DB: &str = "name: t\ndotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    \
                          host: db.internal\n    database: app\n    credentials:\n      \
                          user: ARC_TEST_APP_DB_USER\n      password: ARC_TEST_APP_DB_PASSWORD\nsteps:\n  \
                          - name: recent_orders\n    sql: recent_orders.sql\n    connection: app_db\n";

const APP_DB_PASSWORD: &str = "pgs3cretvalue";

const RECENT_ORDERS: &str =
    "-- the last week\nSELECT * FROM orders WHERE placed_at > now() - interval '7 days';\n";

fn setup_app_db(dir: &Path) {
    setup_project(
        dir,
        APP_DB,
        &[
            ("recent_orders.sql", RECENT_ORDERS),
            (
                ".env",
                &format!(
                    "ARC_TEST_APP_DB_USER=analyst\nARC_TEST_APP_DB_PASSWORD={APP_DB_PASSWORD}\n"
                ),
            ),
        ],
    );
}

// A step on a connection runs its query there and lands it locally, in a process that
// runs the session prelude first. The password reaches DuckDB only inside the prelude's
// secret, never through the environment.
#[test]
fn passthrough_step_runs_wrapped_sql_with_prelude_and_records_contract() {
    let dir = tempfile::tempdir().unwrap();
    setup_app_db(dir.path());
    let engine = MockEngine::new();
    run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
    let calls = engine.calls.borrow();
    let Some(MockCall::Sql {
        sql_content,
        prelude: Some(prelude),
        connection_env,
        env,
        ..
    }) = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }))
    else {
        panic!("no SQL step with a prelude ran: {calls:?}");
    };
    assert!(
        prelude.contains("CREATE TEMP SECRET __arc_conn_app_db (TYPE postgres"),
        "{prelude}"
    );
    assert!(prelude.contains(APP_DB_PASSWORD), "{prelude}");
    assert!(
        prelude.contains("ATTACH '' AS \"app_db\" (TYPE postgres, SECRET __arc_conn_app_db"),
        "{prelude}"
    );
    assert_eq!(
        sql_content,
        "CREATE OR REPLACE TABLE \"recent_orders\" AS SELECT * FROM postgres_query('app_db', \
             'SELECT * FROM orders WHERE placed_at > now() - interval ''7 days''');"
    );
    assert!(connection_env.is_empty(), "{connection_env:?}");
    assert!(
        env.keys()
            .all(|k| k.starts_with("ARC_") && !k.starts_with("ARC_TEST_APP_DB")),
        "{env:?}"
    );
    drop(calls);

    // The record names the connection by its settings, never its credentials, and the
    // step by the connection it ran on.
    let record = latest_record(dir.path());
    assert_eq!(
        record["run"]["engine"]["connections"],
        serde_json::json!([{
            "name": "app_db", "type": "postgres", "read_only": true,
            "host": "db.internal", "database": "app"
        }])
    );
    assert_eq!(record["steps"][0]["connection"], "app_db");
    let text = record.to_string();
    assert!(
        !text.contains(APP_DB_PASSWORD) && !text.contains("ARC_TEST_APP_DB"),
        "{text}"
    );
}

// DuckDB 2.0.1 names a database file's catalogue by the first piece of its name
// between dots, empty pieces skipped, with `_db` after a name it reserves.
#[test]
fn the_local_catalogue_is_named_as_duckdb_names_it() {
    for (file, catalogue) in [
        ("shop.duckdb", "shop"),
        ("data.v2.duckdb", "data"),
        (".local.duckdb", "local"),
        ("...x.duckdb", "x"),
        ("my db.duckdb", "my db"),
        ("plain", "plain"),
        ("main.duckdb", "main_db"),
        ("MAIN.duckdb", "MAIN_db"),
        ("temp.duckdb", "temp_db"),
        ("System.db", "System_db"),
        (".main.duckdb", "main_db"),
        ("memory.duckdb", "memory"),
    ] {
        assert_eq!(
            duckdb_catalog_name(&Path::new("/x").join(file)),
            catalogue,
            "{file}"
        );
    }
}

// A step on a connection DuckDB runs itself lands its rows in the catalogue DuckDB
// attached the Protocol's own database as, whatever `db:` names.
#[test]
fn a_sqlite_step_lands_in_the_catalogue_its_db_file_is_attached_as() {
    for (db, catalogue) in [
        ("main.duckdb", "main_db"),
        (".local.duckdb", "local"),
        ("data.v2.duckdb", "data"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: t\ndb: {db}\nconnections:\n  crm:\n    type: sqlite\n    \
                     path: crm.sqlite\nsteps:\n  - name: recent\n    sql: recent.sql\n    \
                     connection: crm\n"
            ),
            &[
                ("recent.sql", "SELECT * FROM customers -- all of them\n"),
                ("crm.sqlite", ""),
            ],
        );
        let engine = MockEngine::new();
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
        let calls = engine.calls.borrow();
        let Some(MockCall::Sql { sql_content, .. }) =
            calls.iter().find(|c| matches!(c, MockCall::Sql { .. }))
        else {
            panic!("no SQL step ran: {calls:?}");
        };
        assert_eq!(
            sql_content,
            &format!(
                "USE \"crm\"; CREATE OR REPLACE TABLE \"{catalogue}\".main.\"recent\" AS \
                     SELECT * FROM customers; USE \"{catalogue}\";"
            ),
            "{db}"
        );
    }
}

// A check on such a connection hands the session back to that same catalogue, where its
// answer is read.
#[test]
fn a_sqlite_check_returns_to_the_catalogue_its_db_file_is_attached_as() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\ndb: main.duckdb\nconnections:\n  crm:\n    type: sqlite\n    \
             path: crm.sqlite\nsteps:\n  - name: named\n    check: named.sql\n    \
             risk: a customer has no name\n    connection: crm\n",
        &[
            ("named.sql", "SELECT * FROM customers\n"),
            ("crm.sqlite", ""),
        ],
    );
    let engine = MockEngine::new();
    // The mock hands back no answer, so the check fails once its SQL has been recorded.
    run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    let calls = engine.calls.borrow();
    let Some(MockCall::Sql { sql_content, .. }) =
        calls.iter().find(|c| matches!(c, MockCall::Sql { .. }))
    else {
        panic!("no check ran: {calls:?}");
    };
    let there = sql_content.find("USE \"crm\";").expect(sql_content);
    let back = sql_content.find("USE \"main_db\";").expect(sql_content);
    assert!(there < back, "{sql_content}");
}

// A connection with the name DuckDB gives the Protocol's own database, in any case,
// is refused before anything runs: `USE` could not tell the two apart.
#[test]
fn a_connection_named_as_the_local_database_is_refused_before_step_one() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\ndb: Shop.duckdb\nconnections:\n  shop:\n    type: sqlite\n    \
             path: crm.sqlite\nsteps:\n  - name: recent\n    sql: recent.sql\n    \
             connection: shop\n",
        &[
            ("recent.sql", "SELECT * FROM customers\n"),
            ("crm.sqlite", ""),
        ],
    );
    let engine = MockEngine::new();
    let err = run(dir.path(), &engine, &MockStateBackend::new(), false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("connection 'shop'")
            && err.contains("'Shop.duckdb'")
            && err.contains("('Shop')"),
        "{err}"
    );
    assert_eq!(sql_runs(&engine), 0);
    assert!(!dir.path().join("Shop.duckdb").exists());
}

// A Protocol that runs no SQL reaches no connection, so a credential it never uses
// being unset does not stop it.
#[test]
fn a_protocol_running_no_sql_is_not_refused_for_an_unset_credential() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: db.internal\n    \
             credentials:\n      password: ARC_TEST_APP_DB_UNSET_PASSWORD\nsteps:\n  - name: hello\n    \
             command: echo hello\n",
        &[],
    );
    let engine = MockEngine::new();
    run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
    assert_eq!(sql_runs(&engine), 0);
}

// `PGPASSWORD` is a secret only for a Postgres connection that might read it: one that
// names its own password never does, so a common value left in the shell neither
// stops its run log being published nor alters DuckDB's messages.
#[test]
fn an_ambient_password_is_a_secret_only_where_the_connection_names_none() {
    let pgpassword = HashMap::from([("PGPASSWORD".to_string(), "postgres".to_string())]);
    let declares = Manifest::from_yaml_str(&APP_DB.replace("dotenv: [.env]\n", "")).unwrap();
    let mut dotenv = pgpassword.clone();
    dotenv.insert("ARC_TEST_APP_DB_PASSWORD".into(), APP_DB_PASSWORD.into());
    let secrets = connection_secrets_with_lookup(&declares, &connection_lookup(&dotenv));
    assert!(!secrets.iter().any(|s| s == "postgres"), "{secrets:?}");
    assert!(ambient_connection_secrets(&declares, &pgpassword).is_empty());
    let user_only = Manifest::from_yaml_str(
        "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: h\n    \
             credentials:\n      user: ARC_TEST_APP_DB_USER\nsteps:\n  - name: s\n    command: x\n",
    )
    .unwrap();
    assert_eq!(
        ambient_connection_secrets(&user_only, &pgpassword),
        ["postgres"]
    );
    let implicit =
        Manifest::from_yaml_str("name: t\nengine: postgres\nsteps:\n  - name: s\n    command: x\n")
            .unwrap();
    assert_eq!(
        ambient_connection_secrets(&implicit, &pgpassword),
        ["postgres"]
    );

    // DuckDB's message naming the postgres extension reaches the error as it was.
    let dir = tempfile::tempdir().unwrap();
    setup_app_db(dir.path());
    std::fs::write(
        dir.path().join(".env"),
        format!(
            "ARC_TEST_APP_DB_USER=analyst\nARC_TEST_APP_DB_PASSWORD={APP_DB_PASSWORD}\n\
                 PGPASSWORD=postgres\n"
        ),
    )
    .unwrap();
    let message = "IO Error: Unable to connect to postgres at db.internal: postgres refused";
    let engine = MockEngine::new();
    engine.set_failure(1, message);
    match run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err() {
        Error::StepFailed { stderr, .. } => assert_eq!(stderr, message),
        other => panic!("expected StepFailed, got {other:?}"),
    }

    // And a record naming the connection's type publishes.
    #[cfg(feature = "http-fetch")]
    {
        let record = serde_json::json!({
            "run": { "engine": { "connections": [{ "name": "app_db", "type": "postgres" }] } }
        });
        public_record(record.to_string().as_bytes(), dir.path(), &secrets, false).unwrap();
    }
}

// The connection `engine: postgres` implies takes PGPASSWORD from the environment as it
// is; a short value there is not scrubbed from DuckDB's messages, so `password` stays
// whole when PGPASSWORD is `pass`.
#[test]
fn a_short_ambient_password_on_the_engine_connection_leaves_duckdbs_text_alone() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nengine: postgres\ndotenv: [.env]\nsteps:\n  - name: s\n    sql: s.sql\n",
        &[("s.sql", "SELECT 1 AS n;\n"), (".env", "PGPASSWORD=pass\n")],
    );
    let message = "IO Error: password authentication failed for user \"analyst\"";
    let engine = MockEngine::new();
    engine.set_failure(1, message);
    match run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err() {
        Error::StepFailed { stderr, .. } => assert_eq!(stderr, message),
        other => panic!("expected StepFailed, got {other:?}"),
    }
    let calls = engine.calls.borrow();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            MockCall::Sql { connection_env, .. }
                if connection_env.get("PGPASSWORD").is_some_and(|v| v == "pass")
        )),
        "the engine connection did not get PGPASSWORD: {calls:?}"
    );
}

// A connection's file under the home directory refuses the published copy with a
// message naming the connection's path as the thing to change.
#[cfg(feature = "http-fetch")]
#[test]
fn a_connection_path_under_home_refuses_the_published_copy_by_name() {
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let record = serde_json::json!({
        "run": { "engine": { "connections": [{
            "name": "crm", "type": "sqlite", "path": format!("{home}/data/crm.sqlite")
        }] } }
    });
    let err = public_record(record.to_string().as_bytes(), dir.path(), &[], false).unwrap_err();
    assert!(err.contains("connection's path"), "{err}");
    assert!(err.contains("run.engine.connections"), "{err}");
}

// Every record a run writes agrees on a step on a connection: a run that fails after it
// ran, and an unchanged run after that, whose step on the connection runs again.
#[test]
fn records_agree_after_a_failure_past_a_connection_step_and_an_unchanged_rerun() {
    let dir = tempfile::tempdir().unwrap();
    setup_app_db(dir.path());
    let yaml = format!("{APP_DB}  - name: tally\n    sql: tally.sql\n");
    setup_project(
        dir.path(),
        &yaml,
        &[(
            "tally.sql",
            "CREATE OR REPLACE TABLE tally AS SELECT count(*) AS n FROM recent_orders;",
        )],
    );
    let state = MockStateBackend::new();
    let engine = MockEngine::new();
    engine.set_fail_on_call(1, 1, "boom");
    assert!(run(dir.path(), &engine, &state, false).is_err());

    let check = |run_id: &str, outcome: &str, tally: &str| {
        let raw = fs::read_to_string(contract::runs_dir(dir.path()).join(format!("{run_id}.json")))
            .unwrap();
        let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(record["run"]["outcome"], outcome);
        assert_eq!(record["run"]["engine"]["connections"][0]["name"], "app_db");
        assert_eq!(record["steps"][0]["connection"], "app_db");
        assert_eq!(record["steps"][0]["status"]["state"], "success");
        assert_eq!(record["steps"][1]["status"]["state"], tally);
        assert!(record["steps"][1].get("connection").is_none());
        let lines: Vec<serde_json::Value> =
            fs::read_to_string(contract::runs_dir(dir.path()).join(format!("{run_id}.jsonl")))
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
        assert!(
            lines
                .iter()
                .any(|l| l["step"] == "recent_orders" && l["state"] == "success"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l["step"] == "tally" && l["state"] == tally),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l["event"] == "run_complete" && l["outcome"] == outcome),
            "{lines:?}"
        );
    };
    check("run-1", "partial", "failed");
    assert_eq!(
        state
            .get_step_state("recent_orders")
            .unwrap()
            .unwrap()
            .status,
        StepStatus::Success
    );
    assert_eq!(
        state.get_step_state("tally").unwrap().unwrap().status,
        StepStatus::Failed
    );

    // Nothing changed: the step on app_db runs again, as it always does, and so does
    // what reads it.
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_runs(&engine), 2);
    check("run-2", "success", "success");
    assert_eq!(
        state.get_step_state("tally").unwrap().unwrap().status,
        StepStatus::Success
    );
}

/// Every file under `dir`, read as text, with its path.
fn files_under(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else if let Ok(bytes) = fs::read(&path) {
            out.push((path, String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    out
}

// A connection's secret that DuckDB prints back (a prelude statement it refuses quotes
// it) reaches neither the error, nor the text `arc test` reads from its error file
// (the error's own text), nor any record the run writes; and a published copy holding
// one is refused.
#[test]
fn secret_in_duckdb_stderr_is_scrubbed_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    setup_app_db(dir.path());
    let engine = MockEngine::new();
    engine.set_failure(
        1,
        &format!(
            "Parser Error: syntax error at or near \"BOGUS\"\nLINE 1: ...PASSWORD '{APP_DB_PASSWORD}' BOGUS);"
        ),
    );
    let err = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    match &err {
        Error::StepFailed { stderr, .. } => {
            assert!(stderr.contains("PASSWORD '[redacted]' BOGUS"), "{stderr}");
        }
        other => panic!("expected StepFailed, got {other:?}"),
    }
    assert!(!err.to_string().contains(APP_DB_PASSWORD), "{err}");
    assert!(!format!("{err:?}").contains(APP_DB_PASSWORD), "{err:?}");
    let written = files_under(&contract::runs_dir(dir.path()));
    assert!(
        written
            .iter()
            .any(|(p, _)| p.extension().is_some_and(|e| e == "json")),
        "no run record was written"
    );
    for (path, text) in &written {
        assert!(
            !text.contains(APP_DB_PASSWORD),
            "{} holds the secret",
            path.display()
        );
    }

    #[cfg(feature = "http-fetch")]
    {
        let manifest = Manifest::load(dir.path()).unwrap();
        let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
        let resolver = crate::secrets::SecretResolver::new(None, dotenv.clone());
        let scrubber =
            crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
        let secrets = scrubber.values();
        assert!(secrets.iter().any(|s| s == APP_DB_PASSWORD), "{secrets:?}");
        let leaked = serde_json::json!({ "run": { "note": format!("x {APP_DB_PASSWORD} y") } });
        assert!(
            public_record(leaked.to_string().as_bytes(), dir.path(), secrets, false).is_err(),
            "a record holding a connection secret was published"
        );
    }
}

fn sql_runs(engine: &MockEngine) -> usize {
    engine
        .calls
        .borrow()
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .count()
}

/// A spreadsheet's address answers a sign-in page to anyone else, so asking it would
/// write an unchanged table again on every run.
#[test]
fn a_google_sheet_is_not_probed_for_changes_and_a_written_url_is() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nsteps:\n  - name: sheet\n    op: google_sheets_write@1\n    with:\n      \
             input: totals\n      spreadsheet: abc\n      sheet: S\n      credentials_env: KEY\n  \
             - name: copy\n    sql: copy.sql\n  \
             - name: rated\n    op: google_sheets_write@1\n    \
             depends_on: ['https://files.example.com/rates.csv']\n    with:\n      \
             input: totals\n      spreadsheet: abc\n      sheet: R\n      credentials_env: KEY\n",
        &[(
            "copy.sql",
            "COPY totals TO 'https://files.example.com/a.csv';",
        )],
    );
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    let produced = all_produced_assets(&graph);
    let remote = |i: usize| step_remote_assets(&manifest.top_level_steps()[i], &graph, &produced);
    assert!(step_can_skip(&manifest.top_level_steps()[0]));
    assert_eq!(remote(0), remote_freshness::StepRemoteAssets::None);
    assert_eq!(
        remote(1),
        remote_freshness::StepRemoteAssets::Urls {
            reads: Vec::new(),
            produces: vec!["https://files.example.com/a.csv".to_string()],
        }
    );
    assert_eq!(
        remote(2),
        remote_freshness::StepRemoteAssets::Urls {
            reads: vec!["https://files.example.com/rates.csv".to_string()],
            produces: Vec::new(),
        },
        "a URL the step is told it depends on is still probed"
    );
    assert!(
        produced
            .iter()
            .any(|name| name.contains("spreadsheets/d/abc")),
        "the sheet stays in the graph: {produced:?}"
    );
}

// A step reading a table on another database never skips: arc cannot ask that database
// whether its data changed. Pointing a connection somewhere else changes the hash of
// each step that reaches it, and a step that reaches none keeps its file's own hash.
#[test]
fn remote_connection_step_is_always_stale_and_descriptor_change_invalidates() {
    let dir = tempfile::tempdir().unwrap();
    setup_app_db(dir.path());
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_runs(&engine), 2, "the step on app_db skipped");

    let manifest = |sslmode: &str| {
        format!(
            "name: t\nconnections:\n  local_crm:\n    type: postgres\n    host: crm.internal\n    \
                 options:\n      sslmode: {sslmode}\nsteps:\n  - name: s\n    sql: s.sql\n  \
                 - name: plain\n    sql: plain.sql\n"
        )
    };
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        &manifest("require"),
        &[
            (
                "s.sql",
                "CREATE TABLE crm_customers AS SELECT * FROM local_crm.public.customers;",
            ),
            ("plain.sql", "CREATE TABLE a AS SELECT 1 AS n;"),
        ],
    );
    let state = MockStateBackend::new();
    run(dir.path(), &MockEngine::new(), &state, false).unwrap();
    let hash = |name: &str| state.get_step_state(name).unwrap().unwrap().sql_hash;
    let before = hash("s");
    assert_eq!(
        hash("plain"),
        state::content_hash(b"CREATE TABLE a AS SELECT 1 AS n;"),
        "a step on no connection keeps its file's own hash"
    );
    assert_ne!(
        before,
        state::content_hash(
            b"CREATE TABLE crm_customers AS SELECT * FROM local_crm.public.customers;"
        )
    );
    fs::write(dir.path().join("arcform.yaml"), manifest("disable")).unwrap();
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_ne!(hash("s"), before, "the connection's options moved");
    assert_eq!(sql_runs(&engine), 1, "only the step on local_crm ran again");
}

// A step reading a database file through a connection is answerable for that file's
// bytes: it skips while they hold, and runs again once they change.
#[test]
fn a_step_on_a_local_database_file_reruns_when_the_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nconnections:\n  crm:\n    type: sqlite\n    path: crm.sqlite\nsteps:\n  \
             - name: customers_copy\n    sql: copy.sql\n    connection: crm\n",
        &[
            ("copy.sql", "SELECT * FROM customers;"),
            ("crm.sqlite", "one"),
        ],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_runs(&engine), 1, "unchanged, the step skips");
    fs::write(dir.path().join("crm.sqlite"), "two").unwrap();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(sql_runs(&engine), 2, "the file changed, so the step ran");
}

// A declared connection whose credential is unset refuses the run before its first
// step, whether a step uses it or not: nothing runs and no run is started.
#[test]
fn a_declared_connection_missing_its_credential_refuses_the_run_before_step_one() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\ndotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    \
             host: db.internal\n    credentials:\n      user: ARC_TEST_APP_DB_USER\n      \
             password: ARC_TEST_APP_DB_UNSET_PASSWORD\nsteps:\n  - name: s\n    sql: s.sql\n",
        &[
            ("s.sql", "CREATE TABLE a AS SELECT 1 AS n;"),
            (".env", "ARC_TEST_APP_DB_USER=analyst\n"),
        ],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    assert!(
        matches!(&err, Error::ConnectionUnavailable { connection, .. } if connection == "app_db"),
        "{err:?}"
    );
    assert!(err.to_string().contains("app_db"), "{err}");
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. })),
        "a step ran"
    );
    assert!(!contract::runs_dir(dir.path()).join("latest.json").exists());
}

// With `engine: sqlite`, `ARC_SQLITE_PATH` in `.env` overridden through `--secrets-stdin`
// (or `--secrets-file`), the run log and the step's configuration hash record the database
// path the session actually attached, not the shadowed dotenv value.
#[test]
fn engine_sqlite_secrets_stdin_override_records_attached_path_and_config_hash() {
    let dir = tempfile::tempdir().unwrap();
    let sql = "SELECT * FROM customers;\n";
    setup_project(
        dir.path(),
        "name: crm\nengine: sqlite\ndotenv: [.env]\nsteps:\n  - name: extract\n    sql: extract.sql\n",
        &[
            ("extract.sql", sql),
            (".env", "ARC_SQLITE_PATH=data/from_dotenv.sqlite\n"),
        ],
    );

    // Baseline run using dotenv alone.
    let dotenv_engine = MockEngine::new();
    let dotenv_state = MockStateBackend::new();
    run(dir.path(), &dotenv_engine, &dotenv_state, false).unwrap();
    let dotenv_hash = dotenv_state
        .get_step_state("extract")
        .unwrap()
        .unwrap()
        .sql_hash;

    // Override ARC_SQLITE_PATH through --secrets-stdin.
    let stdin_engine = MockEngine::new();
    let stdin_state = MockStateBackend::new();
    let input = crate::secrets::SecretInput::from_stdin_reader(
        br#"{"ARC_SQLITE_PATH": "data/from_stdin.sqlite"}"#.as_slice(),
    )
    .unwrap();
    run_with_request(
        dir.path(),
        &stdin_engine,
        &stdin_state,
        RunRequest {
            secrets_input: Some(input),
            ..Default::default()
        },
    )
    .unwrap();

    // Verify which database path the session prelude actually attached.
    let attached_path = {
        let calls = stdin_engine.calls.borrow();
        let Some(MockCall::Sql {
            prelude: Some(prelude),
            ..
        }) = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }))
        else {
            panic!("no SQL step with a prelude ran: {calls:?}");
        };
        assert!(
            prelude.contains("data/from_stdin.sqlite"),
            "prelude should attach stdin path:\n{prelude}"
        );
        assert!(
            !prelude.contains("data/from_dotenv.sqlite"),
            "prelude must not attach shadowed dotenv path:\n{prelude}"
        );
        "data/from_stdin.sqlite"
    };

    // The run log must name the same database path that was attached.
    let record = latest_record(dir.path());
    assert_eq!(
        record["run"]["engine"]["connections"],
        serde_json::json!([{
            "name": "_engine",
            "type": "sqlite",
            "read_only": true,
            "path": attached_path,
        }])
    );

    // The step's recorded config hash must incorporate the attached path, not dotenv's.
    let stdin_hash = stdin_state
        .get_step_state("extract")
        .unwrap()
        .unwrap()
        .sql_hash;
    assert_ne!(
        stdin_hash, dotenv_hash,
        "config hash must change when --secrets-stdin overrides ARC_SQLITE_PATH"
    );

    // When ARC_SQLITE_PATH is absent from dotenv and provided only via --secrets-stdin,
    // both the attached prelude and the run log must still record it.
    fs::write(dir.path().join(".env"), "").unwrap();
    let stdin_only_engine = MockEngine::new();
    let stdin_only_state = MockStateBackend::new();
    let stdin_only_input = crate::secrets::SecretInput::from_stdin_reader(
        br#"{"ARC_SQLITE_PATH": "data/stdin_only.sqlite"}"#.as_slice(),
    )
    .unwrap();
    run_with_request(
        dir.path(),
        &stdin_only_engine,
        &stdin_only_state,
        RunRequest {
            secrets_input: Some(stdin_only_input),
            ..Default::default()
        },
    )
    .unwrap();
    let stdin_only_record = latest_record(dir.path());
    assert_eq!(
        stdin_only_record["run"]["engine"]["connections"],
        serde_json::json!([{
            "name": "_engine",
            "type": "sqlite",
            "read_only": true,
            "path": "data/stdin_only.sqlite",
        }])
    );
    let stdin_only_hash = stdin_only_state
        .get_step_state("extract")
        .unwrap()
        .unwrap()
        .sql_hash;
    assert_ne!(stdin_only_hash, stdin_hash);

    // A --secrets-stdin override pointing under $HOME must be recorded accurately so
    // `public_record` refuses publishing the run log.
    #[cfg(all(unix, feature = "http-fetch"))]
    {
        let home = std::env::var("HOME").expect("HOME set on unix");
        let home_dir = tempfile::tempdir().unwrap();
        setup_project(
            home_dir.path(),
            "name: crm\nengine: sqlite\ndotenv: [.env]\nsteps:\n  - name: extract\n    sql: extract.sql\n",
            &[
                ("extract.sql", sql),
                (".env", "ARC_SQLITE_PATH=data/from_dotenv.sqlite\n"),
            ],
        );
        let home_db = format!("{home}/private/crm.sqlite");
        let payload = serde_json::json!({ "ARC_SQLITE_PATH": home_db }).to_string();
        let home_input =
            crate::secrets::SecretInput::from_stdin_reader(payload.as_bytes()).unwrap();
        run_with_request(
            home_dir.path(),
            &MockEngine::new(),
            &MockStateBackend::new(),
            RunRequest {
                secrets_input: Some(home_input),
                ..Default::default()
            },
        )
        .unwrap();
        let rec = latest_record(home_dir.path());
        let err =
            public_record(rec.to_string().as_bytes(), home_dir.path(), &[], false).unwrap_err();
        assert!(
            err.contains("run.engine.connections"),
            "public_record should refuse the stdin-overridden home path: {err}"
        );
    }
}

// `connection_descriptors` shares SecretResolver precedence (process env > explicit
// `--secrets-stdin`/`--secrets-file` > `dotenv:`, with blank values treated as unset),
// and falls back to `dotenv:` when called without a resolver.
#[test]
fn connection_descriptors_follow_secret_resolver_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let sql = "SELECT * FROM customers;\n";
    setup_project(
        dir.path(),
        "name: crm\nengine: sqlite\ndotenv: [.env]\nsteps:\n  - name: extract\n    sql: extract.sql\n",
        &[
            ("extract.sql", sql),
            (".env", "ARC_SQLITE_PATH=data/from_dotenv.sqlite\n"),
        ],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
    let path_of = |resolver: Option<&crate::secrets::SecretResolver>| {
        connection_descriptors(&manifest, dir.path(), resolver)
            .into_iter()
            .next()
            .and_then(|d| d.path)
    };

    // Explicit channel overrides dotenv.
    let stdin = crate::secrets::SecretInput::from_stdin_reader(
        br#"{"ARC_SQLITE_PATH": "data/from_stdin.sqlite"}"#.as_slice(),
    )
    .unwrap();
    let r_stdin = crate::secrets::SecretResolver::with_process_env(
        std::collections::BTreeMap::new(),
        Some(stdin),
        dotenv.clone(),
    );
    assert_eq!(
        path_of(Some(&r_stdin)).as_deref(),
        Some("data/from_stdin.sqlite")
    );

    // Process env overrides explicit channel and dotenv.
    let stdin2 = crate::secrets::SecretInput::from_stdin_reader(
        br#"{"ARC_SQLITE_PATH": "data/from_stdin.sqlite"}"#.as_slice(),
    )
    .unwrap();
    let r_proc = crate::secrets::SecretResolver::with_process_env(
        std::collections::BTreeMap::from([(
            "ARC_SQLITE_PATH".to_string(),
            "data/from_env.sqlite".to_string(),
        )]),
        Some(stdin2),
        dotenv.clone(),
    );
    assert_eq!(
        path_of(Some(&r_proc)).as_deref(),
        Some("data/from_env.sqlite")
    );

    // Blank value in explicit channel counts as unset and falls back to dotenv.
    let blank_stdin =
        crate::secrets::SecretInput::from_stdin_reader(br#"{"ARC_SQLITE_PATH": "   "}"#.as_slice())
            .unwrap();
    let r_blank = crate::secrets::SecretResolver::with_process_env(
        std::collections::BTreeMap::new(),
        Some(blank_stdin),
        dotenv,
    );
    assert_eq!(
        path_of(Some(&r_blank)).as_deref(),
        Some("data/from_dotenv.sqlite")
    );

    // Without a resolver (read-only queries), descriptors read dotenv.
    assert_eq!(path_of(None).as_deref(), Some("data/from_dotenv.sqlite"));

    // `sql_config_hash` with the resolver-backed descriptor matches what `run_with_request`
    // records in state when `--secrets-file` overrides dotenv.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let secrets_path = dir.path().join("secrets.env");
        fs::write(&secrets_path, "ARC_SQLITE_PATH=data/from_file.sqlite\n").unwrap();
        fs::set_permissions(&secrets_path, fs::Permissions::from_mode(0o600)).unwrap();
        let file_input = crate::secrets::SecretInput::from_file(&secrets_path).unwrap();
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run_with_request(
            dir.path(),
            &engine,
            &state,
            RunRequest {
                secrets_input: Some(file_input),
                ..Default::default()
            },
        )
        .unwrap();
        let record = latest_record(dir.path());
        assert_eq!(
            record["run"]["engine"]["connections"][0]["path"],
            "data/from_file.sqlite"
        );
        let graph = AssetGraph::build(&manifest, dir.path());
        let expected_input = crate::secrets::SecretInput::from_file(&secrets_path).unwrap();
        let expected_resolver = crate::secrets::SecretResolver::with_process_env(
            std::collections::BTreeMap::new(),
            Some(expected_input),
            load_dotenv_files(dir.path(), &manifest.dotenv),
        );
        let expected_descriptors =
            connection_descriptors(&manifest, dir.path(), Some(&expected_resolver));
        let expected_hash = sql_config_hash(
            &manifest,
            &manifest.top_level_steps()[0],
            sql.as_bytes(),
            graph.steps.get("extract"),
            &expected_descriptors,
        );
        assert_eq!(
            state.get_step_state("extract").unwrap().unwrap().sql_hash,
            expected_hash
        );
    }
}
