use super::extension_pins::*;
use super::extension_scan::*;
use super::*;
use crate::duckdb_tokens::{BatchTokens, Token};

#[test]
fn what_a_source_answered_is_scrubbed() {
    let e = Error::SourceAnswered {
        step: "get".to_string(),
        answer: crate::error::Answer::Missing,
        message: "no key-0123456789 here".to_string(),
    };
    let Error::SourceAnswered { step, message, .. } =
        scrub_error(e, &["key-0123456789".to_string()])
    else {
        panic!("another error");
    };
    assert_eq!(step, "get");
    assert_eq!(message, format!("no {SCRUBBED} here"));
}

#[test]
fn scrubbing_replaces_the_longest_secret_first_and_leaves_short_values() {
    let secrets = vec![
        "sup3rs3cret".to_string(),
        "sup3rs3cretvalue".to_string(),
        String::new(),
        "abc".to_string(),
    ];
    assert_eq!(
        scrub_secrets("PASSWORD 'sup3rs3cretvalue' and sup3rs3cret, abc", &secrets),
        "PASSWORD '[redacted]' and [redacted], abc"
    );
    assert_eq!(scrub_secrets("nothing here", &[]), "nothing here");
    match scrub_error(
        Error::StepFailed {
            step: "s".into(),
            code: 1,
            stderr: "Parser Error: near 'sup3rs3cretvalue'".into(),
        },
        &secrets,
    ) {
        Error::StepFailed { stderr, .. } => {
            assert_eq!(stderr, "Parser Error: near '[redacted]'")
        }
        other => panic!("{other:?}"),
    }
}

// A credential holding a quote or a backslash is not in the prelude as resolved: a SQL
// literal doubles its `'`, and a libpq connection string escapes `'` and `\` with `\`
// before a literal quotes it again. Every one of those forms goes.
#[test]
fn every_form_a_secret_takes_in_the_prelude_is_scrubbed() {
    let secret = r"pa'ss\w0rd".to_string();
    let forms = [
        r"pa'ss\w0rd",
        r"pa''ss\w0rd",
        r"pa\'ss\\w0rd",
        r"pa\''ss\\w0rd",
    ];
    for form in forms {
        let text = format!("LINE 1: ... PASSWORD '{form}' BOGUS");
        let out = scrub_secrets(&text, std::slice::from_ref(&secret));
        assert_eq!(out, "LINE 1: ... PASSWORD '[redacted]' BOGUS", "{form}");
    }
    // A credential the prelude writes goes from four characters up.
    assert_eq!(
        scrub_secrets("pw=hunt", &["hunt".to_string()]),
        "pw=[redacted]"
    );
    assert_eq!(scrub_secrets("pw=abc", &["abc".to_string()]), "pw=abc");
    // One over several lines goes line by line too, as stderr is scrubbed a line at
    // a time.
    let key = "-----BEGIN KEY-----\nMIIEabcdefgh\n-----END KEY-----".to_string();
    assert!(!scrub_secrets("bad key MIIEabcdefgh\n", &[key]).contains("MIIEabcdefgh"));
}

// DuckDB's stderr still streams with a secret to scrub: each line goes out scrubbed as
// it is written, and the text kept for the error is scrubbed the same way.
#[cfg(unix)]
#[test]
fn stderr_is_scrubbed_a_line_at_a_time() {
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg("printf 'one sup3rs3cret\\n' >&2; printf 'two sup3r' >&2; printf 's3cret' >&2")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = SqlStderr::start(&mut child, &["sup3rs3cret".to_string()], None);
    child.wait().unwrap();
    let text = stderr.finish(STDERR_GRACE);
    assert_eq!(text, "one [redacted]\ntwo [redacted]");
}

