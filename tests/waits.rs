//! End to end: a `wait:` step holds the run until a file exists, an address answers or a
//! query says yes, and gives up at its own time limit or the Protocol's.

use std::time::{Duration, Instant};

use crate::common::blocks::{entry, folder, has_log, log, rows, run};
use crate::common::site::Site;

/// A Protocol holding `steps`, each entry written at two spaces.
fn protocol(steps: &str) -> String {
    format!("name: p\ndb: build/p.duckdb\nsteps:\n{steps}")
}

/// A step that writes `build/after.txt`, so a test can tell that the run went on.
const AFTER: &str = "  - name: after\n    command: \"echo done > build/after.txt\"\n";

/// The state row arc keeps for `step`: its status.
fn recorded(dir: &std::path::Path, step: &str) -> Vec<Vec<String>> {
    rows(
        dir,
        &format!("SELECT status FROM _arcform_state WHERE step_name = '{step}'"),
    )
}

/// The states the newest run's status stream gives `step`.
fn streamed(dir: &std::path::Path, step: &str) -> Vec<String> {
    let mut streams: Vec<_> = std::fs::read_dir(dir.join("build/.arcform/runs"))
        .unwrap()
        .flatten()
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    streams.sort();
    std::fs::read_to_string(streams.last().unwrap())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|line| line["step"] == step)
        .map(|line| line["state"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn it_goes_on_when_the_file_is_there() {
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for: {{ file: ready.txt }}\n      every_sec: 0.05\n      at_most_sec: 20\n{AFTER}"
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let ready = dir.path().join("ready.txt");
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(ready, "x").unwrap();
    });
    let (code, stdout, stderr) = run(dir.path());
    writer.join().unwrap();
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(dir.path().join("build/after.txt").exists());

    let log = log(dir.path());
    assert_eq!(log["contract_version"], "b6/1");
    let w = entry(&log, "w");
    assert_eq!(w["kind"], "wait");
    assert_eq!(w["status"]["state"], "success");
    assert!(w["attempts"].as_u64().unwrap() >= 1, "{w}");
    assert_eq!(recorded(dir.path(), "w"), [["success"]]);
    assert_eq!(streamed(dir.path(), "w"), ["success"]);

    // The file is there now, so the next run asks once and goes straight on.
    let started = Instant::now();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(
        entry(&crate::common::blocks::log(dir.path()), "w")["attempts"],
        1
    );
}

#[test]
fn a_folder_or_a_link_out_of_the_protocol_is_not_the_file() {
    let manifest = protocol(
        "  - name: w\n    wait:\n      for: { file: ready }\n      every_sec: 0.05\n      at_most_sec: 0.3\n",
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    std::fs::create_dir(dir.path().join("ready")).unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "step 'w': waited 0.3 seconds for the file ready; at the last look a folder was there"
        ),
        "{stderr}"
    );

    #[cfg(unix)]
    {
        let elsewhere = folder(&[("secret.txt", "x")]);
        std::fs::remove_dir(dir.path().join("ready")).unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path().join("secret.txt"),
            dir.path().join("ready"),
        )
        .unwrap();
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains("step 'w': ready is a link that leads outside the Protocol's folder"),
            "{stderr}"
        );
    }
}

#[test]
fn it_waits_for_a_field_of_an_answer() {
    let site = Site::start();
    let running = r#"{"job":{"status":"running"}}"#;
    site.pages(
        "/job",
        &[
            (200, running),
            (200, running),
            (200, r#"{"job":{"status":"done"}}"#),
        ],
    );
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for:\n        url: \"{}/job\"\n        json: {{ path: job.status, equals: done }}\n      every_sec: 0.05\n      at_most_sec: 20\n{AFTER}",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(site.asked(), ["/job", "/job", "/job"]);
    assert_eq!(entry(&log(dir.path()), "w")["attempts"], 3);
    assert!(dir.path().join("build/after.txt").exists());
}

#[test]
fn an_answer_other_than_200_is_not_yet() {
    let site = Site::start();
    site.pages("/ready", &[(404, ""), (200, "")]);
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for: {{ url: \"{}/ready\" }}\n      every_sec: 0.05\n      at_most_sec: 20\n",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(site.asked(), ["/ready", "/ready"]);
}

#[test]
fn a_connection_that_fails_is_not_yet_and_is_what_was_last_seen() {
    // A port that was free a moment ago and has nobody listening.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for: {{ url: \"http://127.0.0.1:{port}/ready\" }}\n      every_sec: 0.05\n      at_most_sec: 0.5\n"
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("to answer 200; the last request failed: "),
        "{stderr}"
    );
    let asked = entry(&log(dir.path()), "w")["attempts"].as_u64();
    assert!(asked > Some(1), "asked {asked:?}");
}

#[test]
fn a_table_can_be_waited_for() {
    let manifest = protocol(&format!(
        "  - name: t\n    sql: t.sql\n  - name: w\n    wait:\n      for: {{ query: \"SELECT count(*) > 0 FROM t\" }}\n      at_most_sec: 20\n{AFTER}"
    ));
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("t.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n"),
    ]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(entry(&log(dir.path()), "w")["attempts"], 1);
    assert!(dir.path().join("build/after.txt").exists());
}

#[test]
fn a_query_is_asked_again_until_it_says_yes() {
    // The file the query reads is not there at first, which is not yet.
    let manifest = protocol(
        "  - name: w\n    wait:\n      for: { query: \"SELECT count(*) > 1 FROM read_csv('in.csv')\" }\n      every_sec: 0.05\n      at_most_sec: 30\n",
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let data = dir.path().join("in.csv");
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(&data, "n\n1\n").unwrap();
        std::thread::sleep(Duration::from_millis(700));
        std::fs::write(&data, "n\n1\n2\n3\n").unwrap();
    });
    let (code, _, stderr) = run(dir.path());
    writer.join().unwrap();
    assert_eq!(code, Some(0), "{stderr}");
    assert!(entry(&log(dir.path()), "w")["attempts"].as_u64().unwrap() > 1);
}

