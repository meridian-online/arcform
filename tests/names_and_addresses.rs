//! `standardise_contact@1`, `reconcile@1` and `parse_international_address@1` run through
//! the real `arc` binary, on inputs whose answers are known. `parse-address`, for United
//! States addresses, is a SQL operation and is tested in `extension_operations.rs`.

#![cfg(feature = "cli")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// A Protocol folder whose first step runs `seed` and whose second is `step`.
fn protocol(seed: &str, step: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("seed.sql"), seed).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        format!(
            "name: names\nengine: duckdb\ndb: build/names.duckdb\nsteps:\n  - name: seed\n    \
             sql: seed.sql\n{step}"
        ),
    )
    .unwrap();
    dir
}

fn arc(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .envs(env.iter().copied())
        .args(args)
        .output()
        .expect("spawn arc")
}

fn said(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn runs(dir: &Path, args: &[&str], env: &[(&str, &str)]) {
    let out = arc(dir, args, env);
    assert!(out.status.success(), "arc {args:?}:\n{}", said(&out));
}

/// Each row of `sql` as its columns joined with `|`, a NULL as `-`.
fn rows(dir: &Path, sql: &str) -> Vec<String> {
    let conn = duckdb::Connection::open(dir.join("build/names.duckdb")).unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT concat_ws('|', *COLUMNS(lambda c: true)) FROM \
             (SELECT coalesce(COLUMNS(*)::VARCHAR, '-') FROM ({sql}))"
        ))
        .unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn standardise_contact_splits_names_and_writes_phone_numbers_one_way() {
    let dir = protocol(
        "CREATE OR REPLACE TABLE contacts AS SELECT * FROM (VALUES
           (1, 'DR. JOHN QUINCY PUBLIC JR.', '(02) 9374 4000', ['a']),
           (2, 'van der Berg, Anna', '+44 20 7031 3000', ['b']),
           (3, NULL, NULL, []),
           (4, '12345', 'call me', ['d']),
           (5, 'Grace Hopper', '+1 650-253-0000 ext. 123', ['e'])
         ) t(id, full_name, phone, tags);",
        "  - name: tidy\n    op: standardise_contact@1\n    with:\n      input: contacts\n      \
         output: tidy\n      name_column: full_name\n      phone_column: phone\n      \
         phone_region: AU\n",
    );
    runs(dir.path(), &["run"], &[]);
    assert_eq!(
        rows(
            dir.path(),
            "SELECT id, name_title, name_given, name_middle, name_family, name_suffix \
             FROM tidy ORDER BY id"
        ),
        [
            "1|Dr.|John|Quincy|Public|Jr.",
            "2|-|Anna|-|van der Berg|-",
            "3|-|-|-|-|-",
            "4|-|-|-|-|-",
            "5|-|Grace|-|Hopper|-",
        ]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT id, phone_e164, phone_national, phone_extension, phone_region, phone_valid, \
             tags FROM tidy ORDER BY id"
        ),
        [
            "1|+61293744000|(02) 9374 4000|-|AU|true|[a]",
            "2|+442070313000|020 7031 3000|-|GB|true|[b]",
            "3|-|-|-|-|-|[]",
            "4|-|-|-|-|false|[d]",
            "5|+16502530000|(650) 253-0000|123|US|true|[e]",
        ]
    );
}

/// One request the stub service received.
struct Asked {
    path: String,
    headers: HashMap<String, String>,
    queries: Value,
}

/// A reconciliation service on this machine, answering each request with the status,
/// headers and body `answer` gives for its number and its queries.
struct Service {
    url: String,
    asked: Arc<Mutex<Vec<Asked>>>,
}

