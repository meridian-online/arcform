//! Each kind of step and asset, driven through a real run.

use super::*;

// ---- The step kinds, driven through a real `run()` ------------------------

/// One run's executed steps, named by the command line or SQL body the engine was
/// handed. `engine_calls_for_one_run` counts calls; this says WHICH, which is what
/// distinguishes "the right step re-ran" from "something re-ran".
fn executed_bodies(dir: &Path, state: &MockStateBackend) -> Vec<String> {
    let engine = MockEngine::new();
    run(dir, &engine, state, false).unwrap();
    let calls = engine.calls.borrow();
    calls
        .iter()
        .filter_map(|c| match c {
            MockCall::Sql { sql_content, .. } => Some(sql_content.clone()),
            MockCall::Command { command, .. } => Some(command.clone()),
            MockCall::Preflight | MockCall::Platform | MockCall::Install { .. } => None,
        })
        .collect()
}

/// The shape the published `gleif` protocol ships and the shape this whole change
/// is about: a precondition-gated `command:` step declaring an ordering token,
/// and a `sql:` step reading the fetched bytes through a glob. `MockEngine` runs
/// neither, so the CSV is seeded here exactly as the command would have written
/// it; the freshly created `build/src` keeps the `modified_after` precondition
/// fresh, so the fetch skips throughout and the only thing that can mark `load`
/// stale is the glob.
fn glob_read_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  \
                    - name: fetch\n    command: \"echo fetch-into build/src\"\n    \
                    produces: [src_raw]\n    preconditions:\n      \
                    - modified_after: { path: build/src, period: 24h }\n  \
                    - name: load\n    sql: models/load.sql\n    depends_on: [src_raw]\n";
    setup_project(
        dir.path(),
        yaml,
        &[(
            "models/load.sql",
            "CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('build/src/*.csv');",
        )],
    );
    fs::create_dir_all(dir.path().join("build/src")).unwrap();
    fs::write(
        dir.path().join("build/src/data.csv"),
        b"lei,name\nA,Alpha\n",
    )
    .unwrap();
    dir
}

const LOAD_SQL: &str = "CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('build/src/*.csv');";

// The measured defect: neither end hashed the fetched bytes, so appending to,
// truncating or deleting the CSV each left `load` skipping at exit 0 with the
// built table still holding the original row. The producer does not hash it
// (a `command:` step's `produces:` is an ordering token with nothing on disk)
// and the consumer's read is a glob.
#[test]
fn test_glob_read_change_forces_the_reading_step_stale() {
    let dir = glob_read_project();
    let state = MockStateBackend::new();
    let csv = dir.path().join("build/src/data.csv");

    // Settle. Two warm runs, so "it re-ran" below is not just "it always runs".
    executed_bodies(dir.path(), &state);
    for warm in 1..=2 {
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "warm run {warm}: nothing changed, so nothing may execute"
        );
    }

    for (case, mutate) in [
        (
            "append",
            (|p: &Path| {
                let mut existing = fs::read(p).unwrap();
                existing.extend_from_slice(b"B,Beta\n");
                fs::write(p, existing).unwrap();
            }) as fn(&Path),
        ),
        ("truncate", |p: &Path| fs::write(p, b"").unwrap()),
        ("delete", |p: &Path| fs::remove_file(p).unwrap()),
    ] {
        mutate(&csv);
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![LOAD_SQL.to_string()],
            "{case}: the step reading build/src/*.csv must re-run, and the fetch \
                 above it must not — its precondition is still fresh and re-running \
                 it is the expensive answer this change exists not to give"
        );
        // Put the file back so each case starts from a settled run.
        fs::write(&csv, b"lei,name\nA,Alpha\n").unwrap();
        executed_bodies(dir.path(), &state);
    }

    // The control: with the CSV untouched, the same project settles again.
    assert_eq!(
        executed_bodies(dir.path(), &state),
        Vec::<String>::new(),
        "control: the re-runs above were the mutations, not the harness"
    );
}

/// A precondition-gated `command:` step reading `reads` and producing `produces`,
/// in a directory where the precondition is fresh, so only the artifact hash can
/// send it back to work.
fn gated_command(reads: &str, produces: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: test\nsteps:\n  - name: pull\n    command: \"echo pull-it\"\n    \
             depends_on: [\"{reads}\"]\n    produces: [\"{produces}\"]\n    \
             preconditions:\n      - modified_after: {{ path: build/src/data.csv, period: 24h }}\n"
    );
    setup_project(dir.path(), &yaml, &[]);
    fs::create_dir_all(dir.path().join("build/src")).unwrap();
    fs::write(dir.path().join("build/src/data.csv"), b"a\n1\n").unwrap();
    age_file(&dir.path().join("build/src/data.csv"), 48 * 3600);
    fs::write(dir.path().join("in.csv"), b"a\n1\n").unwrap();
    dir
}

