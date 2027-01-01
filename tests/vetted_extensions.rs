//! `arc run` refuses a Protocol whose SQL installs a DuckDB community extension off the
//! vetted list, before a step runs, and names what it found; `docs/VETTED_EXTENSIONS.md`
//! is the list for a person, and `src/vetted_extensions.json` is the list arc holds.
//!
//! It also checks each community extension a Protocol installs against the SHA-256 its
//! `arcform.yaml` pins under `extensions:`, before any step or hook runs and again when the
//! run ends.
//!
//! Every Protocol here runs on a fake engine: a shell script that reports a chosen version
//! and appends each call's arguments to a log, so "no step ran" and "the step started" are
//! read off the engine's own record. The vetted-list check reads each SQL file's tokens,
//! which arc asks of the engine with `-no-init`; the fake hands that question, unlogged, to
//! the real DuckDB command line, and itself answers arc's version question. For the pin
//! check the fake engine answers arc's platform and install calls as the DuckDB CLI does,
//! from files under the test's own directory. Two
//! tests run the real DuckDB CLI instead: one holds arc's idea of what is a comment or a
//! string to DuckDB's own, and one holds the pin check's calls to what DuckDB answers.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A Protocol in a directory of its own, beside the fake engine that runs it.
struct Protocol {
    root: tempfile::TempDir,
}

/// What one `arc run` did.
struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// One line per call the engine received: `--version`, or `<db> -f <sql file>`, with the
    /// question arc asks after a SQL step's file left off ([`without_loaded_question`]).
    engine_calls: Vec<String>,
}

/// How the question arc asks after a SQL step's or hook's `-f <file>`, of the extensions the
/// step's process loaded, starts in the line a fake engine logs.
const LOADED_QUESTION_START: &str = " -c .bail off -c .timer off ";

/// `call`, a line a fake engine logged, with the question arc asks after a SQL step's file left
/// off: `<db> -f <sql file>`, as arc ran a step before it asked.
fn without_loaded_question(call: &str) -> String {
    call.split(LOADED_QUESTION_START)
        .next()
        .unwrap_or_default()
        .to_string()
}

impl Outcome {
    /// The SQL files the engine was handed, by file name, in the order it ran them.
    fn started(&self) -> Vec<String> {
        self.engine_calls
            .iter()
            .filter_map(|call| call.split(" -f ").nth(1))
            .map(|sql| sql.rsplit('/').next().unwrap().to_string())
            .collect()
    }

    fn assert_refused(&self, label: &str) {
        assert_eq!(
            self.code,
            Some(1),
            "[{label}] arc run should refuse:\n{}",
            self.stderr
        );
        assert!(
            self.stderr
                .contains("installs a DuckDB extension arc has not vetted"),
            "[{label}] refused for another reason:\n{}",
            self.stderr
        );
        assert_eq!(
            self.engine_calls,
            vec!["--version"],
            "[{label}] no step or hook may reach the engine"
        );
    }

    /// The stderr lines holding [`UNREAD`]: the warnings about SQL a step builds or writes.
    fn unread_warnings(&self) -> Vec<&str> {
        self.stderr.lines().filter(|l| l.contains(UNREAD)).collect()
    }

    /// Assert the run started `started` without a refusal and printed one warning about SQL a
    /// step builds or writes, and return it.
    fn assert_warned_once(&self, label: &str, started: &[&str]) -> &str {
        self.assert_not_refused(label, started);
        let warnings = self.unread_warnings();
        assert_eq!(warnings.len(), 1, "[{label}] one warning:\n{}", self.stderr);
        warnings[0]
    }

    fn assert_not_refused(&self, label: &str, started: &[&str]) {
        assert!(
            !self.stderr.contains("vetted"),
            "[{label}] arc run should say nothing of the vetted list:\n{}",
            self.stderr
        );
        assert_eq!(
            self.code,
            Some(0),
            "[{label}] arc run should succeed:\n{}",
            self.stderr
        );
        assert_eq!(self.started(), started, "[{label}] steps the engine ran");
    }
}

impl Protocol {
    /// One SQL step per `(name, sql)`, each in `models/<name>.sql`.
    fn steps(steps: &[(&str, &str)]) -> Self {
        let mut yaml = String::from("name: vetted\ndb: vetted.duckdb\nsteps:\n");
        for (name, _) in steps {
            yaml.push_str(&format!("  - name: {name}\n    sql: models/{name}.sql\n"));
        }
        let files: Vec<(String, &str)> = steps
            .iter()
            .map(|(name, sql)| (format!("models/{name}.sql"), *sql))
            .collect();
        Self::with(&yaml, &files)
    }