#[test]
fn a_query_that_cant_answer_fails_at_once() {
    for (query, exit, said) in [
        (
            "SELECT 3",
            1,
            "step 'w': wait's query must answer yes or no in one row; it gave 3",
        ),
        (
            "SELECT NULL::BOOLEAN",
            1,
            "step 'w': wait's query must answer yes or no in one row; it gave an empty value",
        ),
        // An error in the SQL exits as a failed SQL step does.
        ("SELECT count(*) > 0 FROM nowhere", 2, "nowhere"),
    ] {
        let manifest = protocol(&format!(
            "  - name: w\n    wait:\n      for: {{ query: \"{query}\" }}\n      at_most_sec: 600\n{AFTER}"
        ));
        let dir = folder(&[("arcform.yaml", &manifest)]);
        let started = Instant::now();
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(exit), "{query}: {stderr}");
        assert!(stderr.contains(said), "{query}: {stderr}");
        assert!(started.elapsed() < Duration::from_secs(25), "{query}");
        assert!(!dir.path().join("build/after.txt").exists());
    }
}

#[test]
fn a_waits_query_is_checked_before_the_run() {
    for (query, said) in [
        ("INSTALL x FROM community", "x"),
        (
            "CREATE TABLE x AS SELECT 1",
            "step 'w': wait's query holds a statement that is not a query",
        ),
        (
            "SELECT true; SELECT true",
            "step 'w': wait's query holds 2 statements",
        ),
    ] {
        let manifest = protocol(&format!(
            "{AFTER}  - name: w\n    wait:\n      for: {{ query: \"{query}\" }}\n      at_most_sec: 20\n"
        ));
        let dir = folder(&[("arcform.yaml", &manifest)]);
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(1), "{query}: {stderr}");
        assert!(stderr.contains(said), "{query}: {stderr}");
        assert!(!has_log(dir.path()), "{query}: a refused Protocol ran");
        assert!(!dir.path().join("build/after.txt").exists(), "{query}");
    }
}