// A URL a step reads is a `Remote` asset: when no validator can be obtained from the
// source (here an unreachable `.invalid` host), the step keeps rerunning on every run
// rather than settling into a skip, and the URL (read or produced) is never reported
// as a missing file. A command step is the hard case, because it leaves unreadable
// local names out of its hash instead of withholding it.
#[test]
fn test_a_step_reading_an_uncheckable_remote_asset_is_stale_on_every_run() {
    let dir = gated_command("https://example.invalid/b.csv", "out.txt");
    let state = MockStateBackend::new();
    // The first run executes (the precondition file is old) and records a baseline;
    // the runs after it are the ones that could settle into a skip.
    executed_bodies(dir.path(), &state);
    age_file(&dir.path().join("build/src/data.csv"), 0);
    for round in 1..=3 {
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec!["echo pull-it".to_string()],
            "warm run {round}: an uncheckable remote asset must keep rerunning"
        );
    }

    // The control: the same step reading a file settles to a skip, so the reruns
    // above are the URL and not the harness.
    let control = gated_command("in.csv", "out.txt");
    let control_state = MockStateBackend::new();
    executed_bodies(control.path(), &control_state);
    age_file(&control.path().join("build/src/data.csv"), 0);
    assert_eq!(
        executed_bodies(control.path(), &control_state),
        Vec::<String>::new(),
        "control: a step reading a file that has not changed skips"
    );
}

// A step whose only output is an uncheckable remote COPY target (here an S3 URL with
// no configured endpoint/credentials, or built without `opendal`) obtains no
// validator and keeps rerunning on warm runs. The SQL is one the recorded DuckDB
// answers hold (`COPY t TO 's3://b/out.parquet'`).
#[test]
fn test_a_step_producing_an_uncheckable_remote_asset_reruns_when_warm() {
    let dir = tempfile::tempdir().unwrap();
    let sql = crate::duckdb_lineage::recorded_steps::URL_COPY;
    setup_project(
        dir.path(),
        "name: test\nsteps:\n  - name: send\n    sql: models/send.sql\n",
        &[("models/send.sql", sql)],
    );
    let state = MockStateBackend::new();
    assert_eq!(executed_bodies(dir.path(), &state), vec![sql.to_string()]);
    for warm in 1..=2 {
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![sql.to_string()],
            "warm run {warm}: a remote output with no obtainable validator must rerun"
        );
    }
}

// A `file://` URL is remote too: arc never resolves it to a path, so a gated
// command step reading one must rerun rather than skip over a file that changed.
#[test]
fn test_a_gated_command_step_reading_a_file_url_reruns_when_warm() {
    let dir = gated_command("file:///abs/in.csv", "out.txt");
    let state = MockStateBackend::new();
    executed_bodies(dir.path(), &state);
    age_file(&dir.path().join("build/src/data.csv"), 0);
    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec!["echo pull-it".to_string()]
    );
}

// The produced side of the same rule, on the same gated command step: it reads a
// file that does not change, and only its remote output keeps it rerunning.
#[test]
fn test_a_gated_command_step_producing_a_remote_asset_reruns_when_warm() {
    let dir = gated_command("in.csv", "s3://bucket/out.parquet");
    let state = MockStateBackend::new();
    executed_bodies(dir.path(), &state);
    age_file(&dir.path().join("build/src/data.csv"), 0);
    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec!["echo pull-it".to_string()]
    );

    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    assert!(
        missing_declared_produces(&manifest.top_level_steps()[0], dir.path(), &graph).is_empty(),
        "a URL is not a file arc could find missing"
    );
}