type Answer = (u16, Vec<(&'static str, String)>, Value);

impl Service {
    fn start(answer: impl Fn(usize, &Value) -> Answer + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/reconcile", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                let mut headers = HashMap::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    let Some((name, value)) = line.trim_end().split_once(": ") else {
                        break;
                    };
                    headers.insert(name.to_ascii_lowercase(), value.to_string());
                }
                let length = headers["content-length"].parse().unwrap();
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let form: HashMap<_, _> = url::form_urlencoded::parse(&body).into_owned().collect();
                let queries: Value = serde_json::from_str(&form["queries"]).unwrap();
                let (status, extra, reply) = answer(n, &queries);
                seen.lock().unwrap().push(Asked {
                    path,
                    headers,
                    queries,
                });
                let reply = reply.to_string();
                let mut head = format!(
                    "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.len()
                );
                for (name, value) in extra {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                write!(stream, "{head}\r\n{reply}").unwrap();
            }
        });
        Service { url, asked }
    }

    fn step(&self, more: &str) -> String {
        format!(
            "  - name: match\n    op: reconcile@1\n    with:\n      input: banks\n      \
             output: matched\n      column: bank\n      service: {}\n      threshold: 90\n{more}",
            self.url
        )
    }
}

const BANKS: &str = "CREATE OR REPLACE TABLE banks AS SELECT * FROM (VALUES
   (1, 'Bundesbank'), (2, ' Norges Bank '), (3, 'Norges Bank'), (4, 'First Bank'),
   (5, 'Zzqq'), (6, NULL), (7, '  '), (8, 'Riksbank')) t(id, bank);";

/// What the stub knows: an outright match, a tie, a weak one, and nothing.
fn known(queries: &Value) -> Value {
    let candidate = |id: &str, name: &str, score: f64| {
        json!({ "id": id, "name": name, "score": score, "match": false,
                "type": [{ "id": "Q66344", "name": "central bank" }] })
    };
    queries
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, query)| {
            let result = match query["query"].as_str().unwrap() {
                "Bundesbank" => json!([
                    candidate("Q2", "Bundesbank building", 71.0),
                    candidate("Q1", "Deutsche Bundesbank", 98.5),
                ]),
                "Norges Bank" => json!([candidate("Q3", "Norges Bank", 100.0)]),
                "First Bank" => json!([
                    candidate("Q4", "First Bank", 100.0),
                    candidate("Q5", "First Bank", 100.0),
                ]),
                "Riksbank" => json!([candidate("Q6", "Reichsbank", 60.0)]),
                "Zzqq" => json!([]),
                other => panic!("asked about {other:?}"),
            };
            (key.clone(), json!({ "result": result }))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

#[test]
fn reconcile_asks_once_for_each_value_in_batches_and_marks_what_needs_review() {
    let service = Service::start(|_, queries| (200, vec![], known(queries)));
    let dir = protocol(
        BANKS,
        &service.step(
            "      candidates: lookup.candidates\n      type: Q66344\n      limit: 3\n      \
             batch_size: 2\n      headers: { X-Client: test }\n      \
             headers_env: { X-Api-Key: BANK_KEY }\n",
        ),
    );
    let key = [("BANK_KEY", "not-in-any-record-7f3a")];
    runs(dir.path(), &["run"], &key);
    assert_eq!(
        rows(
            dir.path(),
            "SELECT id, match_status, match_id, match_name, match_score FROM matched ORDER BY id"
        ),
        [
            "1|matched|Q1|Deutsche Bundesbank|98.5",
            "2|matched|Q3|Norges Bank|100.0",
            "3|matched|Q3|Norges Bank|100.0",
            "4|review|Q4|First Bank|100.0",
            "5|none|-|-|-",
            "6|-|-|-|-",
            "7|-|-|-|-",
            "8|review|Q6|Reichsbank|60.0",
        ]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT value, rank, id, types, score, service_match FROM lookup.candidates \
             ORDER BY value, rank"
        ),
        [
            "Bundesbank|1|Q1|central bank|98.5|false",
            "Bundesbank|2|Q2|central bank|71.0|false",
            "First Bank|1|Q4|central bank|100.0|false",
            "First Bank|2|Q5|central bank|100.0|false",
            "Norges Bank|1|Q3|central bank|100.0|false",
            "Riksbank|1|Q6|central bank|60.0|false",
        ]
    );
    {
        let asked = service.asked.lock().unwrap();
        let queries: Vec<&Value> = asked.iter().map(|a| &a.queries).collect();
        let query = |value: &str| json!({ "query": value, "limit": 3, "type": "Q66344" });
        assert_eq!(
            queries,
            [
                &json!({ "q0": query("Bundesbank"), "q1": query("First Bank") }),
                &json!({ "q0": query("Norges Bank"), "q1": query("Riksbank") }),
                &json!({ "q0": query("Zzqq") }),
            ]
        );
        for request in asked.iter() {
            assert_eq!(request.path, "/reconcile");
            assert_eq!(request.headers["x-client"], "test");
            assert_eq!(request.headers["x-api-key"], key[0].1);
        }
    }

    // Unchanged, the step is skipped and the service is not asked again.
    runs(dir.path(), &["run"], &key);
    assert_eq!(service.asked.lock().unwrap().len(), 3);
}