// A process a step left behind holds the pipe open; what the step wrote is still handed
// back, without waiting for that process.
#[cfg(unix)]
#[test]
fn a_sql_steps_stderr_is_read_without_waiting_for_a_process_it_left() {
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg("echo refused >&2; sleep 20 >/dev/null &")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let stderr = SqlStderr::start(&mut child, &[], None);
    child.wait().unwrap();
    assert_eq!(stderr.finish(STDERR_GRACE), "refused\n");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn the_prelude_and_the_step_go_in_one_private_file_with_the_preludes_output_set_aside() {
    let answer = AnswerDir::new().unwrap();
    let path = write_prelude_step(
        &answer,
        "CREATE TEMP SECRET s (TYPE postgres, PASSWORD 'p');\nATTACH 'x' AS \"x\";",
        b"SELECT 1;\n",
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let printed = answer.path().join("prelude.out");
    assert_eq!(
        text,
        format!(
            ".output '{}'\nCREATE TEMP SECRET s (TYPE postgres, PASSWORD 'p');\n\
             .print __arc_attaching:x\nATTACH 'x' AS \"x\";\n\
             .print __arc_attached\n.output\nSELECT 1;\n",
            printed.display()
        )
    );
    // A failure during `ATTACH` names that connection, while a failure after `__arc_attached`
    // (such as a later secret or step statement) does not blame the already-attached one.
    std::fs::write(
        &printed,
        "__arc_attaching:up\n__arc_attached\n__arc_attaching:down\n",
    )
    .unwrap();
    assert_eq!(failing_prelude_connection(&answer).as_deref(), Some("down"));
    let prefixed = prefix_failing_connection("down", "IO Error: could not connect to server");
    assert!(prefixed.contains("down"), "{prefixed}");
    assert!(
        crate::manifest::duckdb_error_is(&prefixed, "IO"),
        "prefixed ATTACH failure must still match RetryPolicy::retries: {prefixed}"
    );
    let conn_err = prefix_failing_connection("down", "Connection Error: refused");
    assert!(
        crate::manifest::duckdb_error_is(&conn_err, "Connection"),
        "{conn_err}"
    );
    std::fs::write(&printed, "__arc_attaching:up\n__arc_attached\n").unwrap();
    assert_eq!(failing_prelude_connection(&answer), None);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let dir = answer.path().to_path_buf();
    drop(answer);
    assert!(!dir.exists(), "the prelude goes with its directory");
}

#[test]
fn a_failed_command_keeps_its_stderr_and_a_passing_one_returns_promptly() {
    let env = HashMap::new();
    let no_strip = BTreeSet::new();
    match DuckDbEngine.execute_command(
        "echo 'first' >&2; echo 'the refusal' >&2; exit 4",
        &env,
        &no_strip,
        &[],
        false,
        None,
        None,
    ) {
        Err(Error::StepFailed { code, stderr, .. }) => {
            assert_eq!(code, 4);
            assert_eq!(stderr, "first\nthe refusal");
        }
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }
    // A process left behind holds the pipe open; a step that passed does not wait on it.
    let started = Instant::now();
    let out = DuckDbEngine
        .execute_command(
            "sleep 5 >/dev/null & echo done",
            &env,
            &no_strip,
            &[],
            true,
            None,
            None,
        )
        .unwrap();
    assert_eq!(out.stdout.as_deref(), Some("done"));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

// A timeout stops the programs a line started, not only the shell running it: brush
// never replaces itself with the line's program, so killing it alone would leave the
// program running.
#[test]
fn a_timeout_stops_the_programs_a_command_line_started() {
    use std::io::BufRead;
    for (name, line) in [
        ("alone", "sh -c 'echo pid=$$ >&2; exec sleep 60'"),
        (
            "in_background",
            "sh -c 'echo pid=$$ >&2; exec sleep 60' & echo started; wait",
        ),
        (
            "in_a_pipeline",
            "sh -c 'echo pid=$$ >&2; exec sleep 60' | cat",
        ),
        // These run on threads of brush's own, which dropping the shell does not reach.
        (
            "in_a_substitution",
            "x=$(sh -c 'echo pid=$$ >&2; exec sleep 60')",
        ),
        (
            "in_a_subshell",
            "( sh -c 'echo pid=$$ >&2; exec sleep 60' )",
        ),
        (
            "in_a_loop_stage",
            "echo a | while read l; do sh -c 'echo pid=$$ >&2; exec sleep 60'; done",
        ),
    ] {
        // Wait for the inner program to announce its pid before starting the timeout, so
        // slow process startup on a loaded machine cannot trip the limit first.
        let mut child = crate::shell::command(line)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut seen = String::new();
        let pid = loop {
            let mut announced = String::new();
            if stderr.read_line(&mut announced).unwrap() == 0 {
                let _ = child.wait();
                panic!("{name}: the program never started (stderr: {seen:?})");
            }
            if let Some(pid) = announced
                .trim()
                .strip_prefix("pid=")
                .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            {
                break pid.to_string();
            }
            seen.push_str(&announced);
        };
        let started = Instant::now();
        match wait_with_timeout(&mut child, Some(Duration::ZERO), line) {
            Err(Error::StepTimeout { .. }) => {}
            other => panic!("{name}: expected StepTimeout, got {other:?}"),
        }
        drop(stderr);
        assert!(started.elapsed() < Duration::from_secs(15), "{name}");
        // A killed program is gone once reaped; its new parent may take a moment.
        let alive = || {
            Command::new("kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let outlived = alive();
        if outlived {
            let _ = Command::new("kill").arg(&pid).status();
        }
        assert!(!outlived, "{name}: the line's program outlived its timeout");
    }
}

fn capture(line: &str, timeout: Duration) -> Result<StepOutput> {
    DuckDbEngine.execute_command(
        line,
        &HashMap::new(),
        &BTreeSet::new(),
        &[],
        true,
        None,
        Some(timeout),
    )
}

#[test]
fn a_captured_command_past_its_timeout_is_stopped_and_reported_as_timed_out() {
    let dir = tempfile::tempdir().unwrap();
    let finished = dir.path().join("finished");
    let line = format!("echo started; sleep 8; echo x > {}", finished.display());
    let started = Instant::now();
    match capture(&line, Duration::from_secs(2)) {
        Err(Error::StepTimeout { .. }) => {}
        other => panic!("expected StepTimeout, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(7));
    // Past when the line would have finished, had it been left running.
    std::thread::sleep(Duration::from_secs(10).saturating_sub(started.elapsed()));
    assert!(!finished.exists(), "the line ran on after its timeout");
}

#[test]
fn a_captured_command_within_its_timeout_hands_on_its_whole_output() {
    // More than a pipe holds, so the line cannot exit unless its output is read as it runs.
    let out = capture("seq 1 100000", Duration::from_secs(60)).unwrap();
    let expected: Vec<String> = (1..=100_000).map(|n| n.to_string()).collect();
    assert!(out.stdout.as_deref() == Some(expected.join("\n").as_str()));

    // What a program the line left running writes after the line exits is output too.
    let out = capture(
        "sh -c 'sleep 1; echo late' & echo first",
        Duration::from_secs(60),
    )
    .unwrap();
    assert_eq!(out.stdout.as_deref(), Some("first\nlate"));
}

// Output still open at the limit is not whole, so the step does not pass with part of it.
// The limit counts from the line's start: `sleep 7` closes the output after the limit, but
// sooner than five seconds after the line exits, so a wait counted from there would pass.
#[test]
fn captured_output_held_open_past_the_timeout_is_a_timeout() {
    let line = "sleep 7 & sleep 3; echo first";
    match capture(line, Duration::from_secs(5)) {
        Err(Error::StepTimeout { step }) => assert_eq!(step, line),
        other => panic!("expected StepTimeout, got {other:?}"),
    }
}

#[test]
fn settle_waits_a_moment_for_a_held_pipe_and_no_longer() {
    // `sleep` holds the pipe open after `sh` exits, so the reader is not done.
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 3 >/dev/null &")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let tail = StderrTail::start(&mut child);
    child.wait().unwrap();
    let started = Instant::now();
    tail.settle();
    let waited = started.elapsed();
    assert!(waited >= STDERR_SETTLE, "{waited:?}");
    assert!(waited < Duration::from_secs(2), "{waited:?}");
}

#[test]
fn the_tail_is_the_last_lines_with_text_and_drops_a_cut_first_line() {
    assert_eq!(last_lines(b"a\n\n b  \nc\n", false, 2), " b\nc");
    assert_eq!(last_lines(b"rtial\nwhole\n", true, 5), "whole");
    assert_eq!(last_lines(b"", false, 5), "");
    let mut buf = TailBuffer::default();
    buf.push(&vec![b'x'; 3 * STDERR_TAIL_BYTES]);
    assert!(buf.cut && buf.bytes.len() == STDERR_TAIL_BYTES);
}

// Every arc build must link a DuckDB that reports the release, not a development
// version, or it looks its extensions up under a commit hash.
#[test]
fn the_linked_duckdb_reports_the_release_version() {
    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    let version: String = conn
        .query_row("SELECT version()", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        version, DUCKDB_RECOMMENDED,
        "link DuckDB's release library (DUCKDB_LIB_DIR); a development build such as \
             Homebrew's library reports a development version"
    );
}

// The bundled build compiles ICU in, so a time-zone expression needs no `INSTALL icu`.
#[test]
fn the_linked_duckdb_has_icu() {
    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    conn.execute_batch(
        "SET autoinstall_known_extensions = false; SET autoload_known_extensions = false",
    )
    .unwrap();
    let hour: i64 = conn
        .query_row(
            "SELECT hour(TIMESTAMPTZ '2026-01-01 00:00:00+00' AT TIME ZONE 'Asia/Tokyo')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hour, 9);
}

fn parse_version(output: &str) -> Option<semver::Version> {
    parse_engine_version(output).map(|parsed| parsed.version)
}

// Parse version with codename (standard DuckDB format).
#[test]
fn test_lrp_parse_version_with_codename() {
    let version = parse_version("v1.5.2 (Variegata) 8a5851971f");
    assert_eq!(version.unwrap(), semver::Version::new(1, 5, 2));
}

// A development build of a release's own commit is that release.
#[test]
fn a_tokenizer_error_naming_autocomplete_or_sql_tokenize_is_said_as_a_missing_extension() {
    for error in [
        "Extension Autoloading Error: the required extension 'autocomplete'",
        "Catalog Error: Table Function with name sql_tokenize does not exist!",
    ] {
        assert_eq!(
            no_tokenizer_cause("the duckdb on PATH", error),
            "the duckdb on PATH cannot read SQL into tokens, because it was built without \
                 DuckDB's autocomplete extension. arc needs those tokens to check what each SQL \
                 step installs.",
            "{error}"
        );
    }
}

#[test]
fn any_other_tokenizer_error_is_quoted_rather_than_named() {
    assert_eq!(
        no_tokenizer_cause(
            "the duckdb on PATH",
            "Out of Memory Error: could not allocate"
        ),
        "the duckdb on PATH could not answer DuckDB's tokenizer, `sql_tokenize`, and said \
             \"Out of Memory Error: could not allocate\". arc needs those tokens to check what \
             each SQL step installs."
    );
}

// DuckDB's error can run to several lines; the one-line refusal and warning quote it on
// one, and the sentence goes on after it.
#[test]
fn a_multi_line_tokenizer_error_is_quoted_on_one_line() {
    let error =
        "Parser Error: syntax error at or near \"x\"\n\nLINE 1: SELECT x\n               ^\n";
    let cause = no_tokenizer_cause("the duckdb on PATH", error);
    assert_eq!(
        cause,
        "the duckdb on PATH could not answer DuckDB's tokenizer, `sql_tokenize`, and said \
             \"Parser Error: syntax error at or near \"x\" LINE 1: SELECT x ^\". arc needs those \
             tokens to check what each SQL step installs."
    );
    assert!(!cause.contains('\n'), "{cause}");
    let warning = crate::introspect::no_tokenizer_warning("the duckdb on PATH", error);
    assert!(!warning.contains('\n'), "{warning}");
    let refusal = crate::error::Error::NoTokenizer {
        which: "the duckdb on PATH".to_string(),
        error: error.to_string(),
    }
    .to_string();
    assert!(!refusal.contains('\n'), "{refusal}");
}

#[test]
fn a_told_duckdb_is_named_by_its_path_with_its_printed_version_quoted() {
    let told = DuckDbProgram::Told(PathBuf::from("/opt/duckdb"));
    assert_eq!(
        which_duckdb(&told, "v2.0.0-dev88614 (Development Version) d54cbbe3df\n"),
        "the DuckDB ARC_DUCKDB_BIN names, `/opt/duckdb`, which prints \
             `v2.0.0-dev88614 (Development Version) d54cbbe3df`,"
    );
    assert_eq!(
        which_duckdb(&told, ""),
        "the DuckDB ARC_DUCKDB_BIN names, `/opt/duckdb`,"
    );
}

#[test]
fn a_dev_build_of_a_release_commit_parses_as_the_release() {
    let parsed = parse_engine_version("v2.0.0-dev88614 (Development Version) d54cbbe3df").unwrap();
    assert_eq!(parsed.version, semver::Version::new(2, 0, 0));
    assert_eq!(parsed.dev_build.as_deref(), Some("v2.0.0-dev88614"));
    let release = parse_engine_version("v2.0.0 (Cyanoptera) d54cbbe3df").unwrap();
    assert_eq!(release.version, semver::Version::new(2, 0, 0));
    assert!(release.dev_build.is_none());
}

// Another commit, a commit too short to tell, or another version keeps the pre-release.
#[test]
fn a_dev_build_of_the_2_0_1_commit_is_that_release() {
    let parsed = parse_engine_version("v2.0.1-dev1 (Development Version) 8d78114e90").unwrap();
    assert_eq!(parsed.version, semver::Version::new(2, 0, 1));
}

#[test]
fn a_dev_build_of_any_other_commit_keeps_its_pre_release() {
    for output in [
        "v2.0.0-dev88614 (Development Version) 0123456789",
        "v2.0.0-dev88614 (Development Version) d54cb",
        "v2.0.1-dev88614 (Development Version) d54cbbe3df",
        "v2.0.0-dev88614",
    ] {
        let parsed = parse_engine_version(output).unwrap();
        assert!(!parsed.version.pre.is_empty(), "{output}");
        assert!(parsed.dev_build.is_none(), "{output}");
    }
}

// Parse version without codename.
#[test]
fn test_lrp_parse_version_without_codename() {
    let version = parse_version("v0.10.0 1234abc");
    assert_eq!(version.unwrap(), semver::Version::new(0, 10, 0));
}

// Parse bare version (no leading 'v').
#[test]
fn test_lrp_parse_bare_version() {
    let version = parse_version("1.5.2");
    assert_eq!(version.unwrap(), semver::Version::new(1, 5, 2));
}

// Unparseable output returns None.
#[test]
fn test_lrp_unparseable_version_returns_none() {
    assert!(parse_version("not a version").is_none());
    assert!(parse_version("").is_none());
    assert!(parse_version("duckdb").is_none());
}

// MockEngine returns configurable version.
#[test]
fn test_lrp_mock_engine_configurable_version() {
    let engine = mock::MockEngine::new();

    // Default is 2.0.0, inside the supported range.
    let info = engine.preflight().unwrap();
    assert_eq!(info.version.unwrap(), semver::Version::new(2, 0, 0));

    // Set custom version.
    engine.set_version(Some(semver::Version::new(2, 1, 0)));
    let info = engine.preflight().unwrap();
    assert_eq!(info.version.unwrap(), semver::Version::new(2, 1, 0));

    // Set None (unparseable).
    engine.set_version(None);
    let info = engine.preflight().unwrap();
    assert!(info.version.is_none());
}

fn lex_simple_batch(sql: &str) -> FileTokens {
    let mut tokens = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            tokens.push(Token {
                start,
                token_type: String::new(),
                word: sql[start..i].to_string(),
            });
            continue;
        }
        if bytes[i] == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            tokens.push(Token {
                start,
                token_type: String::new(),
                word: sql[start..i].to_string(),
            });
            continue;
        }
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            tokens.push(Token {
                start,
                token_type: String::new(),
                word: sql[start..i].to_string(),
            });
            continue;
        }
        if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                start,
                token_type: String::new(),
                word: sql[start..i].to_string(),
            });
            continue;
        }
        tokens.push(Token {
            start: i,
            token_type: String::new(),
            word: (bytes[i] as char).to_string(),
        });
        i += 1;
    }
    let line_count = sql.matches('\n').count() + 1;
    let mut origin = Origin::default();
    origin.push_bytes(0, sql.len());
    FileTokens {
        version: "v2.0.1".to_string(),
        batches: vec![BatchTokens {
            text: sql.to_string(),
            lines: (1..=line_count).collect(),
            origin,
            tokens,
        }],
        literals: BTreeMap::new(),
    }
}

#[test]
fn install_and_load_guard_refuses_unvetted_and_paths_and_admits_vetted() {
    let source = ProtocolSql {
        place: "step 's'".into(),
        step: Some("s".into()),
        file: "models/s.sql".into(),
        path: PathBuf::from("models/s.sql"),
        inline: None,
    };

    // Refused INSTALL AND LOAD / FORCE INSTALL AND LOAD forms.
    for (label, sql, needle) in [
        (
            "unvetted community",
            "INSTALL AND LOAD anofox_forecast FROM community;",
            "anofox_forecast",
        ),
        (
            "comment between INSTALL and AND",
            "INSTALL /* c */ AND LOAD shellfs FROM query_farm;",
            "shellfs",
        ),
        (
            "force install and load unvetted",
            "FORCE INSTALL AND LOAD anofox_forecast FROM community;",
            "anofox_forecast",
        ),
        (
            "mixed case",
            "install and load Anofox_Forecast from community;",
            "anofox_forecast",
        ),
        (
            "install and load path",
            "INSTALL AND LOAD '/tmp/x.duckdb_extension';",
            "/tmp/x.duckdb_extension",
        ),
        (
            "wrong repo for vetted ext",
            "INSTALL AND LOAD webbed FROM query_farm;",
            "vetted from community",
        ),
    ] {
        let file_tokens = lex_simple_batch(sql);
        let check = check_file(&source, &file_tokens);
        assert!(
            !check.refusals.is_empty(),
            "[{label}] expected refusal for `{sql}`, got none (installed={:?}, recorded={:?})",
            check.installed,
            check.recorded
        );
        assert!(
            check.refusals.iter().any(|r| r.contains(needle)),
            "[{label}] expected {needle:?} in {:?}",
            check.refusals
        );
    }

    // Admitted vetted INSTALL AND LOAD forms record both `installed` and `recorded`.
    for (label, sql, expected_name) in [
        (
            "vetted community",
            "INSTALL AND LOAD webbed FROM community;",
            "webbed",
        ),
        (
            "vetted query_farm",
            "INSTALL AND LOAD textplot FROM query_farm;",
            "textplot",
        ),
        (
            "force vetted community",
            "FORCE INSTALL AND LOAD webbed FROM community;",
            "webbed",
        ),
    ] {
        let file_tokens = lex_simple_batch(sql);
        let check = check_file(&source, &file_tokens);
        assert!(
            check.refusals.is_empty(),
            "[{label}] unexpected refusals: {:?}",
            check.refusals
        );
        assert_eq!(
            check.installed.iter().map(|e| e.name).collect::<Vec<_>>(),
            vec![expected_name],
            "[{label}] installed"
        );
        assert_eq!(check.recorded, vec![expected_name], "[{label}] recorded");
    }
}

#[test]
fn install_and_load_strip_statically_linked_blanks_only_install_and_prefix() {
    let source = ProtocolSql {
        place: "step 's'".into(),
        step: Some("s".into()),
        file: "models/s.sql".into(),
        path: PathBuf::from("models/s.sql"),
        inline: None,
    };
    let statically_linked = BTreeSet::from(["spatial".to_string()]);

    // Blanks only `INSTALL AND ` prefix, leaving `LOAD spatial [FROM core];` and line numbers intact.
    for (label, sql, expected_sql) in [
        (
            "bare",
            "INSTALL AND LOAD spatial;\nSELECT 1;\n",
            "            LOAD spatial;\nSELECT 1;\n",
        ),
        (
            "from core",
            "INSTALL AND LOAD spatial FROM core;\nSELECT 1;\n",
            "            LOAD spatial FROM core;\nSELECT 1;\n",
        ),
        (
            "multiline with comment",
            "INSTALL /* c */\nAND LOAD spatial;\nSELECT 1;\n",
            "               \n    LOAD spatial;\nSELECT 1;\n",
        ),
    ] {
        let tokens = lex_simple_batch(sql);
        let candidates = core_install_candidates(sql.as_bytes(), &tokens);
        let (rewritten, skipped) = strip_statically_linked_installs(
            &source,
            sql.as_bytes(),
            candidates,
            &statically_linked,
        )
        .unwrap_or_else(|| panic!("[{label}] expected rewrite for `{sql}`"));
        assert_eq!(
            String::from_utf8(rewritten).unwrap(),
            expected_sql,
            "[{label}] rewritten SQL"
        );
        assert_eq!(skipped.len(), 1, "[{label}] skip count");
        assert_eq!(skipped[0].extension, "spatial", "[{label}]");
    }

    // FORCE INSTALL AND LOAD and non-core INSTALL AND LOAD must remain unskipped.
    for (label, sql) in [
        ("force", "FORCE INSTALL AND LOAD spatial;\n"),
        (
            "from community",
            "INSTALL AND LOAD spatial FROM community;\n",
        ),
        (
            "from query_farm",
            "INSTALL AND LOAD spatial FROM query_farm;\n",
        ),
        ("versioned", "INSTALL AND LOAD spatial VERSION 'v1.0.0';\n"),
        (
            "path",
            "INSTALL AND LOAD '/tmp/spatial.duckdb_extension';\n",
        ),
    ] {
        let tokens = lex_simple_batch(sql);
        let candidates = core_install_candidates(sql.as_bytes(), &tokens);
        assert!(
            candidates.is_empty(),
            "[{label}] must not match as candidate: {candidates:?}"
        );
    }
}

#[test]
fn declared_extensions_unified_classifier_and_unvetted_installed_refusal() {
    let catalog = ExtensionCatalog {
        extensions: vec![
            CatalogExtension {
                name: "fts".into(),
                aliases: vec![],
                installed: false,
                install_mode: "NOT_INSTALLED".into(),
                installed_from: String::new(),
                install_path: None,
            },
            CatalogExtension {
                name: "spatial".into(),
                aliases: vec![],
                installed: true,
                install_mode: "REPOSITORY".into(),
                installed_from: "core".into(),
                install_path: Some(PathBuf::from("/ext/spatial.duckdb_extension")),
            },
            CatalogExtension {
                name: "sqlite_scanner".into(),
                aliases: vec!["sqlite".into(), "sqlite3".into()],
                installed: false,
                install_mode: "NOT_INSTALLED".into(),
                installed_from: String::new(),
                install_path: None,
            },
            CatalogExtension {
                name: "anofox_forecast".into(),
                aliases: vec![],
                installed: true,
                install_mode: "REPOSITORY".into(),
                installed_from: "community".into(),
                install_path: Some(PathBuf::from("/ext/anofox_forecast.duckdb_extension")),
            },
            CatalogExtension {
                name: "dropped_local".into(),
                aliases: vec![],
                installed: true,
                install_mode: "UNKNOWN".into(),
                installed_from: String::new(),
                install_path: Some(PathBuf::from("/ext/dropped_local.duckdb_extension")),
            },
        ],
        repositories: vec![],
        repo_paths: None,
    };

    assert_eq!(
        classify_extension("fts", &catalog),
        Ok(ExtensionSource::Core)
    );
    assert_eq!(
        classify_extension("spatial", &catalog),
        Ok(ExtensionSource::Core)
    );
    assert_eq!(
        classify_extension("sqlite", &catalog),
        Ok(ExtensionSource::Core)
    );
    assert_eq!(
        classify_extension("json", &catalog),
        Ok(ExtensionSource::Core)
    );
    assert_eq!(
        classify_extension("webbed", &catalog),
        Ok(ExtensionSource::Community)
    );
    assert_eq!(
        classify_extension("textplot", &catalog),
        Ok(ExtensionSource::QueryFarm)
    );
    for unvetted in [
        "anofox_forecast",
        "dropped_local",
        "shellfs",
        "http_client",
        "/tmp/x.duckdb_extension",
    ] {
        assert!(
            classify_extension(unvetted, &catalog).is_err(),
            "{unvetted} must be refused"
        );
    }
}

#[test]
fn declared_extensions_statically_linked_skips_install_and_warns_once_for_pinned_finetype() {
    let engine = mock::MockEngine::new();
    engine.set_version(Some(semver::Version::new(2, 0, 1)));
    *engine.platform.borrow_mut() = Some("osx_arm64".into());
    {
        let mut sl = engine.statically_linked.borrow_mut();
        sl.insert("spatial".into());
        sl.insert("finetype".into());
    }
    let mut pins = ExtensionPins::new();
    pins.entry("finetype".into())
        .or_default()
        .entry("v2.0.1".into())
        .or_default()
        .insert("osx_arm64".into(), "a".repeat(64));

    let mut events = Vec::new();
    let (outcomes, pinned, warnings) = ensure_declared_extensions(
        &engine,
        &["spatial".into(), "finetype".into()],
        &pins,
        Some(&semver::Version::new(2, 0, 1)),
        false,
        |event| events.push(event),
    )
    .expect("statically linked spatial and pinned finetype succeed");

    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].name, "spatial");
    assert_eq!(outcomes[0].source, ExtensionSource::Core);
    assert_eq!(outcomes[0].status, ExtensionEnsureStatus::StaticallyLinked);
    assert_eq!(outcomes[0].install_path, Some(PathBuf::from(BUILT_IN)));
    assert!(!outcomes[0].pinned);
    assert!(outcomes[0].warnings.is_empty());

    assert_eq!(outcomes[1].name, "finetype");
    assert_eq!(outcomes[1].source, ExtensionSource::Community);
    assert_eq!(outcomes[1].status, ExtensionEnsureStatus::StaticallyLinked);
    assert_eq!(outcomes[1].install_path, Some(PathBuf::from(BUILT_IN)));
    assert!(!outcomes[1].pinned);
    assert_eq!(
        warnings,
        vec![
            "finetype is statically linked into this DuckDB build, so its manifest file pin cannot be checked; running the built-in build"
        ]
    );
    assert!(pinned.is_empty());
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, mock::MockCall::Install { .. })),
        "statically linked extensions must not trigger INSTALL"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, EnsureEvent::Installing { .. })),
        "statically linked extensions must not emit Installing"
    );
}