#[cfg(feature = "http-fetch")]
mod remote_http_runner_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Clone)]
    struct MockRemoteState {
        status: u16,
        etag: Option<String>,
        last_modified: Option<String>,
        honour_conditionals: bool,
    }

    struct MockHttpRemote {
        addr: String,
        state: Arc<Mutex<MockRemoteState>>,
        hits: Arc<AtomicUsize>,
        last_request: Arc<Mutex<Option<String>>>,
    }

    impl MockHttpRemote {
        fn start(expected_path: &'static str, initial: MockRemoteState) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = format!("http://{}", listener.local_addr().unwrap());
            let state = Arc::new(Mutex::new(initial));
            let hits = Arc::new(AtomicUsize::new(0));
            let last_request = Arc::new(Mutex::new(None));

            let state_bg = Arc::clone(&state);
            let hits_bg = Arc::clone(&hits);
            let req_bg = Arc::clone(&last_request);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut stream = stream;
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        continue;
                    }
                    let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    *req_bg.lock().unwrap() = Some(raw.clone());

                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let mut if_none_match = None;
                    let mut if_modified_since = None;
                    for line in raw.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("if-none-match") {
                                if_none_match = Some(v.trim().to_string());
                            } else if k.eq_ignore_ascii_case("if-modified-since") {
                                if_modified_since = Some(v.trim().to_string());
                            }
                        }
                    }

                    let reply = if path != expected_path {
                        "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        let s = state_bg.lock().unwrap().clone();
                        let not_modified = s.status == 200
                            && s.honour_conditionals
                            && (matches!((if_none_match.as_deref(), s.etag.as_deref()), (Some(a), Some(b)) if a == b)
                                || (if_none_match.is_none()
                                    && matches!((if_modified_since.as_deref(), s.last_modified.as_deref()), (Some(a), Some(b)) if a == b)));
                        if not_modified {
                            "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
                        } else {
                            let reason = if s.status == 200 { "OK" } else { "Not Found" };
                            let mut r = format!("HTTP/1.1 {} {reason}\r\n", s.status);
                            if let Some(ref etag) = s.etag {
                                r.push_str(&format!("ETag: {etag}\r\n"));
                            }
                            if let Some(ref lm) = s.last_modified {
                                r.push_str(&format!("Last-Modified: {lm}\r\n"));
                            }
                            r.push_str("Connection: close\r\n\r\n");
                            r
                        }
                    };
                    let _ = stream.write_all(reply.as_bytes());
                }
            });

            MockHttpRemote {
                addr,
                state,
                hits,
                last_request,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("{}{}", self.addr, path)
        }
    }

    #[test]
    fn test_sql_step_reading_http_url_skips_when_etag_unchanged_and_reruns_on_change() {
        let server = MockHttpRemote::start(
            "/Data/Report.CSV",
            MockRemoteState {
                status: 200,
                etag: Some("\"v1\"".to_string()),
                last_modified: None,
                honour_conditionals: true,
            },
        );
        let url = server.url("/Data/Report.CSV");
        let load_sql = "CREATE TABLE customers (id INT);";
        let summary_sql = "CREATE TABLE summary AS SELECT count(*) FROM customers;";

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    \
                     depends_on: [\"{url}\"]\n  \
                     - name: summary\n    sql: models/summary.sql\n"
            ),
            &[
                ("models/load.sql", load_sql),
                ("models/summary.sql", summary_sql),
            ],
        );
        let state = MockStateBackend::new();

        // Run 1: both execute and baseline the remote ETag.
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![load_sql.to_string(), summary_sql.to_string()]
        );

        // Run 2: server answers 304 to conditional HEAD for mixed-case path -> both skip.
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "unchanged HTTP source must skip both the reader and its downstream step"
        );
        let last = server.last_request.lock().unwrap().clone().unwrap();
        assert!(
            last.starts_with("HEAD /Data/Report.CSV "),
            "URL case must be preserved in the HEAD probe: {last}"
        );
        assert!(
            last.to_ascii_lowercase().contains("if-none-match: \"v1\""),
            "staleness probe must send conditional If-None-Match: {last}"
        );

        // Mutate server ETag -> Run 3 reruns both load and summary.
        server.state.lock().unwrap().etag = Some("\"v2\"".to_string());
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![load_sql.to_string(), summary_sql.to_string()],
            "changed ETag must rerun the reading step and propagate downstream"
        );

        // Run 4: unchanged at v2 -> both skip again.
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "unchanged at new ETag must skip again"
        );
    }

    #[test]
    fn test_sql_step_reading_http_url_uses_last_modified_and_reruns_when_server_gives_neither() {
        let server = MockHttpRemote::start(
            "/feed.csv",
            MockRemoteState {
                status: 200,
                etag: None,
                last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".to_string()),
                honour_conditionals: false,
            },
        );
        let url = server.url("/feed.csv");
        let load_sql = "SELECT 1;";

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    \
                     depends_on: [\"{url}\"]\n"
            ),
            &[("models/load.sql", load_sql)],
        );
        let state = MockStateBackend::new();

        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![load_sql.to_string()]
        );
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "matching Last-Modified skips even when server ignores conditionals"
        );

        server.state.lock().unwrap().last_modified =
            Some("Tue, 02 Jan 2026 00:00:00 GMT".to_string());
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![load_sql.to_string()],
            "newer Last-Modified triggers rerun"
        );

        // Drop both validators -> must keep rerunning every time.
        server.state.lock().unwrap().last_modified = None;
        for round in 1..=3 {
            assert_eq!(
                executed_bodies(dir.path(), &state),
                vec![load_sql.to_string()],
                "round {round}: server offering neither ETag nor Last-Modified must rerun"
            );
        }
    }

    #[test]
    fn test_sql_step_producing_remote_url_skips_when_checkable_and_reruns_when_changed_or_missing()
    {
        let server = MockHttpRemote::start(
            "/out.parquet",
            MockRemoteState {
                status: 200,
                etag: Some("\"out-1\"".to_string()),
                last_modified: None,
                honour_conditionals: true,
            },
        );
        let url = server.url("/out.parquet");
        let send_sql = "SELECT 1;";

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: test\nsteps:\n  - name: send\n    sql: models/send.sql\n    \
                     produces: [\"{url}\"]\n"
            ),
            &[("models/send.sql", send_sql)],
        );
        let state = MockStateBackend::new();

        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![send_sql.to_string()]
        );
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "checkable remote output skips while its ETag holds"
        );

        server.state.lock().unwrap().etag = Some("\"out-2\"".to_string());
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![send_sql.to_string()],
            "changed remote output ETag forces rerun"
        );

        server.state.lock().unwrap().status = 404;
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![send_sql.to_string()],
            "missing remote output forces rerun"
        );
    }

    #[test]
    fn test_would_run_does_not_probe_remote_and_marks_settled_remote_step_undecided() {
        let server = MockHttpRemote::start(
            "/data.csv",
            MockRemoteState {
                status: 200,
                etag: Some("\"v1\"".to_string()),
                last_modified: None,
                honour_conditionals: true,
            },
        );
        let url = server.url("/data.csv");
        let load_sql = "CREATE TABLE customers (id INT);";
        let summary_sql = "CREATE TABLE summary AS SELECT count(*) FROM customers;";

        let dir = tempfile::tempdir().unwrap();
        setup_project(
            dir.path(),
            &format!(
                "name: test\ndb: state.duckdb\nsteps:\n  - name: load\n    sql: models/load.sql\n    \
                     depends_on: [\"{url}\"]\n  \
                     - name: summary\n    sql: models/summary.sql\n"
            ),
            &[
                ("models/load.sql", load_sql),
                ("models/summary.sql", summary_sql),
            ],
        );

        let manifest = Manifest::load(dir.path()).unwrap();
        let graph = AssetGraph::build(&manifest, dir.path());
        let backend = state::DuckDbStateBackend::for_protocol(&manifest, dir.path()).unwrap();
        let engine = MockEngine::new();
        run(dir.path(), &engine, &backend, false).unwrap();

        let hits_before = server.hits.load(Ordering::SeqCst);
        let would = would_run(&manifest, dir.path(), &graph).unwrap();
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            hits_before,
            "would_run must not touch the network"
        );
        assert!(would.stale.is_empty(), "stale={:?}", would.stale);
        assert!(would.undecided.contains("load"), "{:?}", would.undecided);
        assert!(
            would.undecided.contains("summary"),
            "downstream of undecided remote step must be undecided: {:?}",
            would.undecided
        );
    }
}

