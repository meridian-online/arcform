//! End to end: what a fetch does with its source's answer. A refusal can be retried by name,
//! a `Retry-After` is waited for, a stuck source ends at the step's `timeout_sec`, and
//! `modified_after` counts from when the source was last asked.

#[path = "common/site.rs"]
#[allow(dead_code)]
mod site;

#[allow(dead_code)]
mod common;

use site::Site;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// A Protocol whose one step, `fetch`, gets `/a.csv` from `site`, with `settings` added to
/// the step.
fn project(site: &Site, settings: &str) -> tempfile::TempDir {
    project_with(site, "", settings)
}

/// [`project`], with `more` added to what the operator is given.
fn project_with(site: &Site, more: &str, settings: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let manifest = format!(
        "name: p\ndb: p.duckdb\nsteps:\n  - name: fetch\n    op: http_fetch@1\n    \
         with: {{ url: \"{}/a.csv\", out: build/a.csv{more} }}\n{settings}",
        site.url
    );
    std::fs::write(dir.path().join("arcform.yaml"), manifest).unwrap();
    dir
}

/// One `arc run`: its exit code, stdout and stderr.
fn run(dir: &Path) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", dir.join("db"))
        .env("ARCFORM_FETCH_CACHE", "off")
        .arg("run")
        .output()
        .expect("spawn arc");
    let text = |bytes: &[u8]| common::strip_ansi(&String::from_utf8_lossy(bytes));
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

#[test]
fn a_status_can_be_retried_by_name() {
    let site = Site::start();
    site.pages("/a.csv", &[(503, "busy"), (200, "id\n1\n")]);
    let dir = project(
        &site,
        "    retry: { max_attempts: 2, backoff_sec: 0.01, on: [http] }\n",
    );
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert_eq!(site.asked(), ["/a.csv", "/a.csv"]);
    let got = std::fs::read_to_string(dir.path().join("build/a.csv")).unwrap();
    assert_eq!(got, "id\n1\n");
}

#[test]
fn a_status_is_not_retried_for_another_reason() {
    let site = Site::start();
    site.page("/a.csv", 503, "busy");
    let dir = project(
        &site,
        "    retry: { max_attempts: 3, backoff_sec: 0.01, on: [timeout] }\n",
    );
    assert_eq!(run(dir.path()).0, Some(2));
    assert_eq!(site.asked(), ["/a.csv"]);
}

#[test]
fn a_refusal_reads_as_before() {
    let site = Site::start();
    let dir = project(
        &site,
        "hooks:\n  on_failure:\n    name: note\n    \
         command: echo \"$ARC_FAILED_STEP $ARC_EXIT_CODE\" > failed.txt\n",
    );
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("step 'fetch' failed (exit code 1)"),
        "{stderr}"
    );
    let said = format!(
        "http_fetch: GET {0}/a.csv: {0}/a.csv: status code 404",
        site.url
    );
    assert!(stderr.contains(&said), "{stderr}");
    let hook = std::fs::read_to_string(dir.path().join("failed.txt")).unwrap();
    assert_eq!(hook.trim(), "fetch 1");
}

#[test]
fn a_redirect_to_nowhere_leaves_the_file_as_it_was() {
    let site = Site::start();
    site.page("/a.csv", 302, "moved");
    let dir = project(&site, "");
    let file = dir.path().join("build/a.csv");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "good").unwrap();
    let (code, _, stderr) = run(dir.path());
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("unexpected status 302"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "good");
    assert!(!dir.path().join("build/a.csv.arcmeta").exists());
}

#[test]
fn retry_after_is_waited_for_up_to_the_cap() {
    let took = |asked: &str, more: &str, retry: &str| {
        let site = Site::start();
        site.pages("/a.csv", &[(429, "slow down"), (200, "id\n1\n")]);
        site.header("/a.csv", "Retry-After", asked);
        let dir = project_with(
            &site,
            more,
            &format!("    retry: {{ max_attempts: 2, {retry} }}\n"),
        );
        let started = Instant::now();
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
        assert_eq!(site.asked().len(), 2);
        started.elapsed()
    };
    for more in ["", ", method: POST, body: ask"] {
        assert!(took("1", more, "backoff_sec: 0.01") >= Duration::from_secs(1));
    }
    // An hour asked for, and not waited.
    let capped = took("3600", "", "backoff_sec: 0.01, max_backoff_sec: 0.05");
    assert!(capped < Duration::from_secs(50), "{capped:?}");
    // A date gone by asks for no wait.
    let past = took("Wed, 21 Oct 2015 07:28:00 GMT", "", "backoff_sec: 0.01");
    assert!(past < Duration::from_secs(50), "{past:?}");
}