#[test]
fn declared_extensions_ensure_installs_pins_offline_and_query_farm_repo() {
    let dir = tempfile::tempdir().unwrap();
    let version = semver::Version::new(2, 0, 1);

    // 1. Unvetted locally installed community extension refuses before installing anything.
    let engine = mock::MockEngine::new();
    engine.set_version(Some(version.clone()));
    engine.catalog.borrow_mut().extensions.extend([
        CatalogExtension {
            name: "fts".into(),
            aliases: vec![],
            installed: false,
            install_mode: "NOT_INSTALLED".into(),
            installed_from: String::new(),
            install_path: None,
        },
        CatalogExtension {
            name: "anofox_forecast".into(),
            aliases: vec![],
            installed: true,
            install_mode: "REPOSITORY".into(),
            installed_from: "community".into(),
            install_path: Some(dir.path().join("anofox_forecast.duckdb_extension")),
        },
    ]);
    let mut events = Vec::new();
    let err = ensure_declared_extensions(
        &engine,
        &["fts".into(), "anofox_forecast".into()],
        &ExtensionPins::new(),
        Some(&version),
        false,
        |e| events.push(e),
    )
    .unwrap_err();
    assert!(matches!(err, Error::ExtensionRefused { .. }), "{err:?}");
    assert!(
        events.iter().any(|e| matches!(
            e,
            EnsureEvent::Refused {
                extension,
                code: EnsureRefusalCode::Unvetted,
                ..
            } if extension == "anofox_forecast"
        )),
        "{events:?}"
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|c| matches!(c, mock::MockCall::Install { .. })),
        "must refuse unvetted before installing fts"
    );

    // 2. Offline refuses missing core extension without calling INSTALL.
    let mut events = Vec::new();
    let err = ensure_declared_extensions(
        &engine,
        &["fts".into()],
        &ExtensionPins::new(),
        Some(&version),
        true,
        |e| events.push(e),
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::ExtensionEnsureFailed { .. }),
        "{err:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            EnsureEvent::Refused {
                extension,
                code: EnsureRefusalCode::OfflineMissing,
                ..
            } if extension == "fts"
        )),
        "{events:?}"
    );

    // 3. Query.Farm: valid pinned repo + file on disk succeeds offline as AlreadyInstalled;
    //    mismatched key fingerprint refuses offline and heals via install when online.
    let qf_file = dir
        .path()
        .join("v2.0.1/linux_amd64/repositories/query_farm/textplot.duckdb_extension");
    std::fs::create_dir_all(qf_file.parent().unwrap()).unwrap();
    std::fs::write(&qf_file, b"textplot-v1").unwrap();
    let qf_hash = crate::fetch_cache::hash_file(&qf_file).unwrap();
    let mut pins = ExtensionPins::new();
    pins.entry("textplot".into())
        .or_default()
        .entry("v2.0.1".into())
        .or_default()
        .insert("linux_amd64".into(), qf_hash.clone());

    let engine = mock::MockEngine::new();
    engine.set_version(Some(version.clone()));
    *engine.platform.borrow_mut() = Some("linux_amd64".into());
    engine.catalog.borrow_mut().repo_paths = Some(ExtensionRepoPaths {
        version: "v2.0.1".into(),
        platform: "linux_amd64".into(),
        roots: vec![dir.path().to_path_buf()],
    });
    engine
        .catalog
        .borrow_mut()
        .repositories
        .push(ExtensionRepository {
            name: QUERY_FARM_ALIAS.into(),
            prefix: QUERY_FARM_PREFIX.into(),
            key_fingerprints: vec![
                crate::extension_meta::QUERY_FARM_KEY_FINGERPRINTS[1].into(),
                crate::extension_meta::QUERY_FARM_KEY_FINGERPRINTS[0].into(),
            ],
        });
    let (outcomes, pinned, warnings) = ensure_declared_extensions(
        &engine,
        &["textplot".into()],
        &pins,
        Some(&version),
        true,
        |_| {},
    )
    .expect("valid pinned query_farm repo + file succeeds offline");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, ExtensionEnsureStatus::AlreadyInstalled);
    assert!(outcomes[0].pinned);
    assert_eq!(outcomes[0].sha256.as_deref(), Some(qf_hash.as_str()));
    assert_eq!(pinned.len(), 1);
    assert!(warnings.is_empty());

    // Tamper the registered repository key fingerprints -> offline refuses; online heals.
    engine.catalog.borrow_mut().repositories[0].key_fingerprints = vec!["sha256:0000".into()];
    let err = ensure_declared_extensions(
        &engine,
        &["textplot".into()],
        &pins,
        Some(&version),
        true,
        |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::ExtensionEnsureFailed { .. }),
        "{err:?}"
    );

    engine.set_install("textplot", Ok(Some(qf_file.clone())));
    let mut events = Vec::new();
    let (outcomes, pinned, _) = ensure_declared_extensions(
        &engine,
        &["textplot".into()],
        &pins,
        Some(&version),
        false,
        |e| events.push(e),
    )
    .expect("online heals mismatched query_farm repo");
    assert_eq!(outcomes[0].status, ExtensionEnsureStatus::Installed);
    assert_eq!(pinned.len(), 1);
    assert!(events.iter().any(|e| matches!(
        e,
        EnsureEvent::Installing {
            extension,
            source: ExtensionSource::QueryFarm
        } if extension == "textplot"
    )));
}