/// A `umap_project` step that persists its fitted projection, staged in a
/// directory with the fit and the input already on disk and a settled prior run
/// recorded. Never executed — `run()` would spawn `uv` and fit a real UMAP — so
/// everything here drives `compute_staleness` directly, which is the function
/// that decides whether a second run re-does the fit or finds it.
fn persisted_fit_project(declare_fit: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let fit_line = if declare_fit {
        "\n      fit: build/homes.fit"
    } else {
        ""
    };
    let yaml = format!(
        "name: test\nsteps:\n  - name: project\n    op: umap_project@1\n    with:\n      \
             input: build/homes.parquet\n      columns: [longitude, latitude]\n      \
             out: build/mapped.parquet{fit_line}\n"
    );
    setup_project(dir.path(), &yaml, &[]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/homes.parquet"), b"PAR1-input").unwrap();
    fs::write(dir.path().join("build/mapped.parquet"), b"PAR1-output").unwrap();
    fs::write(dir.path().join("build/homes.fit"), b"pickled-reducer").unwrap();
    dir
}

/// Record the state a successful run would have left, so the NEXT call to
/// `compute_staleness` is a warm one. This is the same pair `run()` records —
/// the op step's config hash and its artifact hash under the same `Unreadable`
/// policy — computed here rather than by executing the step.
fn settle(dir: &Path, state: &MockStateBackend) {
    let manifest = crate::manifest::Manifest::load(dir).unwrap();
    let asset_graph = AssetGraph::build(&manifest, dir);
    let all_produced = all_produced_assets(&asset_graph);
    for step in manifest.top_level_steps() {
        let artifact = produced_artifact_hash(
            step,
            dir,
            &asset_graph,
            &all_produced,
            Unreadable::for_step(step),
        )
        .unwrap_or_else(|| "MISSING".to_string());
        state
            .record_step(
                &step.name,
                RanWith {
                    sql_hash: &op_config_hash(step, dir).unwrap_or_default(),
                    artifact_hash: &artifact,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
    }
}

/// With no environment, no precondition is evaluated: a hash-clean step that has one
/// is undecided, as is a fresh step downstream of it, but a step a stale upstream
/// step makes stale is stale and not undecided, since it would run whatever its
/// preconditions say.
#[test]
fn without_an_environment_a_precondition_leaves_a_step_undecided_unless_it_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: undecided\nengine: duckdb\nsteps:\n\
             \x20 - name: upstream\n    command: \"true\"\n    produces: [up]\n\
             \x20 - name: writer\n    command: \"true\"\n    depends_on: [up]\n    produces: [written]\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n\
             \x20 - name: after\n    command: \"true\"\n    depends_on: [written]\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n\
             \x20 - name: alone\n    command: \"true\"\n    produces: [apart]\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n\
             \x20 - name: below_alone\n    sql: models/below.sql\n    depends_on: [apart]\n\
             \x20 - name: edited\n    command: \"true\"\n\
             \x20   preconditions:\n      - command: \"touch evaluated\"\n",
        &[("models/below.sql", "SELECT 1;\n")],
    );
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let asset_graph = AssetGraph::build(&manifest, dir.path());
    let all_produced = all_produced_assets(&asset_graph);
    // Every step is left as a successful run leaves it, hash-clean, but `edited`,
    // whose command changed since: hash-stale. `upstream` has no preconditions, so
    // it always runs.
    let state = MockStateBackend::new();
    for step in manifest.top_level_steps() {
        let config = match step.sql_file() {
            Some(sql) => state::content_hash(&fs::read(dir.path().join(sql)).unwrap()),
            None if step.name == "edited" => "an earlier command".to_string(),
            None => command_config_hash(step),
        };
        let artifact = produced_artifact_hash(
            step,
            dir.path(),
            &asset_graph,
            &all_produced,
            Unreadable::for_step(step),
        )
        .unwrap_or_default();
        state
            .record_step(
                &step.name,
                RanWith {
                    sql_hash: &config,
                    artifact_hash: &artifact,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
    }

    let no_strip = std::collections::BTreeSet::new();
    let staleness = compute_staleness(&mut StalenessInputs {
        protocol: ProtocolAssets {
            manifest: &manifest,
            dir: dir.path(),
            source_dir: dir.path(),
            state: &state,
            asset_graph: &asset_graph,
            all_produced: &all_produced,
        },
        force: false,
        no_publish: false,
        env: None,
        strip_env: &no_strip,
        secret_resolver: None,
        scrubber: None,
        resolved_params: &HashMap::new(),
        packs: &PackPlan::default(),
        step_needs: None,
        external_cache: None,
        only: None,
    })
    .unwrap();
    let sorted = |set: &std::collections::HashSet<String>| {
        let mut names: Vec<String> = set.iter().cloned().collect();
        names.sort();
        names
    };
    // A hash-stale step runs whatever its preconditions say, so it is stale.
    assert_eq!(
        sorted(&staleness.stale),
        ["after", "edited", "upstream", "writer"]
    );
    assert_eq!(sorted(&staleness.undecided), ["alone", "below_alone"]);
    assert!(
        !dir.path().join("evaluated").exists(),
        "no precondition is evaluated without an environment"
    );
}

/// Is the `project` step stale right now?
fn project_is_stale(dir: &Path, state: &MockStateBackend) -> bool {
    let manifest = crate::manifest::Manifest::load(dir).unwrap();
    let asset_graph = AssetGraph::build(&manifest, dir);
    let all_produced = all_produced_assets(&asset_graph);
    let env = HashMap::new();
    let no_strip = std::collections::BTreeSet::new();
    compute_staleness(&mut StalenessInputs {
        protocol: ProtocolAssets {
            manifest: &manifest,
            dir,
            source_dir: dir,
            state,
            asset_graph: &asset_graph,
            all_produced: &all_produced,
        },
        force: false,
        no_publish: false,
        env: Some(&env),
        strip_env: &no_strip,
        secret_resolver: None,
        scrubber: None,
        resolved_params: &env,
        packs: &PackPlan::default(),
        step_needs: None,
        external_cache: None,
        only: None,
    })
    .unwrap()
    .stale
    .contains("project")
}

/// The claim at the layer it lives in: a Protocol that declares `fit:` gets a
/// second run that FINDS the fitted projection rather than re-doing it, and a fit
/// that is gone or has been rewritten sends the step back to work.
///
/// This is the half of the claim no Python test can reach and no `uv` is needed
/// for. `operators/umap_project/test_umap_project_fit.py` proves that the script,
/// handed a fit, places rows into it; what it cannot see is whether arc ever
/// reaches the script a second time, or reports the step clean over a fit
/// somebody deleted. That is `compute_staleness`'s answer, and it is an answer
/// only because the operator declares the fit — hence the control below, which
/// is the same project with the field omitted.
#[test]
fn a_declared_fit_makes_the_second_run_find_it_and_a_missing_one_refit() {
    let dir = persisted_fit_project(true);
    let state = MockStateBackend::new();
    let fit = dir.path().join("build/homes.fit");
    settle(dir.path(), &state);

    assert!(
        !project_is_stale(dir.path(), &state),
        "nothing changed, so the second run must find the fit and skip — a step \
             that goes stale here refits on every run and the map never holds still"
    );

    fs::remove_file(&fit).unwrap();
    assert!(
        project_is_stale(dir.path(), &state),
        "a fit that is GONE must send the step back to work. Reporting clean here \
             would leave the graph asserting a fitted projection exists while nothing \
             is on disk, and the next append would have nothing to place into"
    );

    fs::write(&fit, b"pickled-reducer").unwrap();
    assert!(
        !project_is_stale(dir.path(), &state),
        "control: putting the same bytes back settles the step again, so the \
             re-run above was the missing file and not the harness"
    );

    fs::write(&fit, b"pickled-reducer-but-edited").unwrap();
    assert!(
        project_is_stale(dir.path(), &state),
        "a fit whose BYTES moved is a different layout, and a step that skipped \
             here would ship coordinates drawn from a projection its own state has \
             never seen"
    );
}

/// The control, and it is what makes the test above about the declaration rather
/// than about the file. Identical project with `fit:` omitted: the same file on
/// disk, deleted the same way, and the step stays clean — because nothing in the
/// manifest ever said the step was answerable for it.
#[test]
fn an_undeclared_fit_is_a_file_arc_cannot_see() {
    let dir = persisted_fit_project(false);
    let state = MockStateBackend::new();
    settle(dir.path(), &state);

    assert!(
        !project_is_stale(dir.path(), &state),
        "a settled run with no `fit:` is clean, as it was before the field existed"
    );

    fs::remove_file(dir.path().join("build/homes.fit")).unwrap();
    assert!(
        !project_is_stale(dir.path(), &state),
        "with no `fit:` declared, deleting the file changes nothing arc can see — \
             which is exactly why the declaration is the work here, and not a \
             restatement of what the operator already did"
    );
}

/// What the `produces` half of the fit declaration buys, which is NOT the
/// staleness the two tests above measure.
///
/// Deleting `record_produces` from the operator and re-running those two leaves
/// both green, because `produced_artifact_hash` folds in a step's produces AND the
/// reads that nothing in the manifest produces — either declaration alone puts the
/// fit's bytes in the hash. So the `produces` side needs a test of its own or it
/// is decoration that two passing tests appear to cover.
///
/// It buys answerability. `missing_declared_produces` is what `run` consults after
/// a step reports success, and it reads `produces` only: a run that "succeeded"
/// and left no fit on disk is named on stderr rather than exiting 0 in silence.
/// That is the shape of an operator handed `fit:` and ignoring it, and read-only
/// the fit would be indistinguishable from an input the step never had to make.
#[test]
fn a_fit_a_run_claims_to_have_written_and_did_not_is_named() {
    let dir = persisted_fit_project(true);
    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let asset_graph = AssetGraph::build(&manifest, dir.path());
    let step = manifest
        .top_level_steps()
        .iter()
        .find(|s| s.name == "project")
        .unwrap();

    assert!(
        missing_declared_produces(step, dir.path(), &asset_graph).is_empty(),
        "with the fit on disk there is nothing to report"
    );

    fs::remove_file(dir.path().join("build/homes.fit")).unwrap();
    assert_eq!(
        missing_declared_produces(step, dir.path(), &asset_graph),
        vec!["build/homes.fit".to_string()],
        "a step that declared a fit and left none has to be named — by the fit's \
             own path, so the reader knows which of the step's outputs is missing"
    );
}

/// A precondition-gated `command:` step whose `produces:` is a real path a
/// downstream `sql:` step reads. The consumer drops that read (a producer owns
/// it), so if the producer does not hash it, nothing does.
fn command_produces_file_project(command: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "name: test\nsteps:\n  \
             - name: fetch\n    command: \"{command}\"\n    \
             produces: [build/src/data.csv]\n    preconditions:\n      \
             - modified_after: {{ path: build/src/data.csv, period: 24h }}\n  \
             - name: load\n    sql: models/load.sql\n    depends_on: [build/src/data.csv]\n"
    );
    setup_project(
        dir.path(),
        &yaml,
        &[("models/load.sql", "CREATE OR REPLACE TABLE t AS SELECT 1;")],
    );
    fs::create_dir_all(dir.path().join("build/src")).unwrap();
    fs::write(
        dir.path().join("build/src/data.csv"),
        b"lei,name\nA,Alpha\n",
    )
    .unwrap();
    // Age the file past the precondition's window so the FIRST run executes the
    // step and records a baseline. `MockEngine` runs no command, so the seeded
    // file stands in for what the command would have written. Without this the
    // step skips on its precondition from cold, never records anything, and the
    // artifact hash has nothing to compare against — which is itself the
    // behaviour `test_pre_command_with_fresh_precondition_skipped` pins.
    age_file(&dir.path().join("build/src/data.csv"), 48 * 3600);
    dir
}

/// Set a file's modification time `seconds` into the past, so a `modified_after`
/// precondition reads it as stale.
fn age_file(path: &Path, seconds: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

// The producer half, on its own: the file a `command:` step declares it produces
// is rewritten, emptied and deleted underneath it, and each has to re-run the
// step AND the step downstream of it. Before this, a command step recorded an
// empty artifact hash and `compute_staleness` returned before ever asking for
// one, so all three skipped at exit 0.
#[test]
fn test_command_step_produced_file_change_forces_it_and_its_consumer_stale() {
    let dir = command_produces_file_project("echo fetch-into build/src");
    let state = MockStateBackend::new();
    let csv = dir.path().join("build/src/data.csv");
    let fetch = "echo fetch-into build/src".to_string();
    let load = "CREATE OR REPLACE TABLE t AS SELECT 1;".to_string();

    // Run 1 executes the step (the seeded file is older than the precondition's
    // window) and records the artifact hash. `MockEngine` runs no command, so
    // stand in for the write the real command would have done by bringing the
    // file's mtime forward — its CONTENT is unchanged, so the recorded hash still
    // describes what is on disk and only the precondition moves.
    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec![fetch.clone(), load.clone()],
        "run 1: the precondition is stale, so the step runs and records a baseline"
    );
    age_file(&csv, 0);
    for warm in 1..=2 {
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "warm run {warm}: a settled command step must skip"
        );
    }

    // `rewrite` and `truncate` both leave the mtime at NOW, so the
    // `modified_after` precondition stays FRESH through them and the artifact
    // hash is the only thing that can mark the step stale. `delete` is caught by
    // the precondition as well — it is asserted because it is one of the three
    // mutations the defect was measured on, not because it isolates this
    // mechanism.
    for (case, mutate) in [
        (
            "rewrite",
            (|p: &Path| fs::write(p, b"lei,name\nZ,Zeta\n").unwrap()) as fn(&Path),
        ),
        ("truncate", |p: &Path| fs::write(p, b"").unwrap()),
        ("delete", |p: &Path| fs::remove_file(p).unwrap()),
    ] {
        mutate(&csv);
        assert_eq!(
            executed_bodies(dir.path(), &state),
            vec![fetch.clone(), load.clone()],
            "{case}: the command step that declared build/src/data.csv must re-run, \
                 and the sql step reading it must be dragged with it"
        );
        fs::write(&csv, b"lei,name\nA,Alpha\n").unwrap();
        executed_bodies(dir.path(), &state);
    }

    assert_eq!(
        executed_bodies(dir.path(), &state),
        Vec::<String>::new(),
        "control: untouched, it settles"
    );
}

// The third thing a precondition-gated command step could change under and not
// notice: its own command line. A `sql:` step hashes its file and an `op:` step
// hashes its `with:` block; a command step hashed nothing, so editing the
// manifest left the old command's output standing at `[skip: precondition_*]`.
#[test]
fn test_command_line_edit_forces_the_command_step_stale() {
    let dir = command_produces_file_project("echo fetch-into build/src");
    let state = MockStateBackend::new();

    executed_bodies(dir.path(), &state);
    age_file(&dir.path().join("build/src/data.csv"), 0);
    assert_eq!(
        executed_bodies(dir.path(), &state),
        Vec::<String>::new(),
        "settled"
    );

    let yaml = fs::read_to_string(dir.path().join("arcform.yaml")).unwrap();
    fs::write(
        dir.path().join("arcform.yaml"),
        yaml.replace(
            "echo fetch-into build/src",
            "echo fetch-into build/src --v2",
        ),
    )
    .unwrap();

    // The step reading its file is not dragged with it: the mock engine writes
    // nothing, so the file holds the bytes that step last read.
    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec!["echo fetch-into build/src --v2".to_string()],
        "the edited command line must re-run its step"
    );
    assert_eq!(
        executed_bodies(dir.path(), &state),
        Vec::<String>::new(),
        "and settle again on the new command line, rather than re-running forever"
    );
}