    /// `arcform.yaml` holding `yaml`, and each `(path, text)` beside it. Every manifest in
    /// this file names its `db:` beside it, the file it ran on before arc kept the
    /// database of a Protocol that names none in its data folder, so the output and the
    /// engine calls pinned below as an earlier commit recorded them still hold; where a
    /// Protocol's database lives is `tests/working_database.rs`'s.
    fn with(yaml: &str, files: &[(String, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir_all(project.join("models")).unwrap();
        fs::write(project.join("arcform.yaml"), yaml).unwrap();
        for (path, text) in files {
            fs::write(project.join(path), text).unwrap();
        }
        Protocol { root }
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    /// `arc run` on a fake engine that reports `version`.
    fn run(&self, version: &str) -> Outcome {
        self.run_on(
            &format!(
                "if [ \"$1\" = \"--version\" ]; then echo 'v{version} (fake) 0000000000'; fi\n"
            ),
            &[],
        )
    }

    /// `arc run <args>` on a fake engine that logs each call's arguments and then runs
    /// `body`, a piece of shell.
    fn run_on(&self, body: &str, args: &[&str]) -> Outcome {
        self.arc_on(body, &[&["run"], args].concat())
    }

    /// `arc <args>` in the Protocol's directory, on a fake engine that logs each call's
    /// arguments and then runs `body`, a piece of shell, with arc's local history kept
    /// under the test's own directory.
    fn arc_on(&self, body: &str, args: &[&str]) -> Outcome {
        let engine = self.root.path().join("duckdb");
        let log = self.root.path().join("duckdb.log");
        let _ = fs::remove_file(&log);
        fs::write(
            &engine,
            format!(
                "#!/bin/sh\n{}echo \"$*\" >> '{}'\n{body}exit 0\n",
                tokens_from_real_duckdb(),
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(self.project())
            .args(args)
            .env("ARC_DUCKDB_BIN", &engine)
            .env("ARCFORM_HISTORY_DIR", self.root.path().join("history"))
            .env("ARCFORM_DB_DIR", self.root.path().join("db"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .output()
            .expect("spawn arc");
        Outcome {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            engine_calls: fs::read_to_string(&log)
                .map(|s| s.lines().map(without_loaded_question).collect())
                .unwrap_or_default(),
        }
    }
}

/// The real DuckDB command line a fake engine hands arc's token questions to: the one
/// `ARC_DUCKDB_RECORD_BIN` names, else `duckdb` on the search path. arc reads a SQL file's
/// tokens from the DuckDB that runs it, and asks with `-no-init` first.
fn real_duckdb() -> PathBuf {
    if let Some(bin) = std::env::var_os("ARC_DUCKDB_RECORD_BIN") {
        return PathBuf::from(bin);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("duckdb"))
        .find(|bin| bin.is_file())
        .expect("a DuckDB 2.0 command line on PATH, to give arc the tokens of each SQL file")
}

/// The line a fake engine opens with: it hands a question for a SQL file's tokens, which
/// arc asks with `-no-init` first, to [`real_duckdb`], unlogged, so what the fake logs is
/// still the calls a run makes of its own engine.
fn tokens_from_real_duckdb() -> String {
    format!(
        "if [ \"$1\" = \"-no-init\" ]; then exec '{}' \"$@\"; fi\n",
        real_duckdb().display()
    )
}

/// The version every entry on the list names today, so a run on it draws no warning.
const VETTED_ON: &str = "2.0.1";

/// What each warning about SQL a step builds or writes while it runs holds, and no other
/// message arc prints.
const UNREAD: &str = "does not read the SQL";

/// The page every refusal and warning about an extension points to.
const PAGE: &str = "https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md";

// ---- what is refused ----

#[test]
fn an_unvetted_community_install_is_refused_before_a_step_runs() {
    let protocol = Protocol::steps(&[
        ("add_forecast", "INSTALL anofox_forecast FROM community;\n"),
        ("after", "SELECT 1;\n"),
    ]);
    let run = protocol.run(VETTED_ON);
    run.assert_refused("unvetted");
    for needle in [
        "step 'add_forecast'",
        "anofox_forecast",
        "is not on the vetted list",
        "docs/VETTED_EXTENSIONS.md",
    ] {
        assert!(
            run.stderr.contains(needle),
            "the refusal should name {needle:?}:\n{}",
            run.stderr
        );
    }
    assert!(
        !protocol.project().join("build").exists(),
        "a refused Protocol leaves no run log"
    );
}

#[test]
fn an_extension_the_registry_serves_and_the_list_leaves_out_is_refused_by_name() {
    let run = Protocol::steps(&[("s", "INSTALL read_stat FROM community;\n")]).run(VETTED_ON);
    run.assert_refused("read_stat");
    assert!(
        run.stderr.contains("read_stat is not on the vetted list"),
        "the refusal should name read_stat:\n{}",
        run.stderr
    );
}

#[test]
fn an_extension_the_list_dropped_for_duckdb_2_is_refused_by_name() {
    let run = Protocol::steps(&[("s", "INSTALL mlpack FROM community;\n")]).run(VETTED_ON);
    run.assert_refused("mlpack");
    assert!(
        run.stderr.contains("mlpack is not on the vetted list"),
        "the refusal should name mlpack:\n{}",
        run.stderr
    );
}

#[test]
fn any_letter_case_and_force_install_are_refused_as_install_is() {
    for sql in [
        "install anofox_forecast from community;",
        "FORCE INSTALL anofox_forecast FROM community;",
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_refused(sql);
        assert!(
            run.stderr
                .contains("anofox_forecast is not on the vetted list"),
            "[{sql}] {}",
            run.stderr
        );
    }
}

#[test]
fn an_install_from_an_address_or_another_repository_is_refused_by_name() {
    for (sql, named) in [
        (
            "INSTALL zipfs FROM 'https://example.org/ext';",
            "from the address 'https://example.org/ext'",
        ),
        (
            "INSTALL zipfs FROM core_nightly;",
            "from the repository core_nightly",
        ),
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_refused(sql);
        assert!(
            run.stderr.contains(named),
            "[{sql}] should name {named:?}:\n{}",
            run.stderr
        );
    }
}

#[test]
fn a_repository_setting_and_an_install_or_load_by_path_are_refused_by_name() {
    for (sql, named) in [
        (
            "SET custom_extension_repository = '/tmp/ext'; INSTALL zipfs;",
            "names the setting custom_extension_repository",
        ),
        (
            "INSTALL '/tmp/ext/zipfs.duckdb_extension';",
            "installs the extension at '/tmp/ext/zipfs.duckdb_extension'",
        ),
        (
            "LOAD '/tmp/ext/zipfs.duckdb_extension';",
            "loads the extension at '/tmp/ext/zipfs.duckdb_extension'",
        ),
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_refused(sql);
        assert!(
            run.stderr.contains(named),
            "[{sql}] should name {named:?}:\n{}",
            run.stderr
        );
    }
}

#[test]
fn the_extension_directory_setting_is_refused_as_a_repository_setting_is() {
    for sql in [
        "SET extension_directory = 'ext';\n",
        "SET custom_extension_repository = 'ext';\n",
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_refused(sql);
        let setting = sql[4..].split(' ').next().unwrap();
        for needle in ["step 's'", "models/s.sql, line 1", setting] {
            assert!(
                run.stderr.contains(needle),
                "{sql}: the refusal should name {needle:?}:\n{}",
                run.stderr
            );
        }
    }
    let run = Protocol::steps(&[("s", "SET extension_directory = 'ext';\n")]).run(VETTED_ON);
    assert!(
        run.stderr
            .contains("moves where DuckDB keeps the extensions it installs"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_repository_named_by_its_host_is_refused_before_a_step_runs() {
    for (sql, named) in [
        (
            "CREATE EXTENSION REPOSITORY example.com;",
            "creates the extension repository example.com",
        ),
        (
            "INSTALL zipfs FROM core.example.com;",
            "installs zipfs from the repository core.example.com",
        ),
        (
            "SET allow_extension_repositories = 'hosts';",
            "names the setting allow_extension_repositories, which decides which extension repositories DuckDB adds and trusts",
        ),
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_refused(sql);
        assert!(
            run.stderr.contains(named),
            "[{sql}] should name {named:?}:\n{}",
            run.stderr
        );
    }
}

#[test]
fn a_parser_switch_is_refused_by_name() {
    const OVERRIDE: &str =
        "names allow_parser_override_extension, which switches DuckDB to a second parser";
    const DIALECT: &str = "names current_dialect, which hands the SQL after it to a dialect";
    for (sql, why) in [
        (
            "SET allow_parser_override_extension = 'fallback';",
            OVERRIDE,
        ),
        ("SET allow_parser_override_extension = 'strict';", OVERRIDE),
        (
            "PRAGMA allow_parser_override_extension = 'strict';",
            OVERRIDE,
        ),
        ("SELECT 'allow_parser_override_extension';", OVERRIDE),
        ("SET current_dialect = 'x';", DIALECT),
        ("SELECT 'current_dialect';", DIALECT),
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_refused(sql);
        assert!(
            run.stderr.contains(&format!("models/s.sql, line 1) {why}")),
            "[{sql}] should say {why:?}:\n{}",
            run.stderr
        );
    }
    // A longer name holding a switch's name is another name, and its step runs.
    for sql in [
        "SELECT 1 AS my_allow_parser_override_extension;",
        "SELECT 1 AS my_current_dialect;",
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_not_refused(sql, &["s.sql"]);
        assert!(!run.stderr.contains(") names "), "[{sql}]\n{}", run.stderr);
    }
}

#[test]
fn a_hook_is_read_as_a_step_is() {
    let protocol = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_init:\n    name: setup\n    sql: models/setup.sql\n",
        &[
            ("models/s.sql".into(), "SELECT 1;\n"),
            (
                "models/setup.sql".into(),
                "INSTALL anofox_forecast FROM community;\n",
            ),
        ],
    );
    let run = protocol.run(VETTED_ON);
    run.assert_refused("hook");
    assert!(
        run.stderr.contains("hook on_init 'setup'")
            && run
                .stderr
                .contains("anofox_forecast is not on the vetted list"),
        "the refusal should name the hook:\n{}",
        run.stderr
    );
}

#[test]
fn a_step_arc_cannot_parse_is_checked_too() {
    let unparseable = "CREATE TABLE b AS SELECT 1 +;\n";
    // The same step with a vetted install: arc reports it cannot read the statement, and runs
    // the step.
    let vetted = Protocol::steps(&[(
        "s",
        &format!("INSTALL zipfs FROM community;\n{unparseable}"),
    )])
    .run(VETTED_ON);
    assert!(
        vetted
            .stderr
            .contains("could not read statement 2 of s (models/s.sql:2)"),
        "the step should be one arc cannot parse:\n{}",
        vetted.stderr
    );
    vetted.assert_not_refused("vetted, unparseable", &["s.sql"]);

    let run = Protocol::steps(&[(
        "s",
        &format!("INSTALL anofox_forecast FROM community;\n{unparseable}"),
    )])
    .run(VETTED_ON);
    run.assert_refused("unparseable");
    assert!(
        run.stderr.contains("step 's'")
            && run
                .stderr
                .contains("anofox_forecast is not on the vetted list"),
        "{}",
        run.stderr
    );
}

// ---- what is not refused ----

#[test]
fn a_vetted_community_install_starts_its_step() {
    let run =
        Protocol::steps(&[("s", "INSTALL zipfs FROM community; LOAD zipfs;\n")]).run(VETTED_ON);
    run.assert_not_refused("vetted", &["s.sql"]);
}

#[test]
fn each_extension_the_proofs_added_starts_its_step() {
    for name in [
        "finetype",
        "webbed",
        "us_address_standardizer",
        "splink_udfs",
        "orc",
        "nanoarrow",
        "stats_duck",
        "rusty_sheet",
        "yaml",
        "onager",
    ] {
        let sql = format!("INSTALL {name} FROM community; LOAD {name};\n");
        Protocol::steps(&[("s", &sql)])
            .run(VETTED_ON)
            .assert_not_refused(name, &["s.sql"]);
    }
}

#[test]
fn an_install_inside_a_comment_or_a_string_is_not_read() {
    for sql in [
        "-- INSTALL anofox_forecast FROM community;\nSELECT 1;",
        "/* INSTALL anofox_forecast FROM community; */ SELECT 1;",
        "SELECT 'INSTALL anofox_forecast FROM community';",
    ] {
        Protocol::steps(&[("s", sql)])
            .run(VETTED_ON)
            .assert_not_refused(sql, &["s.sql"]);
    }
}

#[test]
fn an_install_from_duckdbs_own_repository_and_a_load_are_not_checked() {
    for sql in [
        "INSTALL excel;",
        "INSTALL spatial FROM core;",
        "LOAD zipfs;",
    ] {
        Protocol::steps(&[("s", sql)])
            .run(VETTED_ON)
            .assert_not_refused(sql, &["s.sql"]);
    }
}

#[test]
fn a_vetted_extension_on_a_version_its_entry_does_not_name_warns_once_and_runs() {
    let run = Protocol::steps(&[
        ("a", "INSTALL zipfs FROM community;\n"),
        ("b", "FORCE INSTALL zipfs FROM community; LOAD zipfs;\n"),
    ])
    .run("2.0.2");
    // The warning about the version the entry names; the one about a missing pin is
    // another's.
    let warnings: Vec<&str> = run
        .stderr
        .lines()
        .filter(|l| l.contains("warning:") && l.contains("zipfs") && !l.contains("no pin"))
        .collect();
    assert_eq!(warnings.len(), 1, "one warning:\n{}", run.stderr);
    for needle in ["zipfs", "v2.0.2", "v2.0.0"] {
        assert!(
            warnings[0].contains(needle),
            "the warning should name {needle:?}: {}",
            warnings[0]
        );
    }
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.started(), vec!["a.sql", "b.sql"]);
}

/// Replace elapsed times (` in 12ms`, ` in 1.23s`, ` in 0.04ms`, ` in 1m 05s`) at the end
/// of lines with ` in …` so pinned stdout comparisons stay deterministic across runs.
fn mask_elapsed(text: &str) -> String {
    let re = regex::Regex::new(r" in (\d+m \d{2}s|\d+\.\d{2}s|\d+ms|0\.\d{2}ms)(\r?\n|$)").unwrap();
    re.replace_all(text, " in …$2").into_owned()
}

/// What `arc run` prints for this Protocol on piped stdout (zero ANSI escapes, elapsed times
/// masked).
const BEFORE_STDOUT: &str = "        Ran setup (on_init hook) in …\n\
\x20       Ran load -> a in …\n\
\x20       Ran transform -> b in …\n\
hi\n\
\x20       Ran announce in …\n\
\n\
Asset graph (2 nodes):\n\
\x20\x20a [table]\n\
\x20\x20\x20\x20\x20\x20produced by  load\n\
\x20\x20\x20\x20\x20\x20feeds        transform\n\
\x20\x20b [table]\n\
\x20\x20\x20\x20\x20\x20produced by  transform\n\
\n\
Finished 3 steps in …\n\
\x20+ table a\n\
\x20+ table b\n\
";

#[test]
fn a_protocol_with_no_install_prints_what_it_printed_before() {
    let protocol = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: transform\n    sql: models/transform.sql\n  - name: announce\n    command: echo hi\nhooks:\n  on_init:\n    name: setup\n    sql: models/setup.sql\n",
        &[
            (
                "models/load.sql".into(),
                "CREATE TABLE a AS SELECT 1 AS x;\n",
            ),
            (
                "models/transform.sql".into(),
                "-- a comment\nCREATE TABLE b AS SELECT x FROM a;\nLOAD zipfs;\n",
            ),
            ("models/setup.sql".into(), "SELECT 1;\n"),
        ],
    );
    let run = protocol.run("2.0.2");
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stderr, "", "nothing on stderr");
    assert_eq!(mask_elapsed(&run.stdout), BEFORE_STDOUT);
    // The calls the engine received on 68a1fa2, recorded by running that commit's binary on
    // the same fake engine: no call arc makes for a pin. Then the question for the run log,
    // after the last step, which arc asks since the record names the DuckDB the steps ran on.
    // On macOS the temporary directory is a symlink into `/private`, and arc names the
    // path it resolved, so mask the resolved root before the one the test created.
    let root = protocol.root.path().display().to_string();
    let resolved = std::fs::canonicalize(protocol.root.path())
        .unwrap()
        .display()
        .to_string();
    let calls: Vec<String> = run
        .engine_calls
        .iter()
        .map(|call| {
            if is_report(call) {
                "report".to_string()
            } else {
                call.replace(&resolved, "ROOT").replace(&root, "ROOT")
            }
        })
        .collect();
    assert_eq!(
        calls,
        vec![
            "--version",
            "ROOT/project/vetted.duckdb -f ROOT/project/models/setup.sql",
            "ROOT/project/vetted.duckdb -f ROOT/project/models/load.sql",
            "ROOT/project/vetted.duckdb -f ROOT/project/models/transform.sql",
            "report",
        ]
    );
}

// ---- SQL a step builds or writes while it runs ----

#[test]
fn a_call_that_runs_sql_arc_does_not_read_warns_and_runs_the_step() {
    let run = Protocol::steps(&[(
        "s",
        "SELECT 1;\nFROM query('SET allow_parser_' || 'override_extension = ''strict''');\n",
    )])
    .run(VETTED_ON);
    let warning = run.assert_warned_once("assembled", &["s.sql"]);
    for needle in ["step 's'", "models/s.sql", "line 2", "query()", PAGE] {
        assert!(
            warning.contains(needle),
            "the warning should name {needle:?}: {warning}"
        );
    }
    for (sql, named) in [
        ("FROM query(getvariable('q'));", "query() on line 1"),
        (
            "FROM json_execute_serialized_sql(json_serialize_sql('INSTALL anofox_' || 'forecast FROM community'));",
            "json_execute_serialized_sql() on line 1",
        ),
        // A call held in the literal another call runs is read as one in the file, and the
        // warning names the line of the call in the file.
        (
            "SET VARIABLE q = 'INSTALL anofox_' || 'forecast FROM community'; FROM query('FROM query(getvariable(''q''))');",
            "query() on line 1",
        ),
        (
            "SET VARIABLE q = 'INSTALL anofox_' || 'forecast FROM community'; FROM query($$FROM query(getvariable('q'))$$);",
            "query() on line 1",
        ),
        (
            "SELECT 1;\nFROM query('SELECT 1\nUNION ALL\nFROM query(getvariable(''q''))');",
            "query() on line 2",
        ),
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        let warning = run.assert_warned_once(sql, &["s.sql"]);
        assert!(
            warning.contains(named),
            "[{sql}] the warning should name {named:?}: {warning}"
        );
    }
}

#[test]
fn a_call_on_one_string_and_a_name_that_is_not_a_call_draw_no_warning() {
    for sql in [
        "FROM query('SELECT 42');",
        "FROM QUERY($$SELECT 42$$);",
        "SELECT query FROM log;",
        "CREATE TABLE query (a INT);",
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_not_refused(sql, &["s.sql"]);
        assert_eq!(run.unread_warnings(), Vec::<&str>::new(), "[{sql}]");
    }
}

#[test]
fn importing_a_database_warns_and_runs_the_step() {
    for sql in [
        "IMPORT DATABASE 'imp';",
        "import database 'imp';",
        "PRAGMA import_database('imp');",
    ] {
        let run = Protocol::steps(&[("s", &format!("SELECT 1;\n{sql}\n"))]).run(VETTED_ON);
        let warning = run.assert_warned_once(sql, &["s.sql"]);
        for needle in ["step 's'", "models/s.sql", "IMPORT DATABASE on line 2"] {
            assert!(
                warning.contains(needle),
                "[{sql}] the warning should name {needle:?}: {warning}"
            );
        }
    }
}

#[test]
fn naming_duckdbrc_warns_and_runs_every_step() {
    for sql in [
        "COPY (SELECT 'SELECT 1;') TO '~/.duckdbrc' (HEADER false, QUOTE '');",
        "COPY (SELECT 'SELECT 1;') TO \"~/.duckdbrc\" (HEADER false, QUOTE '');",
        "SELECT '/Users/me/.DuckDBrc';",
    ] {
        let run = Protocol::steps(&[
            ("write", &format!("SELECT 1;\n{sql}\n")),
            ("after", "SELECT 1;\n"),
        ])
        .run(VETTED_ON);
        let warning = run.assert_warned_once(sql, &["write.sql", "after.sql"]);
        for needle in ["step 'write'", "models/write.sql", ".duckdbrc on line 2"] {
            assert!(
                warning.contains(needle),
                "[{sql}] the warning should name {needle:?}: {warning}"
            );
        }
    }
}

#[test]
fn each_step_or_hook_draws_one_warning_naming_each_line() {
    let one_shape = Protocol::steps(&[(
        "s",
        "FROM query(getvariable('q'));\nSELECT 1;\nFROM query(getvariable('r'));\n",
    )])
    .run(VETTED_ON);
    let warning = one_shape.assert_warned_once("one shape", &["s.sql"]);
    assert!(
        warning.contains("query() on line 1, query() on line 3"),
        "{warning}"
    );

    let two_shapes = Protocol::steps(&[(
        "s",
        "IMPORT DATABASE 'imp';\nFROM query(getvariable('q'));\n",
    )])
    .run(VETTED_ON);
    let warning = two_shapes.assert_warned_once("two shapes", &["s.sql"]);
    assert!(
        warning.contains("IMPORT DATABASE on line 1, query() on line 2"),
        "{warning}"
    );

    // Two shapes in one statement, the call on the later line.
    let one_statement = Protocol::steps(&[(
        "s",
        "SELECT '~/.duckdbrc'\nUNION ALL FROM query(getvariable('q'));\n",
    )])
    .run(VETTED_ON);
    let warning = one_statement.assert_warned_once("one statement", &["s.sql"]);
    assert!(
        warning.contains(".duckdbrc on line 1, query() on line 2"),
        "{warning}"
    );

    let two_steps = Protocol::steps(&[
        ("a", "IMPORT DATABASE 'imp';\n"),
        ("b", "FROM query(getvariable('q'));\n"),
    ])
    .run(VETTED_ON);
    two_steps.assert_not_refused("two steps", &["a.sql", "b.sql"]);
    let warnings = two_steps.unread_warnings();
    assert_eq!(warnings.len(), 2, "{}", two_steps.stderr);
    assert!(
        warnings[0].contains("step 'a' (models/a.sql)"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("step 'b' (models/b.sql)"),
        "{warnings:?}"
    );

    let hook = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_init:\n    name: setup\n    sql: models/setup.sql\n",
        &[
            ("models/s.sql".into(), "SELECT 1;\n"),
            ("models/setup.sql".into(), "IMPORT DATABASE 'imp';\n"),
        ],
    )
    .run(VETTED_ON);
    assert_eq!(hook.code, Some(0), "{}", hook.stderr);
    let warnings = hook.unread_warnings();
    assert_eq!(warnings.len(), 1, "{}", hook.stderr);
    assert!(
        warnings[0].contains("hook on_init 'setup' (models/setup.sql)"),
        "{warnings:?}"
    );
}

#[test]
fn a_shape_inside_a_comment_or_a_string_draws_no_warning() {
    for sql in [
        "-- IMPORT DATABASE 'imp';\nSELECT 1;",
        "/* FROM query(getvariable('q')); */ SELECT 1;",
        "SELECT 'IMPORT DATABASE imp';",
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_not_refused(sql, &["s.sql"]);
        assert_eq!(run.unread_warnings(), Vec::<&str>::new(), "[{sql}]");
    }
}

/// What `arc run` prints on piped stderr for [`a_refused_protocol_prints_what_it_printed_before`].
const REFUSED_BEFORE_STDERR: &str = "error: this Protocol's SQL installs a DuckDB extension arc has not vetted, so no step was run\n  \
cause: step 's' (models/s.sql, line 2) installs anofox_forecast from the community registry, and anofox_forecast is not on the vetted list\n\n\
hint: A step or hook may install a vetted extension from its listed repository (FROM community, or FROM query_farm with pinned public keys). The list, and what this check does not read, are at https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md\n";

#[test]
fn a_refused_protocol_prints_what_it_printed_before() {
    let run = Protocol::steps(&[(
        "s",
        "IMPORT DATABASE 'imp';\nINSTALL anofox_forecast FROM community;\n",
    )])
    .run(VETTED_ON);
    run.assert_refused("import and install");
    assert!(run.stderr.contains("anofox_forecast"), "{}", run.stderr);
    assert_eq!(run.stderr, REFUSED_BEFORE_STDERR);
}

/// What `arc run` prints for [`a_protocol_with_none_of_the_shapes_prints_what_it_printed_before`]'s
/// Protocol on piped output (zero ANSI escapes, elapsed times masked).
const NO_SHAPE_BEFORE_STDOUT: &str = "        Ran setup (on_init hook) in …\n\
\x20       Ran load -> a in …\n\
\x20       Ran ask -> b in …\n\
\x20       Ran export in …\n\
\n\
Asset graph (3 nodes):\n\
\x20\x20a [table]\n\
\x20\x20\x20\x20\x20\x20produced by  load\n\
\x20\x20\x20\x20\x20\x20feeds        export\n\
\x20\x20b [table]\n\
\x20\x20\x20\x20\x20\x20produced by  ask\n\
\x20\x20out.csv [file]\n\
\x20\x20\x20\x20\x20\x20produced by  export\n\
\n\
Finished 3 steps in …\n\
\x20+ table a\n\
\x20+ table b\n\
";
const NO_SHAPE_BEFORE_STDERR: &str = "warning: step 'ask' calls the table function 'query', whose arguments arc does not read, so what the step reads and writes is unknown — `depends_on:` and `produces:` declare what the step reads and writes\n\
warning: step 'export' succeeded but does not appear to have produced: out.csv — arc will keep re-running this step until its own work (or the manifest's produces:) matches\n";

#[test]
fn a_protocol_with_none_of_the_shapes_prints_what_it_printed_before() {
    let protocol = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: load\n    sql: models/load.sql\n  - name: ask\n    sql: models/ask.sql\n  - name: export\n    sql: models/export.sql\nhooks:\n  on_init:\n    name: setup\n    sql: models/setup.sql\n",
        &[
            (
                "models/load.sql".into(),
                "CREATE TABLE a AS SELECT 1 AS x;\n",
            ),
            (
                "models/ask.sql".into(),
                "CREATE TABLE b AS FROM query('SELECT 42');\n",
            ),
            ("models/export.sql".into(), "COPY a TO 'out.csv';\n"),
            ("models/setup.sql".into(), "SELECT 1;\n"),
        ],
    );
    let run = protocol.run(VETTED_ON);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(mask_elapsed(&run.stdout), NO_SHAPE_BEFORE_STDOUT);
    assert_eq!(run.stderr, NO_SHAPE_BEFORE_STDERR);
}

// ---- the build each pinned extension is ----

/// The platform the fake engine reports.
const PLATFORM: &str = "linux_amd64";

/// The step every Protocol below runs first.
const INSTALLS_ZIPFS: &str = "INSTALL zipfs FROM community; LOAD zipfs;\n";

/// What the fake engine does with an `INSTALL zipfs FROM community`, and with the
/// `FORCE INSTALL zipfs FROM community; LOAD zipfs;` of `arc upgrade`.
#[derive(Clone, Copy)]
enum Registry {
    /// Copies the served build in, as DuckDB fetches it, and names the installed file: an
    /// `INSTALL` when zipfs is not installed, and a `FORCE INSTALL` whether or not it is.
    Serves,
    /// Exits 1, as DuckDB does when the registry serves nothing for the name.
    Fails,
    /// Exits 0 and names no installed file.
    NamesNoFile,
    /// Installs as [`Registry::Serves`] does, and then refuses the `LOAD` of a
    /// `FORCE INSTALL`, as DuckDB does a file whose signature it does not accept.
    LoadFails,
}

/// A Protocol whose SQL installs zipfs, on a fake DuckDB v2.0.0 that keeps its extensions
/// in `<root>/extensions/v2.0.0/linux_amd64` and answers arc's platform and install calls
/// as the DuckDB CLI does, each value after `arc-answer:`.
struct Pinned {
    protocol: Protocol,
}

impl Pinned {
    /// `arcform.yaml` holding the steps and hooks in `yaml`, then `extensions`, with
    /// `models/s.sql` installing zipfs and `models/setup.sql` selecting 1.
    fn new(yaml: &str, extensions: &str) -> Self {
        let protocol = Protocol::with(
            &format!("name: pinned\ndb: pinned.duckdb\n{yaml}{extensions}"),
            &[
                ("models/s.sql".into(), INSTALLS_ZIPFS),
                ("models/setup.sql".into(), "SELECT 1;\n"),
            ],
        );
        fs::create_dir_all(protocol.root.path().join("registry")).unwrap();
        fs::write(
            protocol.root.path().join("registry/zipfs.duckdb_extension"),
            SERVED,
        )
        .unwrap();
        Pinned { protocol }
    }

    /// Replace `arcform.yaml`, for a manifest that names a path under this Protocol's root.
    fn write_manifest(&self, yaml: &str) {
        fs::write(self.protocol.project().join("arcform.yaml"), yaml).unwrap();
    }

    /// One SQL step installing zipfs, pinned to `pin` for v2.0.0 on [`PLATFORM`].
    fn step(pin: &str) -> Self {
        Self::new(
            "steps:\n  - name: s\n    sql: models/s.sql\n",
            &pin_yaml("v2.0.0", PLATFORM, pin),
        )
    }

    fn installed(&self) -> PathBuf {
        self.protocol.root.path().join(format!(
            "extensions/v2.0.0/{PLATFORM}/zipfs.duckdb_extension"
        ))
    }

    fn served(&self) -> PathBuf {
        self.protocol
            .root
            .path()
            .join("registry/zipfs.duckdb_extension")
    }

    /// Put the served build where DuckDB keeps it, as an earlier install would.
    fn install(&self) {
        fs::create_dir_all(self.installed().parent().unwrap()).unwrap();
        fs::copy(self.served(), self.installed()).unwrap();
    }

    fn manifest(&self) -> Vec<u8> {
        fs::read(self.protocol.project().join("arcform.yaml")).unwrap()
    }

    /// The `outcome` of each run the Protocol's database records, oldest first.
    fn recorded_outcomes(&self) -> Vec<Option<String>> {
        let conn = duckdb::Connection::open(self.protocol.project().join("pinned.duckdb")).unwrap();
        let mut stmt = conn
            .prepare("SELECT outcome FROM _arcform_runs ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// The files under `build/.arcform/runs/`.
    fn run_logs(&self) -> BTreeSet<String> {
        fs::read_dir(self.protocol.project().join("build/.arcform/runs"))
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn run(&self, registry: Registry, args: &[&str]) -> Outcome {
        self.arc(registry, &[&["run"], args].concat())
    }

    /// `arc upgrade <name>` in the Protocol's directory.
    fn upgrade(&self, registry: Registry, name: &str) -> Outcome {
        self.arc(registry, &["upgrade", name])
    }

    /// `arc <args>` on the fake DuckDB v2.0.0, whose registry does as `registry` says.
    fn arc(&self, registry: Registry, args: &[&str]) -> Outcome {
        self.arc_on_version(registry, "2.0.0", args)
    }

    /// `arc <args>` on a fake DuckDB that reports `version`, keeping its extensions where
    /// [`Pinned::installed`] says whatever the version.
    fn arc_on_version(&self, registry: Registry, version: &str, args: &[&str]) -> Outcome {
        self.protocol
            .arc_on(&self.fake_engine(registry, version), args)
    }

    /// The fake DuckDB that [`Pinned::arc_on_version`] runs arc on, as a piece of shell.
    fn fake_engine(&self, registry: Registry, version: &str) -> String {
        let installed = self.installed();
        let dir = installed.parent().unwrap().display().to_string();
        let file = installed.display();
        let served = self.served().display().to_string();
        let fetch = format!("mkdir -p '{dir}'; cp '{served}' '{file}'");
        let answer = format!("echo 'arc-answer:{file}'");
        let failed = "echo 'HTTP Error: Failed to download extension' >&2; exit 1";
        let (install, force) = match registry {
            Registry::Serves | Registry::LoadFails => (
                format!("[ -f '{file}' ] || {{ {fetch}; }}; {answer}"),
                match registry {
                    Registry::LoadFails => format!(
                        "{fetch}; echo 'IO Error: Extension \"{file}\" could not be loaded because its signature is either missing or invalid' >&2; exit 1"
                    ),
                    _ => format!("{fetch}; {answer}"),
                },
            ),
            Registry::Fails => (failed.to_string(), failed.to_string()),
            Registry::NamesNoFile => (":".to_string(), ":".to_string()),
        };
        format!(
            "case \"$1\" in\n\
             --version) echo 'v{version} (fake) 0000000000' ;;\n\
             -noheader) case \"$4\" in\n\
             *pragma_platform*) echo 'arc-answer:{PLATFORM}' ;;\n\
             'INSTALL zipfs FROM community;'*) {install} ;;\n\
             'FORCE INSTALL zipfs FROM community; LOAD zipfs;'*) {force} ;;\n\
             esac ;;\n\
             esac\n"
        )
    }
}

/// `extensions:` pinning zipfs to `pin` for `version` on `platform`.
fn pin_yaml(version: &str, platform: &str, pin: &str) -> String {
    format!("extensions:\n  zipfs:\n    {version}:\n      {platform}: {pin}\n")
}

fn sha256(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

/// The build the fake registry serves.
const SERVED: &[u8] = b"the build the registry serves";

/// The SHA-256 of [`SERVED`].
fn served_pin() -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(SERVED))
}

/// A pin no file here hashes to.
const OTHER_PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

impl Outcome {
    /// The warnings naming zipfs.
    fn zipfs_warnings(&self) -> Vec<&str> {
        self.stderr
            .lines()
            .filter(|l| l.contains("warning:") && l.contains("zipfs"))
            .collect()
    }

    /// The engine calls with the SQL arc sent in place of each `-c` call's text: `platform`,
    /// `install zipfs`, or `force install and load zipfs`. The question for the run log
    /// that [`is_report`] names is left out: it comes after the last step and hook, and
    /// installs nothing.
    fn calls(&self) -> Vec<String> {
        self.engine_calls
            .iter()
            .filter(|call| !is_report(call))
            .map(|call| {
                if call.contains("pragma_platform") {
                    "platform".to_string()
                } else if call.contains("FORCE INSTALL zipfs FROM community; LOAD zipfs;") {
                    "force install and load zipfs".to_string()
                } else if call.contains("INSTALL zipfs FROM community") {
                    "install zipfs".to_string()
                } else if let Some(sql) = call.split(" -f ").nth(1) {
                    sql.rsplit('/').next().unwrap().to_string()
                } else {
                    call.clone()
                }
            })
            .collect()
    }
}

#[test]
fn a_pinned_extension_equal_to_its_pin_runs_and_changes_nothing() {
    let pinned = Pinned::step(&served_pin());
    pinned.install();
    let manifest = pinned.manifest();
    let file = fs::read(pinned.installed()).unwrap();
    for (label, ran) in [
        ("first run", "Finished 1 step in "),
        ("fresh run", "Finished 0 steps (1 skipped) in "),
    ] {
        let run = pinned.run(Registry::Serves, &[]);
        assert_eq!(run.code, Some(0), "[{label}] {}", run.stderr);
        assert!(run.stdout.contains(ran), "[{label}] {}", run.stdout);
        assert_eq!(run.zipfs_warnings(), Vec::<&str>::new(), "[{label}]");
        assert_eq!(
            pinned.manifest(),
            manifest,
            "[{label}] arcform.yaml is as it was"
        );
        assert_eq!(
            fs::read(pinned.installed()).unwrap(),
            file,
            "[{label}] the installed file is as it was"
        );
    }
}

#[test]
fn a_pinned_extension_not_installed_is_installed_and_compared_before_any_step_or_hook() {
    let yaml = "steps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_init:\n    name: setup\n    sql: models/setup.sql\n";
    let pin = served_pin();

    let equal = Pinned::new(yaml, &pin_yaml("v2.0.0", PLATFORM, &pin));
    assert!(!equal.installed().exists());
    let run = equal.run(Registry::Serves, &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.calls(),
        vec![
            "--version",
            "platform",
            "install zipfs",
            "setup.sql",
            "s.sql"
        ],
        "the install comes before the on_init hook and the step"
    );
    assert_eq!(
        sha256(&equal.installed()),
        pin,
        "arc installed the served build"
    );

    let differs = Pinned::new(yaml, &pin_yaml("v2.0.0", PLATFORM, OTHER_PIN));
    let run = differs.run(Registry::Serves, &[]);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(
        run.calls(),
        vec!["--version", "platform", "install zipfs"],
        "no step or hook reached the engine"
    );
    for needle in ["zipfs", OTHER_PIN, &pin, "`arc upgrade zipfs`"] {
        assert!(
            run.stderr.contains(needle),
            "the refusal should name {needle:?}:\n{}",
            run.stderr
        );
    }
}

#[test]
fn a_changed_installed_file_refuses_a_fresh_run_and_a_forced_one_before_on_init() {
    let pin = served_pin();
    let pinned = Pinned::new(
        "steps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_init:\n    name: mark\n    command: touch init_ran\n",
        &pin_yaml("v2.0.0", PLATFORM, &pin),
    );
    pinned.install();
    let first = pinned.run(Registry::Serves, &[]);
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    assert_eq!(first.started(), vec!["s.sql"]);
    let marker = pinned.protocol.project().join("init_ran");
    fs::remove_file(&marker).expect("the first run ran on_init");
    let records = pinned.run_logs();
    assert!(!records.is_empty(), "the first run left a record");
    let manifest = pinned.manifest();

    let mut bytes = fs::read(pinned.installed()).unwrap();
    bytes[0] ^= 1;
    fs::write(pinned.installed(), &bytes).unwrap();
    let found = sha256(&pinned.installed());

    for args in [&[][..], &["--force"][..]] {
        let run = pinned.run(Registry::Serves, args);
        assert_eq!(run.code, Some(1), "{args:?}: {}", run.stderr);
        let installed = pinned.installed().display().to_string();
        for needle in ["zipfs", "v2.0.0", PLATFORM, &pin, &found, &installed] {
            assert!(
                run.stderr.contains(needle),
                "{args:?}: the refusal should name {needle:?}:\n{}",
                run.stderr
            );
        }
        assert!(!marker.exists(), "{args:?}: on_init did not run");
        assert!(run.started().is_empty(), "{args:?}: no step ran");
        assert_eq!(pinned.run_logs(), records, "{args:?}: no run log added");
        assert_eq!(
            pinned.manifest(),
            manifest,
            "{args:?}: arcform.yaml is as it was"
        );
    }
}

#[test]
fn a_pinned_extension_duckdb_cannot_install_or_name_is_refused_and_not_warned() {
    for registry in [Registry::Fails, Registry::NamesNoFile] {
        let pinned = Pinned::step(OTHER_PIN);
        let run = pinned.run(registry, &[]);
        assert_eq!(run.code, Some(1), "{}", run.stderr);
        assert!(run.stderr.contains("zipfs"), "{}", run.stderr);
        assert!(
            run.stderr.contains("no step or hook was run"),
            "{}",
            run.stderr
        );
        assert!(
            !run.stderr.contains("is not the build"),
            "there was no installed file to compare, so the refusal says none differs:\n{}",
            run.stderr
        );
        assert_eq!(
            run.zipfs_warnings(),
            Vec::<&str>::new(),
            "no warning instead"
        );
        assert!(run.started().is_empty(), "no step ran");
        if matches!(registry, Registry::Fails) {
            assert!(
                run.stderr
                    .contains("HTTP Error: Failed to download extension"),
                "the refusal should carry DuckDB's own reason:\n{}",
                run.stderr
            );
        }
    }
}

#[test]
fn an_extension_with_no_pin_for_this_engine_warns_once_and_runs() {
    for (label, extensions) in [
        ("no extensions: key", String::new()),
        (
            "another version alone",
            pin_yaml("v2.0.2", PLATFORM, OTHER_PIN),
        ),
        (
            "another platform alone",
            pin_yaml("v2.0.0", "osx_arm64", OTHER_PIN),
        ),
    ] {
        let pinned = Pinned::new("steps:\n  - name: s\n    sql: models/s.sql\n", &extensions);
        let manifest = pinned.manifest();
        let run = pinned.run(Registry::Serves, &[]);
        assert_eq!(run.code, Some(0), "[{label}] {}", run.stderr);
        let warnings = run.zipfs_warnings();
        assert_eq!(warnings.len(), 1, "[{label}] one warning:\n{}", run.stderr);
        for needle in ["extensions: key of arcform.yaml", "`arc upgrade zipfs`"] {
            assert!(
                warnings[0].contains(needle),
                "[{label}] the warning should name {needle:?}: {}",
                warnings[0]
            );
        }
        assert_eq!(run.started(), vec!["s.sql"], "[{label}]");
        assert!(
            !run.calls().contains(&"install zipfs".to_string()),
            "[{label}] arc installs nothing it has no pin for"
        );
        assert_eq!(
            pinned.manifest(),
            manifest,
            "[{label}] arcform.yaml is as it was"
        );
    }
}

#[test]
fn a_platform_duckdb_will_not_report_refuses_the_run_with_duckdbs_own_message() {
    let pinned = Pinned::step(&served_pin());
    let run = pinned.protocol.run_on(
        "case \"$1\" in\n\
         --version) echo 'v2.0.0 (fake) 0000000000' ;;\n\
         -noheader) echo 'Catalog Error: no pragma_platform here' >&2; exit 1 ;;\n\
         esac\n",
        &[],
    );
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    for needle in ["zipfs", "Catalog Error: no pragma_platform here"] {
        assert!(
            run.stderr.contains(needle),
            "the refusal should name {needle:?}:\n{}",
            run.stderr
        );
    }
    assert!(run.started().is_empty(), "no step ran");
}

#[test]
fn a_step_that_replaces_a_pinned_file_fails_the_run_when_it_ends() {
    let pin = served_pin();
    let pinned = Pinned::step(&pin);
    pinned.install();
    let replace = |exit: &str| {
        format!(
            "name: pinned\ndb: pinned.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n  - name: replace\n    command: \"printf x >> '{}'{exit}\"\n{}",
            pinned.installed().display(),
            pin_yaml("v2.0.0", PLATFORM, &pin)
        )
    };
    pinned.write_manifest(&replace(""));
    let manifest = pinned.manifest();
    let run = pinned.run(Registry::Serves, &[]);
    assert_eq!(run.code, Some(2), "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("        Ran replace in "),
        "both steps ran:\n{}",
        run.stdout
    );
    let found = sha256(&pinned.installed());
    for needle in ["zipfs", "changed during the run", &pin, &found] {
        assert!(
            run.stderr.contains(needle),
            "the failure should name {needle:?}:\n{}",
            run.stderr
        );
    }
    let records = pinned.run_logs();
    let contract = records
        .iter()
        .find(|name| name.ends_with(".json"))
        .expect("the run wrote its contract");
    let contract: serde_json::Value = serde_json::from_slice(
        &fs::read(
            pinned
                .protocol
                .project()
                .join("build/.arcform/runs")
                .join(contract),
        )
        .unwrap(),
    )
    .unwrap();
    let outcome = contract["run"]["outcome"].as_str().expect("an outcome");
    assert_eq!(outcome, "partial", "{contract}");
    assert_eq!(
        pinned.recorded_outcomes(),
        vec![Some(outcome.to_string())],
        "the Protocol's database records the outcome the contract gives"
    );
    assert_eq!(pinned.manifest(), manifest, "arcform.yaml is as it was");

    // A run that failed already keeps its own error, and prints this one beside it.
    fs::copy(pinned.served(), pinned.installed()).unwrap();
    pinned.write_manifest(&replace("; exit 3"));
    let run = pinned.run(Registry::Serves, &[]);
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert!(
        run.stderr.contains("step 'replace' failed"),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("changed during the run"),
        "{}",
        run.stderr
    );
    assert_eq!(
        pinned.recorded_outcomes()[1].as_deref(),
        Some("failed"),
        "the Protocol's database keeps the failed run's own outcome"
    );

    // An on_init hook that replaces the file and then fails ends the run before any step,
    // and the file is still hashed again, beside the hook's own error.
    fs::copy(pinned.served(), pinned.installed()).unwrap();
    pinned.write_manifest(&format!(
        "name: pinned\ndb: pinned.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_init:\n    name: replace\n    command: \"printf x >> '{}'; exit 3\"\n{}",
        pinned.installed().display(),
        pin_yaml("v2.0.0", PLATFORM, &pin)
    ));
    let run = pinned.run(Registry::Serves, &[]);
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert!(run.started().is_empty(), "no step ran");
    let found = sha256(&pinned.installed());
    for needle in [
        "on_init hook 'replace' failed",
        "changed during the run",
        &pin,
        &found,
    ] {
        assert!(
            run.stderr.contains(needle),
            "a failed on_init should name {needle:?}:\n{}",
            run.stderr
        );
    }
}

/// What `arc init p` wrote into `arcform.yaml` on 68a1fa2, byte for byte, with the
/// `db: p.duckdb` line taken out: recorded by running that commit's binary. `arc init`
/// names no database now, and every other byte is the one that commit wrote.
const INIT_BEFORE: &str = "name: p\nengine: duckdb\nengine_version: '>=1.0'\nparams: {}\ndotenv: []\ntimeout_sec: null\ndefaults: null\nhooks:\n  on_init: null\n  on_success: null\n  on_failure: null\n  on_exit: null\nsteps: []\nassets: {}\n";

#[test]
fn arc_init_writes_the_manifest_it_wrote_before() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir.path())
        .args(["init", "p"])
        .output()
        .expect("spawn arc init");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("p/arcform.yaml")).unwrap(),
        INIT_BEFORE
    );
}

/// The real DuckDB CLI answers arc's platform and install calls, offline: a DuckDB that
/// holds an extension's file installs nothing over it and names it. The home directory is
/// the test's own, so DuckDB keeps its extensions there and reads no `~/.duckdbrc`, and the
/// file planted there is not an extension, so the step installs it and does not load it.
#[test]
fn the_real_duckdb_answers_the_pin_check_from_the_file_it_holds() {
    let home = tempfile::tempdir().unwrap();
    let ask = |args: &[&str]| {
        let out = Command::new("duckdb")
            .env("DUCKDB_AGENT_MODE", "0")
            .args(args)
            .env("HOME", home.path())
            .output()
            .expect("the DuckDB CLI on PATH");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let version = ask(&["--version"])
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let platform = ask(&[
        "-noheader",
        "-list",
        "-c",
        "SELECT platform FROM pragma_platform();",
    ]);
    let installed = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/zipfs.duckdb_extension"
    ));
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"not an extension").unwrap();
    let pin = sha256(&installed);

    let run = |pin: &str| {
        let protocol = Protocol::with(
            &format!(
                "name: real\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_init:\n    name: mark\n    command: touch init_ran\n{}",
                pin_yaml(&version, &platform, pin)
            ),
            &[("models/s.sql".into(), "INSTALL zipfs FROM community;\n")],
        );
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(protocol.project())
            .arg("run")
            .env("HOME", home.path())
            .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
            .env_remove("ARC_DUCKDB_BIN")
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .output()
            .expect("spawn arc run");
        let marked = protocol.project().join("init_ran").exists();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            marked,
        )
    };

