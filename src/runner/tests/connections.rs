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
    assert_eq!(*engine.statically_linked_asks.borrow(), 0);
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

// A declared connection whose credential is unset is skipped when no due step uses it,
// and refuses the run before step one when a due step does: nothing runs and no run log
// is written.
#[test]
fn a_declared_connection_missing_its_credential_refuses_the_run_before_step_one() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = "name: t\ndotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    \
             host: db.internal\n    credentials:\n      user: ARC_TEST_APP_DB_USER\n      \
             password: ARC_TEST_APP_DB_UNSET_PASSWORD\nsteps:\n  - name: s\n    sql: s.sql\n";
    setup_project(
        dir.path(),
        manifest,
        &[
            ("s.sql", "CREATE TABLE a AS SELECT 1 AS n;"),
            (".env", "ARC_TEST_APP_DB_USER=analyst\n"),
        ],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).expect("unused connection with unset credential skips");

    // Once a due step uses `app_db`, the run is refused before step one with no new run log.
    let dir = tempfile::tempdir().unwrap();
    let manifest_using = "name: t\ndotenv: [.env]\nconnections:\n  app_db:\n    type: postgres\n    \
             host: db.internal\n    credentials:\n      user: ARC_TEST_APP_DB_USER\n      \
             password: ARC_TEST_APP_DB_UNSET_PASSWORD\nsteps:\n  - name: s\n    sql: s.sql\n    \
             connection: app_db\n";
    setup_project(
        dir.path(),
        manifest_using,
        &[
            ("s.sql", RECENT_ORDERS),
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

// `--read-only` refuses an unknown connection name before anything runs.
#[test]
fn read_only_override_refuses_unknown_connection_name() {
    let dir = tempfile::tempdir().unwrap();
    setup_app_db(dir.path());
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run_with_request(
        dir.path(),
        &engine,
        &state,
        RunRequest {
            overrides: RunOverrides {
                read_only_connections: vec!["typo_db".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        matches!(&err, Error::ManifestValidation(msg) if msg.contains("typo_db")),
        "{err:?}"
    );
    assert_eq!(sql_runs(&engine), 0);
}

// Two MotherDuck connections with distinct tokens used in separate steps pass preflight
// and each step receives its own `MOTHERDUCK_TOKEN` without conflicting.
#[test]
fn separate_steps_can_use_distinct_motherduck_tokens() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: md_two\ndotenv: [.env]\nconnections:\n  md_a:\n    type: motherduck\n    \
         database: db_a\n    credentials:\n      token: MD_TOKEN_A\n  md_b:\n    \
         type: motherduck\n    database: db_b\n    credentials:\n      token: MD_TOKEN_B\n\
         steps:\n  - name: step_a\n    sql: a.sql\n    connection: md_a\n  - name: step_b\n    \
         sql: b.sql\n    connection: md_b\n",
        &[
            ("a.sql", "SELECT * FROM customers -- all of them\n"),
            ("b.sql", "SELECT * FROM customers -- all of them\n"),
            (
                ".env",
                "MD_TOKEN_A=token_alpha_1234\nMD_TOKEN_B=token_beta_5678\n",
            ),
        ],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).expect("separate MotherDuck steps succeed");
    let calls = engine.calls.borrow();
    let tokens: Vec<Option<&str>> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { connection_env, .. } => {
                Some(connection_env.get("MOTHERDUCK_TOKEN").map(String::as_str))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        tokens,
        vec![Some("token_alpha_1234"), Some("token_beta_5678")]
    );
}

// A check or measure step with `connection:` attaches that connection in its prelude even
// when the SQL file itself does not spell the connection's name.
#[test]
fn check_and_measure_steps_with_connection_attach_only_that_connection() {
    for kind in [
        "check: named.sql\n    risk: a customer has no name",
        "measure: named.sql",
    ] {
        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: t\ndb: main.duckdb\nconnections:\n  crm:\n    type: sqlite\n    \
                 path: crm.sqlite\n  unused:\n    type: sqlite\n    path: unused.sqlite\n\
                 steps:\n  - name: named\n    {kind}\n    connection: crm\n"
            ),
            &[
                ("named.sql", "SELECT * FROM customers\n"),
                ("crm.sqlite", ""),
                ("unused.sqlite", ""),
            ],
        );
        let engine = MockEngine::new();
        // The mock hands back no answer, so the check/measure fails after recording its call.
        run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
        let calls = engine.calls.borrow();
        let Some(MockCall::Sql {
            prelude: Some(prelude),
            ..
        }) = calls.iter().find(|c| matches!(c, MockCall::Sql { .. }))
        else {
            panic!("expected a SQL call with a prelude for {kind}: {calls:?}");
        };
        assert!(prelude.contains("AS \"crm\""), "{kind}: {prelude}");
        assert!(!prelude.contains("AS \"unused\""), "{kind}: {prelude}");
    }
}

// SQL hooks attach only the connections they name, attach none when naming none, and fall
// back to all connections when dynamic SQL prevents full analysis.
#[test]
fn sql_hooks_attach_only_needed_connections_and_fall_back_on_dynamic_sql() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nconnections:\n  side:\n    type: sqlite\n    path: side.sqlite\n  \
         unused:\n    type: sqlite\n    path: unused.sqlite\n\
         hooks:\n  on_init:\n    name: hook_side\n    sql: hook_side.sql\n  \
         on_success:\n    name: hook_dyn\n    sql: hook_dyn.sql\n  \
         on_exit:\n    name: hook_local\n    sql: hook_local.sql\n\
         steps:\n  - name: s\n    sql: s.sql\n",
        &[
            (
                "hook_side.sql",
                "CREATE OR REPLACE TABLE side.x AS SELECT 1;",
            ),
            ("hook_dyn.sql", "FROM main.query(getvariable('q'));"),
            ("hook_local.sql", "SELECT 1;"),
            ("s.sql", "SELECT 1;"),
            ("side.sqlite", ""),
            ("unused.sqlite", ""),
        ],
    );
    let engine = MockEngine::new();
    run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap();
    let calls = engine.calls.borrow();
    let preludes: Vec<Option<&str>> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { prelude, .. } => Some(prelude.as_deref()),
            _ => None,
        })
        .collect();
    // Order: on_init (side only), step s (none), on_success (dynamic -> both), on_exit (none).
    assert_eq!(preludes.len(), 4, "{preludes:?}");
    let before = preludes[0].expect("on_init attaches side");
    assert!(before.contains("AS \"side\""), "{before}");
    assert!(!before.contains("AS \"unused\""), "{before}");
    assert_eq!(preludes[1], None);
    let after = preludes[2].expect("on_success dynamic SQL attaches all connections");
    assert!(after.contains("AS \"side\""), "{after}");
    assert!(after.contains("AS \"unused\""), "{after}");
    assert_eq!(preludes[3], None);
}

// If a step or SQL hook is rewritten mid-run to name a connection whose credential is
// unset, its strict prelude failure stops the run rather than continuing with no prelude.
#[test]
fn mid_run_rewrite_to_unset_connection_fails_step_and_hook() {
    // 1) Step 1 rewrites step 2's SQL to name `side`.
    let dir = tempfile::tempdir().unwrap();
    let target_step = dir.path().join("s2.sql");
    setup_project(
        dir.path(),
        "name: t\nconnections:\n  side:\n    type: postgres\n    host: db.internal\n    \
         credentials:\n      password: ARC_TEST_UNSET_STEP_PW\n\
         steps:\n  - name: s1\n    command: echo rewrite\n  \
         - name: s2\n    sql: s2.sql\n",
        &[("s2.sql", "SELECT 1;")],
    );
    let engine = MockEngine::new();
    let path_for_step = target_step.clone();
    *engine.on_command.borrow_mut() = Some(Box::new(move |_| {
        std::fs::write(
            &path_for_step,
            "CREATE OR REPLACE TABLE side.x AS SELECT 1;",
        )
        .unwrap();
    }));
    let err = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(
        err.to_string().contains("ARC_TEST_UNSET_STEP_PW"),
        "expected missing credential error for step, got: {err}"
    );

    // 2) Step 1 rewrites `on_success` hook SQL to name `side`. `on_success` is non-fatal,
    // so the run finishes, but the hook must fail before executing its SQL.
    let dir2 = tempfile::tempdir().unwrap();
    let target_hook = dir2.path().join("after.sql");
    setup_project(
        dir2.path(),
        "name: t\nconnections:\n  side:\n    type: postgres\n    host: db.internal\n    \
         credentials:\n      password: ARC_TEST_UNSET_HOOK_PW\n\
         hooks:\n  on_success:\n    name: after\n    sql: after.sql\n\
         steps:\n  - name: s1\n    command: echo rewrite\n",
        &[("after.sql", "SELECT 1;")],
    );
    let engine2 = MockEngine::new();
    let path_for_hook = target_hook.clone();
    *engine2.on_command.borrow_mut() = Some(Box::new(move |_| {
        std::fs::write(
            &path_for_hook,
            "CREATE OR REPLACE TABLE side.x AS SELECT 1;",
        )
        .unwrap();
    }));
    run(dir2.path(), &engine2, &MockStateBackend::new(), false).unwrap();
    assert_eq!(
        sql_runs(&engine2),
        0,
        "hook with unset credential must fail before running SQL"
    );
}

// A connection only a block's condition, a list's table or a wait's query reads is still asked for: its
// secrets are checked for a run, with an unrelated SQL step beside it and without, forced
// and not.
#[test]
fn a_connection_only_a_condition_or_a_wait_reads_is_asked_for() {
    let connection = "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: db.internal\n    \
         credentials:\n      password: ARC_TEST_BLOCK_PW\nsteps:\n";
    let condition = "  - name: gate\n    only_if: \"SELECT count(*) > 0 FROM app_db.public.orders\"\n    \
         steps:\n      - name: inner\n        command: echo run\n";
    let wait = "  - name: ready\n    wait:\n      for:\n        query: \"SELECT count(*) > 0 FROM app_db.public.orders\"\n      \
         at_most_sec: 60\n";
    let list = "  - name: each\n    for_each: { table: app_db.public.orders, key: id }\n    \
         steps:\n      - name: inner\n        command: echo run\n";
    let list_and_condition = "  - name: each\n    for_each: { table: app_db.public.orders, key: id }\n    \
         only_if: \"SELECT true\"\n    steps:\n      - name: inner\n        command: echo run\n";
    let local = "  - name: local\n    sql: local.sql\n";
    let quoted_list = "  - name: each\n    for_each: { table: 'app_db.public.\"order-lines\"', key: id }\n    \
         steps:\n      - name: inner\n        command: echo run\n";
    for asks in [condition, wait, list, list_and_condition, quoted_list] {
        for beside in ["", local] {
            for force in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                setup_project(
                    dir.path(),
                    &format!("{connection}{asks}{beside}"),
                    &[("local.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;")],
                );
                let report = check_secrets(dir.path(), None, &[], false, true, force).unwrap();
                assert!(
                    report
                        .missing_required
                        .iter()
                        .any(|v| v == "ARC_TEST_BLOCK_PW"),
                    "force {force}, with {asks}{beside}: {report:?}"
                );
            }
        }
    }
}

// A missing SQL file on a step with `connection:` still retains its explicit connection
// during preflight and `check_secrets --runnable`, refusing missing credentials before any
// generator step runs.
#[test]
fn missing_generated_sql_file_retains_explicit_connection_for_preflight_and_secrets_check() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nconnections:\n  app_db:\n    type: postgres\n    host: db.internal\n    \
         credentials:\n      password: ARC_TEST_GEN_MISSING_PW\n\
         steps:\n  - name: gen\n    command: echo generate\n  \
         - name: extract\n    sql: generated.sql\n    connection: app_db\n",
        &[],
    );
    let report = check_secrets(dir.path(), None, &[], false, true, false).unwrap();
    assert!(
        report
            .missing_required
            .iter()
            .any(|v| v == "ARC_TEST_GEN_MISSING_PW"),
        "expected missing password for generated connection step: {report:?}"
    );

    let engine = MockEngine::new();
    let err = run(dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(err.to_string().contains("ARC_TEST_GEN_MISSING_PW"), "{err}");
    assert!(
        engine
            .calls
            .borrow()
            .iter()
            .all(|c| !matches!(c, MockCall::Command { .. })),
        "generator command must not run when explicit connection credential is missing: {:?}",
        engine.calls.borrow()
    );
}