// The cost this change deliberately does NOT pay, pinned so it cannot be paid by
// accident. A `command:` step declaring an ordering token — the shape EVERY
// precondition-gated command step in `examples/` ships, counted by
// `every_precondition_gated_command_step_in_the_examples_declares_an_ordering_token`
// below — must keep skipping on its preconditions. Withholding the hash there
// instead would re-run a fetch on every single run; in the published `gleif`
// protocol that fetch is a 470 MB download the precondition exists to avoid.
#[test]
fn test_an_ordering_token_on_a_command_step_does_not_force_it_to_refetch() {
    let dir = glob_read_project();
    let state = MockStateBackend::new();

    executed_bodies(dir.path(), &state);
    for warm in 1..=3 {
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "warm run {warm}: `produces: [src_raw]` names nothing on disk, and that \
                 must leave the fetch's skip to its precondition rather than turning \
                 every run into a re-fetch"
        );
    }
}

/// A precondition-gated `command:` step declaring an ordering token — a
/// `produces:` name with no file behind it — seeded so that its FIRST run
/// executes and records a baseline. Without prior state the step is left to its
/// preconditions before the artifact hash is consulted at all, so a project that
/// never runs the step cannot say anything about how an unreadable name is
/// treated.
fn ordering_token_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  \
                    - name: fetch\n    command: \"echo fetch-into build/src\"\n    \
                    produces: [src_raw]\n    preconditions:\n      \
                    - modified_after: { path: build/src/data.csv, period: 24h }\n";
    setup_project(dir.path(), yaml, &[]);
    fs::create_dir_all(dir.path().join("build/src")).unwrap();
    fs::write(
        dir.path().join("build/src/data.csv"),
        b"lei,name\nA,Alpha\n",
    )
    .unwrap();
    age_file(&dir.path().join("build/src/data.csv"), 48 * 3600);
    dir
}