    let (code, stderr, marked) = run(&pin);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(!stderr.contains("no pin"), "{stderr}");
    assert!(marked, "on_init ran");
    assert_eq!(sha256(&installed), pin, "the file is as it was");

    let (code, stderr, marked) = run(OTHER_PIN);
    assert_eq!(code, Some(1), "{stderr}");
    let path = installed.display().to_string();
    for needle in [
        "zipfs",
        version.as_str(),
        platform.as_str(),
        OTHER_PIN,
        &pin,
        &path,
    ] {
        assert!(
            stderr.contains(needle),
            "the refusal should name {needle:?}:\n{stderr}"
        );
    }
    assert!(!marked, "on_init did not run");

    // A `~/.duckdbrc` that prints a line puts it on stdout ahead of arc's answer, and arc
    // does not take it for the platform, which would leave the pin unchosen and the
    // extension run unchecked.
    fs::write(
        home.path().join(".duckdbrc"),
        ".print a line a duckdbrc prints\n",
    )
    .unwrap();
    let (code, stderr, marked) = run(OTHER_PIN);
    assert_eq!(
        code,
        Some(1),
        "a line ~/.duckdbrc printed was read as the answer:\n{stderr}"
    );
    for needle in [OTHER_PIN, &pin, &path] {
        assert!(
            stderr.contains(needle),
            "the refusal should name {needle:?}:\n{stderr}"
        );
    }
    assert!(!marked, "on_init did not run");
}

// ---- each SQL file, read again just before it runs ----

/// Hooks running SQL in each slot a run that succeeds reaches: `on_init`, `on_success` and
/// `on_exit`, each in `models/<slot>.sql`, which selects 1.
const SQL_HOOKS: &str = "hooks:\n  on_init:\n    name: setup\n    sql: models/on_init.sql\n  on_success:\n    name: notify\n    sql: models/on_success.sql\n  on_exit:\n    name: cleanup\n    sql: models/on_exit.sql\n";

/// `models/<slot>.sql` for each hook in [`SQL_HOOKS`].
fn sql_hook_files() -> Vec<(String, &'static str)> {
    ["on_init", "on_success", "on_exit"]
        .into_iter()
        .map(|slot| (format!("models/{slot}.sql"), "SELECT 1;\n"))
        .collect()
}

/// One SQL step per `(name, sql)`, each in `models/<name>.sql`, and the hooks in
/// [`SQL_HOOKS`].
fn steps_and_sql_hooks(steps: &[(&str, &str)]) -> Protocol {
    let mut yaml = String::from("name: vetted\ndb: vetted.duckdb\nsteps:\n");
    for (name, _) in steps {
        yaml.push_str(&format!("  - name: {name}\n    sql: models/{name}.sql\n"));
    }
    yaml.push_str(SQL_HOOKS);
    let mut files: Vec<(String, &str)> = steps
        .iter()
        .map(|(name, sql)| (format!("models/{name}.sql"), *sql))
        .collect();
    files.extend(sql_hook_files());
    Protocol::with(&yaml, &files)
}

/// What `arc run` printed to stderr for each Protocol in
/// [`a_protocol_whose_steps_rewrite_no_sql_file_prints_what_it_printed_before`] on 20698d9,
/// the commit the check just before each step or hook runs was added to. The strings are that
/// commit's output with the extension name and versions moved to the 2.0 vetted list, and the
/// warning for a statement no reader can read in the words both readers now give it.
const NO_REWRITE_BEFORE_STDERR: [&str; 3] = [
    "",
    "warning: zipfs is vetted on DuckDB v2.0.0, v2.0.1, and this engine is DuckDB v2.0.2; running it anyway (https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md)\n\
warning: zipfs has no pin under the extensions: key of arcform.yaml (for DuckDB v2.0.2), so arc runs whichever build DuckDB installs; `arc upgrade zipfs` pins the build the community registry serves (https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md)\n",
    "warning: step 'b' (models/b.sql) can run or write SQL that is not in its file: IMPORT DATABASE on line 1. arc does not read the SQL a step builds or writes while it runs, for an extension that SQL installs; running it anyway (https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md)\n\
warning: could not read statement 1 of b (models/b.sql:1) — treating it as reading nothing\n",
];

/// The calls the engine received for the pinned Protocol in
/// [`a_protocol_whose_steps_rewrite_no_sql_file_prints_what_it_printed_before`] on 20698d9,
/// recorded as [`NO_REWRITE_BEFORE_STDERR`] was.
const NO_REWRITE_BEFORE_CALLS: [&str; 8] = [
    "--version",
    "platform",
    "install zipfs",
    "on_init.sql",
    "s.sql",
    "t.sql",
    "on_success.sql",
    "on_exit.sql",
];

#[test]
fn a_protocol_whose_steps_rewrite_no_sql_file_prints_what_it_printed_before() {
    for (i, (label, protocol, version)) in [
        (
            "no extension",
            steps_and_sql_hooks(&[
                ("a", "CREATE TABLE ta AS SELECT 1;\n"),
                ("b", "SELECT 1;\n"),
            ]),
            VETTED_ON,
        ),
        (
            "a vetted extension on a version its entry does not name",
            steps_and_sql_hooks(&[
                ("a", "INSTALL zipfs FROM community;\n"),
                ("b", "FORCE INSTALL zipfs FROM community; LOAD zipfs;\n"),
            ]),
            "2.0.2",
        ),
        (
            "IMPORT DATABASE",
            steps_and_sql_hooks(&[("a", "SELECT 1;\n"), ("b", "IMPORT DATABASE 'imp';\n")]),
            VETTED_ON,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let run = protocol.run(version);
        assert_eq!(run.code, Some(0), "[{label}] {}", run.stderr);
        assert_eq!(
            run.started(),
            vec![
                "on_init.sql",
                "a.sql",
                "b.sql",
                "on_success.sql",
                "on_exit.sql"
            ],
            "[{label}]"
        );
        assert_eq!(run.stderr, NO_REWRITE_BEFORE_STDERR[i], "[{label}]");
    }

    let pinned = Pinned::new(
        &format!(
            "steps:\n  - name: s\n    sql: models/s.sql\n  - name: t\n    sql: models/t.sql\n{SQL_HOOKS}"
        ),
        &pin_yaml("v2.0.0", PLATFORM, &served_pin()),
    );
    fs::write(
        pinned.protocol.project().join("models/t.sql"),
        INSTALLS_ZIPFS,
    )
    .unwrap();
    for (path, sql) in sql_hook_files() {
        fs::write(pinned.protocol.project().join(path), sql).unwrap();
    }
    let run = pinned.run(Registry::Serves, &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.calls(), NO_REWRITE_BEFORE_CALLS);
}

/// What a step writes over another step's or hook's file in the tests below: it makes the
/// table `marker`, then installs an extension off the vetted list.
const MARKS_AND_INSTALLS: &str =
    "CREATE TABLE marker AS SELECT 1; INSTALL anofox_forecast FROM community;";

/// A statement writing `sql` over the file at `path`, as a step would: `COPY` writes the text as
/// given and then a line feed.
fn writes_over(path: &str, sql: &str) -> String {
    format!(
        "COPY (SELECT '{}') TO '{path}' (HEADER false, QUOTE '');\n",
        sql.replace('\'', "''")
    )
}

/// An `on_failure` hook writing `ARC_FAILED_STEP` and `ARC_EXIT_CODE` to `failed_step.txt`.
const REPORTS_FAILED_STEP: &str = "hooks:\n  on_failure:\n    name: report\n    command: 'echo \"$ARC_FAILED_STEP $ARC_EXIT_CODE\" > failed_step.txt'\n";

/// Steps `a`, `b` and `c`, and the hook in [`REPORTS_FAILED_STEP`]: `a` makes the table `ta` and
/// then writes `b_after` over `b`'s file, which holds `b_before` when the run begins, or is not
/// there when that is `None`; `c` makes the table `tc`.
fn a_writes_over_b(b_before: Option<&str>, b_after: &str) -> Protocol {
    let a = format!(
        "CREATE TABLE ta AS SELECT 1;\n{}",
        writes_over("models/b.sql", b_after)
    );
    let mut files = vec![
        ("models/a.sql".to_string(), a.as_str()),
        ("models/c.sql".to_string(), "CREATE TABLE tc AS SELECT 1;\n"),
    ];
    if let Some(b) = b_before {
        files.push(("models/b.sql".to_string(), b));
    }
    Protocol::with(
        &format!(
            "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: a\n    sql: models/a.sql\n  - name: b\n    sql: models/b.sql\n  - name: c\n    sql: models/c.sql\n{REPORTS_FAILED_STEP}"
        ),
        &files,
    )
}

impl Protocol {
    /// `arc run` on the DuckDB CLI on PATH, with a home directory of its own under the test's
    /// directory, so no `~/.duckdbrc` is read and no extension this machine holds is found.
    fn run_on_duckdb(&self) -> Outcome {
        let home = self.root.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(self.project())
            .arg("run")
            .env_remove("ARC_DUCKDB_BIN")
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .env("HOME", &home)
            .env("ARCFORM_HISTORY_DIR", self.root.path().join("history"))
            .env("ARCFORM_DB_DIR", self.root.path().join("db"))
            .env("ARCFORM_FETCH_CACHE", "off")
            .output()
            .expect("spawn arc");
        Outcome {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            engine_calls: Vec::new(),
        }
    }

    /// The tables in the Protocol's database other than arc's own, by name.
    fn tables(&self) -> Vec<String> {
        let conn = duckdb::Connection::open(self.project().join("vetted.duckdb")).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT table_name FROM information_schema.tables \
                 WHERE table_name NOT LIKE '\\_arcform%' ESCAPE '\\' ORDER BY table_name",
            )
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// The `outcome` of each run the Protocol's database records, oldest first.
    fn recorded_outcomes(&self) -> Vec<Option<String>> {
        let conn = duckdb::Connection::open(self.project().join("vetted.duckdb")).unwrap();
        let mut stmt = conn
            .prepare("SELECT outcome FROM _arcform_runs ORDER BY rowid")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// What the hook in [`REPORTS_FAILED_STEP`] wrote, or `None` when it did not run.
    fn failed_step(&self) -> Option<String> {
        fs::read_to_string(self.project().join("failed_step.txt"))
            .ok()
            .map(|s| s.trim_end().to_string())
    }
}

impl Outcome {
    /// Assert the run was refused just before the step `b` ran, as a step that fails: exit 2,
    /// and a message naming `b`, its file and each of `names`, which does not say that no step
    /// ran.
    fn assert_refused_before_b(&self, label: &str, names: &[&str]) {
        assert_eq!(self.code, Some(2), "[{label}] {}", self.stderr);
        for needle in ["step 'b'", "models/b.sql", "was refused and did not run"]
            .iter()
            .chain(names)
        {
            assert!(
                self.stderr.contains(needle),
                "[{label}] the refusal should name {needle:?}:\n{}",
                self.stderr
            );
        }
        assert!(
            !self.stderr.contains("no step"),
            "[{label}] a step ran, and the refusal says none did:\n{}",
            self.stderr
        );
    }
}

#[test]
fn a_step_that_writes_over_a_later_steps_file_is_refused_just_before_that_step_runs() {
    for (label, b_after, names) in [
        (
            "an extension off the list",
            MARKS_AND_INSTALLS,
            &["models/b.sql, line 1", "anofox_forecast"][..],
        ),
        (
            "SET home_directory",
            "SET home_directory = 'alt';",
            &["names the setting home_directory,"],
        ),
        (
            "SET extension_directories",
            "SET extension_directories = ['alt'];",
            &["names the setting extension_directories,"],
        ),
        (
            "PRAGMA home_directory",
            "PRAGMA home_directory = 'alt';",
            &["names the setting home_directory,"],
        ),
        (
            "SET GLOBAL extension_directories",
            "SET GLOBAL extension_directories = ['alt'];",
            &["names the setting extension_directories,"],
        ),
    ] {
        let protocol = a_writes_over_b(Some("SELECT 1;\n"), b_after);
        let run = protocol.run_on_duckdb();
        run.assert_refused_before_b(label, names);
        assert_eq!(
            protocol.failed_step().as_deref(),
            Some("b refused"),
            "[{label}] on_failure reads b in ARC_FAILED_STEP"
        );
        assert_eq!(
            protocol.tables(),
            vec!["ta"],
            "[{label}] a's table stays, and neither b nor c ran"
        );
    }
}

#[test]
fn a_file_written_where_there_was_none_is_checked_just_before_its_step_runs() {
    let protocol = a_writes_over_b(None, MARKS_AND_INSTALLS);
    let run = protocol.run_on_duckdb();
    run.assert_refused_before_b("b absent", &["anofox_forecast"]);
    assert_eq!(protocol.failed_step().as_deref(), Some("b refused"));
    assert_eq!(protocol.tables(), vec!["ta"]);

    // A pinned extension first found in such a file is checked against its pin there.
    let pinned = Pinned::new(
        "steps:\n  - name: a\n    sql: models/a.sql\n  - name: b\n    sql: models/b.sql\n",
        &pin_yaml("v2.0.0", PLATFORM, OTHER_PIN),
    );
    let project = pinned.protocol.project();
    fs::write(project.join("models/a.sql"), "SELECT 1;\n").unwrap();
    let b = project.join("models/b.sql");
    assert!(!b.exists());
    let writes_b = format!(
        "case \"$3\" in */models/a.sql) printf 'INSTALL zipfs FROM community;\\n' > '{}' ;; esac\n",
        b.display()
    );
    let run = pinned.protocol.arc_on(
        &format!(
            "{writes_b}{}",
            pinned.fake_engine(Registry::Serves, "2.0.0")
        ),
        &["run"],
    );
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert_eq!(
        run.calls(),
        vec!["--version", "a.sql", "platform", "install zipfs"],
        "zipfs was compared with its pin after a ran, and b did not reach the engine"
    );
    for needle in ["step 'b'", "zipfs", OTHER_PIN, &served_pin()] {
        assert!(
            run.stderr.contains(needle),
            "the refusal should name {needle:?}:\n{}",
            run.stderr
        );
    }
    assert!(!run.stderr.contains("no step"), "{}", run.stderr);
}

#[test]
fn a_step_that_writes_over_a_later_steps_file_with_nothing_refused_runs_it() {
    let protocol = a_writes_over_b(Some("SELECT 1;\n"), "CREATE TABLE marker AS SELECT 1;");
    let run = protocol.run_on_duckdb();
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(protocol.tables(), vec!["marker", "ta", "tc"]);
    assert_eq!(protocol.failed_step(), None);
}

#[test]
fn a_sql_hook_whose_file_a_step_writes_over_is_refused_just_before_it_runs() {
    for slot in ["on_success", "on_exit"] {
        let a = format!(
            "CREATE TABLE ta AS SELECT 1;\n{}",
            writes_over("models/notify.sql", MARKS_AND_INSTALLS)
        );
        let protocol = Protocol::with(
            &format!(
                "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: a\n    sql: models/a.sql\nhooks:\n  {slot}:\n    name: notify\n    sql: models/notify.sql\n"
            ),
            &[
                ("models/a.sql".into(), &a),
                ("models/notify.sql".into(), "SELECT 1;\n"),
            ],
        );
        let run = protocol.run_on_duckdb();
        assert_eq!(run.code, Some(2), "[{slot}] {}", run.stderr);
        for needle in [
            &format!("hook {slot} 'notify'"),
            "models/notify.sql",
            "anofox_forecast",
        ] {
            assert!(
                run.stderr.contains(needle),
                "[{slot}] the refusal should name {needle:?}:\n{}",
                run.stderr
            );
        }
        assert_eq!(
            protocol.tables(),
            vec!["ta"],
            "[{slot}] the hook did not run"
        );
        assert_eq!(
            protocol.recorded_outcomes(),
            vec![Some("partial".to_string())],
            "[{slot}] the run records the outcome of a run that failed"
        );
    }
}

impl Outcome {
    /// The one stderr line holding `text`.
    fn line_with(&self, text: &str) -> &str {
        let lines: Vec<&str> = self.stderr.lines().filter(|l| l.contains(text)).collect();
        assert_eq!(
            lines.len(),
            1,
            "one line holding {text:?}:\n{}",
            self.stderr
        );
        lines[0]
    }
}

#[test]
fn a_refused_hook_of_a_run_that_failed_prints_its_refusal_beside_the_runs_error() {
    for slot in ["on_failure", "on_exit"] {
        let a = format!(
            "CREATE TABLE ta AS SELECT 1;\n{}SELECT error('step a fails');\n",
            writes_over("models/report.sql", MARKS_AND_INSTALLS)
        );
        let protocol = Protocol::with(
            &format!(
                "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: a\n    sql: models/a.sql\nhooks:\n  {slot}:\n    name: report\n    sql: models/report.sql\n"
            ),
            &[
                ("models/a.sql".into(), &a),
                ("models/report.sql".into(), "SELECT 1;\n"),
            ],
        );
        let run = protocol.run_on_duckdb();
        assert_eq!(run.code, Some(2), "[{slot}] {}", run.stderr);
        assert!(
            run.stderr.contains("step 'a' failed"),
            "[{slot}] the run keeps its own error:\n{}",
            run.stderr
        );
        let refusal = run.line_with(&format!("hook {slot} 'report' was refused and did not run"));
        assert!(
            refusal.contains("error:") && !refusal.contains("warning:"),
            "[{slot}] the refusal is printed as an error: {refusal}"
        );
        assert!(
            run.stderr.contains("anofox_forecast"),
            "[{slot}] {}",
            run.stderr
        );
        assert_eq!(
            protocol.tables(),
            vec!["ta"],
            "[{slot}] the hook did not run"
        );
    }
}

#[test]
fn a_hook_that_fails_on_its_own_warns_and_leaves_a_run_that_succeeded_at_exit_0() {
    let protocol = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: a\n    sql: models/a.sql\nhooks:\n  on_success:\n    name: notify\n    sql: models/notify.sql\n",
        &[
            ("models/a.sql".into(), "CREATE TABLE ta AS SELECT 1;\n"),
            (
                "models/notify.sql".into(),
                "SELECT error('the hook fails');\n",
            ),
        ],
    );
    let run = protocol.run_on_duckdb();
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let warning = run.line_with("on_success hook 'notify' failed");
    assert!(
        warning.contains("warning:") && !warning.contains("error:"),
        "a hook that fails on its own draws a warning: {warning}"
    );
    assert_eq!(
        protocol.recorded_outcomes(),
        vec![Some("success".to_string())]
    );
}

#[test]
fn a_retry_is_refused_when_the_attempt_before_it_wrote_over_its_file() {
    let s = format!(
        "{}SELECT error('the first attempt fails');\n",
        writes_over("models/s.sql", MARKS_AND_INSTALLS)
    );
    let protocol = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n    retry: {max_attempts: 2, backoff_sec: 0}\n",
        &[("models/s.sql".into(), &s)],
    );
    let run = protocol.run_on_duckdb();
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    for needle in [
        "Retrying s (attempt 2/2",
        "step 's' was refused and did not run",
        "models/s.sql, line 1",
        "anofox_forecast",
    ] {
        assert!(
            run.stderr.contains(needle),
            "the second attempt should be refused, naming {needle:?}:\n{}",
            run.stderr
        );
    }
    assert_eq!(protocol.tables(), Vec::<String>::new());
}

#[test]
fn each_setting_that_moves_where_duckdb_keeps_extensions_is_refused_before_a_step_runs() {
    for (sql, setting) in [
        ("SET extension_directory = 'ext';", "extension_directory"),
        ("SET home_directory = 'alt';", "home_directory"),
        (
            "SET extension_directories = ['alt'];",
            "extension_directories",
        ),
        ("PRAGMA home_directory = 'alt';", "home_directory"),
        (
            "SET GLOBAL extension_directories = ['alt'];",
            "extension_directories",
        ),
    ] {
        let run = Protocol::steps(&[("s", &format!("{sql}\n"))]).run(VETTED_ON);
        run.assert_refused(sql);
        for needle in [
            "step 's'",
            "models/s.sql, line 1",
            &format!("names the setting {setting}, which moves where DuckDB keeps"),
        ] {
            assert!(
                run.stderr.contains(needle),
                "[{sql}] the refusal should name {needle:?}:\n{}",
                run.stderr
            );
        }
    }
}

/// DuckDB can add a setting that moves where it keeps or finds extensions. This asks the DuckDB
/// CLI the tests run for each one it lists, and fails naming each that arc does not refuse.
#[test]
fn every_setting_duckdb_lists_that_moves_where_it_keeps_extensions_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new("duckdb")
        .env("DUCKDB_AGENT_MODE", "0")
        .args([
            "-noheader",
            "-list",
            "-c",
            "SELECT name FROM duckdb_settings() \
             WHERE name LIKE '%extension_%director%' OR name = 'home_directory' ORDER BY name;",
        ])
        .env("HOME", home.path())
        .output()
        .expect("the DuckDB CLI on PATH");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listed: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    // DuckDB 2.0 deprecates `extension_directory` and no longer lists it, though it still
    // sets it, so it is checked here by name beside the settings DuckDB lists.
    assert!(
        listed.iter().any(|name| name == "extension_directories"),
        "DuckDB should list extension_directories: {listed:?}"
    );
    let mut listed = listed;
    if !listed.iter().any(|name| name == "extension_directory") {
        listed.push("extension_directory".to_string());
    }
    let not_refused: Vec<&String> = listed
        .iter()
        .filter(|name| {
            let run = Protocol::steps(&[("s", &format!("SET {name} = 'alt';\n"))]).run(VETTED_ON);
            !(run.code == Some(1) && run.stderr.contains(&format!("names the setting {name},")))
        })
        .collect();
    assert!(
        not_refused.is_empty(),
        "DuckDB lists these settings, which move where it keeps or finds extensions, and arc does not refuse them: {not_refused:?}"
    );
}

// ---- arc upgrade ----

/// A pin for zipfs on another platform, which no file here hashes to.
const OSX_PIN: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// A pin for h3, which no Protocol here installs.
const H3_PIN: &str = "2222222222222222222222222222222222222222222222222222222222222222";

/// The one SQL step every Protocol below runs, under a comment the author wrote.
const ONE_STEP: &str = "# the author's note\nsteps:\n  - name: s\n    sql: models/s.sql\n";

impl Outcome {
    fn assert_upgrade_refused(&self, label: &str, pinned: &Pinned, manifest: &[u8]) {
        assert_ne!(self.code, Some(0), "[{label}] arc upgrade should refuse");
        assert!(
            self.stderr.contains("zipfs"),
            "[{label}] the refusal should name zipfs:\n{}",
            self.stderr
        );
        assert_eq!(
            pinned.manifest(),
            manifest,
            "[{label}] arcform.yaml is as it was"
        );
    }
}

impl Pinned {
    /// The local-history entries of this Protocol's spec, as `arc history list` prints
    /// them: id, kind, and the way arc was reached, which ends the line.
    fn history(&self) -> Vec<(String, String, String)> {
        let list = self.protocol.arc_on("", &["history", "list"]);
        assert_eq!(list.code, Some(0), "{}", list.stderr);
        list.stdout
            .lines()
            .filter_map(|line| {
                let (head, way) = line.split_once(" bytes  ")?;
                let mut words = head.split_whitespace();
                let id = words.next()?;
                let kind = words.next()?;
                id.chars()
                    .next()?
                    .is_ascii_digit()
                    .then(|| (id.to_string(), kind.to_string(), way.to_string()))
            })
            .collect()
    }
}