#[test]
fn reaching_the_limit_fails_and_says_what_it_saw() {
    let site = Site::start();
    site.page("/job", 200, r#"{"status":"running"}"#);
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for:\n        url: \"{}/job\"\n        json: {{ path: status, equals: done }}\n      every_sec: 0.2\n      at_most_sec: 1\n{AFTER}",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    let said = format!(
        "step 'w': waited 1 second for {}/job to have status = done; the last answer was 200 with status = running",
        site.url
    );
    assert!(stderr.contains(&said), "expected `{said}`:\n{stderr}");
    assert!(!dir.path().join("build/after.txt").exists());

    // The run log, arc's own state and the status stream say the same.
    let log = log(dir.path());
    assert_eq!(log["run"]["outcome"], "error");
    let w = entry(&log, "w");
    assert_eq!(w["status"]["state"], "failed");
    assert_eq!(w["status"]["error"], said.as_str());
    assert!(w["attempts"].as_u64().unwrap() > 1, "{w}");
    assert_eq!(recorded(dir.path(), "w"), [["failed"]]);
    assert_eq!(streamed(dir.path(), "w"), ["failed"]);
}

#[test]
fn a_question_due_after_the_limit_is_asked_at_the_limit() {
    let site = Site::start();
    site.pages("/ready", &[(404, ""), (200, "")]);
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for: {{ url: \"{}/ready\" }}\n      every_sec: 600\n      at_most_sec: 1\n",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(site.asked(), ["/ready", "/ready"]);
}

#[test]
fn a_stuck_answer_ends_at_the_limit() {
    let site = Site::start();
    site.stall("/job");
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for:\n        url: \"{}/job\"\n        json: {{ path: status, equals: done }}\n      every_sec: 0.1\n      at_most_sec: 1\n",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let started = Instant::now();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("the last request failed: "), "{stderr}");
    assert!(started.elapsed() < Duration::from_secs(20), "{stderr}");
}

#[test]
fn retry_after_sets_the_next_question() {
    let site = Site::start();
    site.pages("/ready", &[(503, ""), (200, "")]);
    site.header("/ready", "Retry-After", "1");
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for: {{ url: \"{}/ready\" }}\n      every_sec: 0.05\n      at_most_sec: 20\n",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(site.asked(), ["/ready", "/ready"]);
    let waited = entry(&log(dir.path()), "w")["duration_sec"]
        .as_f64()
        .unwrap();
    assert!(waited >= 1.0, "waited {waited}");

    // Asked to stay away for longer than the wait may take, arc gives up there and then.
    site.page("/later", 429, "");
    site.header("/later", "Retry-After", "3600");
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for: {{ url: \"{}/later\" }}\n      at_most_sec: 900\n",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let started = Instant::now();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("it asked not to be asked again for 3600 seconds, past the 900 seconds"),
        "{stderr}"
    );
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(site.asked(), ["/later"]);

    // The same when that is sooner than the next look would have been.
    site.page("/soon", 429, "");
    site.header("/soon", "Retry-After", "5");
    let manifest = protocol(&format!(
        "  - name: w\n    wait:\n      for: {{ url: \"{}/soon\" }}\n      every_sec: 600\n      at_most_sec: 1\n",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("it asked not to be asked again for 5 seconds, past the 1 second"),
        "{stderr}"
    );
    assert_eq!(site.asked(), ["/soon"]);
}

#[test]
fn a_fixed_pause_is_passed_over_when_nothing_needs_it() {
    let manifest =
        protocol("  - name: w\n    wait:\n      for: { sec: 3 }\n  - name: s\n    sql: s.sql\n");
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("s.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n"),
    ]);
    let paused = |log: &serde_json::Value| entry(log, "w")["status"].clone();

    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("Waiting w (for 3 seconds)"), "{stderr}");
    let first = paused(&log(dir.path()));
    assert_eq!(first["state"], "success");
    let took = entry(&log(dir.path()), "w")["duration_sec"].as_f64();
    assert!(took >= Some(3.0), "took {took:?}");

    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert!(!stderr.contains("Waiting"), "{stderr}");
    let second = paused(&log(dir.path()));
    assert_eq!(second["state"], "skipped");
    assert_eq!(second["skip_reason"], "hash_clean");
    assert_eq!(streamed(dir.path(), "w"), ["skipped"]);

    // A change to the step after it brings the pause back.
    std::fs::write(
        dir.path().join("s.sql"),
        "CREATE OR REPLACE TABLE t AS SELECT 2 AS n",
    )
    .unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(paused(&log(dir.path()))["state"], "success");
}

/// A pause inside a block holds back the rest of the block, and nothing after it.
#[test]
fn a_pause_in_a_block_looks_only_at_its_block() {
    let manifest = protocol(&format!(
        "  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: w\n        wait:\n          for: {{ sec: 0.2 }}\n      - name: s\n        sql: s.sql\n{AFTER}"
    ));
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("s.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n"),
    ]);
    for state in ["success", "skipped"] {
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stderr}");
        let log = log(dir.path());
        assert_eq!(entry(&log, "w")["status"]["state"], state);
        assert_eq!(entry(&log, "w")["block"], "b");
        // The command after the block runs each time.
        assert_eq!(entry(&log, "after")["status"]["state"], "success");
    }
}