// The cost this change deliberately does NOT pay, pinned from the side that can
// actually observe it. `produces: [src_raw]` names nothing on disk, the step has
// run and recorded a baseline, and it must still settle to a skip. Treating that
// unreadable name the way a `sql:` step's is treated — withholding the hash and
// forcing staleness — turns every precondition-gated fetch in `examples/` into an
// unconditional re-run, and in the published `gleif` protocol that fetch is a
// 470 MB download the precondition exists to avoid.
#[test]
fn test_an_ordering_token_command_step_with_prior_state_still_skips() {
    let dir = ordering_token_project();
    let state = MockStateBackend::new();
    let fetch = "echo fetch-into build/src".to_string();

    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec![fetch.clone()],
        "run 1: the precondition is stale, so the step runs and records a baseline"
    );
    age_file(&dir.path().join("build/src/data.csv"), 0);

    for warm in 1..=3 {
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "warm run {warm}: an unreadable `produces:` on a command step leaves the \
                 skip to its precondition rather than turning every run into a re-fetch"
        );
    }

    // The control, so the skips above are this configuration and not a step that
    // can no longer be marked stale at all: the same step with a `produces:` its
    // work really does write DOES notice that file changing.
    let real = command_produces_file_project("echo fetch-into build/src");
    let real_state = MockStateBackend::new();
    executed_bodies(real.path(), &real_state);
    age_file(&real.path().join("build/src/data.csv"), 0);
    assert_eq!(
        executed_bodies(real.path(), &real_state),
        Vec::<String>::new()
    );
    fs::write(real.path().join("build/src/data.csv"), b"changed").unwrap();
    assert_eq!(
        executed_bodies(real.path(), &real_state).first(),
        Some(&"echo fetch-into build/src".to_string()),
        "control: a readable declared produces: is still hashed and still bites"
    );
}