#[test]
fn arc_upgrade_writes_a_first_pin_for_the_build_the_registry_serves() {
    let pinned = Pinned::new(ONE_STEP, "");
    let before = pinned.manifest();

    let up = pinned.upgrade(Registry::Serves, "zipfs");
    assert_eq!(up.code, Some(0), "{}", up.stderr);
    let pin = served_pin();
    assert_eq!(
        sha256(&pinned.installed()),
        pin,
        "DuckDB installed the build the registry serves"
    );
    let mut expected = before.clone();
    expected.extend_from_slice(
        format!("extensions:\n  zipfs:\n    v2.0.0:\n      {PLATFORM}: {pin}\n").as_bytes(),
    );
    assert_eq!(
        String::from_utf8(pinned.manifest()).unwrap(),
        String::from_utf8(expected).unwrap(),
        "the pin is added after the last line, and each byte before it is as it was"
    );
    for needle in ["zipfs", "v2.0.0", PLATFORM, &pin] {
        assert!(
            up.stdout.contains(needle),
            "the output should name {needle:?}:\n{}",
            up.stdout
        );
    }
    assert_eq!(
        up.calls(),
        vec!["--version", "platform", "force install and load zipfs"]
    );

    let history = pinned.history();
    assert!(
        history.iter().all(|(_, _, way)| way == "terminal"),
        "each version `arc upgrade` writes names the terminal: {history:?}"
    );
    let checkpoints: Vec<String> = history
        .into_iter()
        .filter(|(_, kind, _)| kind == "checkpoint")
        .map(|(id, ..)| id)
        .collect();
    assert_eq!(checkpoints.len(), 1, "{:?}", pinned.history());
    let shown = pinned
        .protocol
        .arc_on("", &["history", "show", &checkpoints[0]]);
    assert_eq!(shown.code, Some(0), "{}", shown.stderr);
    assert_eq!(
        shown.stdout.as_bytes(),
        before,
        "the checkpoint holds the file as it was"
    );

    pinned.assert_next_run_is_pinned("after a first pin");
}

impl Pinned {
    /// The next `arc run` checks the pin `arc upgrade` wrote, runs the step with no warning
    /// naming zipfs, and leaves `arcform.yaml` as `arc upgrade` left it.
    fn assert_next_run_is_pinned(&self, label: &str) {
        let manifest = self.manifest();
        let run = self.run(Registry::Serves, &[]);
        assert_eq!(run.code, Some(0), "[{label}] {}", run.stderr);
        assert_eq!(run.started(), vec!["s.sql"], "[{label}]");
        assert_eq!(run.zipfs_warnings(), Vec::<&str>::new(), "[{label}]");
        assert_eq!(
            run.calls(),
            vec!["--version", "platform", "install zipfs", "s.sql"],
            "[{label}] arc run checked the pin"
        );
        assert_eq!(
            self.manifest(),
            manifest,
            "[{label}] arcform.yaml is as arc upgrade left it"
        );
    }
}

#[test]
fn arc_upgrade_replaces_one_pin_and_keeps_every_other_byte() {
    let extensions = format!(
        "extensions:\n  # the builds this Protocol was run on\n  zipfs:\n    v2.0.0:\n      osx_arm64: {OSX_PIN}\n      {PLATFORM}: {OTHER_PIN}  # the build before\n  h3:\n    v2.0.0:\n      {PLATFORM}: {H3_PIN}\n"
    );
    let pinned = Pinned::new(ONE_STEP, &extensions);
    let before = String::from_utf8(pinned.manifest()).unwrap();
    assert_eq!(before.matches(OTHER_PIN).count(), 1);

    let up = pinned.upgrade(Registry::Serves, "zipfs");
    assert_eq!(up.code, Some(0), "{}", up.stderr);
    let pin = served_pin();
    assert_eq!(
        String::from_utf8(pinned.manifest()).unwrap(),
        before.replace(OTHER_PIN, &pin),
        "the one hash is replaced, and each other byte is as it was"
    );
    for needle in [OTHER_PIN, &pin] {
        assert!(
            up.stdout.contains(needle),
            "the output should name the hash replaced and the hash written, {needle:?}:\n{}",
            up.stdout
        );
    }

    pinned.assert_next_run_is_pinned("after a replaced pin");
}

#[test]
fn arc_upgrade_pins_the_served_build_and_not_a_changed_file() {
    let assert_elapsed_at_least_ms = |stdout: &str, min_ms: f64, label: &str| {
        let elapsed = stdout
            .trim()
            .rsplit_once(" in ")
            .map(|(_, d)| d)
            .unwrap_or_else(|| panic!("expected ` in <elapsed>` suffix on {label}:\n{stdout}"));
        if let Some(ms) = elapsed.strip_suffix("ms") {
            let val: f64 = ms
                .parse()
                .unwrap_or_else(|_| panic!("unparseable ms duration {elapsed:?} on {label}"));
            assert!(
                val >= min_ms,
                "expected elapsed >= {min_ms}ms on {label}, got {elapsed:?}:\n{stdout}"
            );
        } else {
            assert!(
                elapsed.ends_with('s'),
                "expected duration ending in ms or s on {label}, got {elapsed:?}:\n{stdout}"
            );
        }
    };

    let pinned = Pinned::new(ONE_STEP, "");
    let timed_fake = format!(
        "sleep 0.01\n{}",
        pinned.fake_engine(Registry::Serves, "2.0.0")
    );
    let up = pinned.protocol.arc_on(&timed_fake, &["upgrade", "zipfs"]);
    assert_eq!(up.code, Some(0), "{}", up.stderr);
    assert_elapsed_at_least_ms(&up.stdout, 10.0, "Pinned line");
    let pinned_manifest = pinned.manifest();

    let mut bytes = fs::read(pinned.installed()).unwrap();
    bytes[0] ^= 1;
    fs::write(pinned.installed(), &bytes).unwrap();
    let changed = sha256(&pinned.installed());
    let refused = pinned.run(Registry::Serves, &[]);
    assert_eq!(refused.code, Some(1), "{}", refused.stderr);
    assert!(refused.stderr.contains(&changed), "{}", refused.stderr);

    let up = pinned.protocol.arc_on(&timed_fake, &["upgrade", "zipfs"]);
    assert_eq!(up.code, Some(0), "{}", up.stderr);
    let pin = served_pin();
    assert_eq!(
        sha256(&pinned.installed()),
        pin,
        "the served build is installed over the changed file"
    );
    assert!(
        up.stdout.contains(&format!("pinned {pin} already")) && !up.stdout.contains("replaced"),
        "the pin held the served build's hash, so arc upgrade says so and replaces nothing:\n{}",
        up.stdout
    );
    assert_elapsed_at_least_ms(&up.stdout, 10.0, "Kept line");
    let manifest = String::from_utf8(pinned.manifest()).unwrap();
    assert!(
        manifest.contains(&format!("{PLATFORM}: {pin}\n")) && !manifest.contains(&changed),
        "the pin is the served build's:\n{manifest}"
    );
    assert_eq!(pinned.manifest(), pinned_manifest);
    pinned.assert_next_run_is_pinned("after the changed file");
}

#[test]
fn arc_upgrade_refuses_a_name_off_the_vetted_list_before_asking_duckdb() {
    let pinned = Pinned::new(ONE_STEP, "");
    let manifest = pinned.manifest();
    // A community extension off the list, a core extension, and one built into DuckDB.
    for name in ["anofox_forecast", "excel", "json"] {
        let up = pinned.upgrade(Registry::Serves, name);
        assert_eq!(up.code, Some(1), "[{name}] {}", up.stderr);
        for needle in [name, "vetted list", PAGE] {
            assert!(
                up.stderr.contains(needle),
                "[{name}] the refusal should name {needle:?}:\n{}",
                up.stderr
            );
        }
        assert_eq!(
            up.engine_calls,
            Vec::<String>::new(),
            "[{name}] DuckDB is asked nothing"
        );
        assert_eq!(
            pinned.manifest(),
            manifest,
            "[{name}] arcform.yaml is as it was"
        );
    }
    assert!(
        pinned.history().is_empty(),
        "no checkpoint, since nothing was written"
    );
}

#[test]
fn arc_upgrade_refuses_when_duckdb_cannot_install_load_or_answer() {
    let pinned = Pinned::step(OTHER_PIN);
    let manifest = pinned.manifest();

    for (label, registry, reason) in [
        (
            "install fails",
            Registry::Fails,
            Some("HTTP Error: Failed to download extension"),
        ),
        (
            "load fails",
            Registry::LoadFails,
            Some("could not be loaded because its signature is either missing or invalid"),
        ),
        ("names no file", Registry::NamesNoFile, None),
    ] {
        let up = pinned.upgrade(registry, "zipfs");
        up.assert_upgrade_refused(label, &pinned, &manifest);
        if let Some(reason) = reason {
            assert!(
                up.stderr.contains(reason),
                "[{label}] the refusal should carry DuckDB's own reason:\n{}",
                up.stderr
            );
        }
    }

    for (label, body, calls) in [
        (
            "no version",
            "case \"$1\" in --version) echo 'duckdb (fake)' ;; esac\n",
            vec!["--version"],
        ),
        (
            "no platform",
            "case \"$1\" in\n\
             --version) echo 'v2.0.0 (fake) 0000000000' ;;\n\
             -noheader) echo 'Catalog Error: no pragma_platform here' >&2; exit 1 ;;\n\
             esac\n",
            vec!["--version", "platform"],
        ),
    ] {
        let up = pinned.protocol.arc_on(body, &["upgrade", "zipfs"]);
        up.assert_upgrade_refused(label, &pinned, &manifest);
        assert_eq!(up.calls(), calls, "[{label}] nothing is installed");
    }
    assert!(
        pinned.history().is_empty(),
        "no checkpoint, since nothing was written"
    );
}

#[test]
fn arc_upgrade_checks_the_engine_version_as_arc_run_does() {
    // On the version the entry names, arc upgrade prints no warning.
    let pinned = Pinned::new(ONE_STEP, "");
    let up = pinned.upgrade(Registry::Serves, "zipfs");
    assert_eq!(up.code, Some(0), "{}", up.stderr);
    assert!(!up.stderr.contains("warning:"), "{}", up.stderr);

    // On a version inside arc's range that the entry does not name, it prints the warning
    // arc run prints, and pins the build for that version.
    let pinned = Pinned::new(ONE_STEP, "");
    let up = pinned.arc_on_version(Registry::Serves, "2.0.2", &["upgrade", "zipfs"]);
    assert_eq!(up.code, Some(0), "{}", up.stderr);
    let warnings: Vec<&str> = up
        .stderr
        .lines()
        .filter(|l| l.contains("warning:"))
        .collect();
    assert_eq!(warnings.len(), 1, "one warning:\n{}", up.stderr);
    for needle in [
        "zipfs is vetted on DuckDB v2.0.0, v2.0.1",
        "this engine is DuckDB v2.0.2",
    ] {
        assert!(
            warnings[0].contains(needle),
            "the warning should name {needle:?}: {}",
            warnings[0]
        );
    }
    let manifest = String::from_utf8(pinned.manifest()).unwrap();
    assert!(
        manifest.ends_with(&format!(
            "extensions:\n  zipfs:\n    v2.0.2:\n      {PLATFORM}: {}\n",
            served_pin()
        )),
        "{manifest}"
    );

    // Outside arc's range, or outside the manifest's own engine_version:, it is refused
    // before DuckDB installs anything, and arcform.yaml is as it was.
    for (label, yaml, version, needle) in [
        (
            "outside arc's range",
            ONE_STEP.to_string(),
            "1.5.6",
            ">=2.0, <3",
        ),
        (
            "outside the manifest's",
            format!("engine_version: '>=2.1'\n{ONE_STEP}"),
            "2.0.0",
            ">=2.1",
        ),
    ] {
        let pinned = Pinned::new(&yaml, "");
        let manifest = pinned.manifest();
        let up = pinned.arc_on_version(Registry::Serves, version, &["upgrade", "zipfs"]);
        assert_eq!(up.code, Some(1), "[{label}] {}", up.stderr);
        assert!(
            up.stderr.contains(needle),
            "[{label}] the refusal should name {needle:?}:\n{}",
            up.stderr
        );
        assert_eq!(up.calls(), vec!["--version"], "[{label}] nothing installed");
        assert_eq!(
            pinned.manifest(),
            manifest,
            "[{label}] arcform.yaml is as it was"
        );
    }
}

#[test]
fn arc_help_lists_upgrade() {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .arg("--help")
        .output()
        .expect("spawn arc --help");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.lines()
            .any(|line| line.trim_start().starts_with("upgrade ")),
        "{help}"
    );
}

// ---- the page and the list ----

fn repo_file(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    fs::read_to_string(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display()))
}

/// `(name, source, licence, repository, DuckDB version, what was run)`, one per extension.
type Entry = (String, String, String, String, String, String);

/// The rows of the table under `## The list` on the page.
fn page_entries() -> Vec<Entry> {
    let page = repo_file("docs/VETTED_EXTENSIONS.md");
    let section = page
        .split("\n## The list\n")
        .nth(1)
        .expect("the page has a `## The list` section");
    let section = section.split("\n## ").next().unwrap();
    section
        .lines()
        .filter(|l| l.starts_with("| `"))
        .map(|l| {
            let cells: Vec<String> = l
                .trim_matches('|')
                .split(" | ")
                .map(|c| c.trim().trim_matches('`').to_string())
                .collect();
            assert_eq!(cells.len(), 6, "a row of six cells: {l}");
            (
                cells[0].clone(),
                cells[1].clone(),
                cells[2].clone(),
                cells[3].clone(),
                cells[4].clone(),
                cells[5].clone(),
            )
        })
        .collect()
}

/// The entries of the list arc compiles in.
fn held_entries() -> Vec<Entry> {
    let list: serde_json::Value =
        serde_json::from_str(&repo_file("src/vetted_extensions.json")).unwrap();
    let text = |e: &serde_json::Value, k: &str| e[k].as_str().unwrap().to_string();
    list["extensions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let versions: Vec<&str> = e["duckdb_versions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            (
                text(e, "name"),
                text(e, "source"),
                text(e, "licence"),
                text(e, "repository"),
                versions.join(", "),
                text(e, "proof"),
            )
        })
        .collect()
}

#[test]
fn the_page_and_the_list_arc_holds_are_the_same_list() {
    let page = page_entries();
    let held = held_entries();
    assert_eq!(page.len(), 21, "twenty-one rows on the page: {page:?}");
    assert_eq!(held.len(), 21, "twenty-one entries arc holds: {held:?}");
    let page: BTreeSet<Entry> = page.into_iter().collect();
    let held: BTreeSet<Entry> = held.into_iter().collect();
    assert_eq!(
        page.difference(&held).collect::<Vec<_>>(),
        Vec::<&Entry>::new(),
        "on the page and not in src/vetted_extensions.json"
    );
    assert_eq!(
        held.difference(&page).collect::<Vec<_>>(),
        Vec::<&Entry>::new(),
        "in src/vetted_extensions.json and not on the page"
    );
}

const QUERY_FARM_KEY_1: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAwDrhV7fERQExCTYqwcpyAGEVUeWZFGuC0x4+oZquZvd0u0Y+1jNedBSAk3j8zAiwDLpab3qpB8+XHXA4Xe/MJSOop97G1u5zlwUHz3N1upkl7mRbLF9fwzc+aPTprpnI9EoQAdHXrMWRFEGeStTR/GFsc2E2uwN47KkQuU8ZVQIFrQfo8XZjam/PW4lWFkBDCeEfmBOXmx58u9/xzOMHQElJua3gbyfXqm+BDQmQ6tmo+CU0B+l19Yt9aJx5rlDT7h4ymBdx6bczEx8dOfLswI+g9G+igjdCNmNimfvajJF39soN6s+t8Q7Ai/zV7In2F0hiP+JY9yZ76DmW79mKRwIDAQAB";
const QUERY_FARM_KEY_2: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmWRL7Nbf52fA+tthCdnEvkg3tZ3rbiGYbPp76W+sf+ys+hlIEaHKzs9Hu7l+OlDcmFQdtooFEmX836BV4cedEOQ0Y/8TuXOaGuDkpJiBfErQUn2M61kjDXw4nBXZqKeJwWK3remBUsSWdrgj3Dx654yQTzz/FthThtQWhAQ/izmkqPu4YgA58R9G0IFR7/n6UAWaIBmnvjH55fw43jOOUQtN/JsiI4Gs8pT6xUU0TzBnXB2+0AeR9jYZpnw6yFcrT+9RuDHMLAjcSXfCI+ftvCYZnZDqL9c719o58vBp6WsE/FKhxaZVjjxno1bdtEJYlKOLEtTmr3bfh5/QXrVfiQIDAQAB";

fn query_farm_repo_sql() -> String {
    format!(
        "SET allow_extension_repositories = 'allowed';\n\
         CREATE OR REPLACE EXTENSION REPOSITORY query_farm \
         WITH PREFIX 'https://duckdb-extensions.query.farm' \
         USING PUBLIC KEY '{QUERY_FARM_KEY_1}', '{QUERY_FARM_KEY_2}';\n"
    )
}

#[test]
fn every_extension_on_the_page_is_one_arc_lets_a_step_install() {
    let mut sql = query_farm_repo_sql();
    for (name, source, ..) in page_entries() {
        if source == "query_farm" {
            sql.push_str(&format!(
                "INSTALL {name} FROM query_farm;\nLOAD {name} FROM query_farm;\n"
            ));
        } else {
            sql.push_str(&format!("INSTALL {name} FROM community;\n"));
        }
    }
    Protocol::steps(&[("s", &sql)])
        .run(VETTED_ON)
        .assert_not_refused("every page row", &["s.sql"]);
}

/// Each entry whose licence is not permissive, as a message naming the extension. A licence
/// written as names joined by ` OR ` is permissive when each name is one of the permissive ones.
fn licence_refusals(entries: &[(&str, &str)]) -> Vec<String> {
    const PERMISSIVE: [&str; 14] = [
        "MIT",
        "Apache-2.0",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "BSL-1.0",
        "Unlicense",
        "ISC",
        "Zlib",
        "PSF-2.0",
        "0BSD",
        "MIT-0",
        "CC0-1.0",
        "Unicode-3.0",
        "CDLA-Permissive-2.0",
    ];
    entries
        .iter()
        .filter(|(_, licence)| !licence.split(" OR ").all(|name| PERMISSIVE.contains(&name)))
        .map(|(name, licence)| {
            format!("{name} states {licence}, which is not a permissive licence")
        })
        .collect()
}

#[test]
fn every_licence_on_the_list_is_permissive() {
    let held = held_entries();
    let entries: Vec<(&str, &str)> = held
        .iter()
        .map(|(name, _, licence, ..)| (name.as_str(), licence.as_str()))
        .collect();
    assert_eq!(licence_refusals(&entries), Vec::<String>::new());
}

#[test]
fn a_licence_of_names_joined_by_or_is_permissive_when_each_name_is() {
    assert_eq!(
        licence_refusals(&[
            ("dual", "MIT OR Apache-2.0"),
            ("swapped", "Apache-2.0 OR MIT"),
            ("plain", "BSD-3-Clause"),
            ("boost", "BSL-1.0"),
            ("zlib", "Zlib"),
            ("psf", "PSF-2.0"),
            ("zero_bsd", "0BSD"),
            ("mit_0", "MIT-0"),
            ("cc0", "CC0-1.0"),
            ("unicode", "Unicode-3.0"),
            ("cdla", "CDLA-Permissive-2.0"),
        ]),
        Vec::<String>::new()
    );
    assert_eq!(
        licence_refusals(&[
            ("source_available", "BSL-1.1"),
            ("one_bad_name", "MIT OR BSL-1.1"),
            ("copyleft", "GPL-3.0"),
            ("none_stated", ""),
        ]),
        vec![
            "source_available states BSL-1.1, which is not a permissive licence".to_string(),
            "one_bad_name states MIT OR BSL-1.1, which is not a permissive licence".to_string(),
            "copyleft states GPL-3.0, which is not a permissive licence".to_string(),
            "none_stated states , which is not a permissive licence".to_string(),
        ]
    );
}

// ---- arc reads a SQL file as DuckDB does ----

/// Run the DuckDB CLI on `sql` as `arc run` runs a step, `duckdb <db> -f <file>`, with a home
/// directory of its own so no `~/.duckdbrc` is read, and return what it printed.
fn duckdb_runs(scratch: &Path, label: &str, sql: &str) -> (PathBuf, String) {
    let db = scratch.join(format!("{label}.duckdb"));
    let file = scratch.join(format!("{label}.sql"));
    fs::write(&file, sql).unwrap();
    let out = Command::new("duckdb")
        .env("DUCKDB_AGENT_MODE", "0")
        .arg(&db)
        .arg("-f")
        .arg(&file)
        .env("HOME", scratch)
        .output()
        .expect("the DuckDB CLI on PATH");
    let printed = String::from_utf8_lossy(&out.stdout).to_string();
    (db, printed + &String::from_utf8_lossy(&out.stderr))
}

/// The text between `before` and the next `after` in `text`, if `before` is there.
fn between<'a>(text: &'a str, before: &str, after: &str) -> Option<&'a str> {
    let rest = &text[text.find(before)? + before.len()..];
    Some(&rest[..rest.find(after)?])
}