#[test]
fn a_wait_in_a_block_that_is_skipped_asks_nothing() {
    let site = Site::start();
    let manifest = protocol(&format!(
        "  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: w\n        wait:\n          for: {{ url: \"{}/ready\" }}\n          at_most_sec: 60\n",
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    let w = entry(&log(dir.path()), "w")["status"].clone();
    assert_eq!(w["skip_reason"], "condition_no");
    assert!(site.asked().is_empty());
}

/// An export that hands back an id is a list of one: the row that holds the id is the list.
#[test]
fn a_list_of_one_carries_a_job_id() {
    let site = Site::start();
    site.pages(
        "/exports/42",
        &[
            (200, r#"{"status":"running"}"#),
            (200, r#"{"status":"done"}"#),
        ],
    );
    site.page("/files/42.csv", 200, "n\n1\n");
    let manifest = protocol(&format!(
        "  - name: start\n    sql: start.sql\n  - name: export\n    for_each: {{ table: started, key: export_id }}\n    steps:\n      - name: w\n        wait:\n          for:\n            url: \"{url}/exports/{{{{export_id}}}}\"\n            json: {{ path: status, equals: done }}\n          every_sec: 0.05\n          at_most_sec: 20\n      - name: fetch\n        op: http_fetch@1\n        with: {{ url: \"{url}/files/{{{{export_id}}}}.csv\", out: \"build/exports/{{{{export_id}}}}.csv\" }}\n",
        url = site.url
    ));
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "start.sql",
            "CREATE OR REPLACE TABLE started AS SELECT '42' AS export_id",
        ),
    ]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        site.asked(),
        ["/exports/42", "/exports/42", "/files/42.csv"]
    );
    assert!(dir.path().join("build/exports/42.csv").exists());
    let log = log(dir.path());
    let item = &entry(&log, "export")["block_info"]["items"][0];
    assert_eq!(item["steps"][0]["step"], "w");
    assert_eq!(item["steps"][0]["state"], "success");
    assert_eq!(item["steps"][0]["attempts"], 2);
    assert_eq!(entry(&log, "w")["attempts"], 2);
}

/// Each item waits for its own file, and one that never comes ends that item alone.
#[test]
fn a_wait_that_gives_up_ends_its_item_only() {
    let manifest = protocol(
        "  - name: b\n    for_each: { values: [a/b, c], key: part }\n    steps:\n      - name: w\n        wait:\n          for: { file: \"in/{{part}}.txt\" }\n          every_sec: 0.05\n          at_most_sec: 0.3\n      - name: s\n        command: \"cp \\\"in/$ARC_ITEM_PART_FILE.txt\\\" \\\"build/$ARC_ITEM_PART_FILE.txt\\\"\"\n",
    );
    let dir = folder(&[("arcform.yaml", &manifest), ("in/a%2Fb.txt", "x")]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "{stderr}");
    assert!(dir.path().join("build/a%2Fb.txt").exists());
    assert_eq!(
        rows(
            dir.path(),
            "SELECT part, outcome, failed_step, message FROM b_items ORDER BY part"
        ),
        [
            vec!["a/b", "done", "NULL", "NULL"],
            vec![
                "c",
                "failed",
                "w",
                "step 'w': waited 0.3 seconds for the file in/c.txt; at the last look it was not there"
            ],
        ]
    );
    let log = log(dir.path());
    assert_eq!(entry(&log, "w")["status"]["state"], "failed");
    assert_eq!(streamed(dir.path(), "w"), ["failed"]);
}

#[test]
fn a_query_in_a_list_reads_the_items_values_from_the_environment() {
    let list = |query: &str| {
        protocol(&format!(
            "  - name: b\n    for_each: {{ values: [1, 2], key: n }}\n    steps:\n      - name: w\n        wait:\n          for: {{ query: \"{query}\" }}\n          at_most_sec: 20\n"
        ))
    };
    let dir = folder(&[(
        "arcform.yaml",
        &list("SELECT getenv('ARC_ITEM_N') IN ('1', '2')"),
    )]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");

    // arc fills no value into SQL yet, so it says what to write, quoted or not.
    for query in ["SELECT '{{n}}' = '1'", "SELECT {{n}} = 1"] {
        let dir = folder(&[("arcform.yaml", &list(query))]);
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains(
                "step 'w': this version of arc can't fill {{n}} into a wait's query yet; read it with getenv('ARC_ITEM_N')"
            ),
            "{query}: {stderr}"
        );
        assert!(!has_log(dir.path()));
    }
}

/// A pause in a list is taken for an item whose later steps run, and not for the others.
#[test]
fn a_pause_in_a_list_is_taken_only_for_an_item_that_needs_it() {
    let manifest = protocol(
        "  - name: b\n    for_each: { values: [a, c], key: part }\n    steps:\n      - name: w\n        wait:\n          for: { sec: 0.2 }\n      - name: s\n        command: \"echo x > build/$ARC_ITEM_PART.txt\"\n        produces: [\"build/{{part}}.txt\"]\n        preconditions:\n          - modified_after: { path: \"build/{{part}}.txt\", period: 1d }\n",
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let states = || -> Vec<String> {
        let log = log(dir.path());
        entry(&log, "b")["block_info"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["steps"][0]["state"].as_str().unwrap().to_string())
            .collect()
    };
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(states(), ["success", "success"]);
    std::fs::remove_file(dir.path().join("build/c.txt")).unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(states(), ["skipped", "success"]);
}

#[test]
fn it_stops_when_the_protocols_time_limit_comes_first() {
    let manifest = format!(
        "{}timeout_sec: 4\n",
        protocol(
            "  - name: w\n    wait:\n      for: { file: ready.txt }\n      every_sec: 60\n      at_most_sec: 600\n"
        )
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let started = Instant::now();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "step 'w': the Protocol's own limit, timeout_sec: 4, comes before the next look for the file ready.txt; at the last look it was not there"
        ),
        "{stderr}"
    );
    assert!(started.elapsed() < Duration::from_secs(20));

    let manifest = format!(
        "{}timeout_sec: 4\n",
        protocol(&format!(
            "  - name: w\n    wait:\n      for: {{ sec: 600 }}\n{AFTER}"
        ))
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "step 'w': a pause of 600 seconds goes past the Protocol's own limit, timeout_sec: 4"
        ),
        "{stderr}"
    );
    assert!(!dir.path().join("build/after.txt").exists());
}

#[test]
fn a_header_from_the_environment_isnt_logged() {
    let token = "wait-token-7f3a91";
    let (seen, url) = header_server();
    let manifest = format!(
        "{}dotenv: [.env]\n",
        protocol(&format!(
            "  - name: w\n    wait:\n      for:\n        url: \"{url}/first\"\n        json: {{ path: token, equals: done }}\n        headers_env:\n          Authorization: {{ env: WAIT_TOKEN, prefix: \"Bearer \" }}\n      every_sec: 0.05\n      at_most_sec: 0.4\n"
        ))
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (".env", &format!("WAIT_TOKEN={token}\n")),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    // The server echoes the token back as the field waited for, so the wait gives up
    // having last seen it.
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("the last answer was 200"), "{stderr}");
    let seen = seen.lock().unwrap();
    let first = seen.iter().find(|(path, _)| path == "/first").unwrap();
    assert_eq!(first.1.as_deref(), Some("Bearer wait-token-7f3a91"));
    // The redirect is followed, and the credential is left behind.
    let second = seen.iter().find(|(path, _)| path == "/second").unwrap();
    assert_eq!(second.1, None);
    let logged = log(dir.path()).to_string();
    for (text, what) in [
        (&stdout, "stdout"),
        (&stderr, "stderr"),
        (&logged, "the log"),
    ] {
        assert!(!text.contains(token), "the token is in {what}: {text}");
    }
}

/// Each request's path and its `Authorization` header.
type Requests = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