#[test]
fn reconcile_sends_a_busy_batch_again_and_keeps_the_last_tables_when_the_service_fails() {
    // The first run is told once to wait; every request after it is refused.
    let service = Service::start(|n, queries| match n {
        0 => (429, vec![("Retry-After", "0".into())], json!({})),
        1 => (200, vec![], known(queries)),
        _ => (400, vec![], json!({ "message": "no" })),
    });
    let dir = protocol(BANKS, &service.step("      candidates: found\n"));
    runs(dir.path(), &["run"], &[]);
    let matched = "SELECT count(*) FILTER (match_status = 'matched') FROM matched";
    assert_eq!(rows(dir.path(), matched), ["3"]);

    let spec = dir.path().join("arcform.yaml");
    let changed = std::fs::read_to_string(&spec)
        .unwrap()
        .replace("threshold: 90", "threshold: 10");
    std::fs::write(&spec, changed).unwrap();
    let out = arc(dir.path(), &["run"], &[]);
    assert!(!out.status.success());
    assert!(said(&out).contains("HTTP 400"), "{}", said(&out));
    // A refusal is final: asked once, not four times.
    assert_eq!(service.asked.lock().unwrap().len(), 3);
    assert_eq!(rows(dir.path(), matched), ["3"]);
    assert_eq!(rows(dir.path(), "SELECT count(*) FROM found"), ["6"]);
}

/// A step's `timeout_sec` ends it under the name the Protocol gives it, which is also the
/// one a failure hook is told, and leaves the last run's tables as they were.
#[test]
fn reconcile_out_of_time_names_its_step_and_keeps_the_last_table() {
    // The first run is answered; the second is told to wait longer than the step has.
    let service = Service::start(|n, queries| match n {
        0 => (200, vec![], known(queries)),
        _ => (429, vec![("Retry-After", "60".into())], json!({})),
    });
    let dir = protocol(BANKS, &service.step(""));
    runs(dir.path(), &["run"], &[]);
    let matched = "SELECT count(*) FILTER (match_status = 'matched') FROM matched";
    assert_eq!(rows(dir.path(), matched), ["3"]);

    times_out(dir.path(), "match", "threshold: 90", "threshold: 10");
    assert_eq!(service.asked.lock().unwrap().len(), 2);
    assert_eq!(rows(dir.path(), matched), ["3"]);
}

/// The last attempt a busy service is given ends at the step's limit too: that is a timeout,
/// not a service that failed four times.
#[test]
fn reconcile_out_of_time_on_its_last_attempt_is_a_timeout() {
    let service = Service::start(|n, queries| match n {
        0 => (200, vec![], known(queries)),
        1..=3 => (503, vec![("Retry-After", "0".into())], json!({})),
        _ => {
            std::thread::sleep(std::time::Duration::from_secs(30));
            (503, vec![], json!({}))
        }
    });
    let dir = protocol(BANKS, &service.step(""));
    runs(dir.path(), &["run"], &[]);
    times_out(dir.path(), "match", "threshold: 90", "threshold: 10");
    assert_eq!(service.asked.lock().unwrap().len(), 4);
}