// The claim the `Unreadable::LeavesTheNameOut` doc comment rests on, counted from
// the manifests rather than asserted in prose. If a new example arrives whose
// precondition-gated command step declares a real path, this number moves and the
// comment has to move with it.
#[test]
fn every_precondition_gated_command_step_in_the_examples_declares_an_ordering_token() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut dirs: Vec<std::path::PathBuf> = fs::read_dir(&examples)
        .expect("examples/ is checked in")
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("arcform.yaml").is_file())
        .collect();
    dirs.sort();
    assert!(
        !dirs.is_empty(),
        "examples/ must hold at least one protocol"
    );

    let mut gated = 0usize;
    let mut tokens = 0usize;
    for d in &dirs {
        let manifest = crate::manifest::Manifest::load(d)
            .unwrap_or_else(|e| panic!("{} does not load: {e}", d.display()));
        for step in manifest.top_level_steps() {
            if step.command.is_none() || step.preconditions.is_empty() {
                continue;
            }
            gated += 1;
            // An ordering token by SPELLING — a separator-free name, which is
            // what the manifests carry and what a checked-in test can see
            // without the build directories those steps would write into.
            if !step.produces.is_empty() && step.produces.iter().all(|p| !p.contains(['/', '\\'])) {
                tokens += 1;
            }
        }
    }
    assert_eq!(
        gated, 2,
        "precondition-gated command steps across examples/"
    );
    assert_eq!(
        tokens, gated,
        "every one of them declares a separator-free `produces:` — the ordering \
             token shape `Unreadable::LeavesTheNameOut` is built around"
    );
}