/// A server that sends `/first` on to `/second`, which answers with a token, and keeps the
/// `Authorization` header of each request.
fn header_server() -> (Requests, String) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Requests::default();
    let shared = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let request = lines.next().unwrap().unwrap();
            let path = request.split_whitespace().nth(1).unwrap().to_string();
            let held = lines
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .filter_map(|line| {
                    let (name, value) = line.split_once(": ")?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.to_string())
                })
                .last();
            shared.lock().unwrap().push((path.clone(), held));
            let answer = if path == "/first" {
                "HTTP/1.1 302 Found\r\nLocation: /second\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                let body = r#"{"token":"wait-token-7f3a91"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    (seen, url)
}

/// What the wait was for is what the next step reads: the step is judged after the wait,
/// not before the run.
#[test]
fn a_step_runs_when_its_file_changes_while_the_run_waits() {
    runs_what_changed_during(
        "  - name: w\n    wait:\n      for: { query: \"SELECT count(*) > 0 FROM read_csv('ready.csv')\" }\n      every_sec: 0.05\n      at_most_sec: 30\n",
    );
}

/// The same holds for a step after a list when an item of the list waited.
#[test]
fn a_step_after_a_list_runs_when_its_file_changes_while_an_item_waits() {
    runs_what_changed_during(
        "  - name: b\n    for_each: { values: [ready], key: part }\n    steps:\n      - name: w\n        wait:\n          for: { file: \"{{part}}.csv\" }\n          every_sec: 0.05\n          at_most_sec: 30\n",
    );
}

/// Run `wait` and two steps after it that read a file: once, again with nothing changed, and
/// again with the file changed while the run waits for `ready.csv`.
fn runs_what_changed_during(wait: &str) {
    let manifest = protocol(&format!(
        "{wait}  - name: load\n    sql: load.sql\n  - name: total\n    sql: total.sql\n"
    ));
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("ready.csv", "day\n1\n"),
        ("in.csv", "n\n1\n"),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('in.csv')",
        ),
        (
            "total.sql",
            "CREATE OR REPLACE TABLE total AS SELECT sum(n)::INTEGER AS n FROM loaded",
        ),
    ]);
    let states = || {
        let log = log(dir.path());
        ["load", "total"].map(|step| entry(&log, step)["status"]["state"].to_string())
    };
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(rows(dir.path(), "SELECT n FROM total"), [["1"]]);

    // Nothing changed while it waited, so nothing after it runs.
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(states(), ["\"skipped\"", "\"skipped\""]);

    std::fs::remove_file(dir.path().join("ready.csv")).unwrap();
    let folder = dir.path().to_path_buf();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(folder.join("in.csv"), "n\n1\n2\n").unwrap();
        std::fs::write(folder.join("ready.csv"), "day\n2\n").unwrap();
    });
    let (code, _, stderr) = run(dir.path());
    writer.join().unwrap();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(states(), ["\"success\"", "\"success\""]);
    assert_eq!(rows(dir.path(), "SELECT n FROM total"), [["3"]]);
}

/// A step due only after the wait can't have a value captured before it by a step that was
/// passed over, so it says so, and the next run runs both.
#[test]
fn a_late_step_that_needs_a_skipped_steps_value_says_to_run_again() {
    let manifest = protocol(
        "  - name: job\n    command: \"echo 42 && echo x > build/job.txt\"\n    output: job\n    preconditions:\n      - command: \"test -f build/job.txt\"\n  - name: change\n    command: \"cp next.csv in.csv\"\n  - name: w\n    wait:\n      for: { file: in.csv }\n      at_most_sec: 20\n  - name: load\n    sql: load.sql\n",
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("in.csv", "n\n1\n"),
        ("next.csv", "n\n1\n"),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE loaded AS SELECT n, getenv('ARC_PARAM_JOB') AS job FROM read_csv('in.csv')",
        ),
    ]);
    for _ in 0..2 {
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stderr}");
    }
    assert_eq!(entry(&log(dir.path()), "job")["status"]["state"], "skipped");

    std::fs::write(dir.path().join("next.csv"), "n\n2\n").unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "step 'load': what it reads changed while the run waited, and it needs ARC_PARAM_JOB, which step 'job' captures and was skipped; run again"
        ),
        "{stderr}"
    );
    assert_eq!(recorded(dir.path(), "load"), [["failed"]]);

    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(rows(dir.path(), "SELECT n, job FROM loaded"), [["2", "42"]]);
}