// Local file-backed connections discovered through connection planning (e.g. via a stored
// view) are recorded as File reads on the asset graph so artifact hashing and staleness
// notice when the SQLite file changes on disk.
#[test]
fn record_local_connection_reads_adds_sqlite_file_to_asset_graph_and_staleness() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: t\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n\
         steps:\n  - name: use_view\n    sql: use_view.sql\n",
        &[("use_view.sql", "SELECT 1;"), ("data/up.sqlite", "v1")],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    let mut graph = AssetGraph::build(&manifest, dir.path());
    assert!(!graph.steps["use_view"].reads.contains("data/up.sqlite"));

    let mut step_needs = HashMap::new();
    let mut needs = crate::connection::Needs::none();
    needs.insert("up");
    step_needs.insert("use_view".to_string(), needs);
    graph.record_local_connection_reads(&manifest, &step_needs);

    let step_assets = &graph.steps["use_view"];
    assert!(step_assets.reads.contains("data/up.sqlite"));
    assert_eq!(
        step_assets.declared_kind.get("data/up.sqlite"),
        Some(&crate::asset_kind::AssetKind::File)
    );

    // A step that already produces the local database file must not gain a spurious read edge.
    let mut graph_writer = AssetGraph::build(&manifest, dir.path());
    graph_writer
        .steps
        .get_mut("use_view")
        .unwrap()
        .produces
        .insert("data/up.sqlite".to_string());
    graph_writer.record_local_connection_reads(&manifest, &step_needs);
    assert!(
        !graph_writer.steps["use_view"]
            .reads
            .contains("data/up.sqlite")
    );

    // `would_run` (with `step_needs: None`) plans per-step connection needs and hashes
    // local SQLite files behind stored views when deciding freshness.
    let db_dir = tempfile::tempdir().unwrap();
    setup_project(
        db_dir.path(),
        "name: t\ndb: local.duckdb\nconnections:\n  up:\n    type: sqlite\n    \
         path: data/up.sqlite\n\
         steps:\n  - name: use_view\n    sql: use_view.sql\n",
        &[
            ("use_view.sql", "SELECT * FROM v;"),
            ("data/up.sqlite", "v1"),
        ],
    );
    let up_duck = db_dir.path().join("up.duckdb");
    let conn = crate::scratch_duckdb::open(&db_dir.path().join("local.duckdb")).unwrap();
    conn.execute_batch(&format!(
        "ATTACH '{}' AS up; CREATE TABLE up.t AS SELECT 1 AS n;\n\
         CREATE VIEW v AS SELECT * FROM up.t;",
        up_duck.display()
    ))
    .unwrap();
    drop(conn);

    let m = Manifest::load(db_dir.path()).unwrap();
    let backend = crate::state::DuckDbStateBackend::for_protocol(&m, db_dir.path()).unwrap();
    backend.init().unwrap();
    let built = AssetGraph::build_with_sql(&m, db_dir.path(), None);
    let descriptors = connection_descriptors(&m, db_dir.path(), None);
    let mut needs = crate::connection::Needs::none();
    needs.insert("up");
    let mut step_needs_map = HashMap::new();
    step_needs_map.insert("use_view".to_string(), needs.clone());
    let enriched = built.graph.with_local_connection_reads(&m, &step_needs_map);
    let sql_hash = sql_config_hash_with_needs(
        &m,
        &m.top_level_steps()[0],
        b"SELECT * FROM v;",
        enriched.steps.get("use_view"),
        &descriptors,
        Some(&needs),
    );
    let all_produced = all_produced_assets(&enriched);
    let artifact_hash = produced_artifact_hash(
        &m.top_level_steps()[0],
        db_dir.path(),
        &enriched,
        &all_produced,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    backend
        .record_step(
            "use_view",
            crate::state::RanWith {
                sql_hash: &sql_hash,
                artifact_hash: &artifact_hash,
                pack_hash: "",
                param_hash: "",
                remote_state: "",
                input_hash: "",
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();
    drop(backend);

    // Unchanged: `would_run` sees `use_view` as fresh.
    let w1 = would_run(&m, db_dir.path(), &built.graph).unwrap();
    assert!(!w1.stale.contains("use_view"), "{:?}", w1.stale);

    // Mutate `data/up.sqlite`: `would_run` sees `use_view` as stale.
    std::fs::write(db_dir.path().join("data/up.sqlite"), "v2").unwrap();
    let w2 = would_run(&m, db_dir.path(), &built.graph).unwrap();
    assert!(w2.stale.contains("use_view"), "{:?}", w2.stale);

    // When `on_init` replaces view `v` created by a fresh skipped step `mk_view` (`up` ->
    // `other`), `would_run` reconciles `use_view` to `other` and marks it stale even without
    // editing `use_view.sql` (pinning the fixed-point convergence loop).
    let swap_dir = tempfile::tempdir().unwrap();
    setup_project(
        swap_dir.path(),
        "name: swap\ndb: local.duckdb\nconnections:\n  up:\n    type: sqlite\n    \
         path: data/up.sqlite\n  other:\n    type: sqlite\n    path: data/other.sqlite\n\
         hooks:\n  on_init:\n    name: swap_v\n    sql: swap_v.sql\n\
         steps:\n  - name: mk_view\n    sql: mk_view.sql\n  \
         - name: use_view\n    sql: use_view.sql\n",
        &[
            (
                "swap_v.sql",
                "CREATE OR REPLACE VIEW v AS SELECT * FROM other.t;",
            ),
            (
                "mk_view.sql",
                "CREATE OR REPLACE VIEW v AS SELECT * FROM up.t;",
            ),
            ("use_view.sql", "SELECT * FROM v;"),
            ("data/up.sqlite", "v1"),
            ("data/other.sqlite", "v1"),
        ],
    );
    let m_swap = Manifest::load(swap_dir.path()).unwrap();
    let backend_swap =
        crate::state::DuckDbStateBackend::for_protocol(&m_swap, swap_dir.path()).unwrap();
    backend_swap.init().unwrap();
    let built_swap = AssetGraph::build_with_sql(&m_swap, swap_dir.path(), None);
    let desc_swap = connection_descriptors(&m_swap, swap_dir.path(), None);
    let mut needs_up = crate::connection::Needs::none();
    needs_up.insert("up");
    let map_up = HashMap::from([
        ("mk_view".to_string(), needs_up.clone()),
        ("use_view".to_string(), needs_up.clone()),
    ]);
    let enriched_up = built_swap
        .graph
        .with_local_connection_reads(&m_swap, &map_up);
    let all_prod_up = all_produced_assets(&enriched_up);
    for (step, sql_bytes) in [
        (
            &m_swap.top_level_steps()[0],
            b"CREATE OR REPLACE VIEW v AS SELECT * FROM up.t;".as_slice(),
        ),
        (&m_swap.top_level_steps()[1], b"SELECT * FROM v;".as_slice()),
    ] {
        let sh = sql_config_hash_with_needs(
            &m_swap,
            step,
            sql_bytes,
            enriched_up.steps.get(&step.name),
            &desc_swap,
            Some(&needs_up),
        );
        let ah = produced_artifact_hash(
            step,
            swap_dir.path(),
            &enriched_up,
            &all_prod_up,
            Unreadable::WithholdsTheHash,
        )
        .unwrap();
        backend_swap
            .record_step(
                &step.name,
                crate::state::RanWith {
                    sql_hash: &sh,
                    artifact_hash: &ah,
                    pack_hash: "",
                    param_hash: "",
                    remote_state: "",
                    input_hash: "",
                },
                crate::state::StepStatus::Success,
            )
            .unwrap();
    }
    drop(backend_swap);

    let w_swap = would_run(&m_swap, swap_dir.path(), &built_swap.graph).unwrap();
    assert!(!w_swap.stale.contains("mk_view"), "{:?}", w_swap.stale);
    assert!(w_swap.stale.contains("use_view"), "{:?}", w_swap.stale);

    // A stored view over a remote connection (`pg`) makes `would_run` mark `use_view` stale
    // via `step_needs` even when the recorded `sql_hash` equals the plain SQL bytes hash.
    let remote_dir = tempfile::tempdir().unwrap();
    setup_project(
        remote_dir.path(),
        "name: remote_view\ndb: local.duckdb\nconnections:\n  pg:\n    type: postgres\n    \
         host: db.internal\n\
         steps:\n  - name: use_view\n    sql: use_view.sql\n",
        &[("use_view.sql", "SELECT * FROM v;")],
    );
    let pg_duck = remote_dir.path().join("pg.duckdb");
    let conn_r = crate::scratch_duckdb::open(&remote_dir.path().join("local.duckdb")).unwrap();
    conn_r
        .execute_batch(&format!(
            "ATTACH '{}' AS pg; CREATE TABLE pg.t AS SELECT 1 AS n;\n\
             CREATE VIEW v AS SELECT * FROM pg.t;",
            pg_duck.display()
        ))
        .unwrap();
    drop(conn_r);

    let m_remote = Manifest::load(remote_dir.path()).unwrap();
    let backend_r =
        crate::state::DuckDbStateBackend::for_protocol(&m_remote, remote_dir.path()).unwrap();
    backend_r.init().unwrap();
    let built_r = AssetGraph::build_with_sql(&m_remote, remote_dir.path(), None);
    let all_prod_r = all_produced_assets(&built_r.graph);
    let plain_hash = crate::state::content_hash(b"SELECT * FROM v;");
    let ah_r = produced_artifact_hash(
        &m_remote.top_level_steps()[0],
        remote_dir.path(),
        &built_r.graph,
        &all_prod_r,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    backend_r
        .record_step(
            "use_view",
            crate::state::RanWith {
                sql_hash: &plain_hash,
                artifact_hash: &ah_r,
                pack_hash: "",
                param_hash: "",
                remote_state: "",
                input_hash: "",
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();
    drop(backend_r);

    let w_remote = would_run(&m_remote, remote_dir.path(), &built_r.graph).unwrap();
    assert!(w_remote.stale.contains("use_view"), "{:?}", w_remote.stale);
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

// `preflight_assets` refuses unknown `--read-only` names and applies valid `--read-only`
// overrides before checking staleness so a step whose connection mode changes makes its
// downstream asset-pack step due.
#[test]
fn preflight_assets_applies_and_validates_read_only_overrides() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: ro_preflight\ndb: local.duckdb\n\
         packs:\n  clip-vit-b32:\n    rev: \"2024-10\"\n    \
         sha256: \"bd47c04fd099228725cc6de90e40f0a1a9e574cd1917f98eb6181eb19fa1ae02\"\n\
         connections:\n  up:\n    type: sqlite\n    \
         path: data/up.sqlite\n    read_only: false\n\
         steps:\n  - name: load\n    sql: load.sql\n  \
         - name: embed\n    op: image_embed@1\n    with:\n      input: staged\n      \
         output: embedded\n      column: path\n",
        &[
            ("load.sql", "CREATE TABLE staged AS SELECT * FROM up.t;\n"),
            ("data/up.sqlite", "v1"),
        ],
    );

    // Unknown connection name is refused identically to `arc run --read-only`.
    let err = preflight_assets(dir.path(), false, &[], None, &["nope".to_string()]).unwrap_err();
    assert!(
        err.to_string().contains("--read-only 'nope'"),
        "expected unknown --read-only refusal, got: {err}"
    );

    // Record both steps as fresh under the manifest's `read_only: false`.
    let m = Manifest::load(dir.path()).unwrap();
    let backend = crate::state::DuckDbStateBackend::for_protocol(&m, dir.path()).unwrap();
    backend.init().unwrap();
    let built = AssetGraph::build_with_sql(&m, dir.path(), None);
    let descriptors = connection_descriptors(&m, dir.path(), None);
    let mut needs_up = crate::connection::Needs::none();
    needs_up.insert("up");
    let step_needs = HashMap::from([("load".to_string(), needs_up.clone())]);
    let enriched = built.graph.with_local_connection_reads(&m, &step_needs);
    let all_produced = all_produced_assets(&enriched);
    let load_step = &m.top_level_steps()[0];
    let embed_step = &m.top_level_steps()[1];
    let load_sql_hash = sql_config_hash_with_needs(
        &m,
        load_step,
        b"CREATE TABLE staged AS SELECT * FROM up.t;\n",
        enriched.steps.get("load"),
        &descriptors,
        Some(&needs_up),
    );
    let load_art_hash = produced_artifact_hash(
        load_step,
        dir.path(),
        &enriched,
        &all_produced,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    backend
        .record_step(
            "load",
            crate::state::RanWith {
                sql_hash: &load_sql_hash,
                artifact_hash: &load_art_hash,
                pack_hash: "",
                param_hash: "",
                remote_state: "",
                input_hash: "",
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();
    let embed_cfg_hash = op_config_hash(embed_step, dir.path()).unwrap();
    let embed_art_hash = produced_artifact_hash(
        embed_step,
        dir.path(),
        &enriched,
        &all_produced,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    let embed_pack_hash =
        "clip-vit-b32@bd47c04fd099228725cc6de90e40f0a1a9e574cd1917f98eb6181eb19fa1ae02";
    backend
        .record_step(
            "embed",
            crate::state::RanWith {
                sql_hash: &embed_cfg_hash,
                artifact_hash: &embed_art_hash,
                pack_hash: embed_pack_hash,
                param_hash: "",
                remote_state: "",
                input_hash: "",
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();
    drop(backend);

    let count_packs = |r: &crate::local_assets::run_plan::PreflightReport| {
        r.satisfied.len()
            + r.auto_download.len()
            + r.confirm_required.len()
            + r.corrupt.len()
            + r.unknown_pins.len()
    };

    // Without `--read-only`, both steps are fresh so preflight reports zero needed packs.
    let clean = preflight_assets(dir.path(), false, &[], None, &[]).unwrap();
    assert_eq!(count_packs(&clean), 0, "{clean:?}");

    // With `--read-only up`, `load`'s descriptor changes -> `load` and `embed` go stale
    // -> preflight reports `clip-vit-b32`.
    let ro = preflight_assets(dir.path(), false, &[], None, &["up".to_string()]).unwrap();
    assert_eq!(count_packs(&ro), 1, "{ro:?}");
}

// Re-running graph validations on the reconciled asset graph catches step-order violations,
// case collisions, and publish-before-error-check violations on local SQLite connections
// discovered only through a stored view.
#[test]
fn reconciled_local_connection_reads_enforce_order_case_collisions_and_publish_before_check() {
    let seed_view = |dir: &Path| {
        let up_duck = dir.join("up.duckdb");
        let conn = crate::scratch_duckdb::open(&dir.join("local.duckdb")).unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS up; CREATE TABLE up.t AS SELECT 1 AS n;\n\
             CREATE VIEW a AS SELECT * FROM up.t;",
            up_duck.display()
        ))
        .unwrap();
    };

    // 1) Step ordering: `use_view` reads `data/up.sqlite` via stored view `a` before `make_up` produces it.
    let order_dir = tempfile::tempdir().unwrap();
    setup_project(
        order_dir.path(),
        "name: order_view\ndb: local.duckdb\nconnections:\n  up:\n    type: sqlite\n    \
         path: data/up.sqlite\n\
         steps:\n  - name: use_view\n    sql: use_view.sql\n  \
         - name: make_up\n    command: echo make\n    produces: [data/up.sqlite]\n",
        &[("use_view.sql", "SELECT * FROM a;"), ("data/up.sqlite", "")],
    );
    seed_view(order_dir.path());
    let engine = MockEngine::new();
    let err = run(order_dir.path(), &engine, &MockStateBackend::new(), false).unwrap_err();
    assert!(
        err.to_string().contains("use_view") && err.to_string().contains("make_up"),
        "expected step-order refusal on reconciled local-connection read, got: {err}"
    );
    assert_eq!(sql_runs(&engine), 0, "{:?}", engine.calls.borrow());

    // 2) Case collision: `depends_on: [DATA/UP.sqlite]` collides with `data/up.sqlite` from stored view `a`.
    let case_dir = tempfile::tempdir().unwrap();
    setup_project(
        case_dir.path(),
        "name: case_view\ndb: local.duckdb\nconnections:\n  up:\n    type: sqlite\n    \
         path: data/up.sqlite\n\
         steps:\n  - name: use_view\n    sql: use_view.sql\n    depends_on: [DATA/UP.sqlite]\n",
        &[("use_view.sql", "SELECT * FROM a;"), ("data/up.sqlite", "")],
    );
    seed_view(case_dir.path());
    let engine2 = MockEngine::new();
    let err2 = run(case_dir.path(), &engine2, &MockStateBackend::new(), false).unwrap_err();
    assert!(
        err2.to_string().to_ascii_lowercase().contains("case"),
        "expected case-collision refusal on reconciled local-connection read, got: {err2}"
    );
    assert_eq!(sql_runs(&engine2), 0, "{:?}", engine2.calls.borrow());

    // 3) Publish before error check: remote-producing SQL step reads `data/up.sqlite` via `a`
    // before an error check reading `data/up.sqlite`.
    let pub_dir = tempfile::tempdir().unwrap();
    setup_project(
        pub_dir.path(),
        "name: pub_view\ndb: local.duckdb\nconnections:\n  up:\n    type: sqlite\n    \
         path: data/up.sqlite\n\
         steps:\n  - name: pub_step\n    sql: pub_step.sql\n    produces: [s3://bucket/out.parquet]\n  \
         - name: chk\n    check: chk.sql\n    risk: stale source\n    depends_on: [data/up.sqlite]\n",
        &[
            ("pub_step.sql", "SELECT * FROM a;"),
            ("chk.sql", "SELECT 1;"),
            ("data/up.sqlite", ""),
        ],
    );
    seed_view(pub_dir.path());
    let engine3 = MockEngine::new();
    let err3 = run(pub_dir.path(), &engine3, &MockStateBackend::new(), false).unwrap_err();
    assert!(
        err3.to_string()
            .contains("publishes before the error check"),
        "expected publish-before-error-check refusal on reconciled graph, got: {err3}"
    );
    assert_eq!(sql_runs(&engine3), 0, "{:?}", engine3.calls.borrow());
}

// Multi-pass connection reconciliation caches command preconditions and remote freshness
// probes so each executes at most once per step per run even when `on_init` forces a
// second staleness pass.
#[test]
fn multi_pass_connection_reconciliation_caches_preconditions_and_remote_freshness() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let head_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_thread = Arc::clone(&head_hits);
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(false).unwrap();
        // Accept up to 2 connections in case caching ever regresses, with a short timeout
        // on the second so the test finishes immediately when cached at 1.
        for i in 0..2 {
            if i == 1 {
                let _ = listener.set_nonblocking(true);
                std::thread::sleep(Duration::from_millis(50));
            }
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            hits_for_thread.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 4\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let url = format!("http://{addr}/data.csv");
    setup_project(
        dir.path(),
        &format!(
            "name: cache_passes\ndb: local.duckdb\nconnections:\n  up:\n    type: sqlite\n    \
             path: data/up.sqlite\n  other:\n    type: sqlite\n    path: data/other.sqlite\n\
             hooks:\n  on_init:\n    name: swap_v\n    sql: swap_v.sql\n\
             steps:\n  - name: mk_view\n    sql: mk_view.sql\n  \
             - name: use_view\n    sql: use_view.sql\n  \
             - name: gate\n    command: echo gate\n    preconditions:\n      \
               - command: \"echo hit >> prec_hits.txt\"\n  \
             - name: remote_step\n    sql: remote_step.sql\n    depends_on: [\"{url}\"]\n"
        ),
        &[
            ("swap_v.sql", "CREATE VIEW v (x) AS SELECT * FROM b;"),
            ("mk_view.sql", "CREATE VIEW v AS SELECT * FROM a;"),
            ("use_view.sql", "SELECT * FROM customers;"),
            ("remote_step.sql", "SELECT 1;"),
            ("data/up.sqlite", "v1"),
            ("data/other.sqlite", "v1"),
        ],
    );
    {
        let up_duck = dir.path().join("up.duckdb");
        let other_duck = dir.path().join("other.duckdb");
        let conn = crate::scratch_duckdb::open(&dir.path().join("local.duckdb")).unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS up; CREATE TABLE up.t AS SELECT 1 AS n;\n\
             ATTACH '{}' AS other; CREATE TABLE other.t AS SELECT 2 AS n;\n\
             CREATE VIEW a AS SELECT * FROM up.t;\n\
             CREATE VIEW b AS SELECT * FROM other.t;\n\
             CREATE VIEW v AS SELECT * FROM a;\n\
             CREATE VIEW customers AS SELECT * FROM v;",
            up_duck.display(),
            other_duck.display()
        ))
        .unwrap();
    }

    let m = Manifest::load(dir.path()).unwrap();
    let built = AssetGraph::build_with_sql(&m, dir.path(), None);
    let desc = connection_descriptors(&m, dir.path(), None);
    let mut needs_up = crate::connection::Needs::none();
    needs_up.insert("up");
    let map_up = HashMap::from([
        ("mk_view".to_string(), needs_up.clone()),
        ("use_view".to_string(), needs_up.clone()),
    ]);
    let enriched = built.graph.with_local_connection_reads(&m, &map_up);
    let all_prod = all_produced_assets(&enriched);
    let state = MockStateBackend::new();

    for (idx, bytes) in [
        (0usize, b"CREATE VIEW v AS SELECT * FROM a;".as_slice()),
        (1usize, b"SELECT * FROM customers;".as_slice()),
    ] {
        let step = &m.top_level_steps()[idx];
        let sh = sql_config_hash_with_needs(
            &m,
            step,
            bytes,
            enriched.steps.get(&step.name),
            &desc,
            Some(&needs_up),
        );
        let ah = produced_artifact_hash(
            step,
            dir.path(),
            &enriched,
            &all_prod,
            Unreadable::WithholdsTheHash,
        )
        .unwrap();
        state
            .record_step(
                &step.name,
                crate::state::RanWith {
                    sql_hash: &sh,
                    artifact_hash: &ah,
                    ..Default::default()
                },
                crate::state::StepStatus::Success,
            )
            .unwrap();
    }
    let gate_step = &m.top_level_steps()[2];
    let gate_sh = command_config_hash(gate_step);
    let gate_ah = produced_artifact_hash(
        gate_step,
        dir.path(),
        &enriched,
        &all_prod,
        Unreadable::LeavesTheNameOut,
    )
    .unwrap();
    state
        .record_step(
            "gate",
            crate::state::RanWith {
                sql_hash: &gate_sh,
                artifact_hash: &gate_ah,
                ..Default::default()
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();

    let remote_step = &m.top_level_steps()[3];
    let remote_sh = sql_config_hash_with_needs(
        &m,
        remote_step,
        b"SELECT 1;",
        enriched.steps.get("remote_step"),
        &desc,
        None,
    );
    let remote_ah = produced_artifact_hash(
        remote_step,
        dir.path(),
        &enriched,
        &all_prod,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    let remote_state =
        crate::remote_freshness::encode_remote_state(&std::collections::BTreeMap::from([(
            url.clone(),
            crate::remote_freshness::RemoteValidator {
                etag: Some("\"v1\"".to_string()),
                last_modified: None,
            },
        )]));
    state
        .record_step(
            "remote_step",
            crate::state::RanWith {
                sql_hash: &remote_sh,
                artifact_hash: &remote_ah,
                remote_state: &remote_state,
                ..Default::default()
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();

    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    let _ = server.join();

    let prec_hits = fs::read_to_string(dir.path().join("prec_hits.txt")).unwrap();
    assert_eq!(
        prec_hits.lines().count(),
        1,
        "command precondition must evaluate once across multi-pass reconciliation, got:\n{prec_hits}"
    );
    assert_eq!(
        head_hits.load(Ordering::SeqCst),
        1,
        "remote freshness probe must execute once across multi-pass reconciliation"
    );
}

// Generated SQL files and provisionally skipped upstream view definitions record and
// re-check live runtime connection needs so subsequent runs hash the right connections
// and local database files.
#[test]
fn generated_sql_step_and_provisionally_skipped_view_record_and_detect_live_needs() {
    // 1) Generated SQL file: does not exist at startup; step 1 generates `s2.sql` reading
    // local SQLite connection `local_crm`. Step 2 records `sql_hash` + `artifact_hash` with it.
    let gen_dir = tempfile::tempdir().unwrap();
    let gen_sql_path = gen_dir.path().join("s2.sql");
    setup_project(
        gen_dir.path(),
        "name: gen_sql\nconnections:\n  local_crm:\n    type: sqlite\n    \
         path: data/local_crm.sqlite\n\
         steps:\n  - name: make_sql\n    command: echo make\n    preconditions:\n      \
           - command: \"test -f s2.sql\"\n  \
         - name: use_gen\n    sql: s2.sql\n",
        &[("data/local_crm.sqlite", "v1")],
    );
    let gen_sql_body = "CREATE TABLE crm_customers AS SELECT * FROM local_crm.public.customers;";
    let gen_engine = MockEngine::new();
    let path_for_gen = gen_sql_path.clone();
    *gen_engine.on_command.borrow_mut() = Some(Box::new(move |_| {
        fs::write(&path_for_gen, gen_sql_body).unwrap();
    }));
    let gen_state = MockStateBackend::new();
    run(gen_dir.path(), &gen_engine, &gen_state, false).unwrap();

    // Recorded hashes must match `local_crm`'s descriptor and file so run 2 skips `use_gen`.
    let m_gen = Manifest::load(gen_dir.path()).unwrap();
    let built_gen = AssetGraph::build_with_sql(&m_gen, gen_dir.path(), None);
    let desc_gen = connection_descriptors(&m_gen, gen_dir.path(), None);
    let mut needs_crm = crate::connection::Needs::none();
    needs_crm.insert("local_crm");
    let expected_gen_sql_hash = sql_config_hash_with_needs(
        &m_gen,
        &m_gen.top_level_steps()[1],
        gen_sql_body.as_bytes(),
        built_gen.graph.steps.get("use_gen"),
        &desc_gen,
        Some(&needs_crm),
    );
    let all_prod_gen = all_produced_assets(&built_gen.graph);
    let expected_gen_art_hash = produced_artifact_hash(
        &m_gen.top_level_steps()[1],
        gen_dir.path(),
        &built_gen.graph,
        &all_prod_gen,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    let rec_gen = gen_state.get_step_state("use_gen").unwrap().unwrap();
    assert_eq!(rec_gen.sql_hash, expected_gen_sql_hash);
    assert_eq!(rec_gen.artifact_hash, expected_gen_art_hash);

    // Second run with unchanged `data/local_crm.sqlite` skips `use_gen` cleanly.
    let gen_engine2 = MockEngine::new();
    run(gen_dir.path(), &gen_engine2, &gen_state, false).unwrap();
    assert_eq!(
        sql_runs(&gen_engine2),
        0,
        "unchanged generated SQL step must skip on second run"
    );

    // Mid-run rewrite from a connection-using SQL file to pure local SQL (`Needs::none()`)
    // clears `local_crm` from the recorded `sql_hash` so the next run skips cleanly too.
    let rewrite_dir = tempfile::tempdir().unwrap();
    let rewrite_sql_path = rewrite_dir.path().join("s2.sql");
    let rewrite_done_path = rewrite_dir.path().join("rewritten.flag");
    setup_project(
        rewrite_dir.path(),
        "name: rewrite_to_local\nconnections:\n  local_crm:\n    type: sqlite\n    \
         path: data/local_crm.sqlite\n\
         steps:\n  - name: rewrite\n    command: echo rewrite\n    preconditions:\n      \
           - command: \"test -f rewritten.flag\"\n  \
         - name: use_gen\n    sql: s2.sql\n",
        &[("s2.sql", gen_sql_body), ("data/local_crm.sqlite", "v1")],
    );
    let rw_engine = MockEngine::new();
    let path_for_rw = rewrite_sql_path.clone();
    let flag_for_rw = rewrite_done_path.clone();
    *rw_engine.on_command.borrow_mut() = Some(Box::new(move |_| {
        fs::write(&path_for_rw, "SELECT 1;").unwrap();
        fs::write(&flag_for_rw, "ok").unwrap();
    }));
    let rw_state = MockStateBackend::new();
    run(rewrite_dir.path(), &rw_engine, &rw_state, false).unwrap();
    assert_eq!(
        rw_state
            .get_step_state("use_gen")
            .unwrap()
            .unwrap()
            .sql_hash,
        crate::state::content_hash(b"SELECT 1;"),
        "step rewritten mid-run to pure local SQL must record plain content hash without local_crm"
    );
    let rw_engine2 = MockEngine::new();
    run(rewrite_dir.path(), &rw_engine2, &rw_state, false).unwrap();
    assert_eq!(
        sql_runs(&rw_engine2),
        0,
        "step rewritten to pure local SQL must skip on unchanged next run"
    );

    // Explicit `depends_on:` on a local connection file (even with `./` spelling) is
    // preserved by `with_step_local_connection_reads` when SQL needs drop that connection.
    let dep_dir = tempfile::tempdir().unwrap();
    setup_project(
        dep_dir.path(),
        "name: explicit_dep\nconnections:\n  local_crm:\n    type: sqlite\n    \
         path: ./data/local_crm.sqlite\n\
         steps:\n  - name: s\n    sql: s.sql\n    depends_on: [./data/local_crm.sqlite]\n",
        &[("s.sql", gen_sql_body), ("data/local_crm.sqlite", "v1")],
    );
    let m_dep = Manifest::load(dep_dir.path()).unwrap();
    let g_dep = AssetGraph::build(&m_dep, dep_dir.path());
    let updated_dep =
        g_dep.with_step_local_connection_reads(&m_dep, "s", &crate::connection::Needs::none());
    assert!(
        updated_dep.steps["s"]
            .reads
            .contains("./data/local_crm.sqlite"),
        "explicit depends_on must be kept: {:?}",
        updated_dep.steps["s"].reads
    );

    // Two connections sharing one local SQLite file (`crm_ro`, `crm_rw`): selecting only
    // `crm_ro` in `with_step_local_connection_reads` must keep the shared file in `reads`.
    let shared_dir = tempfile::tempdir().unwrap();
    setup_project(
        shared_dir.path(),
        "name: shared_local\nconnections:\n  crm_ro:\n    type: sqlite\n    \
         path: data/crm.sqlite\n    read_only: true\n  crm_rw:\n    type: sqlite\n    \
         path: data/crm.sqlite\n    read_only: false\n\
         steps:\n  - name: s\n    sql: s.sql\n",
        &[("s.sql", "SELECT 1;"), ("data/crm.sqlite", "v1")],
    );
    let m_shared = Manifest::load(shared_dir.path()).unwrap();
    let g_shared = AssetGraph::build(&m_shared, shared_dir.path());
    let mut needs_ro = crate::connection::Needs::none();
    needs_ro.insert("crm_ro");
    let updated_shared = g_shared.with_step_local_connection_reads(&m_shared, "s", &needs_ro);
    assert!(
        updated_shared.steps["s"].reads.contains("data/crm.sqlite"),
        "shared local file must be preserved when one alias is used: {:?}",
        updated_shared.steps["s"].reads
    );

    // Deleting a planned-fresh SQL step's file mid-run on a Protocol with connections
    // must still record the step failure in the run contract and stream.
    let del_dir = tempfile::tempdir().unwrap();
    let del_sql_path = del_dir.path().join("fresh.sql");
    setup_project(
        del_dir.path(),
        "name: del_fresh\nconnections:\n  up:\n    type: sqlite\n    path: data/up.sqlite\n\
         steps:\n  - name: rm_step\n    command: echo rm\n  \
         - name: fresh_step\n    sql: fresh.sql\n",
        &[("fresh.sql", "SELECT 1;"), ("data/up.sqlite", "v1")],
    );
    let m_del = Manifest::load(del_dir.path()).unwrap();
    let g_del = AssetGraph::build(&m_del, del_dir.path());
    let all_prod_del = all_produced_assets(&g_del);
    let del_state = MockStateBackend::new();
    let fresh_step = &m_del.top_level_steps()[1];
    let fresh_sh = crate::state::content_hash(b"SELECT 1;");
    let fresh_ah = produced_artifact_hash(
        fresh_step,
        del_dir.path(),
        &g_del,
        &all_prod_del,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    del_state
        .record_step(
            "fresh_step",
            crate::state::RanWith {
                sql_hash: &fresh_sh,
                artifact_hash: &fresh_ah,
                ..Default::default()
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();
    let del_engine = MockEngine::new();
    let path_for_del = del_sql_path.clone();
    *del_engine.on_command.borrow_mut() = Some(Box::new(move |_| {
        let _ = fs::remove_file(&path_for_del);
    }));
    let del_err = run(del_dir.path(), &del_engine, &del_state, false).unwrap_err();
    assert!(
        matches!(del_err, Error::SqlFileNotFound { ref step, .. } if step == "fresh_step"),
        "expected SqlFileNotFound for fresh_step, got: {del_err:?}"
    );
    let del_contract = only_contract(del_dir.path());
    let recorded_fresh = del_contract
        .steps
        .iter()
        .find(|s| s.name == "fresh_step")
        .expect("fresh_step recorded in run contract");
    assert_eq!(recorded_fresh.status.state, "failed");

    // 2) Provisionally skipped `mk_view` leaves `on_init`'s replacement (`v -> b -> other.t`)
    // active at runtime: `use_view` must NOT skip as planned under `up`, must attach
    // `other`, must record `other`'s sql_hash + `data/other.sqlite`'s artifact_hash, AND
    // must propagate runtime staleness so downstream `down_step` (reading `labels`) also reruns.
    let prov_dir = tempfile::tempdir().unwrap();
    let use_view_sql =
        "CREATE OR REPLACE TABLE labels AS SELECT x, getenv('ARC_PARAM_OTHER') AS tag FROM base;";
    let down_step_sql = "CREATE OR REPLACE TABLE after AS SELECT * FROM labels;";
    setup_project(
        prov_dir.path(),
        "name: prov_skip\ndb: local.duckdb\nconnections:\n  up:\n    type: sqlite\n    \
         path: data/up.sqlite\n  other:\n    type: sqlite\n    path: data/other.sqlite\n\
         hooks:\n  on_init:\n    name: swap_v\n    sql: swap_v.sql\n\
         steps:\n  - name: emit\n    command: echo emit\n    produces: [flag.txt]\n  \
         - name: mk_view\n    sql: mk_view.sql\n    depends_on: [flag.txt]\n  \
         - name: use_view\n    sql: use_view.sql\n  \
         - name: down_step\n    sql: down_step.sql\n",
        &[
            ("swap_v.sql", "CREATE VIEW v (x) AS SELECT * FROM b;"),
            ("mk_view.sql", "CREATE VIEW v AS SELECT * FROM a;"),
            ("use_view.sql", use_view_sql),
            ("down_step.sql", down_step_sql),
            ("flag.txt", "same"),
            ("data/up.sqlite", "up_v1"),
            ("data/other.sqlite", "other_v1"),
        ],
    );
    {
        let up_duck = prov_dir.path().join("up.duckdb");
        let other_duck = prov_dir.path().join("other.duckdb");
        let conn = crate::scratch_duckdb::open(&prov_dir.path().join("local.duckdb")).unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS up; CREATE TABLE up.t AS SELECT 1 AS n;\n\
             ATTACH '{}' AS other; CREATE TABLE other.t AS SELECT 2 AS n;\n\
             CREATE VIEW a AS SELECT * FROM up.t;\n\
             CREATE VIEW b AS SELECT * FROM other.t;\n\
             CREATE VIEW v AS SELECT * FROM a;\n\
             CREATE VIEW base AS SELECT * FROM v;",
            up_duck.display(),
            other_duck.display()
        ))
        .unwrap();
    }
    let m_prov = Manifest::load(prov_dir.path()).unwrap();
    let built_prov = AssetGraph::build_with_sql(&m_prov, prov_dir.path(), None);
    let desc_prov = connection_descriptors(&m_prov, prov_dir.path(), None);
    let mut needs_up = crate::connection::Needs::none();
    needs_up.insert("up");
    let mut needs_other = crate::connection::Needs::none();
    needs_other.insert("other");
    let map_up = HashMap::from([
        ("mk_view".to_string(), needs_up.clone()),
        ("use_view".to_string(), needs_up.clone()),
    ]);
    let enriched_up = built_prov
        .graph
        .with_local_connection_reads(&m_prov, &map_up);
    let all_prod_prov = all_produced_assets(&enriched_up);
    let prov_state = MockStateBackend::new();

    // Seed `emit`, `mk_view` (recording `flag.txt` in `input_hash`), `use_view`, and
    // `down_step` (reading `labels` produced by `use_view`) as fresh under `up`.
    let emit_step = &m_prov.top_level_steps()[0];
    let emit_ah = produced_artifact_hash(
        emit_step,
        prov_dir.path(),
        &enriched_up,
        &all_prod_prov,
        Unreadable::LeavesTheNameOut,
    )
    .unwrap();
    prov_state
        .record_step(
            "emit",
            crate::state::RanWith {
                sql_hash: &command_config_hash(emit_step),
                artifact_hash: &emit_ah,
                ..Default::default()
            },
            crate::state::StepStatus::Success,
        )
        .unwrap();

    for (idx, bytes, step_needs_opt) in [
        (
            1usize,
            b"CREATE VIEW v AS SELECT * FROM a;".as_slice(),
            Some(&needs_up),
        ),
        (2usize, use_view_sql.as_bytes(), Some(&needs_up)),
        (3usize, down_step_sql.as_bytes(), None),
    ] {
        let step = &m_prov.top_level_steps()[idx];
        let sh = sql_config_hash_with_needs(
            &m_prov,
            step,
            bytes,
            enriched_up.steps.get(&step.name),
            &desc_prov,
            step_needs_opt,
        );
        let ah = produced_artifact_hash(
            step,
            prov_dir.path(),
            &enriched_up,
            &all_prod_prov,
            Unreadable::WithholdsTheHash,
        )
        .unwrap();
        let ih = upstream_inputs(
            step,
            &m_prov.leaves(),
            prov_dir.path(),
            &prov_state,
            &enriched_up,
            &all_prod_prov,
        )
        .unwrap()
        .map(|u| u.to_row())
        .unwrap_or_default();
        prov_state
            .record_step(
                &step.name,
                crate::state::RanWith {
                    sql_hash: &sh,
                    artifact_hash: &ah,
                    input_hash: &ih,
                    ..Default::default()
                },
                crate::state::StepStatus::Success,
            )
            .unwrap();
    }

    let prov_engine = MockEngine::new();
    run(prov_dir.path(), &prov_engine, &prov_state, false).unwrap();

    // `on_init` ran, `mk_view` skipped via `upstream_unchanged`, `use_view` ran with
    // `other`, AND downstream `down_step` ran via runtime staleness propagation!
    let calls = prov_engine.calls.borrow();
    let sql_calls: Vec<(&str, Option<&str>)> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql {
                sql_content,
                prelude,
                ..
            } => Some((sql_content.as_str(), prelude.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(
        sql_calls.len(),
        3,
        "expected on_init + use_view + down_step: {sql_calls:?}"
    );
    let use_prelude = sql_calls[1]
        .1
        .expect("use_view must attach on_init's `other` connection");
    assert!(use_prelude.contains("AS \"other\""), "{use_prelude}");
    assert!(!use_prelude.contains("AS \"up\""), "{use_prelude}");
    assert!(
        sql_calls[2].0.contains(down_step_sql),
        "expected downstream step to rerun after live_needs_stale: {:?}",
        sql_calls[2]
    );
    assert_eq!(sql_calls[2].1, None);

    // Verify `use_view` recorded `other`'s sql_hash and `data/other.sqlite`'s artifact_hash.
    let enriched_other =
        built_prov
            .graph
            .with_step_local_connection_reads(&m_prov, "use_view", &needs_other);
    let expected_other_sh = sql_config_hash_with_needs(
        &m_prov,
        &m_prov.top_level_steps()[2],
        use_view_sql.as_bytes(),
        enriched_other.steps.get("use_view"),
        &desc_prov,
        Some(&needs_other),
    );
    let expected_other_ah = produced_artifact_hash(
        &m_prov.top_level_steps()[2],
        prov_dir.path(),
        &enriched_other,
        &all_prod_prov,
        Unreadable::WithholdsTheHash,
    )
    .unwrap();
    let rec_use = prov_state.get_step_state("use_view").unwrap().unwrap();
    assert_eq!(rec_use.sql_hash, expected_other_sh);
    assert_eq!(rec_use.artifact_hash, expected_other_ah);
}

fn spawn_snowflake_oauth_server(
    responses: Vec<(u16, &'static str)>,
) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handle = std::thread::spawn(move || {
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap_or(0);
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut sink = vec![0u8; content_len];
                let _ = reader.read_exact(&mut sink);
            }
            let reason = if status == 200 { "OK" } else { "Bad Request" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), hits, handle)
}

#[test]
fn a_replaced_refresh_token_is_reported_by_secret_updates_and_reused_in_run() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: sf_run\n\
         dotenv: [.env]\n\
         connections:\n\
         \x20 warehouse:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-prod\n\
         \x20   database: ANALYTICS\n\
         \x20   credentials:\n\
         \x20     refresh_token: ARC_TEST_SF_RT\n\
         steps:\n\
         \x20 - name: s1\n\
         \x20   sql: s1.sql\n\
         \x20   connection: warehouse\n\
         \x20 - name: s2\n\
         \x20   sql: s2.sql\n\
         \x20   connection: warehouse\n",
        &[
            ("s1.sql", RECENT_ORDERS),
            ("s2.sql", RECENT_ORDERS),
            (".env", "ARC_TEST_SF_RT=rt_original_12345\n"),
        ],
    );

    let (base, hits, srv) = spawn_snowflake_oauth_server(vec![(
        200,
        r#"{"access_token":"at_run_99999","refresh_token":"rt_rotated_67890","expires_in":600}"#,
    )]);

    let updates_path = dir.path().join("updates.json");
    let empty_assets = tempfile::tempdir().unwrap();
    let fake_driver = dir.path().join("libadbc_driver_snowflake.dylib");
    std::fs::write(&fake_driver, b"fake-driver").unwrap();
    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    let state = MockStateBackend::new();

    // Run offline with a pre-installed Snowflake driver path so the run completes
    // without downloading the driver pack, performs one OAuth exchange before step 1,
    // injects the caller's driver path into each SQL step, and persists the rotated
    // refresh token to `--secret-updates` at mode 0600.
    run_with_request(
        dir.path(),
        &engine,
        &state,
        RunRequest {
            assets: AssetRunOptions {
                no_download: true,
                offline: true,
                ..Default::default()
            },
            overrides: RunOverrides {
                secret_updates: Some(updates_path.clone()),
                ..Default::default()
            },
            snowflake_oauth_base: Some(base.clone()),
            assets_dir: Some(empty_assets.path().to_path_buf()),
            snowflake_driver_path: Some(fake_driver.clone()),
            ..Default::default()
        },
    )
    .expect("offline run with pre-set driver succeeds");
    srv.join().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Both SQL steps ran and received the caller's driver path in connection_env.
    let sql_driver_envs: Vec<Option<String>> = engine
        .calls
        .borrow()
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { connection_env, .. } => Some(
                connection_env
                    .get(crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV)
                    .cloned(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(sql_driver_envs.len(), 2);
    assert!(
        sql_driver_envs
            .iter()
            .all(|v| v.as_deref() == Some(fake_driver.to_string_lossy().as_ref())),
        "expected caller driver path on both SQL steps: {sql_driver_envs:?}"
    );

    // `--secret-updates` wrote the rotated refresh token as JSON at mode 0600.
    let raw = std::fs::read_to_string(&updates_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["ARC_TEST_SF_RT"], "rt_rotated_67890");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&updates_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "mode was {mode:o}");
    }

    // Within a single ConnectionSession, the access token is reused across multiple steps
    // (one HTTP exchange total) and injected into the DuckDB prelude as `AUTH_TYPE 'oauth'`,
    // never exposing the refresh token. Without `--secret-updates`, the variable name is
    // recorded for a terminal warning without exposing the rotated value.
    let (reuse_base, reuse_hits, reuse_srv) = spawn_snowflake_oauth_server(vec![(
        200,
        r#"{"access_token":"at_run_99999","refresh_token":"rt_rotated_terminal_2","expires_in":600}"#,
    )]);
    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv);
    let mut session = ConnectionSession::new_with_updates(
        &manifest,
        dir.path(),
        &dir.path().join("db.duckdb"),
        &resolver,
        None,
        None,
    );
    session.set_snowflake_oauth_base(Some(reuse_base));
    let mut needs = crate::connection::Needs::none();
    needs.insert("warehouse");

    for _ in 0..2 {
        let (eff_manifest, eff_lookup) = session
            .resolve_snowflake_oauth(&manifest, &needs)
            .unwrap()
            .expect("snowflake refresh_token resolved");
        let prelude = crate::connection::prelude_for(
            &eff_manifest,
            &needs,
            dir.path(),
            &eff_lookup,
            &crate::connection::PreludeOptions {
                mode: crate::connection::PreludeMode::Strict,
                force_read_only: false,
                include_install: true,
                statically_linked: std::collections::BTreeSet::new(),
                installed_extensions: None,
            },
        )
        .unwrap();
        let joined = prelude.attach_statements.join("\n");
        assert!(joined.contains("AUTH_TYPE 'oauth'"), "{joined}");
        assert!(joined.contains("TOKEN 'at_run_99999'"), "{joined}");
        assert!(!joined.contains("rt_original_12345"), "{joined}");
        assert!(!joined.contains("rt_rotated_terminal_2"), "{joined}");
    }
    reuse_srv.join().unwrap();
    assert_eq!(reuse_hits.load(Ordering::SeqCst), 1);
    assert!(session.warned_replaced.contains("ARC_TEST_SF_RT"));

    // Terminal warning names only the variable, never the rotated secret value.
    let warn = snowflake_replaced_warning("ARC_TEST_SF_RT");
    assert!(warn.contains("ARC_TEST_SF_RT"), "{warn}");
    assert!(!warn.contains("rt_rotated_terminal_2"), "{warn}");
}

#[test]
fn an_expired_snowflake_sign_in_stops_run_before_step_1() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: sf_expired\n\
         dotenv: [.env]\n\
         connections:\n\
         \x20 warehouse:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-prod\n\
         \x20   credentials:\n\
         \x20     refresh_token: ARC_TEST_SF_RT\n\
         steps:\n\
         \x20 - name: s1\n\
         \x20   sql: s1.sql\n\
         \x20   connection: warehouse\n",
        &[
            ("s1.sql", RECENT_ORDERS),
            (".env", "ARC_TEST_SF_RT=rt_dead_token_12345\n"),
        ],
    );

    let (base, _, srv) = spawn_snowflake_oauth_server(vec![(
        400,
        r#"{"error":"invalid_grant","message":"Refresh token expired"}"#,
    )]);

    let empty_assets = tempfile::tempdir().unwrap();
    let fake_driver = dir.path().join("libadbc_driver_snowflake.dylib");
    std::fs::write(&fake_driver, b"fake-driver").unwrap();
    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    let state = MockStateBackend::new();

    let err = run_with_request(
        dir.path(),
        &engine,
        &state,
        RunRequest {
            assets: AssetRunOptions {
                no_download: true,
                offline: true,
                ..Default::default()
            },
            snowflake_oauth_base: Some(base),
            assets_dir: Some(empty_assets.path().to_path_buf()),
            snowflake_driver_path: Some(fake_driver),
            ..Default::default()
        },
    )
    .unwrap_err();
    srv.join().unwrap();

    let msg = err.to_string();
    assert!(msg.contains("Sign in to 'warehouse' again"), "{msg}");
    assert!(!msg.contains("rt_dead_token_12345"), "{msg}");
    // Refused before step 1: zero SQL steps executed.
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Sql { .. })),
        "no SQL step may run after expired Snowflake sign-in: {:?}",
        engine.calls.borrow()
    );
}

#[test]
fn mid_run_snowflake_token_rotation_updates_run_scrubber_and_stream() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: sf_midrun_scrub\n\
         dotenv: [.env]\n\
         connections:\n\
         \x20 warehouse:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-prod\n\
         \x20   credentials:\n\
         \x20     refresh_token: ARC_TEST_SF_RT\n\
         steps:\n\
         \x20 - name: s1\n\
         \x20   sql: s1.sql\n\
         \x20   connection: warehouse\n",
        &[
            ("s1.sql", RECENT_ORDERS),
            (".env", "ARC_TEST_SF_RT=rt_midrun_initial_11111\n"),
        ],
    );

    // First exchange returns a short-lived token (expires_in: 1s <= REFRESH_LEAD) so the
    // second resolution mid-run forces a fresh exchange with a new access token and
    // newly rotated refresh token.
    let (base, _, srv) = spawn_snowflake_oauth_server(vec![
        (
            200,
            r#"{"access_token":"at_preflight_aaaa1111","refresh_token":"rt_midrun_second_22222","expires_in":1}"#,
        ),
        (
            200,
            r#"{"access_token":"at_midrun_bbbb2222","refresh_token":"rt_midrun_third_33333","expires_in":600}"#,
        ),
    ]);

    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv);
    let mut session = ConnectionSession::new_with_updates(
        &manifest,
        dir.path(),
        &dir.path().join("db.duckdb"),
        &resolver,
        None,
        None,
    );
    session.set_snowflake_oauth_base(Some(base));

    let mut scrubber = crate::secrets::SecretScrubber::new(Vec::new());
    let mut stream = contract::RunStream::create(dir.path(), "midrun_scrub_test")
        .with_scrubber(scrubber.clone());
    let mut saved_scrubber: Option<crate::secrets::SecretScrubber> = None;
    let mut scrubber_out = Some(&mut saved_scrubber);

    let mut needs = crate::connection::Needs::none();
    needs.insert("warehouse");

    // 1. Preflight exchange.
    let _ = session.resolve_snowflake_oauth(&manifest, &needs).unwrap();
    session.sync_scrubber(&mut scrubber, Some(&mut stream), &mut scrubber_out);
    assert!(
        !scrubber
            .scrub("at_preflight_aaaa1111")
            .contains("at_preflight_aaaa1111")
    );
    assert!(
        !scrubber
            .scrub("rt_midrun_second_22222")
            .contains("rt_midrun_second_22222")
    );

    // 2. Mid-run refresh produces a new access token and a third refresh token.
    let _ = session.resolve_snowflake_oauth(&manifest, &needs).unwrap();
    session.sync_scrubber(&mut scrubber, Some(&mut stream), &mut scrubber_out);
    srv.join().unwrap();

    // Run-level scrubber, RunStream, and scrubber_out all scrub the mid-run secrets.
    let leaked = "leak at_midrun_bbbb2222 and rt_midrun_third_33333";
    assert!(!scrubber.scrub(leaked).contains("at_midrun_bbbb2222"));
    assert!(!scrubber.scrub(leaked).contains("rt_midrun_third_33333"));
    let out_scrub = saved_scrubber.expect("scrubber_out updated");
    assert!(!out_scrub.scrub(leaked).contains("at_midrun_bbbb2222"));
    assert!(!out_scrub.scrub(leaked).contains("rt_midrun_third_33333"));

    stream.step(leaked, "failed");
    let stream_text = std::fs::read_to_string(dir.path().join("midrun_scrub_test.jsonl")).unwrap();
    assert!(!stream_text.contains("at_midrun_bbbb2222"), "{stream_text}");
    assert!(
        !stream_text.contains("rt_midrun_third_33333"),
        "{stream_text}"
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn unusable_secret_updates_path_is_refused_before_any_snowflake_exchange() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        r#"name: sf_bad_updates
dotenv: [.env]
connections:
  warehouse:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    credentials:
      refresh_token: SF_RT_BAD_UPDATES
steps:
  - name: pull
    sql: pull.sql
    connection: warehouse
"#,
        &[
            (".env", "SF_RT_BAD_UPDATES=rt_initial_value_999\n"),
            ("pull.sql", RECENT_ORDERS),
        ],
    );

    // Mock server that must NEVER be contacted because validation happens before exchange.
    let (base, hits, _srv) = spawn_snowflake_oauth_server(vec![]);
    let missing_target = dir.path().join("missing/dir/new.json");

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run_with_request(
        dir.path(),
        &engine,
        &state,
        RunRequest {
            overrides: RunOverrides {
                secret_updates: Some(missing_target),
                ..Default::default()
            },
            snowflake_oauth_base: Some(base),
            ..Default::default()
        },
    )
    .expect_err("missing parent dir for --secret-updates must fail before exchange");
    let msg = err.to_string();
    assert!(
        msg.contains("missing/dir/new.json"),
        "error should name the unusable path: {msg}"
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "OAuth token endpoint must not be contacted when --secret-updates is unusable"
    );
}

#[cfg(all(unix, feature = "http-fetch"))]
#[test]
fn generated_sql_naming_snowflake_receives_driver_env_mid_run() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        r#"name: sf_generated_sql
dotenv: [.env]
connections:
  warehouse:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    credentials:
      token: SF_ACCESS_TOK
steps:
  - name: write_sql
    command: "mkdir -p models && printf 'CREATE TABLE pulled AS SELECT * FROM warehouse.public.orders;' > models/pull.sql"
    produces: [models/pull.sql]
  - name: pull
    depends_on: [write_sql]
    sql: models/pull.sql
"#,
        &[(".env", "SF_ACCESS_TOK=tok_midrun_driver_check\n")],
    );

    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv);
    let mut session = ConnectionSession::new_with_updates(
        &manifest,
        dir.path(),
        &dir.path().join("db.duckdb"),
        &resolver,
        None,
        None,
    );
    // Simulate step 1 having not generated `models/pull.sql` yet during planning:
    // `snowflake_driver_path` starts as `None`, then step 1 writes `models/pull.sql`
    // naming `warehouse`, and `for_step_sql` runs with `no_download: true`.
    session.set_asset_options(crate::local_assets::run_plan::AssetRunOptions {
        no_download: true,
        ..Default::default()
    });
    assert!(session.snowflake_driver_path.is_none());

    // Write the generated SQL file mid-run.
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    let sql_path = dir.path().join("models/pull.sql");
    std::fs::write(
        &sql_path,
        "CREATE TABLE pulled AS SELECT * FROM warehouse.public.orders;",
    )
    .unwrap();

    // If the host already has the pinned Snowflake driver pack installed, `for_step_sql`
    // resolves it cleanly with `no_download: true` even when `snowflake_driver_path` was
    // `None` at start. Otherwise, `no_download: true` fails closed with
    // `LocalAssetDownloadRefused` rather than silently omitting the env var.
    let mut extensions = ExtensionRecheck::default();
    let step = manifest
        .leaves()
        .into_iter()
        .find(|s| s.name == "pull")
        .expect("pull step");
    let engine = MockEngine::new();
    let res = session.for_step_sql(&manifest, step, &sql_path, &engine, &mut extensions);
    match res {
        Ok(sql_session) => {
            assert!(
                sql_session
                    .env_vars
                    .contains_key(crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV),
                "mid-run discovered Snowflake step must receive SNOWFLAKE_ADBC_DRIVER_PATH: {:?}",
                sql_session.env_vars
            );
        }
        Err(Error::LocalAssetDownloadRefused { pack_ids, .. }) => {
            assert!(
                pack_ids.contains("snowflake-driver"),
                "expected clear offline/no-download refusal for snowflake driver: {pack_ids}"
            );
        }
        Err(other) => panic!("unexpected error: {other}"),
    }
}

#[cfg(feature = "http-fetch")]
#[test]
fn run_protocol_child_rotated_secret_reaches_parent_updates_file_and_next_step() {
    use crate::contract::{ChecksSummary, ChildRunInfo};
    use crate::operator::test_run_hook;

    let parent_dir = tempfile::tempdir().unwrap();
    let child_dir = parent_dir.path().join("child");
    std::fs::create_dir_all(&child_dir).unwrap();
    setup_project(&child_dir, "name: child_sf\nsteps: []\n", &[]);
    let parent_yaml = r#"name: parent_sf
dotenv: [.env]
steps:
  - name: sub_one
    op: run_protocol@1
    with:
      protocol: ./child
      secrets: [SF_CHILD_RT]
  - name: sub_two
    depends_on: [sub_one]
    op: run_protocol@1
    with:
      protocol: ./child
      secrets: [SF_CHILD_RT]
"#;
    setup_project(
        parent_dir.path(),
        parent_yaml,
        &[(".env", "SF_CHILD_RT=rt_child_old_111\n")],
    );
    let updates_file = parent_dir.path().join("parent_updates.json");
    let seen_in_step_two = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
    let seen_ref = std::rc::Rc::clone(&seen_in_step_two);

    let ok_info = ChildRunInfo {
        protocol: "child".to_string(),
        protocol_name: "child_sf".to_string(),
        revision: None,
        source_hash: "0".repeat(64),
        run_id: "r1".to_string(),
        log_path: "build/.arcform/subflows/sub_one/work/build/.arcform/runs/r1.json".to_string(),
        outcome: "passed".to_string(),
        checks: ChecksSummary::default(),
        flagged_checks: Vec::new(),
        failed_step: None,
    };

    test_run_hook::with(
        move |_with, ctx| {
            if ctx.step_name == "sub_one" {
                assert_eq!(ctx.optional_secret("SF_CHILD_RT"), Some("rt_child_old_111"));
                // Simulate the child run rotating SF_CHILD_RT via its private --secret-updates.
                if let Some(sink) = ctx.rotated_secrets {
                    sink.lock().unwrap().insert(
                        "SF_CHILD_RT".to_string(),
                        "rt_child_rotated_222".to_string(),
                    );
                }
                return Ok(crate::engine::StepOutput {
                    stderr: String::new(),
                    stdout: None,
                    report: None,
                    child_run: Some(ok_info.clone()),
                });
            }
            *seen_ref.borrow_mut() = ctx.optional_secret("SF_CHILD_RT").map(str::to_string);
            // Simulate step 2 rotating again AND failing: the parent must STILL persist the
            // rotated token into its `--secret-updates` file!
            if let Some(sink) = ctx.rotated_secrets {
                sink.lock().unwrap().insert(
                    "SF_CHILD_RT".to_string(),
                    "rt_child_rotated_333".to_string(),
                );
            }
            Err(Error::ChildRunFailed {
                step: "sub_two".to_string(),
                code: 1,
                message: "child failed while leaking rt_child_rotated_333".to_string(),
                child_run: None,
                retryable: false,
            })
        },
        || {
            let engine = MockEngine::new();
            let state = MockStateBackend::new();
            let err = run_with_request(
                parent_dir.path(),
                &engine,
                &state,
                RunRequest {
                    overrides: RunOverrides {
                        secret_updates: Some(updates_file.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect_err("step 2 failed");
            // Error must be step 2's ChildRunFailed and scrub the rotated token!
            assert!(
                err.to_string().contains("sub_two"),
                "expected sub_two failure, got: {err}"
            );
            assert!(
                !err.to_string().contains("rt_child_rotated_333"),
                "failing child rotated token leaked in parent error: {err}"
            );
        },
    );

    // Step 2 received step 1's rotated refresh token instead of the stale initial token.
    assert_eq!(
        seen_in_step_two.borrow().as_deref(),
        Some("rt_child_rotated_222")
    );
    // Parent's `--secret-updates` file holds step 2's rotated token even though step 2 failed.
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&updates_file).unwrap()).unwrap();
    assert_eq!(saved["SF_CHILD_RT"], "rt_child_rotated_333");
}

#[cfg(feature = "http-fetch")]
#[test]
fn run_protocol_child_cannot_overwrite_unforwarded_parent_secret() {
    use crate::contract::{ChecksSummary, ChildRunInfo};
    use crate::operator::test_run_hook;

    let parent_dir = tempfile::tempdir().unwrap();
    let child_dir = parent_dir.path().join("child");
    std::fs::create_dir_all(&child_dir).unwrap();
    setup_project(&child_dir, "name: child_sf\nsteps: []\n", &[]);
    let parent_yaml = r#"name: parent_sf
dotenv: [.env]
steps:
  - name: sub_one
    op: run_protocol@1
    with:
      protocol: ./child
      secrets: [SF_CHILD_RT]
  - name: sub_two
    depends_on: [sub_one]
    op: run_protocol@1
    with:
      protocol: ./child
      secrets: [PARENT_ONLY_SECRET]
"#;
    setup_project(
        parent_dir.path(),
        parent_yaml,
        &[(
            ".env",
            "SF_CHILD_RT=rt_child_old_111\nPARENT_ONLY_SECRET=parent_secret_original\n",
        )],
    );
    let updates_file = parent_dir.path().join("parent_updates.json");
    let seen_parent_secret = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
    let seen_ref = std::rc::Rc::clone(&seen_parent_secret);

    let ok_info = ChildRunInfo {
        protocol: "./child".to_string(),
        protocol_name: "child_sf".to_string(),
        revision: None,
        source_hash: "0".repeat(64),
        run_id: "r1".to_string(),
        log_path: "build/.arcform/subflows/sub_one/work/build/.arcform/runs/r1.json".to_string(),
        outcome: "passed".to_string(),
        checks: ChecksSummary::default(),
        flagged_checks: Vec::new(),
        failed_step: None,
    };

    test_run_hook::with(
        move |_with, ctx| {
            if ctx.step_name == "sub_one" {
                // Attempt to inject an unforwarded parent secret alongside the forwarded one.
                if let Some(sink) = ctx.rotated_secrets {
                    let mut guard = sink.lock().unwrap();
                    guard.insert(
                        "SF_CHILD_RT".to_string(),
                        "rt_child_rotated_allowed".to_string(),
                    );
                    guard.insert(
                        "PARENT_ONLY_SECRET".to_string(),
                        "poisoned_by_child".to_string(),
                    );
                }
                return Ok(crate::engine::StepOutput {
                    stderr: String::new(),
                    stdout: None,
                    report: None,
                    child_run: Some(ok_info.clone()),
                });
            }
            *seen_ref.borrow_mut() = ctx
                .optional_secret("PARENT_ONLY_SECRET")
                .map(str::to_string);
            Ok(crate::engine::StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: Some(ok_info.clone()),
            })
        },
        || {
            let engine = MockEngine::new();
            let state = MockStateBackend::new();
            run_with_request(
                parent_dir.path(),
                &engine,
                &state,
                RunRequest {
                    overrides: RunOverrides {
                        secret_updates: Some(updates_file.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect("parent run succeeds");
        },
    );

    // Step 2 still sees the original parent secret, never the child's injected value.
    assert_eq!(
        seen_parent_secret.borrow().as_deref(),
        Some("parent_secret_original")
    );
    // Parent's `--secret-updates` file holds ONLY the forwarded key, never the unforwarded one.
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&updates_file).unwrap()).unwrap();
    assert_eq!(saved["SF_CHILD_RT"], "rt_child_rotated_allowed");
    assert!(
        saved.get("PARENT_ONLY_SECRET").is_none(),
        "unforwarded secret must not reach parent --secret-updates: {saved}"
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn database_write_to_snowflake_skips_adbc_driver_and_honours_read_only_and_expired_oauth() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("earlier_step_ran.txt");
    setup_project(
        dir.path(),
        &format!(
            r#"name: sf_write_runner
dotenv: [.env]
connections:
  warehouse:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    schema: PUBLIC
    read_only: false
    credentials:
      refresh_token: SF_RT_WRITE_TEST
steps:
  - name: prepare
    command: "printf ran > {}"
    produces: [earlier_step_ran.txt]
  - name: send
    depends_on: [prepare]
    op: database_write@1
    with:
      table: out_tbl
      connection: warehouse
      into: dst
      mode: replace
"#,
            marker.display()
        ),
        &[(".env", "SF_RT_WRITE_TEST=rt_write_test\n")],
    );

    // 1. `--read-only warehouse` skips both ADBC driver pack and OAuth exchange, and
    //    refuses the write cleanly at `send`. Use an actively listening server that counts
    //    any unexpected connection so the 0-hits assertion can actually fail.
    let ro_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    ro_listener.set_nonblocking(true).unwrap();
    let ro_base = format!("http://{}", ro_listener.local_addr().unwrap());
    let ro_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ro_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ro_hits_bg = std::sync::Arc::clone(&ro_hits);
    let ro_stop_bg = std::sync::Arc::clone(&ro_stop);
    let ro_srv = std::thread::spawn(move || {
        use std::io::Write;
        while !ro_stop_bg.load(Ordering::SeqCst) {
            match ro_listener.accept() {
                Ok((mut stream, _)) => {
                    ro_hits_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let ro_engine = MockEngine::new();
    let ro_state = MockStateBackend::new();
    let err = run_with_request(
        dir.path(),
        &ro_engine,
        &ro_state,
        RunRequest {
            snowflake_oauth_base: Some(ro_base),
            simulate_no_snowflake_driver_pack: true,
            overrides: RunOverrides {
                read_only_connections: vec!["warehouse".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect_err("--read-only warehouse must refuse database_write");
    ro_stop.store(true, Ordering::SeqCst);
    let _ = ro_srv.join();
    assert!(
        err.to_string()
            .contains("connection 'warehouse' is read-only"),
        "expected read-only refusal, got: {err}"
    );
    assert_eq!(
        ro_hits.load(Ordering::SeqCst),
        0,
        "OAuth endpoint must not be contacted for a read-only database_write destination"
    );

    // 2. With `read_only: false` and an expired refresh token, preflight stops before
    //    step 1 with `Sign in to 'warehouse' again`, still without needing the ADBC driver.
    //    Also verify a fully qualified `.snowflakecomputing.com` host is accepted identically.
    let (exp_base, exp_hits, exp_srv) = spawn_snowflake_oauth_server(vec![(
        400,
        r#"{"error":"invalid_grant","error_description":"token expired"}"#,
    )]);
    let exp_engine = MockEngine::new();
    let exp_state = MockStateBackend::new();
    let err = run_with_request(
        dir.path(),
        &exp_engine,
        &exp_state,
        RunRequest {
            snowflake_oauth_base: Some(exp_base),
            simulate_no_snowflake_driver_pack: true,
            ..Default::default()
        },
    )
    .expect_err("expired refresh token must stop before step 1");
    let _ = exp_srv.join();
    assert!(
        err.to_string().contains("Sign in to 'warehouse' again"),
        "expected expired sign-in refusal, got: {err}"
    );
    assert_eq!(exp_hits.load(Ordering::SeqCst), 1);
    assert!(
        !exp_engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Command { .. })),
        "step 1 must not execute on the engine when Snowflake sign-in has expired: {:?}",
        *exp_engine.calls.borrow()
    );

    // 2b. A refresh-token connection with a fully qualified `.snowflakecomputing.com` host
    //     normalises its account before calling Snowflake OAuth.
    let fqdn_dir = tempfile::tempdir().unwrap();
    setup_project(
        fqdn_dir.path(),
        r#"name: sf_write_fqdn_oauth
dotenv: [.env]
connections:
  warehouse:
    type: snowflake
    host: AcMe-Test.SnowflakeComputing.com
    database: ANALYTICS
    schema: PUBLIC
    read_only: false
    credentials:
      refresh_token: SF_RT_FQDN
steps:
  - name: send
    op: database_write@1
    with:
      table: out_tbl
      connection: warehouse
      into: dst
      mode: replace
"#,
        &[(".env", "SF_RT_FQDN=rt_fqdn_test\n")],
    );
    let (fqdn_base, fqdn_hits, fqdn_srv) = spawn_snowflake_oauth_server(vec![(
        400,
        r#"{"error":"invalid_grant","error_description":"token expired"}"#,
    )]);
    let fqdn_engine = MockEngine::new();
    let fqdn_state = MockStateBackend::new();
    let err = run_with_request(
        fqdn_dir.path(),
        &fqdn_engine,
        &fqdn_state,
        RunRequest {
            snowflake_oauth_base: Some(fqdn_base),
            simulate_no_snowflake_driver_pack: true,
            ..Default::default()
        },
    )
    .expect_err("fqdn expired refresh token must stop cleanly");
    let _ = fqdn_srv.join();
    assert!(
        err.to_string().contains("Sign in to 'warehouse' again"),
        "expected expired sign-in refusal for FQDN host, got: {err}"
    );
    assert_eq!(fqdn_hits.load(Ordering::SeqCst), 1);

    // 3. A pinned `extensions.snowflake` on a write-only Snowflake Protocol must NOT
    //    trigger DuckDB extension installation (because `database_write@1` writes via Python).
    let pinned_dir = tempfile::tempdir().unwrap();
    setup_project(
        pinned_dir.path(),
        r#"name: sf_write_pinned_ext
dotenv: [.env]
extensions:
  snowflake:
    "v2.0.0":
      osx_arm64: "0000000000000000000000000000000000000000000000000000000000000000"
      linux_amd64: "0000000000000000000000000000000000000000000000000000000000000000"
    "v2.0.1":
      osx_arm64: "0000000000000000000000000000000000000000000000000000000000000000"
      linux_amd64: "0000000000000000000000000000000000000000000000000000000000000000"
connections:
  warehouse:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    schema: PUBLIC
    read_only: false
    credentials:
      token: SF_TOK_PINNED
steps:
  - name: send
    op: database_write@1
    with:
      table: out_tbl
      connection: warehouse
      into: dst
      mode: replace
"#,
        &[(".env", "SF_TOK_PINNED=tok_pinned\n")],
    );
    let pin_engine = MockEngine::new();
    let pin_state = MockStateBackend::new();
    let pin_err = run_with_request(
        pinned_dir.path(),
        &pin_engine,
        &pin_state,
        RunRequest {
            simulate_no_snowflake_driver_pack: true,
            overrides: RunOverrides {
                read_only_connections: vec!["warehouse".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect_err("read-only refusal expected rather than extension install error");
    assert!(
        pin_err
            .to_string()
            .contains("connection 'warehouse' is read-only"),
        "write-only Snowflake must skip DuckDB extension pin install, got: {pin_err}"
    );
}

#[test]
fn snowflake_oauth_is_not_contacted_on_local_or_offline_refusal() {
    use std::sync::atomic::Ordering;

    // 1. Missing required secret on another runnable step refuses before OAuth exchange.
    let dir_secret = tempfile::tempdir().unwrap();
    setup_project(
        dir_secret.path(),
        "name: sf_missing_other_secret\n\
         dotenv: [.env]\n\
         connections:\n\
         \x20 warehouse:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-prod\n\
         \x20   database: ANALYTICS\n\
         \x20   credentials:\n\
         \x20     refresh_token: ARC_TEST_SF_RT\n\
         steps:\n\
         \x20 - name: s1\n\
         \x20   sql: s1.sql\n\
         \x20   connection: warehouse\n\
         \x20 - name: s2\n\
         \x20   command: echo hi\n\
         \x20   secrets: [ARC_TEST_MISSING_STEP_SECRET_XYZ]\n",
        &[
            ("s1.sql", RECENT_ORDERS),
            (".env", "ARC_TEST_SF_RT=rt_must_not_rotate_1\n"),
        ],
    );
    let fake_driver = dir_secret.path().join("libadbc_driver_snowflake.dylib");
    std::fs::write(&fake_driver, b"fake-driver").unwrap();
    let empty_assets = tempfile::tempdir().unwrap();
    let (base1, hits1, _srv1) = spawn_snowflake_oauth_server(vec![]);
    let engine1 = MockEngine::new();
    engine1
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    let err1 = run_with_request(
        dir_secret.path(),
        &engine1,
        &MockStateBackend::new(),
        RunRequest {
            assets: AssetRunOptions {
                no_download: true,
                offline: true,
                ..Default::default()
            },
            snowflake_oauth_base: Some(base1),
            assets_dir: Some(empty_assets.path().to_path_buf()),
            snowflake_driver_path: Some(fake_driver),
            ..Default::default()
        },
    )
    .expect_err("missing step secret must refuse before Snowflake OAuth");
    assert!(
        err1.to_string()
            .contains("ARC_TEST_MISSING_STEP_SECRET_XYZ"),
        "expected missing secret error, got: {err1}"
    );
    assert_eq!(
        hits1.load(Ordering::SeqCst),
        0,
        "Snowflake OAuth endpoint must not be contacted when another step's secret is missing"
    );

    // 2. Offline mode with a missing Snowflake driver pack refuses before OAuth exchange.
    if crate::local_assets::catalogue::snowflake_driver_pack_for_host().is_some()
        && crate::local_assets::run_plan::process_snowflake_driver_path().is_none()
    {
        let dir_offline = tempfile::tempdir().unwrap();
        setup_project(
            dir_offline.path(),
            "name: sf_offline_missing_pack\n\
             dotenv: [.env]\n\
             connections:\n\
             \x20 warehouse:\n\
             \x20   type: snowflake\n\
             \x20   host: acme-prod\n\
             \x20   database: ANALYTICS\n\
             \x20   credentials:\n\
             \x20     refresh_token: ARC_TEST_SF_RT\n\
             steps:\n\
             \x20 - name: s1\n\
             \x20   sql: s1.sql\n\
             \x20   connection: warehouse\n",
            &[
                ("s1.sql", RECENT_ORDERS),
                (".env", "ARC_TEST_SF_RT=rt_must_not_rotate_2\n"),
            ],
        );
        let (base2, hits2, _srv2) = spawn_snowflake_oauth_server(vec![]);
        let engine2 = MockEngine::new();
        engine2
            .statically_linked
            .borrow_mut()
            .insert("snowflake".into());
        let err2 = run_with_request(
            dir_offline.path(),
            &engine2,
            &MockStateBackend::new(),
            RunRequest {
                assets: AssetRunOptions {
                    no_download: true,
                    offline: true,
                    ..Default::default()
                },
                snowflake_oauth_base: Some(base2),
                assets_dir: Some(empty_assets.path().to_path_buf()),
                ..Default::default()
            },
        )
        .expect_err("offline run without Snowflake driver pack must refuse before OAuth");
        assert!(
            matches!(err2, Error::LocalAssetDownloadRefused { .. }),
            "expected LocalAssetDownloadRefused, got: {err2:?}"
        );
        assert_eq!(
            hits2.load(Ordering::SeqCst),
            0,
            "Snowflake OAuth endpoint must not be contacted when offline pack check refuses"
        );
    }
}

#[test]
fn command_step_receives_rotated_snowflake_refresh_token_when_declared_in_secrets() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: sf_cmd_rotated\n\
         dotenv: [.env]\n\
         connections:\n\
         \x20 warehouse:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-prod\n\
         \x20   database: ANALYTICS\n\
         \x20   credentials:\n\
         \x20     refresh_token: ARC_TEST_SF_CMD_RT\n\
         steps:\n\
         \x20 - name: pull\n\
         \x20   sql: pull.sql\n\
         \x20   connection: warehouse\n\
         \x20 - name: with_secret\n\
         \x20   depends_on: [pull]\n\
         \x20   command: echo with_secret\n\
         \x20   secrets: [ARC_TEST_SF_CMD_RT]\n\
         \x20 - name: without_secret\n\
         \x20   depends_on: [pull]\n\
         \x20   command: echo without_secret\n",
        &[
            ("pull.sql", RECENT_ORDERS),
            (".env", "ARC_TEST_SF_CMD_RT=rt_initial_cmd_111\n"),
        ],
    );
    let empty_assets = tempfile::tempdir().unwrap();
    let fake_driver = dir.path().join("libadbc_driver_snowflake.dylib");
    std::fs::write(&fake_driver, b"fake-driver").unwrap();
    let (base, _, srv) = spawn_snowflake_oauth_server(vec![(
        200,
        r#"{"access_token":"at_cmd_111","refresh_token":"rt_rotated_cmd_222","expires_in":600}"#,
    )]);
    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    run_with_request(
        dir.path(),
        &engine,
        &MockStateBackend::new(),
        RunRequest {
            assets: AssetRunOptions {
                no_download: true,
                offline: true,
                ..Default::default()
            },
            snowflake_oauth_base: Some(base),
            assets_dir: Some(empty_assets.path().to_path_buf()),
            snowflake_driver_path: Some(fake_driver),
            ..Default::default()
        },
    )
    .expect("run succeeds");
    srv.join().unwrap();

    let calls = engine.calls.borrow();
    let cmd_envs: Vec<(&str, Option<&str>)> = calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Command { command, env, .. } => Some((
                command.as_str(),
                env.get("ARC_TEST_SF_CMD_RT").map(String::as_str),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        cmd_envs,
        vec![
            ("echo with_secret", Some("rt_rotated_cmd_222")),
            ("echo without_secret", None),
        ]
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn mid_run_discovered_snowflake_oauth_defers_exchange_until_local_checks_pass() {
    use std::sync::atomic::Ordering;

    if crate::local_assets::catalogue::snowflake_driver_pack_for_host().is_none()
        || crate::local_assets::run_plan::process_snowflake_driver_path().is_some()
    {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        r#"name: sf_midrun_oauth_defer
dotenv: [.env]
connections:
  warehouse:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    credentials:
      refresh_token: SF_MIDRUN_RT
steps:
  - name: write_sql
    command: "echo generate"
    produces: [models/pull.sql]
  - name: pull
    depends_on: [write_sql]
    sql: models/pull.sql
"#,
        &[(".env", "SF_MIDRUN_RT=rt_midrun_must_not_rotate\n")],
    );

    // Mock server ready to answer 200 OK if contacted — proving refusal happens before
    // any HTTP exchange rather than failing due to a closed socket.
    let (base, hits, _srv) = spawn_snowflake_oauth_server(vec![(
        200,
        r#"{"access_token":"at_midrun_ok","refresh_token":"rt_midrun_rotated","expires_in":600}"#,
    )]);

    let empty_assets = tempfile::tempdir().unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv);
    let mut session = ConnectionSession::new_with_updates(
        &manifest,
        dir.path(),
        &dir.path().join("db.duckdb"),
        &resolver,
        None,
        None,
    );
    session.set_snowflake_oauth_base(Some(base));
    session.set_assets_dir(Some(empty_assets.path().to_path_buf()));
    session.set_asset_options(crate::local_assets::run_plan::AssetRunOptions {
        no_download: true,
        ..Default::default()
    });

    // Simulate step 1 generating `models/pull.sql` naming `warehouse` mid-run.
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    let sql_path = dir.path().join("models/pull.sql");
    std::fs::write(
        &sql_path,
        "CREATE TABLE pulled AS SELECT * FROM warehouse.public.orders;",
    )
    .unwrap();

    let mut extensions = ExtensionRecheck::default();
    let step = manifest
        .leaves()
        .into_iter()
        .find(|s| s.name == "pull")
        .expect("pull step");
    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());

    // 1. With missing driver pack and `no_download: true`, `for_step_sql` refuses with
    //    `LocalAssetDownloadRefused` and NEVER contacts Snowflake OAuth (`hits == 0`).
    let Err(err) = session.for_step_sql(&manifest, step, &sql_path, &engine, &mut extensions)
    else {
        panic!("missing driver under no_download must refuse before OAuth exchange");
    };
    assert!(
        matches!(err, Error::LocalAssetDownloadRefused { .. }),
        "expected LocalAssetDownloadRefused, got: {err:?}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "mid-run Snowflake OAuth must not be contacted when driver pack check refuses"
    );

    // 2. Once a driver path is available, the same mid-run step exchanges the refresh
    //    token once and returns both the live access token prelude and driver env var.
    let fake_driver = dir.path().join("libadbc_driver_snowflake.dylib");
    std::fs::write(&fake_driver, b"fake-driver").unwrap();
    session.set_snowflake_driver_path(Some(fake_driver.clone()));
    let sql_session = session
        .for_step_sql(&manifest, step, &sql_path, &engine, &mut extensions)
        .expect("mid-run step succeeds once driver is available");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let prelude_sql = sql_session.prelude_sql.expect("prelude SQL built");
    assert!(
        prelude_sql.contains("TOKEN 'at_midrun_ok'"),
        "{prelude_sql}"
    );
    assert!(
        !prelude_sql.contains("__arc_preflight_placeholder__"),
        "{prelude_sql}"
    );
    assert_eq!(
        sql_session
            .env_vars
            .get(crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV)
            .map(String::as_str),
        Some(fake_driver.to_string_lossy().as_ref())
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn database_write_reading_snowflake_source_refuses_missing_process_driver_before_oauth() {
    use std::sync::atomic::Ordering;

    if crate::connection::apple_silicon_refusal(crate::connection::ConnectionType::Snowflake)
        .is_some()
    {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let sqlite_path = dir.path().join("dst.sqlite");
    std::fs::write(&sqlite_path, b"").unwrap();
    setup_project(
        dir.path(),
        r#"name: sf_source_db_write
dotenv: [.env]
connections:
  up:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    credentials:
      refresh_token: SF_SRC_WRITE_RT
  dst:
    type: sqlite
    path: dst.sqlite
    read_only: false
steps:
  - name: prep
    command: echo prep
  - name: export
    depends_on: [prep]
    op: database_write@1
    with:
      table: up.orders
      connection: dst
      into: out_orders
      mode: replace
"#,
        &[(".env", "SF_SRC_WRITE_RT=rt_db_write_must_not_rotate\n")],
    );

    let (base, hits, _srv) = spawn_snowflake_oauth_server(vec![(
        200,
        r#"{"access_token":"at_unused","refresh_token":"rt_unused","expires_in":600}"#,
    )]);

    // Supply a distinct path that does NOT match process env `SNOWFLAKE_ADBC_DRIVER_PATH`.
    let empty_assets = tempfile::tempdir().unwrap();
    let fake_driver = dir.path().join("unmatched_libadbc_driver_snowflake.dylib");
    std::fs::write(&fake_driver, b"fake").unwrap();

    // 1. Full `run_with_request` refuses before step 1 (zero steps run, zero OAuth hits)
    //    when planning sees `export` (database_write@1) reading `up.orders`.
    let run_engine = MockEngine::new();
    run_engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    run_engine
        .statically_linked
        .borrow_mut()
        .insert("sqlite".into());
    let run_err = run_with_request(
        dir.path(),
        &run_engine,
        &MockStateBackend::new(),
        RunRequest {
            assets: AssetRunOptions {
                no_download: true,
                offline: true,
                ..Default::default()
            },
            snowflake_oauth_base: Some(base.clone()),
            assets_dir: Some(empty_assets.path().to_path_buf()),
            snowflake_driver_path: Some(fake_driver.clone()),
            ..Default::default()
        },
    )
    .expect_err("full run must refuse database_write reading Snowflake before step 1 and OAuth");
    let run_msg = run_err.to_string();
    assert!(
        matches!(
            run_err,
            Error::ConnectionUnavailable { ref connection, .. } if connection == "up"
        ),
        "expected ConnectionUnavailable for 'up', got: {run_err:?}"
    );
    assert!(
        run_msg.contains(crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV),
        "error must name SNOWFLAKE_ADBC_DRIVER_PATH, got: {run_msg}"
    );
    assert!(
        !run_msg.contains("credential"),
        "error must not call driver path a credential: {run_msg}"
    );
    assert!(
        !run_engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Command { .. } | MockCall::Sql { .. })),
        "no upstream step may execute when database_write Snowflake source lacks process driver"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "full run must not contact Snowflake OAuth when database_write source lacks process driver"
    );

    // 2. Mid-run `for_operator` also refuses before OAuth for views discovered mid-run.
    let manifest = Manifest::load(dir.path()).unwrap();
    let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv);
    let db_path = dir.path().join("db.duckdb");
    let mut session =
        ConnectionSession::new_with_updates(&manifest, dir.path(), &db_path, &resolver, None, None);
    session.set_snowflake_oauth_base(Some(base));
    // Record the view definition `v -> up` as `mk_view` would during a run.
    session.record_sql("CREATE VIEW v AS SELECT * FROM up.t;");
    session.set_snowflake_driver_path(Some(fake_driver));

    // When `export` is skipped (not in `will_run`), preflight does not refuse.
    let mut export_needs = crate::connection::Needs::none();
    export_needs.insert("up");
    let step_needs_map = HashMap::from([("export".to_string(), export_needs)]);
    session
        .preflight_write_operator_snowflake_sources(
            &manifest,
            &std::collections::HashSet::new(),
            &step_needs_map,
        )
        .expect("skipped database_write step must not fail Snowflake source driver preflight");

    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    engine
        .statically_linked
        .borrow_mut()
        .insert("sqlite".into());
    let mut extensions = ExtensionRecheck::default();
    let uses = crate::operator::ConnectionUse {
        name: "dst",
        writes: true,
        reads: Some("v"),
    };
    let Err(err) = session.for_operator(&manifest, &uses, &db_path, &engine, &mut extensions)
    else {
        panic!("database_write reading Snowflake without matching process driver must refuse");
    };
    let msg = err.to_string();
    assert!(
        matches!(
            err,
            Error::ConnectionUnavailable { ref connection, .. } if connection == "up"
        ),
        "expected ConnectionUnavailable for 'up', got: {err:?}"
    );
    assert!(
        msg.contains(crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV),
        "error must name SNOWFLAKE_ADBC_DRIVER_PATH, got: {msg}"
    );
    assert!(
        !msg.contains("credential"),
        "error must not call driver path a credential: {msg}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "Snowflake OAuth server must not be contacted when process driver env is unset/mismatched"
    );
}

#[test]
fn read_only_snowflake_refuses_direct_snowflake_query_writes_in_run_and_allows_read_only_false() {
    let dir = tempfile::tempdir().unwrap();
    let bad_sql =
        "CREATE TABLE x AS SELECT * FROM snowflake_query('DROP TABLE orders', '__arc_conn_wh');";
    setup_project(
        dir.path(),
        r#"name: sf_ro_guard
dotenv: [.env]
connections:
  wh:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    credentials:
      token: SF_RO_TOK
steps:
  - name: bad
    sql: bad.sql
"#,
        &[("bad.sql", bad_sql), (".env", "SF_RO_TOK=tok_12345\n")],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    let step = &manifest.top_level_steps()[0];
    let catalog = crate::connection::connection_catalog(&manifest);

    // 1. Asset graph SQL reading refuses direct snowflake_query write on read-only connection.
    let asset_err = crate::asset::read_step_sql(&manifest, step, bad_sql, None, &catalog)
        .expect_err("read_step_sql must refuse direct snowflake_query DDL on read-only connection");
    assert!(
        asset_err
            .to_string()
            .contains("connection 'wh' is read-only"),
        "unexpected error: {asset_err}"
    );

    // 2. Runtime `for_step_sql` also refuses (covering SQL hooks, checks, measures, inline SQL,
    //    and generated SQL files).
    let dotenv = load_dotenv_files(dir.path(), &manifest.dotenv);
    let resolver = crate::secrets::SecretResolver::new(None, dotenv);
    let mut session = ConnectionSession::new_with_updates(
        &manifest,
        dir.path(),
        &dir.path().join("db.duckdb"),
        &resolver,
        None,
        None,
    );
    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    let mut extensions = ExtensionRecheck::default();
    let Err(run_err) = session.for_step_sql(
        &manifest,
        step,
        &dir.path().join("bad.sql"),
        &engine,
        &mut extensions,
    ) else {
        panic!("for_step_sql must refuse direct snowflake_query DDL on read-only connection");
    };
    assert!(
        run_err.to_string().contains("connection 'wh' is read-only"),
        "unexpected error: {run_err}"
    );

    // 3. With `read_only: false`, the same direct `snowflake_query` write is allowed.
    let dir_rw = tempfile::tempdir().unwrap();
    let rw_sql =
        "CREATE TABLE x AS SELECT * FROM snowflake_query('DELETE FROM orders', '__arc_conn_wh');";
    setup_project(
        dir_rw.path(),
        r#"name: sf_rw_allowed
dotenv: [.env]
connections:
  wh:
    type: snowflake
    host: acme-test
    database: ANALYTICS
    read_only: false
    credentials:
      token: SF_RO_TOK
steps:
  - name: ok
    sql: ok.sql
"#,
        &[("ok.sql", rw_sql), (".env", "SF_RO_TOK=tok_12345\n")],
    );
    let rw_manifest = Manifest::load(dir_rw.path()).unwrap();
    let rw_step = &rw_manifest.top_level_steps()[0];
    let rw_catalog = crate::connection::connection_catalog(&rw_manifest);
    crate::asset::read_step_sql(&rw_manifest, rw_step, rw_sql, None, &rw_catalog)
        .expect("read_only: false Snowflake connection allows direct snowflake_query writes");

    let rw_dotenv = load_dotenv_files(dir_rw.path(), &rw_manifest.dotenv);
    let rw_resolver = crate::secrets::SecretResolver::new(None, rw_dotenv);
    let mut rw_session = ConnectionSession::new_with_updates(
        &rw_manifest,
        dir_rw.path(),
        &dir_rw.path().join("db.duckdb"),
        &rw_resolver,
        None,
        None,
    );
    let fake_driver = dir_rw.path().join("libadbc_driver_snowflake.dylib");
    std::fs::write(&fake_driver, b"fake").unwrap();
    rw_session.set_snowflake_driver_path(Some(fake_driver));
    let mut rw_extensions = ExtensionRecheck::default();
    rw_session
        .for_step_sql(
            &rw_manifest,
            rw_step,
            &dir_rw.path().join("ok.sql"),
            &engine,
            &mut rw_extensions,
        )
        .expect("for_step_sql allows direct snowflake_query write when read_only: false");
}

#[cfg(feature = "http-fetch")]
#[test]
fn host_without_snowflake_driver_pack_refuses_before_step_1_and_oauth() {
    use std::sync::atomic::Ordering;

    if crate::connection::apple_silicon_refusal(crate::connection::ConnectionType::Snowflake)
        .is_some()
        || crate::local_assets::run_plan::process_snowflake_driver_path().is_some()
    {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: sf_no_pack_host\n\
         dotenv: [.env]\n\
         connections:\n\
         \x20 warehouse:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-prod\n\
         \x20   database: ANALYTICS\n\
         \x20   credentials:\n\
         \x20     refresh_token: ARC_TEST_SF_NOPACK_RT\n\
         steps:\n\
         \x20 - name: prep\n\
         \x20   command: echo prep\n\
         \x20 - name: pull\n\
         \x20   depends_on: [prep]\n\
         \x20   sql: pull.sql\n\
         \x20   connection: warehouse\n",
        &[
            ("pull.sql", RECENT_ORDERS),
            (".env", "ARC_TEST_SF_NOPACK_RT=rt_nopack_must_not_rotate\n"),
        ],
    );

    let (base, hits, _srv) = spawn_snowflake_oauth_server(vec![(
        200,
        r#"{"access_token":"at_nopack","refresh_token":"rt_nopack_new","expires_in":600}"#,
    )]);
    let empty_assets = tempfile::tempdir().unwrap();
    let engine = MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());

    // 1. Without a driver pack and without SNOWFLAKE_ADBC_DRIVER_PATH, refuses before
    //    step 1 and before contacting Snowflake's OAuth server.
    let err = run_with_request(
        dir.path(),
        &engine,
        &MockStateBackend::new(),
        RunRequest {
            snowflake_oauth_base: Some(base.clone()),
            assets_dir: Some(empty_assets.path().to_path_buf()),
            simulate_no_snowflake_driver_pack: true,
            ..Default::default()
        },
    )
    .expect_err("host without published driver pack must refuse before OAuth");
    let msg = err.to_string();
    assert!(
        matches!(
            err,
            Error::ConnectionUnavailable { ref connection, .. } if connection == "warehouse"
        ),
        "expected ConnectionUnavailable for 'warehouse', got: {err:?}"
    );
    assert!(
        msg.contains("no pinned Snowflake ADBC driver pack is published for this platform"),
        "unexpected error: {msg}"
    );
    assert!(
        msg.contains(crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV),
        "error must mention SNOWFLAKE_ADBC_DRIVER_PATH: {msg}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, MockCall::Command { .. } | MockCall::Sql { .. })),
        "no step may execute when host lacks a Snowflake driver"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "OAuth token endpoint must not be contacted on a host without a Snowflake driver"
    );

    // 2. Providing a caller-supplied driver path allows the run on that same host.
    let fake_driver = dir.path().join("custom_libadbc_driver_snowflake.so");
    std::fs::write(&fake_driver, b"fake").unwrap();
    let engine2 = MockEngine::new();
    engine2
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    run_with_request(
        dir.path(),
        &engine2,
        &MockStateBackend::new(),
        RunRequest {
            snowflake_oauth_base: Some(base),
            assets_dir: Some(empty_assets.path().to_path_buf()),
            snowflake_driver_path: Some(fake_driver),
            simulate_no_snowflake_driver_pack: true,
            ..Default::default()
        },
    )
    .expect("caller-supplied driver path works on a host without a published pack");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 3. Implicit `engine: snowflake` (`_engine`) also refuses before step 1 when no
    //    driver pack or caller path is available.
    let dir_implicit = tempfile::tempdir().unwrap();
    setup_project(
        dir_implicit.path(),
        "name: sf_implicit_no_pack\n\
         engine: snowflake\n\
         dotenv: [.env]\n\
         steps:\n\
         \x20 - name: pull\n\
         \x20   sql: pull.sql\n",
        &[
            ("pull.sql", RECENT_ORDERS),
            (
                ".env",
                "SNOWFLAKE_ACCOUNT=acme-prod\nSNOWFLAKE_TOKEN=tok_implicit_12345\n",
            ),
        ],
    );
    let engine3 = MockEngine::new();
    engine3
        .statically_linked
        .borrow_mut()
        .insert("snowflake".into());
    let implicit_err = run_with_request(
        dir_implicit.path(),
        &engine3,
        &MockStateBackend::new(),
        RunRequest {
            assets_dir: Some(empty_assets.path().to_path_buf()),
            simulate_no_snowflake_driver_pack: true,
            ..Default::default()
        },
    )
    .expect_err("implicit engine: snowflake without driver pack must refuse before step 1");
    assert!(
        matches!(
            implicit_err,
            Error::ConnectionUnavailable { ref connection, .. }
                if connection == crate::connection::IMPLICIT_ENGINE_ALIAS
        ),
        "expected ConnectionUnavailable for _engine, got: {implicit_err:?}"
    );
}

#[test]
fn preflight_assets_force_includes_block_only_snowflake_driver_pack() {
    let Some((pack_id, _)) = crate::local_assets::catalogue::snowflake_driver_pack_for_host()
    else {
        return;
    };
    if crate::local_assets::run_plan::process_snowflake_driver_path().is_some() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: sf_block_preflight\n\
         connections:\n\
         \x20 warehouse:\n\
         \x20   type: snowflake\n\
         \x20   host: acme-prod\n\
         \x20   database: ANALYTICS\n\
         steps:\n\
         \x20 - name: sf_gate\n\
         \x20   only_if: \"SELECT count(*) > 0 FROM warehouse.public.orders\"\n\
         \x20   steps:\n\
         \x20     - name: child\n\
         \x20       command: echo hi\n",
        &[],
    );
    let report = preflight_assets(dir.path(), true, &[], None, &[]).unwrap();
    let entries: Vec<&crate::local_assets::run_plan::PreflightPack> = report
        .satisfied
        .iter()
        .chain(&report.auto_download)
        .chain(&report.confirm_required)
        .chain(&report.corrupt)
        .collect();
    let sf = entries
        .into_iter()
        .find(|p| p.pack_id == pack_id)
        .expect("preflight_assets --force must include Snowflake driver pack for only_if block");
    assert_eq!(sf.steps, vec!["sf_gate".to_string()]);
}