/// Connecting counts towards the step's limit. 192.0.2.1 is set aside for documentation, so
/// nothing answers there. A network that says so at once times out waiting to ask again.
#[test]
fn reconcile_out_of_time_while_connecting_is_a_timeout() {
    let service = Service::start(|_, queries| (200, vec![], known(queries)));
    let dir = protocol(BANKS, &service.step(""));
    runs(dir.path(), &["run"], &[]);
    let started = std::time::Instant::now();
    times_out(dir.path(), "match", &service.url, "http://192.0.2.1/");
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(20), "took {took:?}");
    let matched = "SELECT count(*) FILTER (match_status = 'matched') FROM matched";
    assert_eq!(rows(dir.path(), matched), ["3"]);
}

/// Run the Protocol again with `from` changed to `to`, one second for its last step and a
/// failure hook, and check that `step` is reported as out of time everywhere.
fn times_out(dir: &Path, step: &str, from: &str, to: &str) {
    let spec = dir.join("arcform.yaml");
    let changed = std::fs::read_to_string(&spec).unwrap().replace(from, to);
    std::fs::write(
        &spec,
        format!(
            "{changed}    timeout_sec: 1\nhooks:\n  on_failure:\n    \
             name: tell\n    command: echo \"$ARC_FAILED_STEP\" > failed.txt\n"
        ),
    )
    .unwrap();
    let out = arc(dir, &["run"], &[]);
    assert!(!out.status.success(), "{}", said(&out));
    assert!(
        said(&out).contains(&format!("step '{step}' timed out")),
        "{}",
        said(&out)
    );
    let failed = std::fs::read_to_string(dir.join("failed.txt")).unwrap();
    assert_eq!(failed.trim(), step);
}

#[test]
fn reconcile_sees_a_tie_when_it_keeps_one_candidate() {
    // As a real service does, give no more candidates than each query asks for.
    let service = Service::start(|_, queries| {
        let mut reply = known(queries);
        for (key, query) in queries.as_object().unwrap() {
            let limit = query["limit"].as_u64().unwrap() as usize;
            let result = reply[key]["result"].as_array_mut().unwrap();
            result.truncate(limit);
        }
        (200, vec![], reply)
    });
    let seed = "CREATE OR REPLACE TABLE banks AS SELECT 'First Bank' AS bank;";
    let dir = protocol(
        seed,
        &service.step("      candidates: found\n      limit: 1\n"),
    );
    runs(dir.path(), &["run"], &[]);
    assert_eq!(
        rows(dir.path(), "SELECT match_status, match_id FROM matched"),
        ["review|Q4"]
    );
    assert_eq!(
        rows(dir.path(), "SELECT rank, id, name FROM found"),
        ["1|Q4|First Bank"]
    );
}

#[test]
fn reconcile_refuses_a_redirect_and_sends_nothing_to_where_it_points() {
    let elsewhere = Service::start(|_, queries| (200, vec![], known(queries)));
    let to = elsewhere.url.clone();
    let service = Service::start(move |_, _| (307, vec![("Location", to.clone())], json!({})));
    let dir = protocol(BANKS, &service.step(""));
    let out = arc(dir.path(), &["run"], &[]);
    assert!(!out.status.success());
    assert!(said(&out).contains(&elsewhere.url), "{}", said(&out));
    assert_eq!(service.asked.lock().unwrap().len(), 1);
    assert!(elsewhere.asked.lock().unwrap().is_empty());
}

#[test]
fn reconcile_refuses_a_column_the_input_already_has_before_it_asks_the_service() {
    let service = Service::start(|_, queries| (200, vec![], known(queries)));
    let seed =
        "CREATE OR REPLACE TABLE banks AS SELECT 'Bundesbank' AS bank, 'old' AS MATCH_STATUS;";
    let dir = protocol(seed, &service.step(""));
    let out = arc(dir.path(), &["run"], &[]);
    assert!(!out.status.success());
    assert!(
        said(&out).contains("'match_status' already exists in 'banks'"),
        "{}",
        said(&out)
    );
    assert!(service.asked.lock().unwrap().is_empty());
}