/// A wait's query reads a captured value as a block's condition does: the step that captures
/// it runs again, and the wait is passed over with it when a condition says no.
#[test]
fn a_waits_query_brings_in_the_step_whose_value_it_names() {
    let start = "command: \"echo 42 && echo x > build/job.txt\"\n";
    let wait = "  - name: w\n    wait:\n      for: { query: \"SELECT getenv('ARC_PARAM_JOB') = '42'\" }\n      every_sec: 0.05\n      at_most_sec: 1\n";
    let manifest = protocol(&format!(
        "  - name: job\n    {start}    output: job\n    preconditions:\n      - command: \"test -f build/job.txt\"\n{wait}"
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    for _ in 0..2 {
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stderr}");
    }

    let manifest = protocol(&format!(
        "  - name: b\n    only_if: \"SELECT false\"\n    steps:\n      - name: job\n        {start}        output: job\n{wait}"
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    let w = entry(&log(dir.path()), "w")["status"].clone();
    assert_eq!(w["skip_reason"], "upstream_skipped", "{w}");
}

/// A secret longer than what a message quotes is taken out before the value is cut.
#[test]
fn a_long_secret_an_answer_repeats_is_not_shown_in_part() {
    let site = Site::start();
    let token = "q7Zt".repeat(100);
    site.page("/job", 200, &format!("{{\"token\":\"{token}\"}}"));
    let manifest = format!(
        "{}dotenv: [.env]\n",
        protocol(&format!(
            "  - name: w\n    wait:\n      for:\n        url: \"{}/job\"\n        json: {{ path: token, equals: done }}\n        headers_env:\n          X-Token: {{ env: WAIT_TOKEN }}\n      every_sec: 0.05\n      at_most_sec: 0.2\n",
            site.url
        ))
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (".env", &format!("WAIT_TOKEN={token}\n")),
    ]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("with token = "), "{stderr}");
    let log = log(dir.path()).to_string();
    for said in [&stdout, &stderr, &log] {
        assert!(!said.contains(&token[..40]), "{said}");
    }
}

/// A folder given with `--input` is a link arc makes out of the Protocol's folder. A file
/// that has not come into it yet is waited for, and not taken for a link out.
#[cfg(unix)]
#[test]
fn a_file_is_waited_for_in_a_given_folder() {
    let alone = "  - name: w\n    wait:\n      for: { file: build/drop/a.txt }\n      every_sec: 0.05\n      at_most_sec: LIMIT\n";
    let listed = "  - name: b\n    for_each: { values: [a], key: part }\n    steps:\n      - name: w\n        wait:\n          for: { file: \"build/drop/{{part}}.txt\" }\n          every_sec: 0.05\n          at_most_sec: LIMIT\n      - name: s\n        command: \"cp build/drop/a.txt build/copied.txt\"\n";
    let given_run = |dir: &std::path::Path, given: &std::path::Path| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
            .args(["run", "--input"])
            .arg(format!("drop={}", given.display()))
            .current_dir(dir)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), stderr)
    };
    for (steps, missed) in [(alone, 1), (listed, 2)] {
        let with_limit = |limit: &str| {
            let steps = protocol(&steps.replace("LIMIT", limit));
            format!("{steps}inputs:\n  drop: {{ path: build/drop, kind: directory }}\n")
        };
        // It never comes.
        let given = tempfile::tempdir().unwrap();
        let dir = folder(&[("arcform.yaml", &with_limit("0.2"))]);
        let (code, stderr) = given_run(dir.path(), given.path());
        assert_eq!(code, Some(missed), "{stderr}");
        assert!(
            stderr.contains("for the file build/drop/a.txt; at the last look it was not there"),
            "{stderr}"
        );

        // It comes while the run waits.
        let dir = folder(&[("arcform.yaml", &with_limit("30"))]);
        let coming = given.path().join("a.txt");
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            std::fs::write(coming, "x").unwrap();
        });
        let (code, stderr) = given_run(dir.path(), given.path());
        writer.join().unwrap();
        assert_eq!(code, Some(0), "{stderr}");

        // A link in the given folder may not lead out of it.
        std::fs::remove_file(given.path().join("a.txt")).unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), given.path().join("a.txt")).unwrap();
        let dir = folder(&[("arcform.yaml", &with_limit("30"))]);
        let (code, stderr) = given_run(dir.path(), given.path());
        assert_eq!(code, Some(1), "{stderr}");
        assert!(stderr.contains("the Protocol's folder"), "{stderr}");
    }
}

/// The steps to come are judged again after a wait and not otherwise, so a precondition's
/// command is run once in a run that holds no wait, and once more after one.
#[test]
fn a_precondition_is_asked_again_only_after_a_wait() {
    let gated = |name: &str| {
        format!(
            "  - name: {name}\n    command: \"touch build/{name}\"\n    preconditions:\n      - command: \"echo x >> build/{name}.asked && test -f build/{name}\"\n"
        )
    };
    let wait = "  - name: w\n    wait:\n      for: { file: arcform.yaml }\n      at_most_sec: 20\n";
    for (between, times) in [("", 1), (wait, 2)] {
        let manifest = protocol(&format!(
            "{}{between}{}{}",
            gated("one"),
            gated("two"),
            gated("three")
        ));
        let dir = folder(&[
            ("arcform.yaml", &manifest),
            ("build/one", ""),
            ("build/two", ""),
            ("build/three", ""),
        ]);
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stderr}");
        let asked = |name: &str| {
            std::fs::read_to_string(dir.path().join(format!("build/{name}.asked")))
                .unwrap()
                .lines()
                .count()
        };
        assert_eq!(
            [asked("one"), asked("two"), asked("three")],
            [1, times, times],
            "after `{between}`"
        );
    }
}