/// A `produces:` and a `depends_on:` that each end in a path separator, on two
/// steps with no dependency between them so each can be attributed on its own.
/// Both directories are seeded: `MockEngine` executes no SQL, so they stand in
/// for what a partitioned write and an upstream tool would have left there.
///
/// Declared BY HAND on purpose. SQL introspection types a `COPY … PARTITION_BY`
/// destination as a directory from the COPY options, and `declared_kind` keeps
/// the first kind recorded for a name — so a directory the manifest's own SQL
/// also writes is typed by the parser and says nothing about
/// `default_kind_for_declared_name`. Neither name here appears in any SQL.
fn trailing_separator_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  \
                    - name: emit\n    sql: models/emit.sql\n    \
                    produces: [build/parts_out/]\n  \
                    - name: consume\n    sql: models/consume.sql\n    \
                    depends_on: [build/parts_in/]\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            (
                "models/emit.sql",
                "CREATE OR REPLACE TABLE emitted AS SELECT 1;",
            ),
            (
                "models/consume.sql",
                "CREATE OR REPLACE TABLE consumed AS SELECT 2;",
            ),
        ],
    );
    fs::create_dir_all(dir.path().join("build/parts_out")).unwrap();
    fs::create_dir_all(dir.path().join("build/parts_in")).unwrap();
    fs::write(dir.path().join("build/parts_out/year=2024.parquet"), b"out").unwrap();
    fs::write(dir.path().join("build/parts_in/year=2024.parquet"), b"in").unwrap();
    dir
}

const EMIT: &str = "CREATE OR REPLACE TABLE emitted AS SELECT 1;";

const CONSUME: &str = "CREATE OR REPLACE TABLE consumed AS SELECT 2;";

// A name ending in a separator is a directory, driven through a real `run()` over
// a sequence rather than asserted off the classifier's return value. Reading the
// separator as part of a FILE name makes `fs::read` error on a directory,
// `produced_artifact_hash` withhold the hash, and both steps re-run on every run
// at exit 0 — expensive rather than wrong, which is why nothing caught it, and
// silent on the `depends_on:` side because `missing_declared_produces` reports
// the `produces:` side only.
#[test]
fn test_a_trailing_separator_asset_settles_through_a_real_run() {
    let dir = trailing_separator_project();
    let state = MockStateBackend::new();

    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec![EMIT.to_string(), CONSUME.to_string()],
        "run 1: nothing has run yet"
    );
    // Four warm runs, not one: a step that re-ran once and then went quiet and a
    // step that never settles are the two things being told apart, and only a
    // sequence tells them apart.
    for warm in 2..=5 {
        assert_eq!(
            executed_bodies(dir.path(), &state),
            Vec::<String>::new(),
            "run {warm}: `build/parts_out/` and `build/parts_in/` are directories \
                 that are there and unchanged, so neither step may execute"
        );
    }
}

// The control for the test above, and the reason settling is not enough on its
// own: a name dropped out of the staleness question altogether would settle too.
// Each directory's contents must still decide its own step, and only its own.
#[test]
fn test_a_trailing_separator_asset_is_still_hashed_by_its_contents() {
    let dir = trailing_separator_project();
    let state = MockStateBackend::new();
    executed_bodies(dir.path(), &state);
    assert_eq!(executed_bodies(dir.path(), &state), Vec::<String>::new());

    // A file arriving in the READ directory moves only the reader.
    fs::write(dir.path().join("build/parts_in/year=2025.parquet"), b"in2").unwrap();
    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec![CONSUME.to_string()],
        "a file arriving in build/parts_in/ re-runs the step that declares it, and \
             only that step"
    );
    assert_eq!(executed_bodies(dir.path(), &state), Vec::<String>::new());

    // A file rewritten in the PRODUCED directory moves only the producer.
    fs::write(
        dir.path().join("build/parts_out/year=2024.parquet"),
        b"rewritten",
    )
    .unwrap();
    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec![EMIT.to_string()],
        "rewriting a file in build/parts_out/ re-runs the step that produced it"
    );
    assert_eq!(executed_bodies(dir.path(), &state), Vec::<String>::new());

    // Emptied but still standing is the case a presence check cannot see.
    fs::remove_file(dir.path().join("build/parts_in/year=2024.parquet")).unwrap();
    fs::remove_file(dir.path().join("build/parts_in/year=2025.parquet")).unwrap();
    assert!(dir.path().join("build/parts_in").is_dir());
    assert_eq!(
        executed_bodies(dir.path(), &state),
        vec![CONSUME.to_string()],
        "an emptied but surviving directory is a change to what the step reads"
    );
}

// Every kind either has a hashing strategy or a stated reason not to, decided by
// an exhaustive match so a new variant cannot arrive with the question unanswered.
// That is the class every shape in this file belonged to: a name reaching the
// staleness path carrying a kind nothing hashed.
#[test]
fn every_asset_kind_answers_whether_the_staleness_path_hashes_it() {
    for kind in [
        AssetKind::File,
        AssetKind::Directory,
        AssetKind::Pattern,
        AssetKind::Table,
        AssetKind::Remote,
    ] {
        let expected = match kind {
            // File: its bytes. Directory: a manifest of its contents.
            // Pattern: a manifest of what it resolves to.
            AssetKind::File | AssetKind::Directory | AssetKind::Pattern => true,
            // Table: not a filesystem path, so there are no bytes to read.
            AssetKind::Table => false,
            // Remote: not on disk; checked via `remote_freshness` instead.
            AssetKind::Remote => false,
        };
        assert_eq!(
            kind_is_hashed(kind),
            expected,
            "{kind:?} must keep the answer it was given deliberately"
        );
    }
}