#[test]
fn a_wait_longer_than_the_run_may_take_isnt_started() {
    let site = Site::start();
    site.page("/a.csv", 429, "slow down");
    site.header("/a.csv", "Retry-After", "3600");
    let dir = project(
        &site,
        "    retry: { max_attempts: 2, backoff_sec: 0.01, max_backoff_sec: 30 }\ntimeout_sec: 31\n",
    );
    // The wait alone would fit; with the two seconds the step before takes, it does not.
    let path = dir.path().join("arcform.yaml");
    let manifest = std::fs::read_to_string(&path).unwrap().replace(
        "steps:\n",
        "steps:\n  - name: before\n    command: sleep 2\n    \
         preconditions: [{ tool: { name: sleep, contents: true } }]\n",
    );
    std::fs::write(&path, manifest).unwrap();
    let started = Instant::now();
    let (code, _, stderr) = run(dir.path());
    assert!(started.elapsed() < Duration::from_secs(30), "{stderr}");
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("status code 429"), "{stderr}");
    assert_eq!(site.asked(), ["/a.csv"]);
}

#[test]
fn a_stuck_fetch_ends_at_the_steps_time_limit() {
    let site = Site::start();
    site.stall("/a.csv");
    for method in ["", "      method: POST\n      body: ask\n"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            format!(
                "name: p\ndb: p.duckdb\nsteps:\n  - name: fetch\n    op: http_fetch@1\n    \
                 timeout_sec: 1\n    with:\n      url: {}/a.csv\n      out: build/a.csv\n{method}",
                site.url
            ),
        )
        .unwrap();
        let started = Instant::now();
        let (code, _, stderr) = run(dir.path());
        assert!(started.elapsed() < Duration::from_secs(30), "{stderr}");
        assert_eq!(code, Some(2), "{stderr}");
        assert!(stderr.contains("step 'fetch' timed out"), "{stderr}");
        assert_eq!(
            std::fs::read_dir(dir.path().join("build"))
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with('a'))
                .count(),
            0,
            "nothing half fetched is left"
        );
    }
}

/// 192.0.2.1 is set aside for documentation, so nothing answers there. A network that says
/// so at once fails the fetch sooner, and shows nothing about the limit.
#[test]
fn a_fetch_that_cannot_connect_ends_at_the_steps_time_limit() {
    for method in ["", "      method: POST\n      body: ask\n"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            format!(
                "name: p\ndb: p.duckdb\nsteps:\n  - name: fetch\n    op: http_fetch@1\n    \
                 timeout_sec: 1\n    with:\n      url: http://192.0.2.1/a.csv\n      \
                 out: build/a.csv\n{method}"
            ),
        )
        .unwrap();
        let started = Instant::now();
        let (code, _, stderr) = run(dir.path());
        assert!(started.elapsed() < Duration::from_secs(20), "{stderr}");
        assert_ne!(code, Some(0), "{stderr}");
    }
}

#[test]
fn modified_after_counts_from_when_the_source_was_asked() {
    let site = Site::start();
    site.page("/a.csv", 200, "id\n1\n");
    let dir = project(
        &site,
        "    preconditions:\n      - modified_after: { path: build/a.csv, period: 12h }\n",
    );
    let outcome = || {
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
        common::step_outcome(&stdout, "fetch")
    };
    assert_eq!(outcome(), "ran");
    assert_eq!(site.sent(), ["/a.csv"]);

    // Two days go by, for the file and for arc's note of when it asked.
    let file = dir.path().join("build/a.csv");
    let old = SystemTime::now() - Duration::from_secs(48 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let record = dir.path().join("build/a.csv.arcmeta");
    let aged: String = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(|line| match line.starts_with("asked_unix:") {
            true => "asked_unix: 1000000000\n".to_string(),
            false => format!("{line}\n"),
        })
        .collect();
    assert!(aged.contains("asked_unix: 1000000000"), "{aged}");
    std::fs::write(&record, aged).unwrap();

    assert_eq!(outcome(), "ran", "the period has passed");
    assert_eq!(site.sent(), [""; 0], "nothing had changed");
    let skipped = outcome();
    assert!(skipped.starts_with("skip"), "{skipped}");
    assert_eq!(
        site.asked(),
        ["/a.csv", "/a.csv"],
        "the third run asked nothing"
    );
    assert!(
        std::fs::metadata(&file).unwrap().modified().unwrap() < old + Duration::from_secs(60),
        "the file's own date did not move"
    );
}