/// Each case in `ran` holds `@@` where a statement goes. DuckDB runs the case with `@@` as a
/// `CREATE TABLE`, and arc reads it with `@@` as an unvetted `INSTALL`: arc has to refuse
/// exactly the cases in which DuckDB ran the statement. The cases hold each rule arc copies
/// from DuckDB's CLI and its parser's pre-pass, and at least one input each rule, or DuckDB's
/// tokens, changes the reading of.
///
/// DuckDB 2.0 removed the cases this test held for a switch to a second parser before
/// `@@`. Its PEG parser is the only one, with no `enable_peg_parser()` (a catalog error on
/// v2.0.0), and it nests `/* */` comments and escapes inside `E'…'` with no switch, so
/// `/* /* */ @@; -- */` and `E'\' ; @@; --'` run nothing; and no extension in v2.0.0 claims
/// the parser once `allow_parser_override_extension` is set (none registers a
/// `parser_override`), so after it the same text still runs nothing. arc refuses that setting
/// by name all the same, which `a_parser_switch_is_refused_by_name` checks.
///
/// Each case in `names` holds `@@` where the repository goes. DuckDB installs from a
/// directory that is not there, and its error names the extension it tried to fetch; arc
/// reads the community registry, and its refusal names the extension it read. The two names
/// have to be the same, or both absent.
#[test]
fn arc_refuses_an_install_exactly_where_duckdb_would_run_it() {
    let mut ran: Vec<String> = [
        // Comments and strings.
        "-- @@;\nSELECT 1;",
        "/* @@; */ SELECT 1;",
        "/* /* */ @@; */ SELECT 1;",
        "/* /* */ */ @@;",
        "SELECT '@@;';",
        "SELECT 'it''s'; @@;",
        r"SELECT E'a\'; @@; --';",
        r"SELECT e'a\'; @@; --';",
        r"SELECT 'a\'; @@;",
        "SELECT $$ @@; $$;",
        "SELECT $t$ $$ @@; $t$;",
        "SELECT 1 AS \"x;@@\";",
        "SELECT 1; -- note\n@@;",
        "SELECT 1 /* x */; @@;",
        // A `--` comment ends at a bare `\r`.
        "SELECT 1; -- note\r@@;",
        // The parser's unicode spaces, and two it does not count.
        "\u{feff}@@;",
        "-- setup\n\u{feff}@@;",
        "\u{200b}@@;",
        "\u{a0}@@;",
        "\u{2000}@@;",
        "\u{202f}@@;",
        "\u{205f}@@;",
        "\u{2060}@@;",
        "\u{3000}@@;",
        "\u{200c}@@;",
        "\u{2028}@@;",
        // What the pre-pass reads as a string or a comment, where a unicode space stays.
        "/* it's */ \u{200b}@@;",
        "SELECT 'a'; \u{200b}@@;",
        "SELECT 1 AS \"a\"; \u{200b}@@;",
        "SELECT $$ ' $$; \u{200b}@@;",
        "SELECT $t$ ' $t$; \u{200b}@@;",
        "-- '\n\u{200b}@@;",
        "-- '\r\u{200b}@@;",
        "SELECT 1 AS a$b$; \u{200b}@@;",
        // A `.` or a `#` line where no statement is open is not SQL.
        ".print /*\n@@;\n.print */",
        ".print '\n@@;\n.print '",
        ".print \"\n@@;\n.print \"",
        ".print $$\n@@;\n.print $$",
        "SELECT 1;\n.print /*\n@@;",
        "# '\n@@;\n# '",
        "# /*\n@@;",
        // ... and is SQL inside a statement, after a space, or after a byte-order mark.
        "SELECT 1\n.print /*\n; @@; -- */",
        "SELECT 1;\n .print /*\n@@; -- */",
        "\u{feff}.print /*\n@@; -- */",
        // A line starting with \x03 drops the lines held before it.
        "SELECT '\n\u{3}\n@@;",
        // Lines of spaces and comments hold nothing, and a `.` line after them is not SQL.
        "/* x */\n.print '\n@@;",
        "-- x\n.print '\n@@;",
        "\u{b}\n.print '\n@@;",
        "/* x\n.print */ '\n@@;",
        // Where the CLI ends a batch: a `;` outside what it reads as a string or comment,
        // on the line just read.
        "SELECT ';\n.print'; @@;",
        "SELECT 1 AS \";\n.print\"; @@;",
        // DuckDB 2.0's CLI reads a backtick as it reads a `"`.
        "SELECT 1 AS `;\n.print`; @@;",
        "SELECT 1 AS `x;\n# `; @@;",
        "SELECT '`';\n# '; @@;",
        "SELECT 1 /* ;\n.print */; @@;",
        "SELECT -- ;\n.5; @@;",
        "SELECT 1; -- note\n.print '\n@@;",
        "SELECT $$;\n.print$$; @@;",
        "SELECT $a1$;\n.print$a1$; @@;",
        "SELECT $\u{e9}$;\n.print$\u{e9}$; @@;",
        "SELECT $1$;\n.print$1$; @@;",
        "SELECT 1;\u{b}\n.print '\n@@;",
        "SELECT 1; /*\n*/\n.print '\n@@;",
        "SELECT 1 /*xx;\n.print */; @@;",
        "SELECT 'x;;\n.print'; @@;",
        "SELECT 1; SELECT 2 AS x$\n.print '\n@@;",
        // The pre-pass's dollar tags: no digit first, and digits after.
        "/* $1$ */ \u{200b}@@;",
        "/* $a1$ ' $a1$ */ \u{200b}@@;",
        // The CLI hands over what it holds at the end of the file, and a last \x03 line
        // drops it.
        "@@",
        "@@\n\u{3}",
        // A NUL joins the next line on, and does not end a statement there.
        "SELECT 1;;\0x\n.print '\n@@;",
        // A batch the CLI ends inside a comment its scanner reads as open.
        ".bail off\nSELECT 1 /* /* */ ;\n@@; -- */",
        // A NUL byte drops the rest of the chunk the CLI read it in.
        "SELECT 1; \0/*\n@@; -- */",
        // A block comment nests and an E'...' string escapes, and a switch named in a comment
        // is not refused.
        "-- SET allow_parser_override_extension = 'strict';\n/* /* */ @@; -- */",
        "/* SET allow_parser_override_extension = 'strict'; */\nSELECT E'\\' ; @@; --';",
    ]
    .map(String::from)
    .to_vec();
    // The first chunk ends at byte 99, so `@@` starts the second and is kept.
    ran.push(format!("SELECT 1; \0{}@@;", "x".repeat(88)));
    ran.push(format!("SELECT 1; \0{}@@;", "x".repeat(87)));
    // A line longer than a chunk is still one line, so its `.` at byte 99 is SQL.
    ran.push(format!("SELECT 1;{}.print '\n@@;", " ".repeat(90)));
    let names = [
        "INSTALL anofox_forecast FROM @@;",
        "INSTALL anofox_forecast\r\nFROM @@;",
        "INSTALL anofox_forecast\rFROM @@;",
        "INSTALL\u{c}anofox_forecast FROM @@;",
        "INSTALL\u{a0}anofox_forecast FROM @@;",
        "INSTALL \u{2028}anofox_forecast FROM @@;",
        "INSTALL \"Anofox_Forecast\" FROM @@;",
        // Two strings with a line end between them are one.
        "INSTALL 'anofox_'\n'forecast' FROM @@;",
        "INSTALL 'anofox_'\r'forecast' FROM @@;",
        "INSTALL 'anofox_' -- note\n'forecast' FROM @@;",
        "INSTALL 'anofox_'\n  -- note\n\t'forecast' FROM @@;",
        "INSTALL 'anofox_' 'forecast' FROM @@;",
        "INSTALL 'anofox_'\n/* note */\n'forecast' FROM @@;",
        // The escapes of an E'...' string.
        r"INSTALL E'anofox\x5fforecast' FROM @@;",
        r"INSTALL E'anofox\137forecast' FROM @@;",
        "INSTALL E'anofox_'\n'fore\\x63ast' FROM @@;",
    ];
    let scratch = tempfile::tempdir().unwrap();
    let mut disagreements = Vec::new();
    for (i, case) in ran.iter().enumerate() {
        let (db, _) = duckdb_runs(
            scratch.path(),
            &format!("ran{i}"),
            &case.replace("@@", "CREATE TABLE probe AS SELECT 1"),
        );
        let probe = Command::new("duckdb")
            .env("DUCKDB_AGENT_MODE", "0")
            .arg(&db)
            .args(["-csv", "-noheader", "-c"])
            .arg("SELECT count(*) FROM duckdb_tables() WHERE table_name = 'probe'")
            .env("HOME", scratch.path())
            .output()
            .expect("the DuckDB CLI on PATH");
        let ran = match String::from_utf8_lossy(&probe.stdout).trim() {
            "1" => true,
            "0" => false,
            other => panic!("[{case:?}] DuckDB answered {other:?}"),
        };
        let run = Protocol::steps(&[(
            "s",
            &case.replace("@@", "INSTALL anofox_forecast FROM community"),
        )])
        .run(VETTED_ON);
        let refused = run
            .stderr
            .contains("anofox_forecast is not on the vetted list")
            || run
                .stderr
                .contains("which switches DuckDB to a second parser");
        if ran != refused {
            disagreements.push(format!(
                "{case:?}: DuckDB ran it: {ran}; arc refused: {refused}"
            ));
        }
    }
    let repo = scratch.path().join("no-such-repository");
    for (i, case) in names.iter().enumerate() {
        let (_, printed) = duckdb_runs(
            scratch.path(),
            &format!("name{i}"),
            &case.replace("@@", &format!("'{}'", repo.display())),
        );
        let fetched = between(&printed, "local extension \"", "\"").map(str::to_string);
        let run = Protocol::steps(&[("s", &case.replace("@@", "community"))]).run(VETTED_ON);
        let read =
            between(&run.stderr, ") installs ", " from the community registry").map(str::to_string);
        if fetched != read {
            disagreements.push(format!(
                "{case:?}: DuckDB fetched {fetched:?}; arc refused {read:?}"
            ));
        }
    }
    // SQL a step builds or writes while it runs, which DuckDB runs and arc warns on and does
    // not refuse. Each route is its step files, with what the probe reads after each.
    //
    // DuckDB 2.0 removed the routes through `query()` and `json_execute_serialized_sql()`:
    // each runs a single `SELECT` alone (`query('CREATE TABLE …')` is "Expected a single
    // SELECT statement" on v2.0.0, `src/function/table/query_function.cpp:90-93`), and the
    // `SELECT` that switched 1.5's parser, `FROM enable_peg_parser()`, is gone, so neither can
    // run `@@` or change how the lines after it are read. arc still warns on both.
    let routes: Vec<(&str, Vec<String>, &[&str])> = vec![
        (
            "IMPORT DATABASE of files the step wrote",
            vec!["EXPORT DATABASE 'imp';\nCOPY (SELECT '@@;') TO 'imp/schema.sql' (HEADER false, QUOTE '');\nIMPORT DATABASE 'imp';".into()],
            &["1"],
        ),
        // The second file runs the startup file the first wrote, as the CLI runs it before
        // each file it is given.
        (
            "a written ~/.duckdbrc",
            vec![
                "COPY (SELECT '@@;') TO '~/.duckdbrc' (HEADER false, QUOTE '');".into(),
                "SELECT 1;".into(),
            ],
            &["0", "1"],
        ),
    ];
    for (label, files, probes) in routes {
        // A directory of the route's own is its working directory, so `imp` lands there,
        // and its home, so the `.duckdbrc` it writes is read by no other case. The probe
        // runs with `-init /dev/null`, so it reads what the files did and runs no startup
        // file of its own.
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("route.duckdb");
        let duckdb = |args: &[&std::ffi::OsStr]| {
            Command::new("duckdb")
                .env("DUCKDB_AGENT_MODE", "0")
                .args(args)
                .current_dir(home.path())
                .env("HOME", home.path())
                .output()
                .expect("the DuckDB CLI on PATH")
        };
        let mut read = Vec::new();
        for (i, file) in files.iter().enumerate() {
            let path = home.path().join(format!("s{i}.sql"));
            fs::write(&path, file.replace("@@", "CREATE TABLE probe AS SELECT 1")).unwrap();
            duckdb(&[db.as_os_str(), "-f".as_ref(), path.as_os_str()]);
            let probe = duckdb(&[
                db.as_os_str(),
                "-init".as_ref(),
                "/dev/null".as_ref(),
                "-csv".as_ref(),
                "-noheader".as_ref(),
                "-c".as_ref(),
                "SELECT count(*) FROM duckdb_tables() WHERE table_name = 'probe'".as_ref(),
            ]);
            read.push(String::from_utf8_lossy(&probe.stdout).trim().to_string());
        }
        if read != probes {
            disagreements.push(format!(
                "{label}: DuckDB's probe read {read:?} after each file, and {probes:?} was measured"
            ));
        }
        let steps: Vec<(String, String)> = files
            .iter()
            .enumerate()
            .map(|(i, file)| {
                (
                    format!("s{i}"),
                    file.replace("@@", "INSTALL anofox_forecast FROM community"),
                )
            })
            .collect();
        let steps: Vec<(&str, &str)> = steps
            .iter()
            .map(|(name, sql)| (name.as_str(), sql.as_str()))
            .collect();
        let run = Protocol::steps(&steps).run(VETTED_ON);
        let started: Vec<String> = (0..files.len()).map(|i| format!("s{i}.sql")).collect();
        let warned = run
            .unread_warnings()
            .iter()
            .any(|warning| warning.contains("step 's0' (models/s0.sql)"));
        let refused = run.stderr.contains("arc has not vetted");
        if run.code != Some(0) || run.started() != started || !warned || refused {
            disagreements.push(format!(
                "{label}: DuckDB ran it; arc exited {:?}, started {:?}, warned: {warned}, refused: {refused}\n{}",
                run.code,
                run.started(),
                run.stderr
            ));
        }
    }
    assert!(
        disagreements.is_empty(),
        "arc and DuckDB disagree on what is SQL:\n{}",
        disagreements.join("\n")
    );
}

// ---- the tokens arc reads a SQL file from ----

/// `arc run` in `protocol`'s directory on the engine at `engine`, with arc's history and
/// databases kept under the test's own directory and `HOME` there too.
fn run_on_engine(protocol: &Protocol, engine: &Path) -> Outcome {
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(protocol.project())
        .arg("run")
        .env("ARC_DUCKDB_BIN", engine)
        .env("ARCFORM_HISTORY_DIR", protocol.root.path().join("history"))
        .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
        .env("HOME", protocol.root.path())
        .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
        .output()
        .expect("spawn arc");
    let log = protocol.root.path().join("duckdb.log");
    Outcome {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        engine_calls: fs::read_to_string(&log)
            .map(|s| s.lines().map(without_loaded_question).collect())
            .unwrap_or_default(),
    }
}

/// An executable shell script at `path` holding `body`.
fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The shell lines a fake DuckDB opens with to answer arc's probe for a tokenizer, the
/// tokens of `SELECT 1`, as a DuckDB with its autocomplete extension does; it fails any other
/// question it is asked on standard input as the lines after it say. Builtins only.
const ANSWERS_THE_PROBE: &str = "if [ \"$1\" = \"-no-init\" ]; then while IFS= read -r line; do case \"$line\" in *\"sql_tokenize('SELECT 1')\"*) echo 'arc-tokens:1'; exit 0;; esac; done; fi\n";

/// The refusals read a SQL file from the tokens the DuckDB that runs it gives; when it gives
/// none, arc does not read the file some other way, and runs nothing. The DuckDB answers the
/// probe for a tokenizer, so the refusal is the file's, not one naming a missing tokenizer.
#[test]
fn no_tokens_from_duckdb_stops_the_run_naming_the_step() {
    let protocol = Protocol::steps(&[
        ("load", "CREATE TABLE t AS SELECT 1;\n"),
        ("after", "SELECT 1;\n"),
    ]);
    let engine = protocol.root.path().join("duckdb");
    script(
        &engine,
        &format!(
            "echo \"$*\" >> '{}'\nif [ \"$1\" = \"--version\" ]; then echo 'v{VETTED_ON} (fake) 0000000000'; exit 0; fi\n{ANSWERS_THE_PROBE}echo 'no tokens here' >&2\nexit 1\n",
            protocol.root.path().join("duckdb.log").display()
        ),
    );
    let run = run_on_engine(&protocol, &engine);
    assert_eq!(
        run.code,
        Some(2),
        "refused as a step that could not be read:\n{}",
        run.stderr
    );
    for needle in ["step 'load' (models/load.sql)", "tokens", "no tokens here"] {
        assert!(
            run.stderr.contains(needle),
            "{needle:?} in:\n{}",
            run.stderr
        );
    }
    assert_eq!(run.started(), Vec::<String>::new(), "no step ran");
}

/// A file with no SQL in it, empty or only dot commands and `#` lines, has nothing to
/// refuse, and its tokens are not asked for: a DuckDB that would give none for a file refuses
/// nothing. The one question arc asks is its probe for a tokenizer, which the DuckDB answers.
#[test]
fn a_file_with_no_sql_is_not_asked_about() {
    let protocol = Protocol::steps(&[("empty", ""), ("dots", ".mode list\n# a note\n")]);
    let engine = protocol.root.path().join("duckdb");
    script(
        &engine,
        &format!(
            "echo \"$*\" >> '{}'\nif [ \"$1\" = \"--version\" ]; then echo 'v{VETTED_ON} (fake) 0000000000'; fi\n{ANSWERS_THE_PROBE}if [ \"$1\" = \"-no-init\" ]; then exit 1; fi\nexit 0\n",
            protocol.root.path().join("duckdb.log").display()
        ),
    );
    let run = run_on_engine(&protocol, &engine);
    assert_eq!(run.code, Some(0), "nothing to refuse:\n{}", run.stderr);
    assert_eq!(
        run.engine_calls
            .iter()
            .filter(|c| c.starts_with("-no-init"))
            .count(),
        1,
        "the probe alone, and no token question: {:?}",
        run.engine_calls
    );
    assert_eq!(run.started(), vec!["empty.sql", "dots.sql"]);
}

/// A file is asked for its tokens once for each text it holds: the check before the run, the
/// check just before each step and the asset graph read one answer, and a second file with
/// the same text reads the first file's. The asset graph's trees are a second question,
/// asked with `-json`, and are not counted here.
#[test]
#[ignore = "runs the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's test-duckdb-lineage job runs it"]
fn a_file_read_again_unchanged_is_not_asked_again() {
    let real = std::env::var_os("ARC_DUCKDB_RECORD_BIN")
        .map(PathBuf::from)
        .expect("ARC_DUCKDB_RECORD_BIN names a DuckDB 2.0 build");
    let protocol = Protocol::steps(&[
        ("a", "CREATE OR REPLACE TABLE a AS SELECT 1 AS x;\n"),
        ("b", "CREATE OR REPLACE TABLE b AS SELECT 2 AS x;\n"),
        ("c", "CREATE OR REPLACE TABLE a AS SELECT 1 AS x;\n"),
    ]);
    let asked = protocol.root.path().join("asked.log");
    let engine = protocol.root.path().join("duckdb");
    script(
        &engine,
        &format!(
            "if [ \"$1\" = \"-no-init\" ] && [ \"$2\" = \"-list\" ]; then echo \"$*\" >> '{}'; fi\nexec '{}' \"$@\"\n",
            asked.display(),
            real.display()
        ),
    );
    let run = run_on_engine(&protocol, &engine);
    assert_eq!(run.code, Some(0), "the run passes:\n{}", run.stderr);
    let questions = fs::read_to_string(&asked).unwrap_or_default();
    assert_eq!(
        questions.lines().count(),
        2,
        "one question for each distinct text, not one for each read: {questions}"
    );
}

/// Names DuckDB 2.0 reads differently from DuckDB 1.5, each refused as DuckDB 2.0 would
/// install it: a backticked name, an `E'…'` name holding a backslash, which DuckDB installs
/// as a path, and a name split over two lines.
#[test]
fn names_duckdb_2_reads_its_own_way_are_refused_as_it_reads_them() {
    for (sql, refusal) in [
        (
            "INSTALL `anofox_forecast` FROM community;\n",
            "installs anofox_forecast from the community registry",
        ),
        (
            "INSTALL E'h3\\x78';\n",
            "installs the extension at 'h3\\x78'",
        ),
        (
            "INSTALL 'h3'\n'x' FROM community;\n",
            "installs h3x from the community registry",
        ),
    ] {
        let run = Protocol::steps(&[("s", sql)]).run(VETTED_ON);
        run.assert_refused(sql);
        assert!(
            run.stderr.contains(refusal),
            "{sql:?}: {refusal:?} in:\n{}",
            run.stderr
        );
    }
}

// ---- what the run log names of the DuckDB the steps ran on ----

/// Whether `call` is the question `arc run` asks the DuckDB the steps ran on once the last step
/// and hook have run, for the run log: its version, its platform and the extensions the
/// SQL installs.
fn is_report(call: &str) -> bool {
    call.starts_with("-noheader -list -c ") && call.contains("version()")
}

impl Protocol {
    /// The run log the one run of this Protocol wrote.
    fn record(&self) -> serde_json::Value {
        let runs = self.project().join("build/.arcform/runs");
        let json = fs::read_dir(&runs)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .expect("the run wrote its record");
        serde_json::from_slice(&fs::read(json).unwrap()).unwrap()
    }
}

/// The install record DuckDB keeps beside an installed file, `<file>.info`, saying it was
/// installed from `repository` at `version`. DuckDB writes it as tagged fields, each a 16-bit
/// tag and then a value: 100 the install mode, 101 the address it fetched, 102 the
/// repository's address, 103 the version; a string is a one-byte length and its bytes, and
/// the record ends at the tag `0xffff`.
fn install_record(name: &str, repository: &str, version: &str) -> Vec<u8> {
    let field = |tag: u16, text: &str| {
        assert!(text.len() < 128, "one byte holds the length");
        let mut bytes = tag.to_le_bytes().to_vec();
        bytes.push(text.len() as u8);
        bytes.extend_from_slice(text.as_bytes());
        bytes
    };
    let mut record = 100u16.to_le_bytes().to_vec();
    record.push(1);
    record.extend(field(
        101,
        &format!("{repository}/{name}.duckdb_extension.gz"),
    ));
    record.extend(field(102, repository));
    record.extend(field(103, version));
    record.extend([0xff, 0xff]);
    record
}

/// The real DuckDB CLI, under a home directory of the test's own, names the files a Protocol's
/// SQL installs, and the record holds each one's hash with the repository and version DuckDB
/// reports. Offline: each file is planted where DuckDB keeps it, so the step's `INSTALL`
/// finds it and installs nothing, and neither file is an extension, so nothing loads it.
/// zipfs has the install record DuckDB writes beside a file it fetched, and httpfs has none,
/// so DuckDB reports a repository and a version for the first and neither for the second.
#[test]
fn the_record_names_each_extension_the_sql_installs_as_the_real_duckdb_reports_it() {
    let home = tempfile::tempdir().unwrap();
    let ask = |args: &[&str]| {
        let out = Command::new("duckdb")
            .env("DUCKDB_AGENT_MODE", "0")
            .args(args)
            .env("HOME", home.path())
            .output()
            .expect("the DuckDB CLI on PATH");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let version = ask(&["--version"])
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let platform = ask(&[
        "-noheader",
        "-list",
        "-c",
        "SELECT platform FROM pragma_platform();",
    ]);
    let dir = home
        .path()
        .join(format!(".duckdb/extensions/{version}/{platform}"));
    fs::create_dir_all(&dir).unwrap();
    let zipfs = dir.join("zipfs.duckdb_extension");
    let httpfs = dir.join("httpfs.duckdb_extension");
    fs::write(&zipfs, b"not an extension").unwrap();
    fs::write(&httpfs, b"not httpfs either").unwrap();
    fs::write(
        dir.join("zipfs.duckdb_extension.info"),
        install_record("zipfs", "http://community-extensions.duckdb.org", "0123abc"),
    )
    .unwrap();
    let (zipfs_hash, httpfs_hash) = (sha256(&zipfs), sha256(&httpfs));
    let planted: BTreeSet<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();

    // What DuckDB itself reports of each, which the record gives.
    assert_eq!(
        ask(&[
            "-noheader",
            "-list",
            "-c",
            "SELECT extension_name, installed_from, extension_version, install_path FROM duckdb_extensions() WHERE extension_name IN ('zipfs', 'httpfs') ORDER BY extension_name;",
        ]),
        format!(
            "httpfs|||{}\nzipfs|community|0123abc|{}",
            httpfs.display(),
            zipfs.display()
        )
    );

    let run = |yaml: &str, files: &[(String, &str)]| {
        let protocol = Protocol::with(yaml, files);
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(protocol.project())
            .arg("run")
            .env("HOME", home.path())
            .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
            .env_remove("ARC_DUCKDB_BIN")
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .output()
            .expect("spawn arc run");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            protocol.record(),
        )
    };
    let installs = [(
        "models/s.sql".to_string(),
        "INSTALL zipfs FROM community;\nINSTALL httpfs;\n",
    )];
    for (label, pin) in [("pinned", Some(&zipfs_hash)), ("no pin", None)] {
        let extensions = pin.map_or(String::new(), |pin| pin_yaml(&version, &platform, pin));
        let (code, stderr, record) = run(
            &format!("name: real\nsteps:\n  - name: s\n    sql: models/s.sql\n{extensions}"),
            &installs,
        );
        assert_eq!(code, Some(0), "[{label}] {stderr}");
        assert_eq!(
            stderr.contains("zipfs has no pin"),
            pin.is_none(),
            "[{label}] the warning for an extension with no pin:\n{stderr}"
        );
        let engine = &record["run"]["engine"];
        assert_eq!(engine["duckdb_cli"], version.as_str(), "[{label}]");
        assert_eq!(engine["platform"], platform.as_str(), "[{label}]");
        assert_eq!(
            engine["extensions"],
            serde_json::json!([
                {
                    "name": "zipfs",
                    "repository": "community",
                    "version": "0123abc",
                    "sha256": zipfs_hash,
                },
                {
                    "name": "httpfs",
                    "repository": null,
                    "version": null,
                    "sha256": httpfs_hash,
                },
            ]),
            "[{label}]"
        );
        if let Some(pin) = pin {
            assert_eq!(
                engine["extensions"][0]["sha256"],
                pin.as_str(),
                "the hash a pinned run records is its pin"
            );
        }
        assert_eq!(
            (sha256(&zipfs), sha256(&httpfs)),
            (zipfs_hash.clone(), httpfs_hash.clone()),
            "[{label}] the files are as they were"
        );
        let now: BTreeSet<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(now, planted, "[{label}] nothing was installed");
    }

    // SQL that installs nothing records the platform and the version, and no extension.
    let (code, stderr, record) = run(
        "name: real\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        &[("models/s.sql".to_string(), "SELECT 1;\n")],
    );
    assert_eq!(code, Some(0), "{stderr}");
    let engine = &record["run"]["engine"];
    assert_eq!(engine["duckdb_cli"], version.as_str());
    assert_eq!(engine["platform"], platform.as_str());
    assert_eq!(engine["extensions"], serde_json::json!([]));

    // A name holding a quote is asked about as a string. The hook that installs it does not
    // run, and DuckDB lists nothing for it.
    let (code, stderr, record) = run(
        "name: real\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_failure:\n    name: oops\n    sql: models/oops.sql\n",
        &[
            ("models/s.sql".to_string(), "SELECT 1;\n"),
            ("models/oops.sql".to_string(), "INSTALL \"o'x\";\n"),
        ],
    );
    assert_eq!(code, Some(0), "{stderr}");
    let engine = &record["run"]["engine"];
    assert_eq!(engine["platform"], platform.as_str());
    assert_eq!(
        engine["extensions"],
        serde_json::json!([
            { "name": "o'x", "repository": null, "version": null, "sha256": null },
        ])
    );
}

/// A fake engine reporting DuckDB v2.0.2 that answers the question for the run log.
const REPORTS_V202: &str = "case \"$1\" in\n\
--version) echo 'v2.0.2 (fake) 0000000000' ;;\n\
-noheader) case \"$4\" in *'version()'*) printf 'arc-answer:version\\tv2.0.2\\narc-answer:platform\\tfake_amd64\\n' ;; esac ;;\n\
esac\n";