/// A view that fails part way through its rows: the step names the column it could not read.
#[test]
fn reconcile_says_which_column_it_could_not_read_and_asks_the_service_nothing() {
    let service = Service::start(|_, queries| (200, vec![], known(queries)));
    let seed = "CREATE OR REPLACE VIEW banks AS
                SELECT CAST(v AS INTEGER) AS bank FROM (VALUES ('1'), ('x')) t(v);";
    let dir = protocol(seed, &service.step(""));
    let out = arc(dir.path(), &["run"], &[]);
    assert!(!out.status.success());
    assert!(
        said(&out).contains("read column 'bank' from 'banks'"),
        "{}",
        said(&out)
    );
    assert!(service.asked.lock().unwrap().is_empty());
}

/// A step that cannot write its table says which operator failed, and which table.
#[test]
fn a_step_that_cannot_write_its_table_names_its_operator() {
    let service = Service::start(|_, queries| (200, vec![], known(queries)));
    let seed = format!("{BANKS}\nCREATE OR REPLACE VIEW matched AS SELECT 1 AS id;");
    let standardise = "  - name: names\n    op: standardise_contact@1\n    with:\n      \
                       input: banks\n      output: matched\n      name_column: bank\n";
    for (operator, step) in [
        ("reconcile", service.step("")),
        ("standardise_contact", standardise.to_string()),
    ] {
        let dir = protocol(&seed, &step);
        let out = arc(dir.path(), &["run"], &[]);
        assert!(!out.status.success());
        assert!(
            said(&out).contains(&format!("{operator}: write output table 'matched'")),
            "{}",
            said(&out)
        );
    }
}

/// `arc test` loads the matches and the candidates from files, and asks no service.
#[test]
fn a_protocol_that_matches_names_is_tested_from_fixtures_without_its_service() {
    let service = Service::start(|_, queries| (200, vec![], known(queries)));
    let key = "      headers_env: { X-Api-Key: BANK_KEY_NOT_SET }\n";
    for (more, fixtures) in [
        ("", "    match: matched.csv\n"),
        (
            "      candidates: lookup.candidates\n",
            "    matched: matched.csv\n    lookup.candidates: candidates.csv\n",
        ),
    ] {
        let dir = protocol(BANKS, &service.step(&format!("{more}{key}")));
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write(
            "matched.csv",
            "id,bank,match_status\n1,Bundesbank,matched\n",
        );
        write("candidates.csv", "value,rank,id\nBundesbank,1,Q1\n");
        let second = if more.is_empty() {
            ""
        } else {
            "    - SELECT 1 WHERE (SELECT id FROM lookup.candidates) IS DISTINCT FROM 'Q1'\n"
        };
        write(
            "tests.yaml",
            &format!(
                "- name: matches load\n  risk: a bank publishes unmatched\n  \
                 fixtures:\n{fixtures}  checks:\n    \
                 - SELECT 1 WHERE (SELECT match_status FROM matched) IS DISTINCT FROM 'matched'\n\
                 {second}"
            ),
        );
        runs(dir.path(), &["test"], &[]);
    }
    assert!(service.asked.lock().unwrap().is_empty());
}