#[test]
fn declared_extensions_preload_cmd_args_and_catalog_parser() {
    assert_eq!(preload_cmd_args(&[]).unwrap(), Vec::<String>::new());
    assert_eq!(
        preload_cmd_args(&["fts".into(), "webbed".into(), "textplot".into()]).unwrap(),
        vec![
            "-cmd".to_string(),
            "LOAD fts;\nLOAD webbed;\nLOAD textplot FROM query_farm;".to_string(),
        ]
    );
    assert!(preload_cmd_args(&["fts; DROP TABLE x".into()]).is_err());
    let dir = tempfile::tempdir().unwrap();
    let sql_path = dir.path().join("s.sql");
    std::fs::write(&sql_path, "SELECT 1;\n").unwrap();
    let bad_preload = vec!["fts; DROP TABLE x".to_string()];
    let mut loaded = None;
    let err = DuckDbEngine
        .execute_sql(
            &dir.path().join("db.duckdb"),
            &sql_path,
            &HashMap::new(),
            None,
            &mut loaded,
            SqlExecutionExtra {
                preload_extensions: &bad_preload,
                ..SqlExecutionExtra::none()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::EngineQuery { .. }), "{err:?}");

    let answers = vec![
        "ext\tjson\ttrue\tSTATICALLY_LINKED\t\t(BUILT-IN)\t".to_string(),
        "ext\tsqlite_scanner\tfalse\tNOT_INSTALLED\t\t\tsqlite,sqlite3".to_string(),
        format!(
            "repo\t{QUERY_FARM_ALIAS}\t{QUERY_FARM_PREFIX}\t{},{}",
            QUERY_FARM_KEY_FINGERPRINTS[0], QUERY_FARM_KEY_FINGERPRINTS[1]
        ),
        "version\tv2.0.1".to_string(),
        "platform\tlinux_amd64".to_string(),
        "home_dir\t/tmp/fake-home".to_string(),
    ];
    let catalog = parse_extension_catalog(&answers);
    assert!(catalog.is_statically_linked("json"));
    assert!(!catalog.is_statically_linked("sqlite"));
    assert_eq!(
        catalog.find_extension("sqlite").map(|e| e.name.as_str()),
        Some("sqlite_scanner")
    );
    assert!(catalog.query_farm_repo_valid());
    assert_eq!(
        catalog.repo_paths.as_ref().map(|p| p.roots.clone()),
        Some(vec![PathBuf::from("/tmp/fake-home/.duckdb/extensions")])
    );
}

#[test]
fn extension_roots_need_a_directory_or_a_home_to_derive_one() {
    let answers = |extra: &[&str]| -> Vec<String> {
        ["version\tv2.0.1", "platform\tlinux_amd64"]
            .iter()
            .chain(extra)
            .map(|s| s.to_string())
            .collect()
    };
    assert!(parse_repo_paths(&answers(&[])).is_none());
    assert_eq!(
        parse_repo_paths(&answers(&["env_home\t/tmp/env-home"])).map(|p| p.roots),
        Some(vec![PathBuf::from("/tmp/env-home/.duckdb/extensions")])
    );
    assert_eq!(
        parse_repo_paths(&answers(&["ext_dir_legacy\t/opt/ext"])).map(|p| p.roots),
        Some(vec![PathBuf::from("/opt/ext")])
    );
}