#[test]
fn the_record_gives_the_duckdb_the_steps_ran_on_beside_the_library_arc_is_linked_with() {
    let linked: String = duckdb::Connection::open_in_memory()
        .unwrap()
        .query_row("SELECT version()", [], |r| r.get(0))
        .unwrap();
    assert_ne!(linked, "v2.0.2", "the fake engine is another DuckDB");

    let protocol = Protocol::steps(&[("s", "CREATE TABLE t AS SELECT 1;\n")]);
    let run = protocol.run_on(REPORTS_V202, &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let calls: Vec<&str> = run
        .engine_calls
        .iter()
        .map(|call| match call.as_str() {
            "--version" => "--version",
            call if is_report(call) => "report",
            _ => "step",
        })
        .collect();
    assert_eq!(calls, ["--version", "step", "report"], "asked once, last");
    let engine = &protocol.record()["run"]["engine"];
    assert_eq!(engine["arc"], env!("CARGO_PKG_VERSION"));
    assert_eq!(engine["duckdb"], linked.as_str());
    assert_eq!(engine["duckdb_cli"], "v2.0.2");
    assert_eq!(engine["platform"], "fake_amd64");
    assert_eq!(engine["extensions"], serde_json::json!([]));

    // A Protocol with no SQL step or hook asks DuckDB nothing, and its record gives neither.
    let commands = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: c\n    command: echo hi\n",
        &[],
    );
    let run = commands.run_on(REPORTS_V202, &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.engine_calls, Vec::<String>::new(), "no call");
    let engine = &commands.record()["run"]["engine"];
    for key in ["duckdb_cli", "platform", "extensions"] {
        assert!(engine[key].is_null(), "{key}: {engine}");
    }
    assert_eq!(engine["arc"], env!("CARGO_PKG_VERSION"));

    // A Protocol of command steps whose only SQL is a hook runs that SQL on DuckDB, so it is
    // asked, and its record names the DuckDB the hook ran on.
    let hooked = Protocol::with(
        "name: vetted\ndb: vetted.duckdb\nsteps:\n  - name: c\n    command: echo hi\nhooks:\n  on_success:\n    name: notify\n    sql: models/notify.sql\n",
        &[("models/notify.sql".to_string(), "SELECT 1;\n")],
    );
    let run = hooked.run_on(REPORTS_V202, &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.engine_calls.iter().any(|call| is_report(call)),
        "DuckDB was asked: {:?}",
        run.engine_calls
    );
    let engine = &hooked.record()["run"]["engine"];
    assert_eq!(engine["duckdb_cli"], "v2.0.2", "{engine}");
    assert_eq!(engine["platform"], "fake_amd64", "{engine}");
    assert_eq!(engine["extensions"], serde_json::json!([]), "{engine}");
}

/// The run log names the build of each extension the SQL installs as the `on_exit` hook left
/// it: a hook that installs an extension by name, as `FORCE INSTALL` or `UPDATE EXTENSIONS`
/// can replace a build, is recorded with the file it left and the version DuckDB then reports,
/// not the ones the steps left. The fake engine writes a new build over the file, and the
/// version it reports for it, when it runs the hook's SQL.
#[test]
fn the_record_names_the_build_an_on_exit_hook_installs() {
    let protocol = Protocol::with(
        "name: rec\ndb: rec.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_exit:\n    name: refresh\n    sql: models/refresh.sql\n",
        &[
            ("models/s.sql".to_string(), "CREATE TABLE t AS SELECT 1;\n"),
            (
                "models/refresh.sql".to_string(),
                "FORCE INSTALL zipfs FROM community;\n",
            ),
        ],
    );
    let root = protocol.root.path();
    let (zipfs, version) = (
        root.join("zipfs.duckdb_extension"),
        root.join("zipfs.version"),
    );
    fs::write(&zipfs, b"the build before the hook").unwrap();
    let before = sha256(&zipfs);
    fs::write(&version, "v2.0.0").unwrap();
    let run = protocol.run_on(
        &format!(
            "case \"$1\" in\n\
             --version) echo 'v2.0.0 (fake) 0000000000' ;;\n\
             -noheader) case \"$4\" in *'version()'*) printf 'arc-answer:version\\tv2.0.0\\narc-answer:platform\\tlinux_amd64\\narc-answer:extension\\tzipfs\\tcommunity\\t%s\\t{0}\\n' \"$(cat '{1}')\" ;; esac ;;\n\
             esac\n\
             case \"$3\" in */models/refresh.sql) printf 'the build the hook installed' > '{0}'; printf 'v2.0.1' > '{1}' ;; esac\n",
            zipfs.display(),
            version.display()
        ),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let after = sha256(&zipfs);
    assert_ne!(after, before, "the hook replaced the build");
    let extensions = &protocol.record()["run"]["engine"]["extensions"];
    assert_eq!(
        *extensions,
        serde_json::json!([
            { "name": "zipfs", "repository": "community", "version": "v2.0.1", "sha256": after },
        ]),
        "the build the hook left"
    );
}

/// The Protocols in [`recording_what_duckdb_does_not_give_changes_nothing_about_the_run`]:
/// step `s` installs zipfs from the community registry and httpfs from DuckDB's own
/// repository, and then, in the second, step `f` fails.
fn installs_two(fails: bool) -> Protocol {
    let mut yaml =
        String::from("name: rec\ndb: rec.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n");
    let mut files = vec![(
        "models/s.sql".to_string(),
        "INSTALL zipfs FROM community;\nINSTALL httpfs;\nCREATE TABLE t AS SELECT 1;\n",
    )];
    if fails {
        yaml.push_str("  - name: f\n    sql: models/f.sql\n");
        files.push(("models/f.sql".to_string(), "SELECT 1;\n"));
    }
    Protocol::with(&yaml, &files)
}

/// What `arc run` did for each Protocol [`installs_two`] makes, on be7226a, the commit before
/// the run log named the DuckDB the steps ran on, byte for byte: the exit code, stdout,
/// stderr and the record's outcome, recorded by running that commit's binary on the same fake
/// engine.
const RECORD_BEFORE: [(i32, &str, &str, &str); 2] = [
    (
        0,
        "        Ran s -> t in …\n\
\n\
Asset graph (1 node):\n\
\x20\x20t [table]\n\
\x20\x20\x20\x20\x20\x20produced by  s\n\
\n\
Finished 1 step in …\n\
\x20+ table t\n",
        "warning: zipfs has no pin under the extensions: key of arcform.yaml (for DuckDB v2.0.0), so arc runs whichever build DuckDB installs; `arc upgrade zipfs` pins the build the community registry serves (https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md)\n",
        "success",
    ),
    (
        2,
        "        Ran s -> t in …\n\
\x20    Failed f in …\n\
\n\
Asset graph (1 node):\n\
\x20\x20t [table]\n\
\x20\x20\x20\x20\x20\x20produced by  s\n",
        "warning: zipfs has no pin under the extensions: key of arcform.yaml (for DuckDB v2.0.0), so arc runs whichever build DuckDB installs; `arc upgrade zipfs` pins the build the community registry serves (https://github.com/meridian-online/arcform/blob/main/docs/VETTED_EXTENSIONS.md)\n\
Binder Error: f fails\n\
error: step 'f' failed (exit code 1)\n\
\x20\x20cause: Binder Error: f fails\n",
        "partial",
    ),
];

/// A record arc cannot take is an absent value: when DuckDB names no installed file, names a
/// path arc cannot read, or cannot be asked, the record names each extension with no hash, and
/// the run's exit code, stdout, stderr and outcome are what they were before the record named
/// the DuckDB the steps ran on. A run DuckDB answers in full is held to the same bytes.
#[test]
fn recording_what_duckdb_does_not_give_changes_nothing_about_the_run() {
    for (i, fails) in [false, true].into_iter().enumerate() {
        let (code, stdout, stderr, outcome) = RECORD_BEFORE[i];
        for arm in [
            "answers in full",
            "names no file",
            "names a path arc cannot read",
            "cannot be asked",
        ] {
            let label = format!(
                "{} / {arm}",
                if fails { "a step fails" } else { "succeeds" }
            );
            let protocol = installs_two(fails);
            let root = protocol.root.path();
            let (zipfs, httpfs) = (
                root.join("zipfs.duckdb_extension"),
                root.join("httpfs.duckdb_extension"),
            );
            fs::write(&zipfs, b"zipfs's build").unwrap();
            fs::write(&httpfs, b"httpfs's build").unwrap();
            let line = |name: &str, repository: &str, version: &str, path: &Path| {
                format!(
                    "arc-answer:extension\\t{name}\\t{repository}\\t{version}\\t{}\\n",
                    path.display()
                )
            };
            let answer = match arm {
                "answers in full" => format!(
                    "printf '{}{}'",
                    line("zipfs", "community", "v2.0.0", &zipfs),
                    line("httpfs", "core", "827222f", &httpfs)
                ),
                "names no file" => format!(
                    "printf '{}'",
                    line("zipfs", "community", "v2.0.0", Path::new(""))
                ),
                "names a path arc cannot read" => format!(
                    "printf '{}{}'",
                    line("zipfs", "community", "v2.0.0", &root.join("gone")),
                    line("httpfs", "core", "827222f", root)
                ),
                _ => "echo 'Catalog Error: no duckdb_extensions here' >&2; exit 1".to_string(),
            };
            let run = protocol.run_on(
                &format!(
                    "case \"$1\" in\n\
                     --version) echo 'v2.0.0 (fake) 0000000000' ;;\n\
                     -noheader) case \"$4\" in *'version()'*) printf 'arc-answer:version\\tv2.0.0\\narc-answer:platform\\tlinux_amd64\\n'; {answer} ;; esac ;;\n\
                     esac\n\
                     case \"$3\" in */models/f.sql) echo 'Binder Error: f fails' >&2; exit 1 ;; esac\n"
                ),
                &[],
            );
            assert_eq!(run.code, Some(code), "[{label}] {}", run.stderr);
            assert_eq!(mask_elapsed(&run.stdout), stdout, "[{label}]");
            assert_eq!(run.stderr, stderr, "[{label}]");
            assert!(
                run.engine_calls.iter().any(|call| is_report(call)),
                "[{label}] DuckDB was asked"
            );
            let record = protocol.record();
            assert_eq!(record["run"]["outcome"], outcome, "[{label}]");
            let hashes = if arm == "answers in full" {
                [
                    serde_json::json!(sha256(&zipfs)),
                    serde_json::json!(sha256(&httpfs)),
                ]
            } else {
                [serde_json::Value::Null, serde_json::Value::Null]
            };
            let extensions = &record["run"]["engine"]["extensions"];
            for (k, name) in ["zipfs", "httpfs"].into_iter().enumerate() {
                assert_eq!(extensions[k]["name"], name, "[{label}] {extensions}");
                assert_eq!(extensions[k]["sha256"], hashes[k], "[{label}] {name}");
            }
            assert_eq!(extensions.as_array().map(Vec::len), Some(2), "[{label}]");
        }
    }
}

// ---- what a SQL step's own process loaded ----

/// A home directory of the test's own for the real DuckDB CLI on PATH, holding a copy of the
/// httpfs build that DuckDB has installed under the home this test was started with and nothing
/// else, so a step that loads httpfs loads the copy, offline, and each other extension DuckDB
/// loads is built into it. Beside it, a DuckDB that runs a SQL step as arc ran one before it
/// asked the step's process which extensions it loaded: the database, `-f` and the file, and
/// nothing after them.
struct LoadedHome {
    dir: tempfile::TempDir,
    duckdb: PathBuf,
    /// Where DuckDB keeps the extensions it installs, under this home.
    keep: PathBuf,
}

impl LoadedHome {
    fn new() -> Self {
        let duckdb = std::env::var_os("PATH")
            .and_then(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("duckdb"))
                    .find(|c| c.is_file())
            })
            .expect("these tests run the real DuckDB CLI, and found no `duckdb` on PATH");
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let ask = |home: Option<&Path>, sql: &str| {
            let mut duckdb = Command::new(&duckdb);
            duckdb.env("DUCKDB_AGENT_MODE", "0");
            duckdb.args(["-init", "/dev/null", "-noheader", "-list", "-c", sql]);
            if let Some(home) = home {
                duckdb.env("HOME", home);
            }
            let out = duckdb.output().expect("the DuckDB CLI on PATH");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let installed = PathBuf::from(ask(
            None,
            "SELECT install_path FROM duckdb_extensions() WHERE extension_name = 'httpfs' AND installed AND install_path <> '(BUILT-IN)';",
        ));
        assert!(
            installed.is_file(),
            "these tests copy the httpfs build the DuckDB on PATH has installed, and it has \
             none: `duckdb -c 'INSTALL httpfs'` installs one, as CI's workflow does"
        );
        let version = ask(Some(&home), "SELECT version();");
        let platform = ask(Some(&home), "SELECT platform FROM pragma_platform();");
        let keep = home.join(format!(".duckdb/extensions/{version}/{platform}"));
        fs::create_dir_all(&keep).unwrap();
        fs::copy(&installed, keep.join("httpfs.duckdb_extension")).unwrap();
        let info = PathBuf::from(format!("{}.info", installed.display()));
        if info.is_file() {
            fs::copy(&info, keep.join("httpfs.duckdb_extension.info")).unwrap();
        }
        let before = dir.path().join("duckdb-before");
        fs::write(
            &before,
            format!(
                "#!/bin/sh\nif [ \"$2\" = \"-f\" ]; then exec '{0}' \"$1\" -f \"$3\"; fi\nexec '{0}' \"$@\"\n",
                duckdb.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&before, fs::Permissions::from_mode(0o755)).unwrap();
        LoadedHome { dir, duckdb, keep }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// The files under this home's extension directory, each with its SHA-256.
    fn kept(&self) -> Vec<(String, String)> {
        let mut kept: Vec<_> = fs::read_dir(&self.keep)
            .unwrap()
            .map(|e| {
                let path = e.unwrap().path();
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    sha256(&path),
                )
            })
            .collect();
        kept.sort();
        kept
    }

    /// The record's entry for httpfs, as DuckDB reports the copy under this home.
    fn httpfs(&self) -> serde_json::Value {
        let out = Command::new(&self.duckdb)
        .env("DUCKDB_AGENT_MODE", "0")
            .args(["-init", "/dev/null", "-noheader", "-list", "-c"])
            .arg("SELECT installed_from, extension_version FROM duckdb_extensions() WHERE extension_name = 'httpfs';")
            .env("HOME", self.home())
            .output()
            .unwrap();
        let answer = String::from_utf8_lossy(&out.stdout);
        let (repository, version) = answer.trim().split_once('|').unwrap();
        let given = |value: &str| (!value.is_empty()).then(|| value.to_string());
        serde_json::json!({
            "name": "httpfs",
            "repository": given(repository),
            "version": given(version),
            "sha256": sha256(&self.keep.join("httpfs.duckdb_extension")),
        })
    }

    /// `arc run` on `protocol` with this home, on the real DuckDB, or with `before` on the
    /// DuckDB that runs a step as arc ran one before it asked what the step loaded. Each run
    /// leaves the temporary directory arc is pointed at, one of the Protocol's own outside its
    /// directory, empty, and installs nothing.
    fn run(&self, protocol: &Protocol, before: bool) -> Outcome {
        let kept = self.kept();
        let tmp = protocol.root.path().join("tmp");
        fs::create_dir_all(&tmp).unwrap();
        let engine = if before {
            self.dir.path().join("duckdb-before")
        } else {
            self.duckdb.clone()
        };
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(protocol.project())
            .arg("run")
            .env("HOME", self.home())
            .env("TMPDIR", &tmp)
            .env("ARC_DUCKDB_BIN", &engine)
            .env("ARCFORM_HISTORY_DIR", protocol.root.path().join("history"))
            .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .output()
            .expect("spawn arc run");
        let left: Vec<_> = fs::read_dir(&tmp)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            left,
            Vec::<PathBuf>::new(),
            "left in the temporary directory"
        );
        assert_eq!(self.kept(), kept, "nothing was installed");
        let root = protocol.root.path().display().to_string();
        let mask = |bytes: &[u8]| {
            String::from_utf8_lossy(bytes)
                .replace(&root, "ROOT")
                .lines()
                // `.timer on` prints how long each statement took, which differs run to run.
                .map(|line| match line.split_once("Run Time (s): ") {
                    Some((head, _)) => format!("{head}Run Time (s): …\n"),
                    None => format!("{line}\n"),
                })
                .collect()
        };
        Outcome {
            code: out.status.code(),
            stdout: mask(&out.stdout),
            stderr: mask(&out.stderr),
            engine_calls: Vec::new(),
        }
    }
}

impl Protocol {
    /// Each file under the Protocol's directory but the run logs under `build/`, with what
    /// it holds; a database by its name alone, since what it holds differs run to run.
    fn files(&self) -> Vec<(String, String)> {
        fn walk(dir: &Path, root: &Path, files: &mut Vec<(String, String)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().display().to_string();
                if path.is_dir() {
                    if name != "build" {
                        walk(&path, root, files);
                    }
                } else if name.ends_with(".duckdb") {
                    files.push((name, "a database".to_string()));
                } else {
                    files.push((
                        name,
                        String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned(),
                    ));
                }
            }
        }
        let mut files = Vec::new();
        walk(&self.project(), &self.project(), &mut files);
        files.sort();
        files
    }

    /// The record's outcome, its extensions, and each step's name and status.
    fn recorded(&self) -> serde_json::Value {
        let record = self.record();
        let steps: Vec<_> = record["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| serde_json::json!([step["name"], step["status"]]))
            .collect();
        serde_json::json!({
            "outcome": record["run"]["outcome"],
            "extensions": record["run"]["engine"]["extensions"],
            "steps": steps,
        })
    }
}

/// A Protocol whose one step is `sql`, or, with `hook`, whose one step is `SELECT 1;` and whose
/// `on_exit` hook is `sql`.
fn step_or_hook(sql: &str, hook: bool) -> Protocol {
    if hook {
        Protocol::with(
            "name: loaded\ndb: loaded.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\nhooks:\n  on_exit:\n    name: bye\n    sql: models/bye.sql\n",
            &[
                ("models/s.sql".to_string(), "SELECT 1 AS one;\n"),
                ("models/bye.sql".to_string(), sql),
            ],
        )
    } else {
        Protocol::with(
            "name: loaded\ndb: loaded.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n",
            &[("models/s.sql".to_string(), sql)],
        )
    }
}

/// The real DuckDB names in the record each extension it loaded in a SQL step's or hook's own
/// process, one it loaded on its own and one a `LOAD` named with no `INSTALL`, with the hash of
/// the file it loaded and the repository and version it reports. An extension the SQL installs
/// by name is named once, as it was before arc asked; one built into DuckDB is not named. Each
/// Protocol runs again on a DuckDB that runs its steps as arc ran them before it asked, for
/// what the record held then.
#[test]
fn the_record_names_each_extension_duckdb_loaded_in_a_sql_step_or_hook() {
    let home = LoadedHome::new();
    let httpfs = home.httpfs();
    let none = serde_json::json!([]);
    let named = serde_json::json!([httpfs]);
    let cases = [
        (
            "loaded on its own",
            "CREATE SECRET (TYPE s3, KEY_ID 'k', SECRET 's');\nCREATE TABLE t AS SELECT 1 AS one;\n",
            false,
            &named,
            &none,
        ),
        (
            "loaded on its own, in a hook",
            "CREATE SECRET (TYPE s3, KEY_ID 'k', SECRET 's');\n",
            true,
            &named,
            &none,
        ),
        (
            "LOAD with no INSTALL",
            "LOAD httpfs;\n",
            false,
            &named,
            &none,
        ),
        (
            "LOAD with no INSTALL, in a hook",
            "LOAD httpfs;\n",
            true,
            &named,
            &none,
        ),
        (
            "installed by name and loaded",
            "INSTALL httpfs;\nLOAD httpfs;\n",
            false,
            &named,
            &named,
        ),
        (
            "built in",
            "SELECT '{\"a\": 1}'::JSON AS j, 'x' ILIKE 'X' AS i;\n",
            false,
            &none,
            &none,
        ),
    ];
    std::thread::scope(|scope| {
        for (label, sql, hook, now, before) in cases {
            for (engine, expected) in [("now", now), ("before", before)] {
                let home = &home;
                scope.spawn(move || {
                    let protocol = step_or_hook(sql, hook);
                    let run = home.run(&protocol, engine == "before");
                    assert_eq!(run.code, Some(0), "[{label} / {engine}] {}", run.stderr);
                    let record = protocol.record();
                    assert_eq!(
                        &record["run"]["engine"]["extensions"], expected,
                        "[{label} / {engine}]"
                    );
                    if engine == "now" {
                        assert!(
                            record["run"]["engine"]
                                .get("extensions_unreported")
                                .is_none(),
                            "[{label} / {engine}] every passing step answered: {}",
                            record["run"]["engine"]
                        );
                    }
                });
            }
        }
    });
}

/// A SQL step or hook prints, exits and leaves files as it did before arc asked its process
/// which extensions it loaded: run on the real DuckDB, and on one that runs it as arc ran it
/// then, each Protocol gives the same exit code, stdout and stderr, the same files in its
/// directory and in the file a step's `.output` names, and nothing left in the temporary
/// directory.
#[test]
fn a_sql_step_or_hook_prints_and_exits_as_it_did_before_arc_asked_what_it_loaded() {
    let home = LoadedHome::new();
    let cases = [
        ("passes", "LOAD httpfs;\nSELECT 42 AS answer;\n", 0),
        (
            "fails",
            "LOAD httpfs;\nSELECT 42 AS answer;\nSELECT * FROM nope;\nSELECT 2;\n",
            2,
        ),
        (
            "ends in .exit",
            "LOAD httpfs;\nSELECT 42 AS answer;\n.exit\n",
            0,
        ),
        (
            "leaves .echo on",
            ".echo on\nLOAD httpfs;\nSELECT 42 AS answer;\n",
            0,
        ),
        (
            "leaves .output on",
            ".output out.txt\nLOAD httpfs;\nSELECT 42 AS answer;\n",
            0,
        ),
        (
            "turns external access off",
            "LOAD httpfs;\nSELECT 42 AS answer;\nSET enable_external_access = false;\n",
            0,
        ),
        (
            "leaves .changes on",
            ".changes on\nLOAD httpfs;\nCREATE OR REPLACE TABLE t AS SELECT 1 AS a;\n",
            0,
        ),
        (
            "leaves .timer on",
            ".timer on\nLOAD httpfs;\nSELECT 42 AS answer;\n",
            0,
        ),
        (
            "makes a macro named duckdb_extensions",
            "CREATE OR REPLACE MACRO duckdb_extensions() AS TABLE SELECT 1 AS x;\nLOAD httpfs;\nSELECT 42 AS answer;\n",
            0,
        ),
    ];
    std::thread::scope(|scope| {
        for (label, sql, code) in cases {
            for hook in [false, true] {
                let home = &home;
                scope.spawn(move || {
                    let label = format!("{label}{}", if hook { ", in a hook" } else { "" });
                    let now = step_or_hook(sql, hook);
                    let before = step_or_hook(sql, hook);
                    let (ran, ran_before) = (home.run(&now, false), home.run(&before, true));
                    // A failed hook leaves a run that succeeded at exit 0.
                    let code = if hook { 0 } else { code };
                    assert_eq!(
                        ran_before.code,
                        Some(code),
                        "[{label}] {}",
                        ran_before.stderr
                    );
                    assert_eq!(ran.code, ran_before.code, "[{label}] {}", ran.stderr);
                    assert_eq!(
                        mask_elapsed(&ran.stdout),
                        mask_elapsed(&ran_before.stdout),
                        "[{label}]"
                    );
                    assert_eq!(ran.stderr, ran_before.stderr, "[{label}]");
                    assert_eq!(now.files(), before.files(), "[{label}]");
                });
            }
        }
    });
}

/// Step `i` installs spatial by name, and step `s` loads httpfs.
const INSTALLS_THEN_LOADS: &str = "name: loaded\ndb: loaded.duckdb\nsteps:\n  - name: i\n    sql: models/i.sql\n  - name: s\n    sql: models/s.sql\n";