/// A step that becomes due only after the wait has its secrets checked then, as a step due
/// from the start has before the run, and is recorded as failed when one is missing.
#[test]
fn a_late_step_whose_secret_is_missing_does_not_start() {
    let manifest = protocol(
        "  - name: w\n    wait:\n      for: { file: go.txt }\n      every_sec: 0.05\n      at_most_sec: 30\n  - name: send\n    command: \"touch build/sent\"\n    secrets: [ARC_TEST_NO_SUCH_SECRET]\n    preconditions:\n      - command: \"test ! -f go.txt\"\n",
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let go = dir.path().join("go.txt");
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(go, "x").unwrap();
    });
    let (code, _, stderr) = run(dir.path());
    writer.join().unwrap();
    assert_ne!(code, Some(0), "{stderr}");
    assert!(stderr.contains("ARC_TEST_NO_SUCH_SECRET"), "{stderr}");
    assert!(!dir.path().join("build/sent").exists());
    let log = log(dir.path());
    assert_eq!(entry(&log, "w")["status"]["state"], "success");
    assert_eq!(entry(&log, "send")["status"]["state"], "failed");
    assert_eq!(recorded(dir.path(), "send"), [["failed"]]);
}

/// A precondition judged again after a wait is given the step's own secrets, as it was
/// before the run.
#[test]
fn a_precondition_asked_after_a_wait_has_the_steps_secrets() {
    let manifest = protocol(
        "  - name: w\n    wait:\n      for: { file: arcform.yaml }\n      at_most_sec: 20\n  - name: send\n    command: \"touch build/sent\"\n    secrets: [SEND_TOKEN]\n    preconditions:\n      - command: \"test -n \\\"$SEND_TOKEN\\\"\"\n",
    );
    let dir = folder(&[
        ("arcform.yaml", &format!("{manifest}dotenv: [.env]\n")),
        (".env", "SEND_TOKEN=not-a-real-token\n"),
    ]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        entry(&log(dir.path()), "send")["status"]["state"],
        "skipped"
    );
}

/// A wait is there for the steps after it, so one that follows a pause is no reason to take
/// the pause.
#[test]
fn a_pause_with_only_a_wait_after_it_is_passed_over() {
    let manifest = protocol(
        "  - name: pause\n    wait:\n      for: { sec: 20 }\n  - name: w\n    wait:\n      for: { file: arcform.yaml }\n      at_most_sec: 20\n",
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    let log = log(dir.path());
    assert_eq!(entry(&log, "pause")["status"]["state"], "skipped");
    assert_eq!(entry(&log, "w")["status"]["state"], "success");
}

/// Outside a list there is no item to fill a value from, so `{{n}}` is the query's own text.
#[test]
fn braces_in_a_query_outside_a_list_are_its_own_text() {
    let manifest = protocol(
        "  - name: w\n    wait:\n      for: { query: \"SELECT '{{n}}' = concat('{', '{n}', '}')\" }\n      at_most_sec: 20\n",
    );
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
}

/// A step that reads a pattern an earlier step writes into, too, runs when another file of
/// the pattern changes during the wait, though the earlier step is passed over.
#[test]
fn a_step_runs_for_a_file_that_changes_beside_an_earlier_steps_file() {
    let manifest = protocol(
        "  - name: ref\n    sql: ref.sql\n  - name: w\n    wait:\n      for: { file: go.txt }\n      every_sec: 0.05\n      at_most_sec: 30\n  - name: load\n    sql: load.sql\n",
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        ("go.txt", ""),
        ("in/today.csv", "n\n1\n"),
        ("ref.sql", "COPY (SELECT 10 AS n) TO 'in/ref.csv' (HEADER)"),
        (
            "load.sql",
            "CREATE OR REPLACE TABLE loaded AS SELECT sum(n)::INTEGER AS n FROM read_csv('in/*.csv')",
        ),
    ]);
    let states = || {
        let log = log(dir.path());
        ["ref", "load"].map(|step| entry(&log, step)["status"]["state"].to_string())
    };
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(rows(dir.path(), "SELECT n FROM loaded"), [["11"]]);

    // Unchanged when the run starts. The same file written again leaves the step passed over, and a changed one runs it.
    for (text, state, sum) in [("n\n1\n", "skipped", "11"), ("n\n5\n", "success", "15")] {
        let (today, go) = (dir.path().join("in/today.csv"), dir.path().join("go.txt"));
        std::fs::remove_file(&go).unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            std::fs::write(today, text).unwrap();
            std::fs::write(go, "").unwrap();
        });
        let (code, _, stderr) = run(dir.path());
        writer.join().unwrap();
        assert_eq!(code, Some(0), "{stderr}");
        assert_eq!(
            states(),
            ["\"skipped\"".to_string(), format!("\"{state}\"")]
        );
        assert_eq!(rows(dir.path(), "SELECT n FROM loaded"), [[sum]]);
    }
}