/// Reads addresses from ten countries with libpostal's own model, which the test installs
/// from its release (763 MB) into `ARCFORM_ASSETS_DIR`, or this machine's store.
#[cfg(feature = "libpostal")]
#[test]
#[ignore = "downloads libpostal's 763 MB model; ci.yml's libpostal job runs it"]
fn parse_international_address_reads_addresses_from_several_countries() {
    let dir = protocol(
        "CREATE OR REPLACE TABLE places AS SELECT * FROM (VALUES
           (1, '221B Baker Street, London NW1 6XE, United Kingdom'),
           (2, 'Platz der Republik 1, 11011 Berlin, Deutschland'),
           (3, '55 Rue du Faubourg Saint-Honoré, 75008 Paris, France'),
           (4, 'Avenida Paulista 1578, São Paulo, SP, 01310-200, Brasil'),
           (5, '48 Pirrama Road, Pyrmont NSW 2009, Australia'),
           (6, 'Via del Corso 12, 00186 Roma, Italia'),
           (7, 'Calle de Alcalá 48, 28014 Madrid, España'),
           (8, 'Karl Johans gate 22, 0026 Oslo, Norge'),
           (9, '1600 Pennsylvania Avenue NW, Washington, DC 20500, USA'),
           (10, '10 Bayfront Avenue, Singapore 018956'),
           (11, NULL), (12, ' ')
         ) t(id, address);",
        "  - name: split\n    op: parse_international_address@1\n    with:\n      \
         input: places\n      output: split\n      column: address\n      prefix: a_\n",
    );
    runs(dir.path(), &["assets", "pull", "libpostal"], &[]);
    runs(dir.path(), &["run"], &[]);
    assert_eq!(
        rows(
            dir.path(),
            "SELECT id, a_house_number, a_road, a_city, a_postcode, a_country FROM split \
             ORDER BY id"
        ),
        [
            "1|221b|baker street|london|nw1 6xe|united kingdom",
            "2|1|platz der republik|berlin|11011|deutschland",
            "3|55|rue du faubourg saint-honoré|paris|75008|france",
            "4|1578|avenida paulista|são paulo|01310-200|brasil",
            "5|48|pirrama road|-|2009|australia",
            "6|12|via del corso|roma|00186|italia",
            "7|48|calle de alcalá|madrid|28014|españa",
            "8|22|karl johans gate|oslo|0026|norge",
            "9|1600|pennsylvania avenue nw|washington|20500|usa",
            "10|10|bayfront avenue|singapore|018956|-",
            "11|-|-|-|-|-",
            "12|-|-|-|-|-",
        ]
    );
    assert_eq!(
        rows(
            dir.path(),
            "SELECT a_suburb, a_state FROM split WHERE id = 5"
        ),
        ["pyrmont|nsw"]
    );
}

/// A table too large for the step's `timeout_sec` stops it part way through the rows.
#[cfg(feature = "libpostal")]
#[test]
#[ignore = "downloads libpostal's 753 MB model; ci.yml's libpostal job runs it"]
fn parse_international_address_out_of_time_names_its_step_and_keeps_the_last_table() {
    let dir = protocol(
        "CREATE OR REPLACE TABLE few AS SELECT '10 Bayfront Avenue, Singapore' AS address;
         CREATE OR REPLACE TABLE many AS
           SELECT i || ' Pirrama Road, Pyrmont NSW 2009, Australia' AS address
           FROM range(1000000) t(i);",
        "  - name: split_places\n    op: parse_international_address@1\n    with:\n      \
         input: few\n      output: split\n      column: address\n",
    );
    runs(dir.path(), &["assets", "pull", "libpostal"], &[]);
    runs(dir.path(), &["run"], &[]);
    let kept = "SELECT address_road FROM split";
    assert_eq!(rows(dir.path(), kept), ["bayfront avenue"]);

    times_out(dir.path(), "split_places", "input: few", "input: many");
    assert_eq!(rows(dir.path(), kept), ["bayfront avenue"]);
}

/// The operator is listed, checked and described in every build, and a build without
/// libpostal says so before it runs a step or downloads the model.
#[cfg(not(feature = "libpostal"))]
#[test]
fn a_build_without_libpostal_refuses_the_step_before_anything_runs_or_downloads() {
    let dir = protocol(
        "CREATE TABLE places AS SELECT '1 High St' AS address;",
        "  - name: split\n    op: parse_international_address@1\n    with:\n      \
         input: places\n      output: split\n      column: address\n",
    );
    let store = dir.path().join("assets");
    let out = arc(
        dir.path(),
        &["run", "--download-assets"],
        &[("ARCFORM_ASSETS_DIR", store.to_str().unwrap())],
    );
    assert!(!out.status.success());
    assert!(said(&out).contains("`libpostal` feature"), "{}", said(&out));
    assert!(!store.join("packs").exists());
    assert!(!dir.path().join("build/names.duckdb").exists());
}