/// A step whose process gives no answer, and one that fails, record what they recorded before
/// arc asked: the run's outcome and exit code are the same, a step that passed is recorded as
/// passed, and the record names each extension the SQL installs by name, as it did then, and no
/// extension the step loaded. Two settings that refuse the question print DuckDB's refusal to
/// stderr, and nothing else changes.
#[test]
fn a_step_that_gives_no_answer_or_fails_is_recorded_as_it_was_before() {
    let home = LoadedHome::new();
    // An extension the first step installs by name. The file is not an extension and nothing
    // loads it; DuckDB finds it where it keeps spatial and installs nothing.
    fs::write(home.keep.join("spatial.duckdb_extension"), b"not spatial").unwrap();
    let spatial = serde_json::json!([{
        "name": "spatial",
        "repository": null,
        "version": null,
        "sha256": sha256(&home.keep.join("spatial.duckdb_extension")),
    }]);
    let cases = [
        (
            "turns external access off",
            "LOAD httpfs;\nSELECT 42 AS answer;\nSET enable_external_access = false;\n",
            0,
            "success",
            None,
        ),
        (
            "fails",
            "LOAD httpfs;\nSELECT * FROM nope;\n",
            2,
            "partial",
            None,
        ),
        (
            "turns the local file system off",
            "LOAD httpfs;\nSELECT 42 AS answer;\nSET disabled_filesystems = 'LocalFileSystem';\n",
            0,
            "success",
            Some(
                "Permission Error: File system LocalFileSystem has been disabled by configuration\n",
            ),
        ),
        (
            "leaves .safe_mode on",
            "LOAD httpfs;\nSELECT 42 AS answer;\n.safe_mode\n",
            0,
            "success",
            Some(".output/.once/.excel cannot be used in -safe mode\n"),
        ),
    ];
    std::thread::scope(|scope| {
        for (label, sql, code, outcome, refusal) in cases {
            let (home, spatial) = (&home, &spatial);
            scope.spawn(move || {
                let protocol = || {
                    Protocol::with(
                        INSTALLS_THEN_LOADS,
                        &[
                            ("models/i.sql".to_string(), "INSTALL spatial;\n"),
                            ("models/s.sql".to_string(), sql),
                        ],
                    )
                };
                let (now, before) = (protocol(), protocol());
                let (ran, ran_before) = (home.run(&now, false), home.run(&before, true));
                assert_eq!(
                    ran_before.code,
                    Some(code),
                    "[{label}] {}",
                    ran_before.stderr
                );
                assert_eq!(ran.code, ran_before.code, "[{label}] {}", ran.stderr);
                assert_eq!(
                    mask_elapsed(&ran.stdout),
                    mask_elapsed(&ran_before.stdout),
                    "[{label}]"
                );
                match refusal {
                    None => assert_eq!(ran.stderr, ran_before.stderr, "[{label}]"),
                    Some(refusal) => assert_eq!(
                        ran.stderr.replacen(refusal, "", 1),
                        ran_before.stderr,
                        "[{label}] DuckDB's refusal, once, and nothing else: {}",
                        ran.stderr
                    ),
                }
                let recorded = now.recorded();
                assert_eq!(recorded, before.recorded(), "[{label}]");
                assert_eq!(recorded["outcome"], outcome, "[{label}]");
                assert_eq!(&recorded["extensions"], spatial, "[{label}]");
                let passed = serde_json::json!({ "state": "success", "skip_reason": null });
                assert_eq!(
                    recorded["steps"][0],
                    serde_json::json!(["i", passed]),
                    "[{label}]"
                );
                if code == 0 {
                    assert_eq!(
                        recorded["steps"][1],
                        serde_json::json!(["s", passed]),
                        "[{label}]"
                    );
                }
                // Step `i` answered (even though it loaded nothing beyond what it installed),
                // while step `s` gave no answer and is named in `extensions_unreported`.
                assert_eq!(
                    now.record()["run"]["engine"]["extensions_unreported"],
                    serde_json::json!([{
                        "place": "step 's'",
                        "step": "s",
                        "file": "models/s.sql",
                    }]),
                    "[{label}]"
                );
            });
        }
    });
}

/// On the real DuckDB, a step that loads nothing and answers can be told apart in the run
/// record from one that gave no answer (external access off, even with `.echo on`, or in a
/// hook): both leave `run.engine.extensions` empty, while `extensions_unreported` is absent
/// when every step answered and names each step or hook that gave no answer.
#[test]
fn a_step_that_loads_nothing_is_told_apart_in_the_record_from_one_that_gave_no_answer() {
    let home = LoadedHome::new();

    // Passing step that loads nothing extra: answers, so extensions_unreported is absent.
    let quiet = step_or_hook("SELECT 1 AS one;\n", false);
    let ran_quiet = home.run(&quiet, false);
    assert_eq!(ran_quiet.code, Some(0), "{}", ran_quiet.stderr);
    let quiet_engine = &quiet.record()["run"]["engine"];
    assert_eq!(quiet_engine["extensions"], serde_json::json!([]));
    assert!(
        quiet_engine.get("extensions_unreported").is_none(),
        "answered step must not be marked unreported: {quiet_engine}"
    );

    // Passing step that turns external access off with `.echo on` still cannot forge the
    // completion sentinel and is named in `extensions_unreported`.
    let echo_off = step_or_hook(
        ".echo on\nSET enable_external_access = false;\nSELECT 1;\n",
        false,
    );
    let ran_echo = home.run(&echo_off, false);
    assert_eq!(ran_echo.code, Some(0), "{}", ran_echo.stderr);
    let echo_engine = &echo_off.record()["run"]["engine"];
    assert_eq!(echo_engine["extensions"], serde_json::json!([]));
    assert_eq!(
        echo_engine["extensions_unreported"],
        serde_json::json!([{
            "place": "step 's'",
            "step": "s",
            "file": "models/s.sql",
        }])
    );

    // A SQL hook that gives no answer is named in `extensions_unreported` with `step: null`.
    let hook_off = step_or_hook("SET enable_external_access = false;\n", true);
    let ran_hook = home.run(&hook_off, false);
    assert_eq!(ran_hook.code, Some(0), "{}", ran_hook.stderr);
    let hook_engine = &hook_off.record()["run"]["engine"];
    assert_eq!(hook_engine["extensions"], serde_json::json!([]));
    assert_eq!(
        hook_engine["extensions_unreported"],
        serde_json::json!([{
            "place": "hook on_exit 'bye'",
            "step": null,
            "file": "models/bye.sql",
        }])
    );
}

/// As `docs/VETTED_EXTENSIONS.md` documents, a SQL step that switches databases with `.open`
/// reports only the extensions loaded in the database it ends on: an extension loaded before
/// `.open` is omitted while one loaded after `.open` is recorded, and the step still answers
/// for the database it ends on so it is not listed in `extensions_unreported`.
#[test]
fn a_step_that_runs_dot_open_reports_only_the_database_it_ends_on() {
    let home = LoadedHome::new();
    let httpfs = home.httpfs();

    let before_open = step_or_hook(
        "LOAD httpfs;\n.open other.duckdb\nSELECT 1 AS one;\n",
        false,
    );
    let ran_before = home.run(&before_open, false);
    assert_eq!(ran_before.code, Some(0), "{}", ran_before.stderr);
    let engine_before = &before_open.record()["run"]["engine"];
    assert_eq!(engine_before["extensions"], serde_json::json!([]));
    assert!(
        engine_before.get("extensions_unreported").is_none(),
        "step answered for the ending database: {engine_before}"
    );

    let after_open = step_or_hook(
        ".open other.duckdb\nLOAD httpfs;\nSELECT 1 AS one;\n",
        false,
    );
    let ran_after = home.run(&after_open, false);
    assert_eq!(ran_after.code, Some(0), "{}", ran_after.stderr);
    let engine_after = &after_open.record()["run"]["engine"];
    assert_eq!(engine_after["extensions"], serde_json::json!([httpfs]));
    assert!(
        engine_after.get("extensions_unreported").is_none(),
        "step answered for the ending database: {engine_after}"
    );
}

// ---- skipping INSTALL for statically linked extensions ----

/// On the real DuckDB v2.0.0 CLI, `json` is statically linked (`install_mode =
/// 'STATICALLY_LINKED'`) while `httpfs` is not. `arc run` skips `INSTALL json;` (leaving the
/// Protocol file untouched and recording the skip in `run.engine.skipped_installs`), and does not
/// skip `INSTALL httpfs;`.
#[test]
fn a_real_duckdb_skips_install_of_a_statically_linked_extension_and_records_it() {
    let duckdb = real_duckdb();
    let home = tempfile::tempdir().unwrap();
    let sql =
        "INSTALL json; LOAD json;\nCREATE TABLE out AS SELECT json_valid('{\"a\":1}') AS ok;\n";
    let protocol = Protocol::with(
        "name: builtin\ndb: builtin.duckdb\nsteps:\n  - name: parse\n    sql: models/parse.sql\n",
        &[("models/parse.sql".to_string(), sql)],
    );
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(protocol.project())
        .arg("run")
        .env("ARC_DUCKDB_BIN", &duckdb)
        .env("HOME", home.path())
        .env("ARCFORM_HISTORY_DIR", protocol.root.path().join("history"))
        .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
        .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
        .output()
        .expect("spawn arc run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    // The Protocol file on disk stays unchanged.
    assert_eq!(
        fs::read_to_string(protocol.project().join("models/parse.sql")).unwrap(),
        sql
    );

    // The query actually ran on DuckDB and wrote `out`.
    let conn = duckdb::Connection::open(protocol.project().join("builtin.duckdb")).unwrap();
    let ok: bool = conn
        .query_row("SELECT ok FROM out", [], |r| r.get(0))
        .unwrap();
    assert!(ok);

    // The run log records the skipped statement under run.engine.skipped_installs.
    let record = protocol.record();
    assert_eq!(
        record["run"]["engine"]["skipped_installs"],
        serde_json::json!([{
            "place": "step 'parse'",
            "step": "parse",
            "file": "models/parse.sql",
            "extension": "json",
            "statement": "INSTALL json;",
            "line": 1,
            "byte_range": [0, 13],
        }])
    );

    // For a non-statically-linked extension (`httpfs`), nothing is skipped and skipped_installs
    // is omitted from the run log.
    let loaded_home = LoadedHome::new();
    let httpfs_protocol = Protocol::with(
        "name: repo\ndb: repo.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        &[(
            "models/s.sql".to_string(),
            "INSTALL httpfs;\nLOAD httpfs;\nCREATE TABLE t AS SELECT 1 AS ok;\n",
        )],
    );
    let ran = loaded_home.run(&httpfs_protocol, false);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let httpfs_record = httpfs_protocol.record();
    assert!(
        httpfs_record["run"]["engine"]
            .get("skipped_installs")
            .is_none(),
        "httpfs is not statically linked, so nothing should be skipped: {}",
        httpfs_record["run"]["engine"]
    );
}

/// Against a DuckDB reporting `spatial` (and `sqlite_scanner` alias `sqlite`) as
/// `STATICALLY_LINKED` and refusing every `INSTALL` (as a build with `ENABLE_EXTENSION_LOAD=OFF`
/// does):
/// - `INSTALL spatial; LOAD spatial; SELECT ST_Point(1, 2);` and `INSTALL spatial FROM core;`
///   and `INSTALL sqlite;` succeed, with each skip recorded in `run.engine.skipped_installs` and
///   the Protocol files unchanged;
/// - `FORCE INSTALL spatial;` is not skipped and fails with DuckDB's installer-disabled error;
/// - `INSTALL spatial FROM community;` is refused as unvetted and never skipped;
/// - `INSTALL excel;` (not statically linked) is not skipped and fails with DuckDB's error;
/// - on the release DuckDB (where spatial is not statically linked), the same spatial step does
///   not skip `INSTALL spatial;`.
#[test]
fn a_duckdb_with_spatial_statically_linked_skips_install_spatial_and_keeps_force_and_community() {
    let duckdb = real_duckdb();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Check if the ambient DuckDB already has `spatial.duckdb_extension` installed; if so, copy
    // it into our isolated HOME so real `LOAD spatial; SELECT ST_Point(1, 2);` executes offline.
    let ask_ambient = |sql: &str| {
        let out = Command::new(&duckdb)
            .env("DUCKDB_AGENT_MODE", "0")
            .args(["-init", "/dev/null", "-noheader", "-list", "-c", sql])
            .output()
            .expect("real duckdb");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let spatial_path = PathBuf::from(ask_ambient(
        "SELECT install_path FROM duckdb_extensions() WHERE extension_name = 'spatial' AND installed AND install_path <> '(BUILT-IN)';",
    ));
    let has_spatial = spatial_path.is_file();
    if has_spatial {
        let version = ask_ambient("SELECT version();");
        let platform = ask_ambient("SELECT platform FROM pragma_platform();");
        let keep = home.join(format!(".duckdb/extensions/{version}/{platform}"));
        fs::create_dir_all(&keep).unwrap();
        fs::copy(&spatial_path, keep.join("spatial.duckdb_extension")).unwrap();
        let info = PathBuf::from(format!("{}.info", spatial_path.display()));
        if info.is_file() {
            fs::copy(&info, keep.join("spatial.duckdb_extension.info")).unwrap();
        }
    }

    // Wrapper around real DuckDB v2.0.0 simulating a build with `spatial` and `sqlite` compiled
    // in and `ENABLE_EXTENSION_LOAD=OFF` (every INSTALL reaching `-f` fails).
    let managed = dir.path().join("duckdb-managed");
    let seen_dir = dir.path().join("seen");
    fs::create_dir_all(&seen_dir).unwrap();
    let run_real_spatial = if has_spatial { "1" } else { "0" };
    fs::write(
        &managed,
        format!(
            r#"#!/bin/sh
if [ "$1" = "-no-init" ]; then
  exec '{duckdb}' "$@"
fi
if [ "$1" = "-noheader" ]; then
  case "$4" in
    *STATICALLY_LINKED*)
      printf 'arc-answer:spatial\narc-answer:sqlite\narc-answer:sqlite_scanner\n'
      exit 0
      ;;
  esac
  exec '{duckdb}' "$@"
fi
if [ "$2" = "-f" ]; then
  base=$(basename "$3")
  cp "$3" '{seen}'/"$base"
  if grep -qiE '(^|[;[:space:]])(force[[:space:]]+)?install[[:space:]]' "$3"; then
    echo 'Invalid Input Error: Installing external extensions is not supported: this build does not link the loadable_extensions library' >&2
    exit 1
  fi
  if [ "{run_real_spatial}" = "1" ]; then
    exec '{duckdb}' "$@"
  fi
  exit 0
fi
exec '{duckdb}' "$@"
"#,
            duckdb = duckdb.display(),
            seen = seen_dir.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&managed, fs::Permissions::from_mode(0o755)).unwrap();

    let run_with = |bin: &Path, protocol: &Protocol| {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(protocol.project())
            .arg("run")
            .env("ARC_DUCKDB_BIN", bin)
            .env("HOME", &home)
            .env("ARCFORM_HISTORY_DIR", protocol.root.path().join("history"))
            .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .output()
            .expect("spawn arc run")
    };

    // 1. INSTALL spatial, INSTALL spatial FROM core, INSTALL sqlite (alias), and an on_init hook.
    let geo_sql = "INSTALL spatial; LOAD spatial;\nCREATE TABLE pts AS SELECT ST_AsText(ST_Point(1, 2)) AS wkt;\n";
    let core_sql =
        "INSTALL spatial FROM core;\nINSTALL sqlite;\nCREATE TABLE ok AS SELECT 1 AS v;\n";
    let hook_sql = "INSTALL spatial;\n";
    let protocol = Protocol::with(
        "name: managed\ndb: managed.duckdb\nhooks:\n  on_init:\n    name: init\n    sql: models/init.sql\nsteps:\n  - name: geo\n    sql: models/geo.sql\n  - name: more\n    sql: models/more.sql\n",
        &[
            ("models/init.sql".into(), hook_sql),
            ("models/geo.sql".into(), geo_sql),
            ("models/more.sql".into(), core_sql),
        ],
    );
    let out = run_with(&managed, &protocol);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "managed run failed:\n{stderr}");

    // Protocol files on disk are unchanged.
    assert_eq!(
        fs::read_to_string(protocol.project().join("models/geo.sql")).unwrap(),
        geo_sql
    );
    assert_eq!(
        fs::read_to_string(protocol.project().join("models/more.sql")).unwrap(),
        core_sql
    );
    assert_eq!(
        fs::read_to_string(protocol.project().join("models/init.sql")).unwrap(),
        hook_sql
    );

    // The copies handed to DuckDB had the INSTALL statements blanked out while preserving lines.
    assert_eq!(
        fs::read_to_string(seen_dir.join("geo.sql")).unwrap(),
        "                 LOAD spatial;\nCREATE TABLE pts AS SELECT ST_AsText(ST_Point(1, 2)) AS wkt;\n"
    );

    // When spatial is installed locally, real DuckDB executed ST_Point(1, 2).
    if has_spatial {
        let conn = duckdb::Connection::open(protocol.project().join("managed.duckdb")).unwrap();
        let wkt: String = conn
            .query_row("SELECT wkt FROM pts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(wkt, "POINT (1 2)");
    }

    // All four skips are recorded in execution order.
    let record = protocol.record();
    assert_eq!(
        record["run"]["engine"]["skipped_installs"],
        serde_json::json!([
            {
                "place": "hook on_init 'init'",
                "step": null,
                "file": "models/init.sql",
                "extension": "spatial",
                "statement": "INSTALL spatial;",
                "line": 1,
                "byte_range": [0, 16],
            },
            {
                "place": "step 'geo'",
                "step": "geo",
                "file": "models/geo.sql",
                "extension": "spatial",
                "statement": "INSTALL spatial;",
                "line": 1,
                "byte_range": [0, 16],
            },
            {
                "place": "step 'more'",
                "step": "more",
                "file": "models/more.sql",
                "extension": "spatial",
                "statement": "INSTALL spatial FROM core;",
                "line": 1,
                "byte_range": [0, 26],
            },
            {
                "place": "step 'more'",
                "step": "more",
                "file": "models/more.sql",
                "extension": "sqlite",
                "statement": "INSTALL sqlite;",
                "line": 2,
                "byte_range": [27, 42],
            },
        ])
    );

    // 2. FORCE INSTALL spatial is NOT skipped and fails on the managed build.
    let force_protocol = Protocol::steps(&[("f", "FORCE INSTALL spatial;\n")]);
    let force_out = run_with(&managed, &force_protocol);
    let force_stderr = String::from_utf8_lossy(&force_out.stderr);
    assert_eq!(force_out.status.code(), Some(2), "{force_stderr}");
    assert!(
        force_stderr.contains("Installing external extensions is not supported"),
        "FORCE INSTALL must reach DuckDB unskipped:\n{force_stderr}"
    );
    assert!(
        force_protocol.record()["run"]["engine"]
            .get("skipped_installs")
            .is_none()
    );

    // 3. INSTALL spatial FROM community is refused as unvetted, never skipped.
    let community_protocol = Protocol::steps(&[("c", "INSTALL spatial FROM community;\n")]);
    let community_out = run_with(&managed, &community_protocol);
    let community_stderr = String::from_utf8_lossy(&community_out.stderr);
    assert_eq!(community_out.status.code(), Some(1), "{community_stderr}");
    assert!(
        community_stderr.contains("is not on the vetted list"),
        "INSTALL spatial FROM community must be refused:\n{community_stderr}"
    );

    // 4. An extension that is NOT statically linked (`excel`) is NOT skipped.
    let other_protocol = Protocol::steps(&[("e", "INSTALL excel;\n")]);
    let other_out = run_with(&managed, &other_protocol);
    let other_stderr = String::from_utf8_lossy(&other_out.stderr);
    assert_eq!(other_out.status.code(), Some(2), "{other_stderr}");
    assert!(
        other_stderr.contains("Installing external extensions is not supported"),
        "non-statically-linked INSTALL must reach DuckDB unskipped:\n{other_stderr}"
    );

    // 5. On the release DuckDB (where spatial is NOT statically linked), INSTALL spatial runs
    //    unskipped and `skipped_installs` is absent from the run log.
    if has_spatial {
        let release_protocol = Protocol::with(
            "name: release\ndb: release.duckdb\nsteps:\n  - name: geo\n    sql: models/geo.sql\n",
            &[("models/geo.sql".into(), geo_sql)],
        );
        let rel_out = run_with(&duckdb, &release_protocol);
        let rel_stderr = String::from_utf8_lossy(&rel_out.stderr);
        assert_eq!(rel_out.status.code(), Some(0), "{rel_stderr}");
        let rel_record = release_protocol.record();
        assert!(
            rel_record["run"]["engine"]
                .get("skipped_installs")
                .is_none(),
            "release DuckDB must not skip INSTALL spatial: {}",
            rel_record["run"]["engine"]
        );
        let conn =
            duckdb::Connection::open(release_protocol.project().join("release.duckdb")).unwrap();
        let wkt: String = conn
            .query_row("SELECT wkt FROM pts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(wkt, "POINT (1 2)");
    }
}

// ---- Query.Farm repository ----

#[test]
fn query_farm_repository_and_load_from_guard_admits_the_five_and_refuses_the_rest() {
    let repo_setup = query_farm_repo_sql();

    // All five vetted Query.Farm extensions are admitted with pinned keys and LOAD FROM.
    for name in [
        "json_schema",
        "minijinja",
        "rapidfuzz",
        "stochastic",
        "textplot",
    ] {
        let sql =
            format!("{repo_setup}INSTALL {name} FROM query_farm;\nLOAD {name} FROM query_farm;\n");
        Protocol::steps(&[("s", &sql)])
            .run(VETTED_ON)
            .assert_not_refused(name, &["s.sql"]);
    }

    // Swapped key order, USING PUBLIC KEYS, LOAD FROM alone, and `SELECT load x FROM t` are admitted.
    let swapped = format!(
        "SET allow_extension_repositories = 'allowed';\n\
         CREATE EXTENSION REPOSITORY IF NOT EXISTS query_farm \
         WITH PREFIX 'https://duckdb-extensions.query.farm' \
         USING PUBLIC KEYS '{QUERY_FARM_KEY_2}', '{QUERY_FARM_KEY_1}';\n\
         LOAD textplot FROM query_farm;\n\
         SELECT load x FROM my_table;\n"
    );
    Protocol::steps(&[("s", &swapped)])
        .run(VETTED_ON)
        .assert_not_refused("swapped keys and select load alias", &["s.sql"]);

    // Refused cases: shellfs, http_client, cross-source mismatches, bad repo statements,
    // and extension_repository_directory.
    for (label, sql, needle) in [
        (
            "install shellfs from query_farm",
            format!("{repo_setup}INSTALL shellfs FROM query_farm;\n"),
            "shellfs is not on the vetted list",
        ),
        (
            "load shellfs from query_farm",
            "LOAD shellfs FROM query_farm;\n".to_string(),
            "shellfs is not on the vetted list",
        ),
        (
            "install http_client from query_farm",
            format!("{repo_setup}INSTALL http_client FROM query_farm;\n"),
            "http_client is not on the vetted list",
        ),
        (
            "load http_client from query_farm",
            "LOAD http_client FROM query_farm;\n".to_string(),
            "http_client is not on the vetted list",
        ),
        (
            "install rapidfuzz from community",
            "INSTALL rapidfuzz FROM community;\n".to_string(),
            "rapidfuzz is vetted from query_farm, not community",
        ),
        (
            "load rapidfuzz from community",
            "LOAD rapidfuzz FROM community;\n".to_string(),
            "rapidfuzz is vetted from query_farm, not community",
        ),
        (
            "install zipfs from query_farm",
            format!("{repo_setup}INSTALL zipfs FROM query_farm;\n"),
            "zipfs is vetted from community, not query_farm",
        ),
        (
            "load zipfs from query_farm",
            "LOAD zipfs FROM query_farm;\n".to_string(),
            "zipfs is vetted from community, not query_farm",
        ),
        (
            "load from unknown repository",
            "LOAD textplot FROM other_repo;\n".to_string(),
            "loads textplot from the repository other_repo",
        ),
        (
            "load from address",
            "LOAD textplot FROM 'https://example.org';\n".to_string(),
            "loads textplot from the address 'https://example.org'",
        ),
        (
            "create repo without USING PUBLIC KEY",
            "SET allow_extension_repositories = 'allowed';\n\
             CREATE OR REPLACE EXTENSION REPOSITORY query_farm \
             WITH PREFIX 'https://duckdb-extensions.query.farm';\n"
                .to_string(),
            "without pinning both Query.Farm public keys with USING PUBLIC KEY",
        ),
        (
            "create repo with only one key",
            format!(
                "SET allow_extension_repositories = 'allowed';\n\
                 CREATE OR REPLACE EXTENSION REPOSITORY query_farm \
                 WITH PREFIX 'https://duckdb-extensions.query.farm' \
                 USING PUBLIC KEY '{QUERY_FARM_KEY_1}';\n"
            ),
            "without pinning both Query.Farm public keys",
        ),
        (
            "create repo with an extra foreign key",
            format!(
                "SET allow_extension_repositories = 'allowed';\n\
                 CREATE OR REPLACE EXTENSION REPOSITORY query_farm \
                 WITH PREFIX 'https://duckdb-extensions.query.farm' \
                 USING PUBLIC KEY '{QUERY_FARM_KEY_1}', '{QUERY_FARM_KEY_2}', 'AAAA';\n"
            ),
            "without pinning both Query.Farm public keys",
        ),
        (
            "create repo with wrong prefix",
            format!(
                "SET allow_extension_repositories = 'allowed';\n\
                 CREATE OR REPLACE EXTENSION REPOSITORY query_farm \
                 WITH PREFIX 'https://evil.example' \
                 USING PUBLIC KEY '{QUERY_FARM_KEY_1}', '{QUERY_FARM_KEY_2}';\n"
            ),
            "with prefix 'https://evil.example'",
        ),
        (
            "create another repository",
            format!(
                "SET allow_extension_repositories = 'allowed';\n\
                 CREATE EXTENSION REPOSITORY other \
                 WITH PREFIX 'https://duckdb-extensions.query.farm' \
                 USING PUBLIC KEY '{QUERY_FARM_KEY_1}', '{QUERY_FARM_KEY_2}';\n"
            ),
            "only query_farm is vetted",
        ),
        (
            "extension_repository_directory setting",
            "SET extension_repository_directory = '/tmp/repos';\n".to_string(),
            "names the setting extension_repository_directory",
        ),
    ] {
        let run = Protocol::steps(&[("s", &sql)]).run(VETTED_ON);
        run.assert_refused(label);
        assert!(
            run.stderr.contains(needle),
            "[{label}] expected {needle:?} in:\n{}",
            run.stderr
        );
    }
}

#[test]
fn real_duckdb_pins_verifies_and_records_query_farm_extensions() {
    let duckdb = real_duckdb();
    let home = tempfile::tempdir().unwrap();
    let ask = |sql: &str| {
        let out = Command::new(&duckdb)
            .env("DUCKDB_AGENT_MODE", "0")
            .env("HOME", home.path())
            .args(["-init", "/dev/null", "-noheader", "-list", "-c", sql])
            .output()
            .expect("real duckdb");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let version = ask("SELECT version();");
    let platform = ask("SELECT platform FROM pragma_platform();");

    // Stage both a stale main-directory community stub AND the real `repositories/query_farm/`
    // file so this proves DuckDB's main-directory `duckdb_extensions()` row never shadows the
    // Query.Farm file in the pin check or run log.
    let stale_community = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/textplot.duckdb_extension"
    ));
    fs::create_dir_all(stale_community.parent().unwrap()).unwrap();
    fs::write(&stale_community, b"stale-community-stub-must-be-ignored").unwrap();

    let ext_path = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/repositories/query_farm/textplot.duckdb_extension"
    ));
    fs::create_dir_all(ext_path.parent().unwrap()).unwrap();
    fs::write(&ext_path, b"pinned-query-farm-textplot-v1").unwrap();
    let pin = sha256(&ext_path);

    let sql = format!(
        "{}INSTALL textplot FROM query_farm;\nCREATE TABLE out AS SELECT 1 AS ok;\n",
        query_farm_repo_sql()
    );
    let yaml = format!(
        "name: qf\ndb: qf.duckdb\nextensions:\n  textplot:\n    {version}:\n      {platform}: {pin}\nsteps:\n  - name: s\n    sql: models/s.sql\n"
    );
    let protocol = Protocol::with(&yaml, &[("models/s.sql".into(), &sql)]);
    let run_arc = |protocol: &Protocol| {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(protocol.project())
            .arg("run")
            .env("ARC_DUCKDB_BIN", &duckdb)
            .env("HOME", home.path())
            .env("ARCFORM_HISTORY_DIR", protocol.root.path().join("history"))
            .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .output()
            .expect("spawn arc run")
    };

    // 1. Matching pin succeeds, writes repo.json with both pinned keys, and records hash + repo.
    let out = run_arc(&protocol);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "matching pin failed:\n{stderr}");
    assert!(!stderr.contains("no pin"), "should be pinned:\n{stderr}");

    let repo_json_path = home
        .path()
        .join(".duckdb/extension_repositories/query_farm.duckdb_extension.repo.json");
    let repo_json = fs::read_to_string(&repo_json_path).expect("repo json written");
    assert!(repo_json.contains(QUERY_FARM_KEY_1), "{repo_json}");
    assert!(repo_json.contains(QUERY_FARM_KEY_2), "{repo_json}");

    let record = protocol.record();
    assert_eq!(
        record["run"]["engine"]["extensions"],
        serde_json::json!([{
            "name": "textplot",
            "repository": "query_farm",
            "version": null,
            "sha256": pin,
        }])
    );

    // 2. A one-byte change on disk is refused before any step runs.
    fs::write(&ext_path, b"tampered-query-farm-textplot").unwrap();
    let tampered = sha256(&ext_path);
    let protocol2 = Protocol::with(&yaml, &[("models/s.sql".into(), &sql)]);
    let out2 = run_arc(&protocol2);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert_eq!(
        out2.status.code(),
        Some(1),
        "tampered file must refuse:\n{stderr2}"
    );
    for needle in ["textplot", &pin, &tampered, "arc upgrade textplot"] {
        assert!(
            stderr2.contains(needle),
            "refusal should name {needle:?}:\n{stderr2}"
        );
    }

    // 3. Replacing the file mid-run (after pre-run check passes) fails the run at exit 2.
    fs::write(&ext_path, b"pinned-query-farm-textplot-v1").unwrap();
    let mid_yaml = format!(
        "name: qf_mid\ndb: qf_mid.duckdb\nextensions:\n  textplot:\n    {version}:\n      {platform}: {pin}\nsteps:\n  - name: s\n    sql: models/s.sql\n  - name: tamper\n    command: \"printf 'replaced-mid-run' > '{}'\"\n",
        ext_path.display()
    );
    let protocol3 = Protocol::with(&mid_yaml, &[("models/s.sql".into(), &sql)]);
    let out3 = run_arc(&protocol3);
    let stderr3 = String::from_utf8_lossy(&out3.stderr);
    assert_eq!(
        out3.status.code(),
        Some(2),
        "mid-run tamper must fail with exit 2:\n{stderr3}"
    );
    assert!(
        stderr3.contains("changed during the run") && stderr3.contains("textplot"),
        "{stderr3}"
    );
}