/// The states the newest run gives each step of each item of the list `b`.
fn item_states(dir: &std::path::Path) -> Vec<Vec<String>> {
    entry(&log(dir), "b")["block_info"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let steps = item["steps"].as_array().unwrap();
            steps
                .iter()
                .map(|step| step["state"].as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

/// A wait leaves nothing behind, so looking again is no reason to run the item's later
/// steps. A pause is passed over when they all are, and taken when one of them runs.
#[test]
fn a_wait_in_a_list_does_not_make_unchanged_steps_run() {
    for (wait, when_nothing_runs) in [
        ("for: { sec: 0.2 }", "skipped"),
        (
            "for: { file: raw.txt }\n          at_most_sec: 5",
            "success",
        ),
    ] {
        let manifest = protocol(&format!(
            r#"  - name: b
    for_each: {{ values: [a, c], key: part }}
    steps:
      - name: w
        wait:
          {wait}
      - name: copy
        command: cp raw.txt "build/$ARC_ITEM_PART.txt"
        depends_on: [raw.txt]
        produces: ["build/{{{{part}}}}.txt"]
      - name: again
        command: cp "build/$ARC_ITEM_PART.txt" "build/$ARC_ITEM_PART.2.txt"
        depends_on: ["build/{{{{part}}}}.txt"]
        produces: ["build/{{{{part}}}}.2.txt"]
"#
        ));
        let dir = folder(&[("arcform.yaml", &manifest), ("raw.txt", "one\n")]);
        let states_after_a_run = || {
            let (code, _, stderr) = run(dir.path());
            assert_eq!(code, Some(0), "{stderr}");
            item_states(dir.path())
        };
        let all_ran = vec![["success"; 3]; 2];
        assert_eq!(states_after_a_run(), all_ran, "{wait}");
        let unchanged = vec![[when_nothing_runs, "skipped", "skipped"]; 2];
        assert_eq!(states_after_a_run(), unchanged, "{wait}");
        // Only the last step of the one item has work to do.
        std::fs::remove_file(dir.path().join("build/c.2.txt")).unwrap();
        assert_eq!(
            states_after_a_run(),
            [unchanged[0], ["success", "skipped", "success"]],
            "{wait}"
        );
        std::fs::write(dir.path().join("raw.txt"), "two\n").unwrap();
        assert_eq!(states_after_a_run(), all_ran, "{wait}");
    }
}

/// A pause before a fetch is passed over for an item its source is known not to have, while
/// that answer is still good, as the fetch is.
#[test]
fn a_pause_is_passed_over_for_an_item_known_not_to_be_there() {
    let site = Site::start();
    site.page("/a.csv", 200, "n\n1\n");
    site.page("/c.csv", 404, "gone");
    let manifest = protocol(&format!(
        r#"  - name: b
    for_each: {{ values: [a, c], key: part, not_found: [404] }}
    steps:
      - name: w
        wait:
          for: {{ sec: 0.2 }}
      - name: get
        op: http_fetch@1
        with: {{ url: "{}/{{{{part}}}}.csv", out: "build/{{{{part}}}}.csv" }}
        preconditions:
          - modified_after: {{ path: "build/{{{{part}}}}.csv", period: 1d }}
"#,
        site.url
    ));
    let dir = folder(&[("arcform.yaml", &manifest)]);
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        item_states(dir.path()),
        [["success", "success"], ["success", "not_found"]]
    );
    site.asked();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        item_states(dir.path()),
        [["skipped", "skipped"], ["skipped", "not_found"]]
    );
    assert!(site.asked().is_empty());
}

/// `pause_sec` comes after an item whose wait asked an address, even when its later steps
/// were passed over, and not after one that looked at a file.
#[test]
fn pause_sec_follows_a_wait_that_asked_an_address() {
    let site = Site::start();
    site.page("/ready", 200, "yes");
    let address = format!("url: \"{}/ready\"", site.url);
    for (what, pauses) in [(address.as_str(), true), ("file: raw.txt", false)] {
        let manifest = |pause: &str| {
            protocol(&format!(
                r#"  - name: b
    for_each: {{ values: [a, c], key: part{pause} }}
    steps:
      - name: w
        wait:
          for: {{ {what} }}
          at_most_sec: 5
      - name: copy
        command: cp raw.txt "build/$ARC_ITEM_PART.txt"
        depends_on: [raw.txt]
        produces: ["build/{{{{part}}}}.txt"]
"#
            ))
        };
        let dir = folder(&[("arcform.yaml", &manifest("")), ("raw.txt", "one\n")]);
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stderr}");
        std::fs::write(dir.path().join("arcform.yaml"), manifest(", pause_sec: 4")).unwrap();
        let start = Instant::now();
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stderr}");
        assert_eq!(item_states(dir.path()), [["success", "skipped"]; 2]);
        let paused = start.elapsed() >= Duration::from_secs(4);
        assert_eq!(paused, pauses, "{what}: {:?}", start.elapsed());
    }
}

/// Steps judged again after a wait still know which run is under way: a block that started
/// earlier in this same run is no sign that it wrote over another's table.
#[test]
fn a_block_judged_again_after_a_wait_is_not_written_over_by_this_run() {
    let manifest = protocol(
        r#"  - name: raw
    sql: raw.sql
  - name: parts
    only_if: "SELECT true"
    for_each: { values: [a, b], key: k }
    steps:
      - name: fill
        op: convert_charset@1
        with: { input: raw, output: "clean_{{k}}", column: txt }
  - name: w
    wait:
      for: { file: raw.sql }
      at_most_sec: 5
  - name: total
    only_if: "SELECT true"
    steps:
      - name: sum
        sql: sum.sql
"#,
    );
    let dir = folder(&[
        ("arcform.yaml", &manifest),
        (
            "raw.sql",
            "CREATE OR REPLACE TABLE raw AS SELECT 'x' AS txt;",
        ),
        (
            "sum.sql",
            "CREATE OR REPLACE TABLE clean_total AS SELECT 1 AS n;",
        ),
    ]);
    for state in ["success", "skipped", "skipped"] {
        let (code, _, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stderr}");
        assert_eq!(entry(&log(dir.path()), "sum")["status"]["state"], state);
    }
}