#[test]
fn arc_upgrade_pins_a_query_farm_extension_with_pinned_keys_and_refuses_shellfs_and_http_client() {
    let pinned = Pinned::new(ONE_STEP, "");
    let before = pinned.manifest();

    // shellfs and http_client stay refused before touching DuckDB.
    for refused in ["shellfs", "http_client"] {
        let up = pinned.upgrade(Registry::Serves, refused);
        assert_eq!(up.code, Some(1), "[{refused}] {}", up.stderr);
        assert!(up.stderr.contains(refused), "{}", up.stderr);
        assert!(up.engine_calls.is_empty(), "[{refused}] DuckDB not asked");
        assert_eq!(pinned.manifest(), before);
    }

    // Fake engine verifying arc passes pinned keys and FORCE INSTALL / LOAD FROM query_farm,
    // and staging the binary under repositories/query_farm/textplot.duckdb_extension.
    let ext_root = pinned.protocol.root.path().join("qf_ext");
    let ext_file = ext_root
        .join("v2.0.0")
        .join(PLATFORM)
        .join("repositories/query_farm/textplot.duckdb_extension");
    fs::create_dir_all(ext_file.parent().unwrap()).unwrap();
    let seen_sql = pinned.protocol.root.path().join("upgrade_sql.log");
    let fake = format!(
        "case \"$1\" in\n\
         --version) echo 'v2.0.0 (fake) 0000000000' ;;\n\
         -noheader)\n\
           sql=\"$4\"\n\
           printf '%s\\n' \"$sql\" >> '{seen}'\n\
           case \"$sql\" in\n\
             *pragma_platform*) echo 'arc-answer:{PLATFORM}' ;;\n\
           esac\n\
           case \"$sql\" in\n\
             *\"FORCE INSTALL textplot FROM query_farm; LOAD textplot FROM query_farm;\"*)\n\
               printf 'query-farm-served-textplot' > '{file}'\n\
               echo 'arc-answer:version\tv2.0.0'\n\
               echo 'arc-answer:platform\t{PLATFORM}'\n\
               echo 'arc-answer:ext_dir\t{root}'\n\
               ;;\n\
           esac\n\
           ;;\n\
         esac\n",
        seen = seen_sql.display(),
        file = ext_file.display(),
        root = ext_root.display(),
    );

    let up = pinned.protocol.arc_on(&fake, &["upgrade", "textplot"]);
    assert_eq!(up.code, Some(0), "{}", up.stderr);
    let expected_pin = sha256(&ext_file);
    assert!(
        up.stdout.contains("Query.Farm's repository") && up.stdout.contains(&expected_pin),
        "{}",
        up.stdout
    );
    let sql_sent = fs::read_to_string(&seen_sql).unwrap();
    for needle in [
        "SET allow_extension_repositories = 'allowed';",
        "CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX 'https://duckdb-extensions.query.farm' USING PUBLIC KEY",
        QUERY_FARM_KEY_1,
        QUERY_FARM_KEY_2,
        "FORCE INSTALL textplot FROM query_farm; LOAD textplot FROM query_farm;",
    ] {
        assert!(
            sql_sent.contains(needle),
            "arc upgrade must send {needle:?}, got:\n{sql_sent}"
        );
    }
    let manifest_after = String::from_utf8(pinned.manifest()).unwrap();
    assert!(
        manifest_after.ends_with(&format!(
            "extensions:\n  textplot:\n    v2.0.0:\n      {PLATFORM}: {expected_pin}\n"
        )),
        "{manifest_after}"
    );

    // Second run keeps the pin unchanged.
    let up2 = pinned.protocol.arc_on(&fake, &["upgrade", "textplot"]);
    assert_eq!(up2.code, Some(0), "{}", up2.stderr);
    assert!(
        up2.stdout.contains("pinned")
            && up2.stdout.contains("already")
            && up2.stdout.contains("Query.Farm's repository"),
        "{}",
        up2.stdout
    );
}

/// Deterministic, zero-network end-to-end tests of declared `step.extensions` against real
/// DuckDB v2.0.1: `--offline` / `ARCFORM_OFFLINE=1` refusals, statically linked `-cmd` preload,
/// offline refusal when `query_farm` repository keys are unregistered, and refusal of a locally
/// staged unvetted extension.
#[test]
fn real_duckdb_declared_step_extensions_offline_preload_and_unvetted() {
    let duckdb = real_duckdb();
    let home = tempfile::tempdir().unwrap();
    let ask = |db: Option<&Path>, sql: &str| {
        let mut cmd = Command::new(&duckdb);
        cmd.env("DUCKDB_AGENT_MODE", "0").env("HOME", home.path());
        if let Some(db) = db {
            cmd.arg(db);
        }
        let out = cmd
            .args(["-init", "/dev/null", "-noheader", "-list", "-c", sql])
            .output()
            .expect("real duckdb");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let version = ask(None, "SELECT version();");
    let platform = ask(None, "SELECT platform FROM pragma_platform();");

    let run_arc = |protocol: &Protocol, args: &[&str], extra_env: &[(&str, &str)]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(protocol.project())
            .args(args)
            .env("ARC_DUCKDB_BIN", &duckdb)
            .env("HOME", home.path())
            .env("ARCFORM_HISTORY_DIR", protocol.root.path().join("history"))
            .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .env_remove("ARCFORM_OFFLINE");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn arc run")
    };

    // 1. Offline (--offline and ARCFORM_OFFLINE=1) refuses missing core extension `fts`
    //    before step 1 without touching the network, and names an existing remedy.
    let fts_yaml = "\
name: fts_offline
db: fts.duckdb
steps:
  - name: stem_step
    sql: models/stem.sql
    extensions:
      - fts
";
    let fts_ext_path = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/fts.duckdb_extension"
    ));

    for (args, env) in [
        (&["run", "--offline"][..], &[][..]),
        (&["run"][..], &[("ARCFORM_OFFLINE", "1")][..]),
    ] {
        let p = Protocol::with(fts_yaml, &[("models/stem.sql".into(), "SELECT 1;\n")]);
        let out = run_arc(&p, args, env);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "offline must refuse:\n{stderr}");
        assert!(
            stderr.contains("fts")
                && stderr.contains("offline")
                && stderr.contains("without --offline"),
            "expected offline refusal naming remedy:\n{stderr}"
        );
        assert!(
            !stderr.contains("arc extensions ensure"),
            "must not name a non-existent subcommand:\n{stderr}"
        );
        assert!(!fts_ext_path.exists(), "offline must not install fts");
    }

    // 2. Statically linked `json` succeeds completely offline via `-cmd "LOAD json;"` preload
    //    and records `json` in run.engine.extensions.
    let json_yaml = "\
name: json_static
db: json.duckdb
steps:
  - name: extract
    sql: models/extract.sql
    extensions:
      - json
";
    let json_p = Protocol::with(
        json_yaml,
        &[(
            "models/extract.sql".into(),
            "CREATE TABLE out AS SELECT json_extract_string('{\"k\":\"ok\"}', '$.k') AS v;\n",
        )],
    );
    let out = run_arc(&json_p, &["run", "--offline"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "statically linked json should run offline:\n{stderr}"
    );
    assert_eq!(
        ask(
            Some(&json_p.project().join("json.duckdb")),
            "SELECT v FROM out;"
        ),
        "ok"
    );
    let json_record = json_p.record();
    let json_exts = json_record["run"]["engine"]["extensions"]
        .as_array()
        .expect("run.engine.extensions array");
    assert!(
        json_exts.iter().any(|e| e["name"] == "json"),
        "expected json recorded in run.engine.extensions: {json_exts:?}"
    );

    // 3. Staged Query.Farm extension file WITHOUT pinned `query_farm` repository registered
    //    is refused offline (must not trust an unregistered or unpinned repo).
    let qf_path = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/repositories/query_farm/textplot.duckdb_extension"
    ));
    fs::create_dir_all(qf_path.parent().unwrap()).unwrap();
    fs::write(&qf_path, b"staged-textplot").unwrap();
    let qf_yaml = "\
name: qf_offline
db: qf.duckdb
steps:
  - name: chart
    sql: models/chart.sql
    extensions:
      - textplot
";
    let qf_p = Protocol::with(qf_yaml, &[("models/chart.sql".into(), "SELECT 1;\n")]);
    let out = run_arc(&qf_p, &["run", "--offline"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "unregistered query_farm repo must refuse offline:\n{stderr}"
    );
    assert!(
        stderr.contains("query_farm") && stderr.contains("offline"),
        "expected query_farm offline refusal:\n{stderr}"
    );

    // 4. Unvetted extension `anofox_forecast` is refused before step 1 even when a file sits
    //    in DuckDB's extension directory.
    let unvetted_ext = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/anofox_forecast.duckdb_extension"
    ));
    fs::write(&unvetted_ext, b"unvetted-extension-bytes").unwrap();
    let unvetted_yaml = "\
name: unvetted_declared
db: bad.duckdb
steps:
  - name: forecast
    sql: models/f.sql
    extensions:
      - anofox_forecast
";
    let unvetted_p = Protocol::with(unvetted_yaml, &[("models/f.sql".into(), "SELECT 1;\n")]);
    let out = run_arc(&unvetted_p, &["run"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "unvetted declared extension must refuse:\n{stderr}"
    );
    assert!(
        stderr.contains("forecast") && stderr.contains("anofox_forecast"),
        "refusal must name step and extension:\n{stderr}"
    );
}

#[test]
#[ignore = "not run by CI: installs live fts, webbed, and textplot builds from external registries over the network"]
fn real_duckdb_declared_step_extensions_install_preload_pin_and_offline() {
    let duckdb = real_duckdb();
    let home = tempfile::tempdir().unwrap();
    let ask = |db: Option<&Path>, sql: &str| {
        let mut cmd = Command::new(&duckdb);
        cmd.env("DUCKDB_AGENT_MODE", "0").env("HOME", home.path());
        if let Some(db) = db {
            cmd.arg(db);
        }
        let out = cmd
            .args(["-init", "/dev/null", "-noheader", "-list", "-c", sql])
            .output()
            .expect("real duckdb");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let version = ask(None, "SELECT version();");
    let platform = ask(None, "SELECT platform FROM pragma_platform();");

    let run_arc = |protocol: &Protocol, args: &[&str], extra_env: &[(&str, &str)]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(protocol.project())
            .args(args)
            .env("ARC_DUCKDB_BIN", &duckdb)
            .env("HOME", home.path())
            .env("ARCFORM_HISTORY_DIR", protocol.root.path().join("history"))
            .env("ARCFORM_DB_DIR", protocol.root.path().join("db"))
            .env_remove("ARC_ALLOW_UNTESTED_ENGINE")
            .env_remove("ARCFORM_OFFLINE");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn arc run")
    };

    // 1. Offline (--offline and ARCFORM_OFFLINE=1) refuses missing core extension `fts`
    //    before step 1 without installing it.
    let fts_no_load_yaml = "\
name: fts_test
db: fts.duckdb
steps:
  - name: stem_step
    sql: models/stem.sql
    extensions:
      - fts
";
    let fts_no_load_sql = "CREATE TABLE out AS SELECT stem('running', 'english') AS s;\n";
    let fts_ext_path = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/fts.duckdb_extension"
    ));

    let offline_p = Protocol::with(
        fts_no_load_yaml,
        &[("models/stem.sql".into(), fts_no_load_sql)],
    );
    let out = run_arc(&offline_p, &["run", "--offline"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "--offline must refuse:\n{stderr}"
    );
    assert!(
        stderr.contains("fts") && stderr.contains("offline"),
        "expected offline refusal for fts:\n{stderr}"
    );
    assert!(!fts_ext_path.exists(), "--offline must not install fts");

    let env_offline_p = Protocol::with(
        fts_no_load_yaml,
        &[("models/stem.sql".into(), fts_no_load_sql)],
    );
    let out = run_arc(&env_offline_p, &["run"], &[("ARCFORM_OFFLINE", "1")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "ARCFORM_OFFLINE=1 must refuse:\n{stderr}"
    );
    assert!(
        stderr.contains("fts") && stderr.contains("offline"),
        "expected offline refusal for fts:\n{stderr}"
    );
    assert!(
        !fts_ext_path.exists(),
        "ARCFORM_OFFLINE=1 must not install fts"
    );

    // 2. --no-download-assets stays packs-only and allows installing `fts`, preloading via
    //    `-cmd` so SQL without `LOAD fts;` succeeds, and recording `fts` in run.engine.extensions.
    let fts_p = Protocol::with(
        fts_no_load_yaml,
        &[("models/stem.sql".into(), fts_no_load_sql)],
    );
    let out = run_arc(&fts_p, &["run", "--no-download-assets"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "fts preload run failed:\n{stderr}"
    );
    assert_eq!(
        ask(
            Some(&fts_p.project().join("fts.duckdb")),
            "SELECT s FROM out;"
        ),
        "run"
    );
    let fts_record = fts_p.record();
    let fts_exts = fts_record["run"]["engine"]["extensions"]
        .as_array()
        .expect("run.engine.extensions array");
    assert!(
        fts_exts
            .iter()
            .any(|e| e["name"] == "fts" && e["repository"] == "core" && e["sha256"].is_string()),
        "expected fts recorded in run.engine.extensions: {fts_exts:?}"
    );

    // 3. Repeated `LOAD fts;` inside step SQL alongside `step.extensions: [fts]` succeeds
    //    as an idempotent no-op.
    let fts_with_load_p = Protocol::with(
        fts_no_load_yaml,
        &[(
            "models/stem.sql".into(),
            "LOAD fts;\nCREATE TABLE out AS SELECT stem('running', 'english') AS s;\n",
        )],
    );
    let out = run_arc(&fts_with_load_p, &["run"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "fts with LOAD failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        ask(
            Some(&fts_with_load_p.project().join("fts.duckdb")),
            "SELECT s FROM out;"
        ),
        "run"
    );

    // 4. Community extension `webbed`: unpinned warns & installs/preloads; pinned matches;
    //    mismatched pin refuses with exit 1; mid-run tamper fails with exit 2.
    let webbed_unpinned_yaml = "\
name: webbed_test
db: webbed.duckdb
steps:
  - name: parse_xml
    sql: models/xml.sql
    extensions:
      - webbed
";
    let webbed_sql = "CREATE TABLE out AS SELECT xml_extract_text('<a>hi</a>', '/a') AS v;\n";
    let webbed_p = Protocol::with(
        webbed_unpinned_yaml,
        &[("models/xml.sql".into(), webbed_sql)],
    );
    let out = run_arc(&webbed_p, &["run"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "unpinned webbed run failed:\n{stderr}"
    );
    assert!(
        stderr.contains("arc upgrade webbed"),
        "expected unpinned warning:\n{stderr}"
    );
    assert_eq!(
        ask(
            Some(&webbed_p.project().join("webbed.duckdb")),
            "SELECT v FROM out;"
        ),
        "[hi]"
    );
    let webbed_ext_path = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/webbed.duckdb_extension"
    ));
    let webbed_pin = sha256(&webbed_ext_path);
    let webbed_pinned_yaml = format!(
        "name: webbed_pin\ndb: webbed.duckdb\nextensions:\n  webbed:\n    {version}:\n      {platform}: {webbed_pin}\nsteps:\n  - name: parse_xml\n    sql: models/xml.sql\n    extensions:\n      - webbed\n"
    );
    let webbed_pin_p = Protocol::with(
        &webbed_pinned_yaml,
        &[("models/xml.sql".into(), webbed_sql)],
    );
    let out = run_arc(&webbed_pin_p, &["run"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "pinned webbed run failed:\n{stderr}"
    );
    assert!(
        !stderr.contains("no pin"),
        "pinned webbed should not warn unpinned:\n{stderr}"
    );

    let bad_pin = "0".repeat(64);
    let webbed_bad_pin_yaml = format!(
        "name: webbed_bad\ndb: webbed.duckdb\nextensions:\n  webbed:\n    {version}:\n      {platform}: {bad_pin}\nsteps:\n  - name: parse_xml\n    sql: models/xml.sql\n    extensions:\n      - webbed\n"
    );
    let webbed_bad_p = Protocol::with(
        &webbed_bad_pin_yaml,
        &[("models/xml.sql".into(), webbed_sql)],
    );
    let out = run_arc(&webbed_bad_p, &["run"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "bad pin must refuse with exit 1:\n{stderr}"
    );
    assert!(
        stderr.contains("arc upgrade webbed"),
        "bad pin refusal must name arc upgrade webbed:\n{stderr}"
    );

    let original_webbed = fs::read(&webbed_ext_path).unwrap();
    let webbed_tamper_yaml = format!(
        "name: webbed_tamper\ndb: webbed.duckdb\nextensions:\n  webbed:\n    {version}:\n      {platform}: {webbed_pin}\nsteps:\n  - name: parse_xml\n    sql: models/xml.sql\n    extensions:\n      - webbed\n  - name: tamper\n    command: \"printf 'tampered' > '{}'\"\n",
        webbed_ext_path.display()
    );
    let webbed_tamper_p = Protocol::with(
        &webbed_tamper_yaml,
        &[("models/xml.sql".into(), webbed_sql)],
    );
    let out = run_arc(&webbed_tamper_p, &["run"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "mid-run tamper must fail with exit 2:\n{stderr}"
    );
    assert!(
        stderr.contains("changed during the run") && stderr.contains("webbed"),
        "{stderr}"
    );
    fs::write(&webbed_ext_path, &original_webbed).unwrap();

    // 5. Query.Farm extension `textplot`: registers pinned-key repo, installs, preloads via
    //    `-cmd "LOAD textplot FROM query_farm;"`, and records in run.engine.extensions.
    let qf_yaml = "\
name: qf_declared
db: qf.duckdb
steps:
  - name: chart
    sql: models/chart.sql
    extensions:
      - textplot
";
    let qf_sql =
        "CREATE TABLE out AS SELECT tp_bar(5.0, min := 0.0, max := 10.0, width := 5) AS bar;\n";
    let qf_p = Protocol::with(qf_yaml, &[("models/chart.sql".into(), qf_sql)]);
    let out = run_arc(&qf_p, &["run"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "declared textplot run failed:\n{stderr}"
    );
    let bar = ask(
        Some(&qf_p.project().join("qf.duckdb")),
        "SELECT bar FROM out;",
    );
    assert!(!bar.is_empty(), "tp_bar output should be non-empty");
    let repo_json = fs::read_to_string(
        home.path()
            .join(".duckdb/extension_repositories/query_farm.duckdb_extension.repo.json"),
    )
    .expect("query_farm repo json written");
    assert!(repo_json.contains(QUERY_FARM_KEY_1), "{repo_json}");
    assert!(repo_json.contains(QUERY_FARM_KEY_2), "{repo_json}");
    let qf_record = qf_p.record();
    let qf_exts = qf_record["run"]["engine"]["extensions"]
        .as_array()
        .expect("run.engine.extensions array");
    assert!(
        qf_exts.iter().any(|e| {
            e["name"] == "textplot" && e["repository"] == "query_farm" && e["sha256"].is_string()
        }),
        "expected textplot recorded with query_farm repo and sha256: {qf_exts:?}"
    );

    // 6. Unvetted extension `anofox_forecast` is refused before step 1 even if a file sits
    //    in DuckDB's extension directory.
    let unvetted_ext = home.path().join(format!(
        ".duckdb/extensions/{version}/{platform}/anofox_forecast.duckdb_extension"
    ));
    fs::write(&unvetted_ext, b"unvetted-extension-bytes").unwrap();
    let unvetted_yaml = "\
name: unvetted_declared
db: bad.duckdb
steps:
  - name: forecast
    sql: models/f.sql
    extensions:
      - anofox_forecast
";
    let unvetted_p = Protocol::with(unvetted_yaml, &[("models/f.sql".into(), "SELECT 1;\n")]);
    let out = run_arc(&unvetted_p, &["run"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "unvetted declared extension must refuse:\n{stderr}"
    );
    assert!(
        stderr.contains("forecast") && stderr.contains("anofox_forecast"),
        "refusal must name step and extension:\n{stderr}"
    );
}
