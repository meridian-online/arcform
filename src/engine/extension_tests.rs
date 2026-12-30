use super::extension_pins::*;
use super::extension_scan::*;
use super::*;
use crate::duckdb_tokens::recorded::{self, record_program};
use crate::duckdb_tokens::tokenize_file;
use crate::manifest::Manifest;

/// [`super::extension_scan::scan_extension_sql`] on the tokens DuckDB v2.0.1 gives for `file`, as
/// [`recorded`] holds them.
fn scan_extension_sql(file: &[u8]) -> Vec<(ExtensionSql, usize)> {
    super::extension_scan::scan_extension_sql(&recorded::tokenize(file).expect("tokens"))
}

/// [`super::check_extension_installs`], with the tokens DuckDB v2.0.1 gives for each
/// file, as [`recorded`] holds them.
fn check_extension_installs(
    sql: &[ProtocolSql],
    engine_version: Option<&semver::Version>,
) -> Result<ExtensionInstalls> {
    super::check_extension_installs(sql, engine_version, &mock::MockEngine::new())
}

/// The findings of `sql`, without their lines.
fn scan(sql: &str) -> Vec<ExtensionSql> {
    scan_extension_sql(sql.as_bytes())
        .into_iter()
        .map(|(f, _)| f)
        .collect()
}

fn install(name: &str, from: InstallFrom) -> ExtensionSql {
    ExtensionSql::Install {
        name: name.to_string(),
        from,
    }
}

// ---- what the scan finds ----

#[test]
fn scan_reads_where_each_install_fetches_from() {
    assert_eq!(
        scan("INSTALL zipfs FROM community;"),
        vec![install("zipfs", InstallFrom::Community)]
    );
    assert_eq!(
        scan("INSTALL spatial FROM core; INSTALL excel; INSTALL x VERSION 'v1';"),
        vec![
            install("spatial", InstallFrom::Core),
            install("excel", InstallFrom::Core),
            install("x", InstallFrom::Core)
        ]
    );
    assert_eq!(
        scan("INSTALL zipfs FROM core_nightly;"),
        vec![install("zipfs", InstallFrom::Alias("core_nightly".into()))]
    );
    assert_eq!(
        scan("INSTALL zipfs FROM 'https://example.org/ext';"),
        vec![install(
            "zipfs",
            InstallFrom::Address("https://example.org/ext".into())
        )]
    );
}

#[test]
fn scan_compares_a_repository_as_written() {
    assert_eq!(
        scan("INSTALL zipfs FROM Community;"),
        vec![install("zipfs", InstallFrom::Alias("Community".into()))]
    );
    assert_eq!(
        scan(r#"INSTALL zipfs FROM "community";"#),
        vec![install("zipfs", InstallFrom::Community)]
    );
    assert_eq!(
        scan("INSTALL zipfs FROM 'community';"),
        vec![install("zipfs", InstallFrom::Address("community".into()))]
    );
}

#[test]
fn scan_lowercases_a_name_and_reads_force_and_any_case() {
    assert_eq!(
        scan("force install ANOFOX_forecast from community;"),
        vec![install("anofox_forecast", InstallFrom::Community)]
    );
    assert_eq!(
        scan(r#"INSTALL "ZIPFS" FROM community; INSTALL 'Rapidfuzz' FROM community;"#),
        vec![
            install("zipfs", InstallFrom::Community),
            install("rapidfuzz", InstallFrom::Community)
        ]
    );
    assert_eq!(
        scan(r#"INSTALL "from" FROM community;"#),
        vec![install("from", InstallFrom::Community)]
    );
}

#[test]
fn scan_finds_an_install_after_explain_analyze() {
    assert_eq!(
        scan("EXPLAIN ANALYZE INSTALL anofox_forecast FROM community;"),
        vec![install("anofox_forecast", InstallFrom::Community)]
    );
}

#[test]
fn scan_reads_a_name_holding_a_path_character_as_a_path() {
    assert_eq!(
        scan("INSTALL '/tmp/ext/zipfs.duckdb_extension';"),
        vec![ExtensionSql::InstallPath(
            "/tmp/ext/zipfs.duckdb_extension".into()
        )]
    );
    assert_eq!(
        scan(r#"INSTALL 'a.b'; INSTALL 'c\d'; INSTALL "e/f" FROM community;"#),
        vec![
            ExtensionSql::InstallPath("a.b".into()),
            ExtensionSql::InstallPath(r"c\d".into()),
            ExtensionSql::InstallPath("e/f".into())
        ]
    );
}

#[test]
fn scan_reads_a_load_of_a_name_holding_a_path_character_as_a_path() {
    assert_eq!(
        scan(r#"LOAD mlpack; LOAD '/tmp/x.duckdb_extension'; LOAD 'a.b'; LOAD "c\d";"#),
        vec![
            ExtensionSql::LoadPath("/tmp/x.duckdb_extension".into()),
            ExtensionSql::LoadPath("a.b".into()),
            ExtensionSql::LoadPath(r"c\d".into()),
        ]
    );
}

#[test]
fn scan_skips_what_is_not_an_install_statement() {
    assert_eq!(scan("SELECT t.install FROM community;"), vec![]);
    assert_eq!(scan("SELECT t.install x FROM community;"), vec![]);
    assert_eq!(scan("SELECT install FROM community;"), vec![]);
    assert_eq!(scan(r#"SELECT "install" x FROM community;"#), vec![]);
    assert_eq!(scan("INSTALL x FROM; INSTALL; INSTALL"), vec![]);
    assert_eq!(scan("LOAD zipfs; LOAD 'httpfs';"), vec![]);
    assert_eq!(
        scan(
            "-- INSTALL a FROM community;\n/* INSTALL b FROM community; */ SELECT 'INSTALL c FROM community';"
        ),
        vec![]
    );
}

#[test]
fn scan_finds_a_repository_setting_in_any_form() {
    assert_eq!(
        scan("SET custom_extension_repository = '/tmp/ext'; INSTALL zipfs;"),
        vec![
            ExtensionSql::Setting("custom_extension_repository".into()),
            install("zipfs", InstallFrom::Core)
        ]
    );
    assert_eq!(
        scan(
            r#"PRAGMA Autoinstall_Extension_Repository='x'; SET GLOBAL "custom_extension_repository" TO 'y';"#
        ),
        vec![
            ExtensionSql::Setting("autoinstall_extension_repository".into()),
            ExtensionSql::Setting("custom_extension_repository".into())
        ]
    );
    assert_eq!(
        scan("SELECT current_setting('custom_extension_repository');"),
        vec![]
    );
}

// DuckDB reads `core.example.com` after FROM as one repository name, one registered for
// that host, and not as the `core` it starts with.
#[test]
fn scan_reads_a_host_name_after_from_whole() {
    for (written, name) in [
        ("core.example.com", "core.example.com"),
        ("community.example.com", "community.example.com"),
        ("query_farm.example.com", "query_farm.example.com"),
        ("core-x.example.com", "core-x.example.com"),
    ] {
        assert_eq!(
            scan(&format!("INSTALL zipfs FROM {written};")),
            vec![install("zipfs", InstallFrom::Alias(name.into()))]
        );
        assert_eq!(
            scan(&format!("LOAD zipfs FROM {written};")),
            vec![ExtensionSql::Load {
                name: "zipfs".into(),
                from: InstallFrom::Alias(name.into()),
            }]
        );
    }
}

// A label can open with a digit, which DuckDB's tokenizer does not read as a word.
#[test]
fn scan_reads_a_host_name_with_a_digit_label() {
    for written in [
        "1.example.com",
        "3m.com",
        "core.3m.com",
        "a.1.com",
        "1-a.example.com",
        "core-1.example.com",
        "core.a-1b.com",
    ] {
        assert_eq!(
            scan(&format!("INSTALL zipfs FROM {written};")),
            vec![install("zipfs", InstallFrom::Alias(written.into()))]
        );
        assert_eq!(
            scan(&format!("LOAD zipfs FROM {written};")),
            vec![ExtensionSql::Load {
                name: "zipfs".into(),
                from: InstallFrom::Alias(written.into()),
            }]
        );
        assert_eq!(
            scan(&format!("CREATE EXTENSION REPOSITORY {written};")),
            vec![ExtensionSql::ExtensionRepository(RepoStatement::Refused(
                format!("creates the extension repository {written}; only query_farm is vetted")
            ))]
        );
    }
}

#[test]
fn scan_refuses_a_repository_named_by_its_host() {
    for written in [
        "example.com",
        "query_farm.example.com",
        "my-host.example.com",
    ] {
        assert_eq!(
            scan(&format!("CREATE EXTENSION REPOSITORY {written};")),
            vec![ExtensionSql::ExtensionRepository(RepoStatement::Refused(
                format!("creates the extension repository {written}; only query_farm is vetted")
            ))]
        );
    }
}

#[test]
fn scan_admits_only_a_setting_of_allow_extension_repositories_that_adds_no_host() {
    for sql in [
        "SET allow_extension_repositories = 'allowed';",
        "SET GLOBAL allow_extension_repositories TO 'hosts_only';",
        "SET allow_extension_repositories = forbidden",
        "SELECT current_setting('allow_extension_repositories');",
    ] {
        assert_eq!(scan(sql), vec![], "{sql}");
    }
    for sql in [
        "SET allow_extension_repositories = 'hosts';",
        "RESET allow_extension_repositories;",
        "SET allow_extension_repositories = getvariable('v');",
        "SET allow_extension_repositories = 'allowed' || '';",
        "PRAGMA \"Allow_Extension_Repositories\"='hosts';",
    ] {
        assert_eq!(
            scan(sql),
            vec![ExtensionSql::Setting("allow_extension_repositories".into())],
            "{sql}"
        );
    }
}

#[test]
fn scan_finds_the_extension_directory_setting_in_any_form() {
    assert_eq!(
        scan(
            r#"SET extension_directory = 'ext'; SET GLOBAL "Extension_Directory" TO 'x'; PRAGMA extension_directory='y';"#
        ),
        vec![ExtensionSql::Setting("extension_directory".into()); 3]
    );
    assert_eq!(
        scan("SELECT current_setting('extension_directory');"),
        vec![]
    );
}

#[test]
fn check_refuses_the_extension_directory_setting_saying_what_it_moves() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[("step 'a'", "SELECT 1;\nSET extension_directory = 'ext';")],
    );
    assert_eq!(
        refusals(check_extension_installs(&sql, Some(&v("2.0.0")))),
        vec![
            "step 'a' (s0.sql, line 2) names the setting extension_directory, which moves where DuckDB keeps the extensions it installs"
        ]
    );
}

#[test]
fn check_lists_each_vetted_community_install_once_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[
            ("step 'a'", "INSTALL webbed FROM community; INSTALL excel;"),
            (
                "step 'b'",
                "FORCE INSTALL zipfs FROM community; INSTALL webbed FROM community;",
            ),
            (
                "hook on_exit 'h'",
                "LOAD finetype; INSTALL spatial FROM core;",
            ),
        ],
    );
    assert_eq!(
        check_extension_installs(&sql, Some(&v("2.0.0")))
            .unwrap()
            .installed,
        vec!["webbed".to_string(), "zipfs".to_string()]
    );
}

// ---- the pins ----

const PIN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// `extensions:` holding each `(name, version, platform, pin)`.
fn pins(entries: &[(&str, &str, &str, &str)]) -> ExtensionPins {
    let mut pins = ExtensionPins::new();
    for (name, version, platform, pin) in entries {
        pins.entry(name.to_string())
            .or_default()
            .entry(version.to_string())
            .or_default()
            .insert(platform.to_string(), pin.to_string());
    }
    pins
}

/// A file holding `bytes`, and its SHA-256.
fn installed_file(dir: &Path, name: &str, bytes: &[u8]) -> (PathBuf, String) {
    let path = dir.join(format!("{name}.duckdb_extension"));
    std::fs::write(&path, bytes).unwrap();
    let hash = crate::fetch_cache::hash_file(&path).unwrap();
    (path, hash)
}

fn calls(engine: &mock::MockEngine) -> Vec<String> {
    engine
        .calls
        .borrow()
        .iter()
        .map(|c| match c {
            mock::MockCall::Platform => "platform".to_string(),
            mock::MockCall::Install { name } => format!("install {name}"),
            other => format!("{other:?}"),
        })
        .collect()
}

fn pin_refusals(result: Result<(Vec<PinnedExtension>, Vec<String>)>) -> Vec<String> {
    match result {
        Err(Error::ExtensionPinRefused { refusals }) => refusals,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_pin_equal_to_the_installed_file_passes_and_is_kept_for_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let (path, hash) = installed_file(dir.path(), "zipfs", b"build one");
    let engine = mock::MockEngine::new();
    engine.set_install("zipfs", Ok(Some(path.clone())));
    let (pinned, warnings) = check_extension_pins(
        &engine,
        &["zipfs".into()],
        &pins(&[("zipfs", "v2.0.0", "linux_amd64", &hash)]),
        Some(&v("2.0.0")),
    )
    .unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(
        pinned,
        vec![PinnedExtension {
            name: "zipfs".into(),
            version: "v2.0.0".into(),
            platform: "linux_amd64".into(),
            pin: hash,
            path,
        }]
    );
    assert_eq!(calls(&engine), vec!["platform", "install zipfs"]);
}

#[test]
fn a_pin_that_differs_is_refused_naming_each_part() {
    let dir = tempfile::tempdir().unwrap();
    let (path, hash) = installed_file(dir.path(), "zipfs", b"build two");
    let engine = mock::MockEngine::new();
    engine.set_install("zipfs", Ok(Some(path.clone())));
    let refused = pin_refusals(check_extension_pins(
        &engine,
        &["zipfs".into()],
        &pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
        Some(&v("2.0.0")),
    ));
    assert_eq!(
        refused,
        vec![format!(
            "zipfs on DuckDB v2.0.0, linux_amd64: pinned {PIN_A}, and the installed file {} hashes to {hash}; `arc upgrade zipfs` installs the build the community registry serves and pins it",
            path.display()
        )]
    );
}

#[test]
fn an_install_that_fails_or_names_no_file_is_refused_and_not_warned() {
    let pinned = pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]);
    let engine = mock::MockEngine::new();
    engine.set_install("zipfs", Err("HTTP 404".into()));
    let failed = pin_refusals(check_extension_pins(
        &engine,
        &["zipfs".into()],
        &pinned,
        Some(&v("2.0.0")),
    ));
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(
        failed[0].starts_with("zipfs on DuckDB v2.0.0, linux_amd64: arc could not install zipfs")
            && failed[0].contains("HTTP 404"),
        "{failed:?}"
    );

    let engine = mock::MockEngine::new();
    engine.set_install("zipfs", Ok(None));
    let no_file = pin_refusals(check_extension_pins(
        &engine,
        &["zipfs".into()],
        &pinned,
        Some(&v("2.0.0")),
    ));
    assert_eq!(
        no_file,
        vec![
            "zipfs on DuckDB v2.0.0, linux_amd64: DuckDB named no installed file for zipfs after installing it"
        ]
    );

    let engine = mock::MockEngine::new();
    engine.set_install(
        "zipfs",
        Ok(Some(PathBuf::from("/nonexistent/zipfs.duckdb_extension"))),
    );
    let unreadable = pin_refusals(check_extension_pins(
        &engine,
        &["zipfs".into()],
        &pinned,
        Some(&v("2.0.0")),
    ));
    assert!(
        unreadable[0]
            .contains("could not read the installed file /nonexistent/zipfs.duckdb_extension"),
        "{unreadable:?}"
    );
}

#[test]
fn a_platform_duckdb_cannot_report_refuses_each_extension_with_a_pin() {
    let engine = mock::MockEngine::new();
    *engine.platform.borrow_mut() = None;
    let refused = pin_refusals(check_extension_pins(
        &engine,
        &["zipfs".into(), "webbed".into()],
        &pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
        Some(&v("2.0.0")),
    ));
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        refused[0].starts_with("zipfs has a pin for DuckDB v2.0.0, and arc could not choose it"),
        "{refused:?}"
    );
    assert_eq!(calls(&engine), vec!["platform"]);
}

#[test]
fn an_extension_with_no_pin_for_this_version_and_platform_warns_once_and_asks_only_what_it_needs() {
    let tail = format!(
        ", so arc runs whichever build DuckDB installs; `arc upgrade zipfs` pins the build the community registry serves ({VETTED_EXTENSIONS_DOC})"
    );
    // (label, pins, version, the warning's place, the calls DuckDB receives)
    type Case = (
        &'static str,
        ExtensionPins,
        Option<semver::Version>,
        &'static str,
        Vec<&'static str>,
    );
    let cases: [Case; 4] = [
        (
            "no key",
            pins(&[]),
            Some(v("2.0.0")),
            "for DuckDB v2.0.0",
            vec![],
        ),
        (
            "another version",
            pins(&[("zipfs", "v2.0.1", "linux_amd64", PIN_A)]),
            Some(v("2.0.0")),
            "for DuckDB v2.0.0",
            vec![],
        ),
        (
            "another platform",
            pins(&[("zipfs", "v2.0.0", "osx_arm64", PIN_A)]),
            Some(v("2.0.0")),
            "for DuckDB v2.0.0 on linux_amd64",
            vec!["platform"],
        ),
        (
            "no version",
            pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
            None,
            "arc could not read this engine's DuckDB version to choose one",
            vec![],
        ),
    ];
    for (label, pins, version, place, asked) in cases {
        let engine = mock::MockEngine::new();
        let (pinned, warnings) =
            check_extension_pins(&engine, &["zipfs".into()], &pins, version.as_ref()).unwrap();
        assert!(pinned.is_empty(), "[{label}]");
        assert_eq!(
            warnings,
            vec![format!(
                "zipfs has no pin under the extensions: key of arcform.yaml ({place}){tail}"
            )],
            "[{label}]"
        );
        assert_eq!(calls(&engine), asked, "[{label}]");
    }
}

#[test]
fn a_pin_for_an_extension_the_sql_does_not_install_is_neither_installed_nor_compared() {
    let engine = mock::MockEngine::new();
    let (pinned, warnings) = check_extension_pins(
        &engine,
        &[],
        &pins(&[("zipfs", "v2.0.0", "linux_amd64", PIN_A)]),
        Some(&v("2.0.0")),
    )
    .unwrap();
    assert!(pinned.is_empty() && warnings.is_empty());
    assert_eq!(calls(&engine), Vec::<String>::new());
}

#[test]
fn the_end_of_the_run_fails_on_a_file_that_changed_and_passes_one_that_did_not() {
    let dir = tempfile::tempdir().unwrap();
    let (path, hash) = installed_file(dir.path(), "zipfs", b"build one");
    let (other, other_hash) = installed_file(dir.path(), "webbed", b"build one");
    let pinned = vec![
        PinnedExtension {
            name: "zipfs".into(),
            version: "v2.0.0".into(),
            platform: "linux_amd64".into(),
            pin: hash.clone(),
            path: path.clone(),
        },
        PinnedExtension {
            name: "webbed".into(),
            version: "v2.0.0".into(),
            platform: "linux_amd64".into(),
            pin: other_hash,
            path: other,
        },
    ];
    recheck_extension_pins(&pinned).unwrap();
    std::fs::write(&path, b"build one!").unwrap();
    let found = crate::fetch_cache::hash_file(&path).unwrap();
    match recheck_extension_pins(&pinned) {
        Err(Error::ExtensionChanged { changes }) => assert_eq!(
            changes,
            vec![format!(
                "zipfs on DuckDB v2.0.0, linux_amd64: pinned {hash}, and when the run ended {} hashed to {found}",
                path.display()
            )]
        ),
        other => panic!("expected the run to fail, got {other:?}"),
    }
}

/// DuckDB 2.0 has no `enable_peg_parser()`: its PEG parser is the only one, and
/// `CALL enable_peg_parser();` is a catalog error. Naming it switches nothing.
#[test]
fn naming_enable_peg_parser_is_no_longer_refused() {
    for sql in [
        "SELECT 'enable_peg_parser';",
        "CALL enable_peg_parser();",
        "FROM query('FROM ENABLE_PEG_PARSER()');",
    ] {
        assert_eq!(scan(sql), vec![], "{sql}");
    }
}

/// Serialized SQL reaches no parser switch on the DuckDB arc links. Of two `function_name`
/// keys DuckDB runs the first, so a repeated key can hide a `query()` call (which
/// [`serialized_calls`] warns of), but `query()` and `json_execute_serialized_sql()` each
/// run a single `SELECT` alone, so neither can run a `SET`, however its name is escaped.
#[test]
fn serialized_sql_reaches_no_parser_switch_on_the_linked_duckdb() {
    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    let first = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0));
    let serialized = first("SELECT json_serialize_sql('FROM query(''SELECT 42 AS a'')')")
        .unwrap()
        .replace(
            r#""function_name":"query""#,
            r#""function_name":"query","function_name":"range""#,
        );
    assert!(
        serialized.contains(r#""function_name":"query","function_name":"range""#),
        "{serialized}"
    );
    let run = |json: &str| {
        conn.query_row(
            "SELECT a::VARCHAR FROM json_execute_serialized_sql(?)",
            [json],
            |r| r.get::<_, String>(0),
        )
    };
    assert_eq!(
        run(&serialized).unwrap(),
        "42",
        "DuckDB runs the first key's query()"
    );
    let set = serialized.replace(
        "SELECT 42 AS a",
        r"SET allow_parser_override_extension = 'fallback'",
    );
    let err = run(&set).unwrap_err().to_string();
    assert!(err.contains("Expected a single SELECT statement"), "{err}");
    let err = first("FROM query('SET allow_parser_override_extension = ''fallback''')")
        .unwrap_err()
        .to_string();
    assert!(err.contains("Expected a single SELECT statement"), "{err}");
    let refused =
        first("SELECT json_serialize_sql('SET allow_parser_override_extension = 1')").unwrap();
    assert!(
        refused.contains("Only SELECT statements can be serialized"),
        "{refused}"
    );
}

#[test]
fn setting_allow_parser_override_extension_is_still_refused() {
    let switch = |name: &str| ExtensionSql::ParserSwitch(name.into());
    assert_eq!(
        scan(
            r#"SET allow_parser_override_extension = 'fallback'; PRAGMA ALLOW_PARSER_OVERRIDE_EXTENSION='strict'; SET GLOBAL "allow_parser_override_extension" TO 'default';"#
        ),
        vec![switch("allow_parser_override_extension"); 3]
    );
    // A string, with its escapes read.
    assert_eq!(
        scan(r"SELECT 'ALLOW_PARSER_OVERRIDE_EXTENSION', E'allow\x5fparser_override_extension';"),
        vec![switch("allow_parser_override_extension"); 2]
    );
    // In a comment, and inside a longer name.
    assert_eq!(
        scan(
            "-- SET allow_parser_override_extension = 'strict';\n/* SET current_dialect = 'x'; */ SELECT my_allow_parser_override_extension;"
        ),
        vec![]
    );
}

/// DuckDB 2.0's `current_dialect` hands the parser to a dialect an extension registers,
/// with a tokenizer of the dialect's own, so it is refused as the parser override is.
#[test]
fn setting_current_dialect_is_refused() {
    let switch = |name: &str| ExtensionSql::ParserSwitch(name.into());
    assert_eq!(
        scan(
            "SET current_dialect = 'x'; RESET Current_Dialect; SET LOCAL \"current_dialect\" TO 'y';"
        ),
        vec![switch("current_dialect"); 3]
    );
}

/// Every byte of a batch the CLI holds, after the parser's unicode-space pass, is found
/// in the file where the batch's origin says, except the `\n` between lines and a unicode
/// space the pass replaced (which comes from the space's first byte).
#[test]
fn a_batch_byte_is_found_in_the_file_where_its_origin_says() {
    let files: [&[u8]; 6] = [
        b"SELECT 1;\nSELECT 2;\n",
        b".mode list\n# note\nSELECT 1;\n\x03junk\nSELECT 2;\n",
        b"SELECT 1;\r\nSELECT\r\n 2;\r\n",
        "\u{feff}SELECT 1;\nSELECT\u{a0}2;\n".as_bytes(),
        // A NUL ends what the line keeps of its chunk, and the next line joins it.
        b"SELECT 1;\0 dropped\nSELECT 2;\n",
        b"-- a comment only\n\nSELECT 1\n;\n.print x\nSELECT 2",
    ];
    for file in files {
        for batch in cli_batches_mapped(file) {
            let (stripped, copies) = strip_unicode_spaces_copies(&batch.text);
            let origin = batch.origin.through(&copies, stripped.len());
            for (i, byte) in stripped.iter().enumerate() {
                if *byte == b'\n' || *byte == b' ' {
                    continue;
                }
                let found = origin.at(i).map(|f| file[f]);
                assert_eq!(
                    found,
                    Some(*byte),
                    "byte {i} of {:?} in {:?}",
                    String::from_utf8_lossy(&stripped),
                    String::from_utf8_lossy(file)
                );
            }
        }
    }
}

#[test]
fn a_nul_joins_the_next_line_and_the_origin_skips_what_it_dropped() {
    let file = b"SELECT 1;\0 dropped\nSELECT 2;\n";
    let batches = cli_batches_mapped(file);
    let first = &batches[0];
    assert_eq!(first.text, b"SELECT 1;SELECT 2;");
    // The second `SELECT` starts at text byte 9, after the NUL and what it dropped.
    assert_eq!(first.origin.at(9), Some(19));
    assert_eq!(file[19], b'S');
}

/// DuckDB 2.0's CLI reads a backtick as it reads a `"` when it decides whether the lines it
/// holds end in a `;`, so a `.` or `#` line after an open backtick is SQL.
#[test]
fn a_backtick_holds_a_batch_open_across_lines_on_2_0() {
    let file = b"SELECT 1 AS `x;\n# `; INSTALL h3x FROM community;\n";
    let first = &cli_batches_mapped(file)[0];
    assert_eq!(
        (first.text.clone(), first.lines.clone()),
        (
            b"SELECT 1 AS `x;\n# `; INSTALL h3x FROM community;".to_vec(),
            vec![1, 2]
        )
    );
    assert_eq!(
        scan_extension_sql(file),
        vec![(install("h3x", InstallFrom::Community), 2)]
    );
    assert_eq!(
        scan_extension_sql(b"SELECT 1 AS `;\n.print`; INSTALL h3x FROM community;"),
        vec![(install("h3x", InstallFrom::Community), 2)]
    );
    // Inside a string a backtick opens nothing, and the `#` line after is not SQL.
    assert_eq!(
        scan_extension_sql(b"SELECT '`';\n# INSTALL h3x FROM community;"),
        vec![]
    );
}

#[test]
fn scan_gives_each_finding_its_line() {
    assert_eq!(
        scan_extension_sql(
            b"SELECT 1;\n\nINSTALL a FROM community;\nSET custom_extension_repository = 'x';"
        ),
        vec![
            (install("a", InstallFrom::Community), 3),
            (
                ExtensionSql::Setting("custom_extension_repository".into()),
                4
            )
        ]
    );
}

#[test]
fn scan_gives_a_finding_the_file_line_of_its_batch_line() {
    assert_eq!(
        scan_extension_sql(b"SELECT 1;\n\nINSTALL a\nFROM community; INSTALL\nb FROM community;"),
        vec![
            (install("a", InstallFrom::Community), 3),
            (install("b", InstallFrom::Community), 4)
        ]
    );
}

// ---- SQL a step builds or writes while it runs ----

/// The places in `sql` where it runs or writes SQL that is not in the file, with their
/// lines.
fn run_time(sql: &str) -> Vec<(RunTimeSql, usize)> {
    scan_extension_sql(sql.as_bytes())
        .into_iter()
        .filter_map(|(found, line)| match found {
            ExtensionSql::RunTime(shape) => Some((shape, line)),
            _ => None,
        })
        .collect()
}

#[test]
fn run_time_reads_a_call_on_anything_but_one_string() {
    let call = |name| vec![(RunTimeSql::Call(name), 1)];
    for sql in [
        "FROM query(getvariable('q'));",
        "FROM query('SELECT ' || '42');",
        "FROM query();",
        "FROM query('SELECT 1', 'x');",
        "FROM main.query(getvariable('q'));",
        "FROM system.main.query(getvariable('q'));",
        "FROM \"query\"(getvariable('q'));",
        "FROM Query ( getvariable('q') );",
        "FROM t, main.query(getvariable('q'));",
    ] {
        assert_eq!(run_time(sql), call("query"), "{sql}");
    }
    assert_eq!(
        run_time("FROM json_execute_serialized_sql(json_serialize_sql('SELECT 1'));"),
        call("json_execute_serialized_sql")
    );
    for sql in [
        "FROM query('SELECT 42');",
        "FROM query(E'SELECT 42');",
        "FROM query($t$SELECT 42$t$);",
        "FROM query('SELECT '\n'42');",
        "SELECT query FROM log;",
        "SELECT count(query) FROM log;",
    ] {
        assert_eq!(run_time(sql), vec![], "{sql}");
    }
}

#[test]
fn run_time_reads_the_calls_a_literal_query_runs_as_calls_in_the_file() {
    for sql in [
        "FROM query('FROM query(getvariable(''q''))');",
        "FROM query($$FROM query(getvariable('q'))$$);",
        "FROM query('FROM query(''FROM query(getvariable(''''q''''))'')');",
        // DuckDB reads a zero-width space in the literal as a space, as in a file.
        "FROM query('FROM\u{200b}query(getvariable(''q''))');",
    ] {
        assert_eq!(run_time(sql), vec![(RunTimeSql::Call("query"), 1)], "{sql}");
    }
    // The line is the call's in the file, not the line inside the literal.
    assert_eq!(
        run_time("SELECT 1;\nFROM query('SELECT 1\n\nUNION ALL FROM query(getvariable(''q''))');"),
        vec![(RunTimeSql::Call("query"), 2)]
    );
    assert_eq!(run_time("FROM query('FROM query(''SELECT 42'')');"), vec![]);
}

#[test]
fn run_time_reads_the_calls_serialized_sql_makes() {
    let json = |name: &str| {
        format!(
            r#"{{"statements":[{{"node":{{"from_table":{{"function":{{"class":"FUNCTION","function_name":"{name}","children":[]}}}}}}}}]}}"#
        )
    };
    // A serialized call to either function, in any letter case and escaped, and text that
    // is not JSON.
    for literal in [
        json("query"),
        json("QUERY"),
        json("json_execute_serialized_sql"),
        json(r"query"),
        "not json".to_string(),
        // An object whose key cannot be read: a bad escape, a number, a trailing comma.
        r#"{"\q}"#.to_string(),
        "{1:2}".to_string(),
        r#"{"a":1,}"#.to_string(),
        // And one inside an array or another object's value.
        r#"[{"\q]"#.to_string(),
        r#"{"a":{"\q}}"#.to_string(),
        // DuckDB reads the first of two keys, serde_json the last, and a key's name is
        // compared once its escapes are read.
        json(r#"query","function_name":"abs"#),
        json(r#"abs","function\u005fname":"abs"#),
    ] {
        let sql = format!("FROM json_execute_serialized_sql('{literal}');");
        assert_eq!(
            run_time(&sql),
            vec![(RunTimeSql::Call("json_execute_serialized_sql"), 1)],
            "{sql}"
        );
    }
    // Serialized SQL that calls another function, or none, and a name that is not a
    // function's.
    for literal in [
        json("abs"),
        r#"{"statements":[]}"#.to_string(),
        r#"{"alias":"query"}"#.to_string(),
    ] {
        let sql = format!("FROM json_execute_serialized_sql('{literal}');");
        assert_eq!(run_time(&sql), vec![], "{sql}");
    }
    // `query()` runs its literal as SQL, not JSON.
    assert_eq!(
        run_time(&format!("FROM query('{}');", json("query"))),
        vec![]
    );
}

#[test]
fn run_time_reads_a_name_a_column_list_follows_as_no_call() {
    for sql in [
        "CREATE TABLE query (a INT);",
        "CREATE TABLE main.query (a INT);",
        "CREATE TABLE IF NOT EXISTS query (a INT);",
        "INSERT INTO query (a) VALUES (1);",
        "CREATE VIEW query (a) AS SELECT 1;",
        "WITH query (a) AS (SELECT 1) FROM query;",
        "WITH RECURSIVE query (a) AS (SELECT 1) FROM query;",
        "CREATE TABLE json_execute_serialized_sql (a INT);",
    ] {
        assert_eq!(run_time(sql), vec![], "{sql}");
    }
}

#[test]
fn run_time_reads_importing_a_database_and_naming_duckdbrc() {
    for sql in [
        "IMPORT DATABASE 'imp';",
        "import Database 'imp';",
        "PRAGMA import_database('imp');",
        "PRAGMA IMPORT_DATABASE('imp');",
        "PRAGMA \"import_database\"('imp');",
    ] {
        assert_eq!(
            run_time(sql),
            vec![(RunTimeSql::ImportDatabase, 1)],
            "{sql}"
        );
    }
    for sql in [
        "COPY t TO '~/.duckdbrc';",
        "COPY t TO \"~/.duckdbrc\";",
        "SELECT '/Users/me/.DuckDBrc';",
        "SELECT $$.duckdbrc$$;",
    ] {
        assert_eq!(run_time(sql), vec![(RunTimeSql::Duckdbrc, 1)], "{sql}");
    }
    for sql in [
        "EXPORT DATABASE 'imp';",
        "DETACH DATABASE lib;",
        "SELECT 'IMPORT DATABASE imp';",
        "-- IMPORT DATABASE 'imp';",
        "SELECT '~/.duck' || 'dbrc';",
        "SELECT duckdbrc FROM t;",
    ] {
        assert_eq!(run_time(sql), vec![], "{sql}");
    }
}

// ---- the check a run makes ----

#[test]
fn check_warns_once_per_file_naming_each_line_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[
            (
                "step 'a'",
                "IMPORT DATABASE 'imp';\nFROM query(getvariable('q')) UNION ALL FROM query(getvariable('r'));\nCOPY (SELECT 1) TO '~/.duckdbrc';",
            ),
            ("step 'b'", "SELECT 1;"),
            // One batch: the scan gives its call first, and its `.duckdbrc` on an earlier
            // line after it.
            (
                "step 'c'",
                "SELECT '~/.duckdbrc'\nUNION ALL FROM query(getvariable('q'));",
            ),
            // One line holding a shape twice with another between.
            (
                "step 'd'",
                "IMPORT DATABASE 'a'; SELECT '.duckdbrc'; IMPORT DATABASE 'b';",
            ),
            (
                "hook on_exit 'h'",
                "INSTALL zipfs FROM community;\nPRAGMA import_database('imp');",
            ),
        ],
    );
    let tail = format!(
        ". arc does not read the SQL a step builds or writes while it runs, for an extension that SQL installs; running it anyway ({VETTED_EXTENSIONS_DOC})"
    );
    assert_eq!(
        check_extension_installs(&sql, Some(&v("2.0.2")))
            .unwrap()
            .warnings,
        vec![
            format!(
                "zipfs is vetted on DuckDB v2.0.0, v2.0.1, and this engine is DuckDB v2.0.2; running it anyway ({VETTED_EXTENSIONS_DOC})"
            ),
            format!(
                "step 'a' (s0.sql) can run or write SQL that is not in its file: IMPORT DATABASE on line 1, query() on line 2, .duckdbrc on line 3{tail}"
            ),
            format!(
                "step 'c' (s2.sql) can run or write SQL that is not in its file: .duckdbrc on line 1, query() on line 2{tail}"
            ),
            format!(
                "step 'd' (s3.sql) can run or write SQL that is not in its file: IMPORT DATABASE on line 1, .duckdbrc on line 1{tail}"
            ),
            format!(
                "hook on_exit 'h' (s4.sql) can run or write SQL that is not in its file: IMPORT DATABASE on line 2{tail}"
            ),
        ]
    );
}

#[test]
fn check_refuses_a_protocol_whatever_it_builds_at_run_time() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[
            ("step 'a'", "IMPORT DATABASE 'imp';"),
            ("step 'b'", "INSTALL anofox_forecast FROM community;"),
        ],
    );
    assert_eq!(
        refusals(check_extension_installs(&sql, Some(&v("2.0.0")))),
        vec![
            "step 'b' (s1.sql, line 1) installs anofox_forecast from the community registry, and anofox_forecast is not on the vetted list"
        ]
    );
}

/// Each `(place, sql)` written to a file of its own in `dir`.
fn sources(dir: &Path, files: &[(&str, &str)]) -> Vec<ProtocolSql> {
    files
        .iter()
        .enumerate()
        .map(|(i, (place, sql))| {
            let file = format!("s{i}.sql");
            std::fs::write(dir.join(&file), sql).unwrap();
            ProtocolSql {
                place: place.to_string(),
                step: None,
                path: dir.join(&file),
                file,
                inline: None,
            }
        })
        .collect()
}

fn v(s: &str) -> semver::Version {
    semver::Version::parse(s).unwrap()
}

fn refusals(result: Result<ExtensionInstalls>) -> Vec<String> {
    match result {
        Err(Error::ExtensionRefused { refusals }) => refusals,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_plain_extension_name_is_letters_digits_and_underscores() {
    for name in ["zipfs", "splink_udfs", "h3", "us_address_standardizer"] {
        assert!(is_plain_extension_name(name), "{name}");
    }
    for name in ["", "x'y", "a.b", "a b", "a;b", "a-b", "ä"] {
        assert!(!is_plain_extension_name(name), "{name:?}");
    }
    for entry in vetted_extensions() {
        assert!(
            is_plain_extension_name(entry.name),
            "{} on the vetted list is not a plain name",
            entry.name
        );
    }
}

#[test]
fn duckdb_is_not_started_to_install_a_name_that_is_not_plain() {
    for source in [
        ExtensionSource::Core,
        ExtensionSource::Community,
        ExtensionSource::QueryFarm,
    ] {
        match DuckDbEngine.install_vetted_extension("x'; SELECT 1; --", source) {
            Err(Error::EngineQuery { what, reason }) => {
                assert!(what.contains("x'; SELECT 1; --"), "{what}");
                assert_eq!(reason, "arc installs an extension by a plain name alone");
            }
            other => panic!("expected the name to be refused ({source:?}), got {other:?}"),
        }
    }
}

#[test]
fn the_list_arc_holds_names_each_extension_once() {
    let names: Vec<&str> = vetted_extensions().iter().map(|e| e.name).collect();
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "a name appears twice: {names:?}");
    assert!(names.contains(&"zipfs"), "{names:?}");
    assert!(!names.contains(&"anofox_forecast"), "{names:?}");
    assert!(
        vetted_extensions()
            .iter()
            .all(|e| !e.duckdb_versions.is_empty()),
        "every entry names a DuckDB version"
    );
}

#[test]
fn check_refuses_each_unvetted_install_with_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[
            ("step 'a'", "INSTALL anofox_forecast FROM community;"),
            (
                "hook on_init 'h'",
                "SELECT 1;\nINSTALL zipfs FROM core_nightly;\nINSTALL zipfs FROM 'https://x.org/e';",
            ),
            (
                "step 'b'",
                "INSTALL '/tmp/m.duckdb_extension';\nSET custom_extension_repository = '/tmp';\nSET allow_parser_override_extension = 'strict';",
            ),
        ],
    );
    assert_eq!(
        refusals(check_extension_installs(&sql, Some(&v("2.0.0")))),
        vec![
            "step 'a' (s0.sql, line 1) installs anofox_forecast from the community registry, and anofox_forecast is not on the vetted list",
            "hook on_init 'h' (s1.sql, line 2) installs zipfs from the repository core_nightly; a vetted extension is installed FROM community or FROM query_farm",
            "hook on_init 'h' (s1.sql, line 3) installs zipfs from the address 'https://x.org/e'",
            "step 'b' (s2.sql, line 1) installs the extension at '/tmp/m.duckdb_extension'",
            "step 'b' (s2.sql, line 2) names the setting custom_extension_repository, which moves where DuckDB installs an extension from",
            "step 'b' (s2.sql, line 3) names allow_parser_override_extension, which switches DuckDB to a second parser whose comments and strings arc does not read",
        ]
    );
}

#[test]
fn check_refuses_whatever_else_the_protocol_installs() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[
            ("step 'a'", "INSTALL zipfs FROM community;"),
            ("step 'b'", "INSTALL anofox_forecast FROM community;"),
        ],
    );
    assert_eq!(
        refusals(check_extension_installs(&sql, Some(&v("2.0.2")))).len(),
        1
    );
}

#[test]
fn check_passes_core_installs_and_a_missing_file_without_a_word() {
    let dir = tempfile::tempdir().unwrap();
    let mut sql = sources(
        dir.path(),
        &[(
            "step 'a'",
            "INSTALL spatial FROM core; INSTALL excel; LOAD zipfs;",
        )],
    );
    sql.push(ProtocolSql {
        place: "step 'later'".into(),
        step: Some("later".into()),
        file: "later.sql".into(),
        path: dir.path().join("later.sql"),
        inline: None,
    });
    assert_eq!(
        check_extension_installs(&sql, Some(&v("2.0.2")))
            .unwrap()
            .warnings,
        Vec::<String>::new()
    );
}

#[test]
fn check_warns_once_per_vetted_extension_on_a_version_its_entry_does_not_name() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[
            ("step 'a'", "INSTALL zipfs FROM community; LOAD zipfs;"),
            ("step 'b'", "FORCE INSTALL zipfs FROM community;"),
            ("step 'c'", "INSTALL h3 FROM community;"),
        ],
    );
    assert_eq!(
        check_extension_installs(&sql, Some(&v("2.0.2")))
            .unwrap()
            .warnings,
        vec![
            format!(
                "zipfs is vetted on DuckDB v2.0.0, v2.0.1, and this engine is DuckDB v2.0.2; running it anyway ({VETTED_EXTENSIONS_DOC})"
            ),
            format!(
                "h3 is vetted on DuckDB v2.0.0, v2.0.1, and this engine is DuckDB v2.0.2; running it anyway ({VETTED_EXTENSIONS_DOC})"
            ),
        ]
    );
    assert_eq!(
        check_extension_installs(&sql, Some(&v("2.0.0")))
            .unwrap()
            .warnings,
        Vec::<String>::new(),
        "an engine the entry names draws no warning"
    );
    assert_eq!(
        check_extension_installs(&sql[..1], None).unwrap().warnings,
        vec![format!(
            "zipfs is vetted on DuckDB v2.0.0, v2.0.1, and arc could not read this engine's version; running it anyway ({VETTED_EXTENSIONS_DOC})"
        )]
    );
}

#[test]
fn the_refusal_lists_each_line_and_names_the_page() {
    let message = Error::ExtensionRefused {
        refusals: vec!["step 'a' one".into(), "step 'b' two".into()],
    }
    .to_string();
    assert!(
        message.contains("\n  step 'a' one\n  step 'b' two\n"),
        "{message}"
    );
    assert!(message.contains("docs/VETTED_EXTENSIONS.md"), "{message}");
    assert!(message.contains("no step was run"), "{message}");
}

#[test]
fn protocol_sql_lists_the_sql_steps_then_the_sql_hooks() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nsteps:\n  - name: one\n    sql: a.sql\n  - name: two\n    command: echo\n  - name: three\n    sql: c.sql\nhooks:\n  on_init:\n    name: i\n    sql: i.sql\n  on_success:\n    name: s\n    command: echo\n  on_failure:\n    name: f\n    sql: f.sql\n  on_exit:\n    name: x\n    sql: x.sql\n",
    )
    .unwrap();
    let manifest = Manifest::load(dir.path()).unwrap();
    let listed: Vec<(String, String, PathBuf)> = protocol_sql(&manifest, dir.path())
        .into_iter()
        .map(|s| (s.place, s.file, s.path))
        .collect();
    let at = |f: &str| dir.path().join(f);
    assert_eq!(
        listed,
        vec![
            ("step 'one'".into(), "a.sql".into(), at("a.sql")),
            ("step 'three'".into(), "c.sql".into(), at("c.sql")),
            ("hook on_init 'i'".into(), "i.sql".into(), at("i.sql")),
            ("hook on_failure 'f'".into(), "f.sql".into(), at("f.sql")),
            ("hook on_exit 'x'".into(), "x.sql".into(), at("x.sql")),
        ]
    );
}

// ---- what the run log names ----

#[test]
fn the_report_reads_each_tagged_answer_and_skips_the_rest() {
    let answers: Vec<String> = [
        "version\tv2.0.1",
        "platform\tlinux_amd64",
        "extension\tzipfs\tcommunity\tv2.0.0\t/x/zipfs.duckdb_extension",
        // DuckDB gives no repository and no version for a file with no `.info` beside it,
        // and a tab in the path stays in it.
        "extension\thttpfs\t\t\t/x/a\tb/httpfs.duckdb_extension",
        "extension\tjson\tcore\tv2.0.1\t",
        // Too few fields, an answer to another question, and a tag arc does not ask for.
        "extension\tshort\tcore",
        "linux_amd64",
        "other\tvalue",
    ]
    .map(String::from)
    .to_vec();
    let report = read_report(&answers);
    assert_eq!(report.version.as_deref(), Some("v2.0.1"));
    assert_eq!(report.platform.as_deref(), Some("linux_amd64"));
    let expected: HashMap<String, ReportedExtension> = [
        (
            "zipfs",
            ReportedExtension {
                path: Some("/x/zipfs.duckdb_extension".into()),
                repository: Some("community".into()),
                version: Some("v2.0.0".into()),
            },
        ),
        (
            "httpfs",
            ReportedExtension {
                path: Some("/x/a\tb/httpfs.duckdb_extension".into()),
                repository: None,
                version: None,
            },
        ),
        (
            "json",
            ReportedExtension {
                path: None,
                repository: Some("core".into()),
                version: Some("v2.0.1".into()),
            },
        ),
    ]
    .into_iter()
    .map(|(name, ext)| (name.to_string(), ext))
    .collect();
    assert_eq!(report.extensions, expected);

    let empty = ["version\t", "platform\t"].map(String::from).to_vec();
    assert_eq!(read_report(&empty), EngineReport::default());
}

#[test]
fn the_scan_records_each_install_by_name_once_in_the_order_the_protocol_first_installs_it() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[
            (
                "step 'a'",
                "INSTALL httpfs; INSTALL zipfs FROM community; INSTALL httpfs FROM core;",
            ),
            (
                "step 'b'",
                "FORCE INSTALL zipfs FROM community; INSTALL spatial; LOAD json;",
            ),
        ],
    );
    let installs = check_extension_installs(&sql, Some(&v("2.0.0"))).unwrap();
    assert_eq!(installs.recorded, vec!["httpfs", "zipfs", "spatial"]);
    assert_eq!(installs.installed, vec!["zipfs"]);
}

#[test]
fn the_check_before_a_file_runs_records_what_it_installs_that_no_check_found() {
    let dir = tempfile::tempdir().unwrap();
    let before = sources(dir.path(), &[("step 'a'", "INSTALL httpfs;")]);
    let installs = check_extension_installs(&before, Some(&v("2.0.0"))).unwrap();
    let mut recheck = ExtensionRecheck::new(
        installs,
        Vec::new(),
        Vec::new(),
        &ExtensionPins::new(),
        Some(&v("2.0.0")),
    );
    assert_eq!(recheck.recorded(), ["httpfs"]);
    let engine = mock::MockEngine::new();

    // A file the check refuses ran nothing, and adds nothing.
    let refused = sources(
        dir.path(),
        &[("step 'b'", "INSTALL excel; INSTALL nope FROM community;")],
    );
    assert!(recheck.check(&engine, &refused[0]).is_err());
    assert_eq!(recheck.recorded(), ["httpfs"]);

    let passed = sources(
        dir.path(),
        &[(
            "step 'c'",
            "INSTALL httpfs; INSTALL excel; INSTALL zipfs FROM community;",
        )],
    );
    recheck.check(&engine, &passed[0]).unwrap();
    assert_eq!(recheck.recorded(), ["httpfs", "excel", "zipfs"]);
}

// ---- Which extensions a SQL step's own process loaded ----

fn reported(repository: &str, version: &str, path: &str) -> ReportedExtension {
    ReportedExtension {
        path: given(path).map(PathBuf::from),
        repository: given(repository),
        version: given(version),
    }
}

#[test]
fn the_extensions_a_run_loaded_are_each_named_once_with_what_the_first_report_gave() {
    let mut loaded = LoadedExtensions::default();
    loaded.add(vec![
        ("fts".into(), reported("core", "v2.0.0", "/a/fts")),
        ("json".into(), reported("", "", BUILT_IN)),
    ]);
    loaded.add(vec![
        ("httpfs".into(), reported("core", "v2.0.0", "/a/httpfs")),
        ("fts".into(), reported("community", "0000000", "/b/fts")),
    ]);
    assert_eq!(
        loaded.iter().cloned().collect::<Vec<_>>(),
        vec![
            ("fts".to_string(), reported("core", "v2.0.0", "/a/fts")),
            ("json".to_string(), reported("", "", BUILT_IN)),
            (
                "httpfs".to_string(),
                reported("core", "v2.0.0", "/a/httpfs")
            ),
        ]
    );
}

#[test]
fn the_answer_a_steps_process_writes_is_read_in_order_and_nothing_else_is() {
    let answer = "arc-answer:extension\tfts\tcore\tv2.0.0\t/x/fts.duckdb_extension\n\
                      arc-answer:extension\tparquet\t\t\t(BUILT-IN)\n\
                      extension\tunmarked\tcore\tv1\t/x/unmarked\n\
                      arc-answer:version\tv2.0.0\n\
                      arc-answer:extension\tshort\tcore\n\
                      arc-answer:extension\thttpfs\t\t\t/x/a\tb\n\
                      arc-answer:done\n";
    assert_eq!(
        read_loaded(answer),
        Some(vec![
            (
                "fts".to_string(),
                reported("core", "v2.0.0", "/x/fts.duckdb_extension")
            ),
            ("parquet".to_string(), reported("", "", BUILT_IN)),
            ("httpfs".to_string(), reported("", "", "/x/a\tb")),
        ])
    );
    // A completion sentinel with no extensions means DuckDB answered and loaded nothing.
    assert_eq!(read_loaded("arc-answer:done\n"), Some(Vec::new()));
    // Without the completion sentinel (empty file, echoed SQL, or truncated output),
    // DuckDB gave no answer.
    assert_eq!(read_loaded(""), None);
    assert_eq!(
        read_loaded("SELECT 'arc-answer:' || 'done' WHERE false;\n"),
        None
    );
    assert_eq!(
        read_loaded("arc-answer:extension\tfts\tcore\tv2.0.0\t/x/fts.duckdb_extension\n"),
        None
    );
}

#[test]
fn loaded_extensions_records_unreported_steps_once_in_order() {
    let mut loaded = LoadedExtensions::default();
    let step_a = ProtocolSql {
        place: "step 'a'".into(),
        step: Some("a".into()),
        file: "models/a.sql".into(),
        path: PathBuf::from("models/a.sql"),
        inline: None,
    };
    let hook = ProtocolSql {
        place: "hook on_exit 'bye'".into(),
        step: None,
        file: "models/bye.sql".into(),
        path: PathBuf::from("models/bye.sql"),
        inline: None,
    };
    loaded.record(&step_a, Some(Vec::new()));
    assert!(loaded.unreported().is_empty());

    // Errors where DuckDB never started do not mark the step unreported.
    let spawn_err: Result<StepOutput> = Err(Error::StepExecution {
        step: "a".into(),
        source: std::io::Error::other("not started"),
    });
    loaded.record_result(&step_a, &spawn_err, None);
    let read_err: Result<StepOutput> = Err(Error::FileRead {
        path: PathBuf::from("models/a.sql"),
        source: std::io::Error::other("missing"),
    });
    loaded.record_result(&step_a, &read_err, None);
    assert!(loaded.unreported().is_empty());

    loaded.record(&step_a, None);
    loaded.record(&step_a, None);
    loaded.record(&hook, None);
    assert_eq!(
        loaded.unreported(),
        &[
            UnreportedExtensions {
                place: "step 'a'".into(),
                step: Some("a".into()),
                file: "models/a.sql".into(),
            },
            UnreportedExtensions {
                place: "hook on_exit 'bye'".into(),
                step: None,
                file: "models/bye.sql".into(),
            },
        ]
    );
}

#[test]
fn the_question_turns_bail_off_and_writes_its_answer_to_the_file_it_is_given() {
    let args = loaded_question(Path::new("/tmp/arc-loaded-1-0/loaded")).unwrap();
    let commands: Vec<&str> = args
        .chunks(2)
        .map(|pair| {
            assert_eq!(pair[0], "-c", "{args:?}");
            pair[1].as_str()
        })
        .collect();
    assert_eq!(commands.first(), Some(&".bail off"));
    assert_eq!(commands[4], ".once '/tmp/arc-loaded-1-0/loaded'");
    assert!(
        commands[5].starts_with(&format!("SELECT '{ANSWER_MARK}extension'")),
        "{}",
        commands[5]
    );
    assert!(
        commands[5].contains(&format!("'{ANSWER_MARK}' || 'done'")),
        "{}",
        commands[5]
    );
    assert_eq!(commands.len(), 6, "{commands:?}");
    // A path a dot command cannot be given in quotes is not asked about.
    assert_eq!(loaded_question(Path::new("/tmp/it's/loaded")), None);
}

// ---- a connection prelude on the DuckDB command line ----

// The catalogue arc names the Protocol's own database by is the one the DuckDB on PATH
// attaches the file as: read back with `current_database()` for names DuckDB cuts or
// reserves.
#[test]
#[ignore = "starts the duckdb on PATH; ci.yml's test-duckdb-lineage job runs it"]
fn the_local_catalogue_name_is_the_one_duckdb_attaches_the_file_as() {
    let tmp = tempfile::tempdir().unwrap();
    for file in [
        "main.duckdb",
        "MAIN.duckdb",
        ".local.duckdb",
        "data.v2.duckdb",
        "temp.duckdb",
        "System.db",
    ] {
        let db = tmp.path().join(file);
        let out = duckdb_program()
            .unwrap()
            .command()
            .arg(&db)
            .args(["-noheader", "-list", "-c", "SELECT current_database();"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{file}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            crate::runner::duckdb_catalog_name(&db),
            "{file}"
        );
    }
}

/// What runs before a step's SQL, with the variables and files it reads and the values
/// scrubbed from what it prints.
#[derive(Clone, Copy)]
struct Prelude<'a> {
    sql: Option<&'a str>,
    vars: &'a BTreeMap<String, String>,
    temp_files: &'a [crate::connection::PreludeTempFile],
    secrets: &'a [String],
}

/// Run `sql` through [`DuckDbEngine`] on `db` with `prelude` first, as a step would.
fn run_with_prelude(
    dir: &Path,
    db: &Path,
    sql: &str,
    prelude: Prelude<'_>,
    loaded: &mut Option<Vec<(String, ReportedExtension)>>,
) -> Result<StepOutput> {
    let file = dir.join("step.sql");
    std::fs::write(&file, sql).unwrap();
    let no_strip = BTreeSet::new();
    DuckDbEngine.execute_sql(
        db,
        &file,
        &HashMap::new(),
        None,
        loaded,
        SqlExecutionExtra {
            prelude_sql: prelude.sql,
            env_vars: prelude.vars,
            temp_files: prelude.temp_files,
            secrets_to_scrub: prelude.secrets,
            preload_extensions: &[],
            strip_env_vars: &no_strip,
            scrubber: None,
        },
    )
}

#[test]
#[ignore = "starts the duckdb on PATH; ci.yml's test-duckdb-lineage job runs it"]
fn a_prelude_runs_before_the_step_and_a_failing_one_stops_it_with_its_secret_scrubbed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let crm = dir.join("crm.duckdb");
    let db = dir.join("local.duckdb");
    let none = BTreeMap::new();
    let secrets = vec!["sup3rs3cretvalue".to_string()];
    run_with_prelude(
        dir,
        &crm,
        "CREATE TABLE customers AS SELECT 1 AS id UNION ALL SELECT 2;",
        Prelude {
            sql: None,
            vars: &none,
            temp_files: &[],
            secrets: &[],
        },
        &mut None,
    )
    .unwrap();
    let attach = format!("ATTACH '{}' AS \"crm\" (READ_ONLY);", crm.display());

    // The step reads the attached catalogue, and the loaded extensions are still asked.
    let mut loaded = None;
    run_with_prelude(
        dir,
        &db,
        "CREATE TABLE local_c AS SELECT * FROM crm.customers;",
        Prelude {
            sql: Some(&attach),
            vars: &none,
            temp_files: &[],
            secrets: &secrets,
        },
        &mut loaded,
    )
    .unwrap();
    assert!(loaded.is_some(), "the step still answers what it loaded");

    // A prelude statement DuckDB cannot parse is quoted back with its secret: the run
    // stops before the step, and the secret is scrubbed from what arc keeps.
    let bad = format!(
        "CREATE TEMP SECRET __arc_conn_x (TYPE postgres, PASSWORD 'sup3rs3cretvalue' BOGUS);\n{attach}"
    );
    match run_with_prelude(
        dir,
        &db,
        "CREATE TABLE never AS SELECT 1;",
        Prelude {
            sql: Some(&bad),
            vars: &none,
            temp_files: &[],
            secrets: &secrets,
        },
        &mut None,
    ) {
        Err(Error::StepFailed { stderr, .. }) => {
            assert!(!stderr.contains("sup3rs3cretvalue"), "{stderr}");
            assert!(stderr.contains("[redacted]"), "{stderr}");
        }
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }

    // A password holding `'` and `\` is in the prelude escaped, as a SQL literal and as
    // a connection string inside one; DuckDB quotes either back, and neither survives.
    let quoted = vec![r"pa'ss\w0rd9".to_string()];
    for bad in [
        r"CREATE TEMP SECRET __arc_conn_x (TYPE postgres, PASSWORD 'pa''ss\w0rd9' BOGUS);",
        r"ATTACH 'host=nowhere password=''pa\''ss\\w0rd9''' BOGUS AS x (TYPE postgres);",
    ] {
        match run_with_prelude(
            dir,
            &db,
            "CREATE TABLE never AS SELECT 1;",
            Prelude {
                sql: Some(bad),
                vars: &none,
                temp_files: &[],
                secrets: &quoted,
            },
            &mut None,
        ) {
            Err(Error::StepFailed { stderr, .. }) => {
                assert!(!stderr.contains("w0rd9"), "{stderr}");
                assert!(stderr.contains("[redacted]"), "{stderr}");
            }
            other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
        }
    }
    // A failing ATTACH stops it too.
    let missing = format!(
        "ATTACH '{}' AS \"gone\" (READ_ONLY);",
        dir.join("missing.duckdb").display()
    );
    assert!(matches!(
        run_with_prelude(
            dir,
            &db,
            "CREATE TABLE never AS SELECT 1;",
            Prelude {
                sql: Some(&missing),
                vars: &none,
                temp_files: &[],
                secrets: &secrets
            },
            &mut None
        ),
        Err(Error::StepFailed { .. })
    ));
    // Neither failing prelude let the step run.
    assert!(matches!(
        run_with_prelude(
            dir,
            &db,
            "SELECT * FROM never;",
            Prelude {
                sql: None,
                vars: &none,
                temp_files: &[],
                secrets: &[]
            },
            &mut None
        ),
        Err(Error::StepFailed { .. })
    ));
}

#[test]
#[ignore = "starts the duckdb on PATH; ci.yml's test-duckdb-lineage job runs it"]
fn a_failing_step_after_a_prelude_names_its_own_line_and_the_files_are_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = dir.join("local.duckdb");
    let out = dir.join("seen.csv");
    let mut vars = BTreeMap::new();
    vars.insert(
        "ARC_PRELUDE_TEST_VAR".to_string(),
        "from-the-prelude".to_string(),
    );
    let files = vec![crate::connection::PreludeTempFile {
        env_var: "ARC_PRELUDE_TEST_FILE".into(),
        contents: "{}".into(),
    }];
    run_with_prelude(dir, &db, &format!(
            "COPY (SELECT getenv('ARC_PRELUDE_TEST_VAR') AS v, getenv('ARC_PRELUDE_TEST_FILE') AS f) TO '{}' (HEADER false);",
            out.display()
        ), Prelude { sql: Some("SELECT 1;"), vars: &vars, temp_files: &files, secrets: &[] }, &mut None)
    .unwrap();
    let seen = std::fs::read_to_string(&out).unwrap();
    let (value, file) = seen.trim().split_once(',').unwrap();
    assert_eq!(value, "from-the-prelude");
    assert!(
        !Path::new(file).exists(),
        "{file} is removed when the step exits"
    );

    match run_with_prelude(
        dir,
        &db,
        "SELECT 1;\nSELECT *\nFROM nonexistent_tbl;\n",
        Prelude {
            sql: Some("SELECT 1;\nSELECT 2;\nSELECT 3;"),
            vars: &vars,
            temp_files: &files,
            secrets: &[],
        },
        &mut None,
    ) {
        Err(Error::StepFailed { stderr, .. }) => {
            assert!(stderr.contains("LINE 2:"), "{stderr}")
        }
        other => panic!("expected StepFailed, got {:?}", other.map(|_| ())),
    }
}

// ---- read from DuckDB 2.0's own tokens ----

/// The findings in `file`, with their lines, read from the tokens the DuckDB
/// `ARC_DUCKDB_RECORD_BIN` names gives for it.
fn live(file: &[u8]) -> Vec<(ExtensionSql, usize)> {
    super::extension_scan::scan_extension_sql(
        &tokenize_file(&record_program(), file).expect("DuckDB gives the file's tokens"),
    )
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's \
            test-duckdb-lineage job runs it"]
fn an_install_in_sql_duckdb_cannot_parse_is_still_refused() {
    assert_eq!(
        live(b"selec 1 frm ;; INSTALL h3x FROM community;"),
        vec![(install("h3x", InstallFrom::Community), 1)]
    );
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's \
            test-duckdb-lineage job runs it"]
fn an_install_inside_a_nested_comment_is_not_refused() {
    assert_eq!(
        live(b"/* a /* INSTALL h3x FROM community; */ still */ SELECT 1;"),
        vec![]
    );
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's \
            test-duckdb-lineage job runs it"]
fn a_switch_name_in_an_e_string_with_an_escaped_quote_is_refused() {
    assert_eq!(
        live(br"SELECT E'it\'s allow_parser_override_extension';"),
        vec![(
            ExtensionSql::ParserSwitch("allow_parser_override_extension".into()),
            1
        )]
    );
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's \
            test-duckdb-lineage job runs it"]
fn crlf_bom_and_zero_width_space_files_are_read_as_lf() {
    let lf = "SELECT 1;\n\nINSTALL h3x FROM community;\n";
    let refused = vec![(install("h3x", InstallFrom::Community), 3)];
    assert_eq!(live(lf.as_bytes()), refused);
    let zero_width = lf.replace("INSTALL", "\u{200b}INSTALL");
    for file in [
        lf.replace('\n', "\r\n"),
        format!("\u{feff}{lf}"),
        zero_width.clone(),
        format!("\u{feff}{}", zero_width.replace('\n', "\r\n")),
    ] {
        assert_eq!(live(file.as_bytes()), refused, "{file:?}");
    }
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's \
            test-duckdb-lineage job runs it"]
fn a_five_megabyte_values_list_is_tokenised_within_thirty_seconds() {
    let mut sql = String::from("INSERT INTO t VALUES ");
    let mut i = 0;
    while sql.len() < 5_000_000 {
        sql.push_str(&format!("({i}, 'name {i}', 'it''s'),"));
        i += 1;
    }
    sql.push_str("(0, 'last', '');\nINSTALL h3x FROM community;\n");
    let started = Instant::now();
    let found = live(sql.as_bytes());
    let took = started.elapsed();
    assert_eq!(found, vec![(install("h3x", InstallFrom::Community), 2)]);
    assert!(took < Duration::from_secs(30), "tokenising took {took:?}");
}

/// DuckDB 2.0 reads a backticked name as it reads a double-quoted one, and runs
/// `` INSTALL `h3x` FROM community ``.
#[test]
fn a_backticked_name_is_read_as_a_quoted_one() {
    assert_eq!(
        scan("INSTALL `h3x` FROM community;"),
        vec![install("h3x", InstallFrom::Community)]
    );
    assert_eq!(
        scan("SET `custom_extension_repository` = '/tmp/ext';"),
        vec![ExtensionSql::Setting("custom_extension_repository".into())]
    );
}

/// DuckDB 2.0 installs an `E'…'` name as it is written, escapes and all, so one holding
/// a backslash is a path: `INSTALL E'h3\x78'` installs a file called `h3\x78`.
#[test]
fn an_install_of_an_e_string_holding_a_backslash_is_a_path() {
    assert_eq!(
        scan(r"INSTALL E'h3\x78' FROM community;"),
        vec![ExtensionSql::InstallPath(r"h3\x78".into())]
    );
    assert_eq!(
        scan(r"INSTALL E'h3\x78';"),
        vec![ExtensionSql::InstallPath(r"h3\x78".into())]
    );
    assert_eq!(
        scan("INSTALL E'h3x' FROM community;"),
        vec![install("h3x", InstallFrom::Community)]
    );
}

/// A name split over two lines is one to DuckDB, so a vetted prefix does not pass it.
#[test]
fn a_name_continued_on_the_next_line_is_read_whole() {
    assert_eq!(
        scan("INSTALL 'h3'\n'x' FROM community;"),
        vec![install("h3x", InstallFrom::Community)]
    );
    assert_eq!(
        scan("INSTALL 'h3' -- note\r'x' FROM community;"),
        vec![install("h3x", InstallFrom::Community)]
    );
}

#[test]
fn a_file_duckdb_gives_no_tokens_for_is_refused_naming_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(dir.path(), &[("step 'load'", "SELECT 1;")]);
    let engine = mock::MockEngine::new();
    *engine.tokens_failure.borrow_mut() = Some("it printed nothing".into());
    let refused = super::check_extension_installs(&sql, Some(&v("2.0.0")), &engine).unwrap_err();
    assert!(matches!(refused, Error::SqlNotRead { .. }), "{refused:?}");
    assert_eq!(refused.exit_code(), 2);
    let message = refused.to_string();
    for needle in ["step 'load' (s0.sql)", "tokens", "it printed nothing"] {
        assert!(message.contains(needle), "{needle:?} in {message}");
    }
    // The check just before the file runs refuses it too, as a step refused before it ran.
    let mut recheck = ExtensionRecheck::default();
    let refused = recheck.check(&engine, &sql[0]).unwrap_err();
    assert!(refused.refused_before_it_ran(), "{refused:?}");
}

#[test]
fn a_file_with_no_sql_is_not_refused_when_duckdb_gives_no_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[("step 'a'", ""), ("step 'b'", ".mode list\n# x\n")],
    );
    let engine = mock::MockEngine::new();
    *engine.tokens_failure.borrow_mut() = Some("it would not start".into());
    assert!(super::check_extension_installs(&sql, Some(&v("2.0.0")), &engine).is_ok());
}

#[test]
fn the_check_before_each_file_runs_asks_again_only_for_a_file_that_changed() {
    let dir = tempfile::tempdir().unwrap();
    let sql = sources(
        dir.path(),
        &[("step 'a'", "SELECT 1;"), ("step 'b'", "SELECT 2;")],
    );
    let engine = mock::MockEngine::new();
    let installs = super::check_extension_installs(&sql, Some(&v("2.0.0")), &engine).unwrap();
    assert_eq!(*engine.tokenized.borrow(), 2);
    let mut recheck = ExtensionRecheck::new(
        installs,
        Vec::new(),
        Vec::new(),
        &ExtensionPins::new(),
        Some(&v("2.0.0")),
    );
    recheck.check(&engine, &sql[0]).unwrap();
    recheck.check(&engine, &sql[1]).unwrap();
    assert_eq!(*engine.tokenized.borrow(), 2, "neither file changed");
    std::fs::write(&sql[1].path, "SELECT 3;").unwrap();
    recheck.check(&engine, &sql[1]).unwrap();
    assert_eq!(
        *engine.tokenized.borrow(),
        3,
        "the file that changed is asked again"
    );
}

#[test]
fn each_answer_directory_is_new_and_is_removed_with_what_is_in_it() {
    let first = AnswerDir::new().unwrap();
    let second = AnswerDir::new().unwrap();
    assert_ne!(first.file(), second.file());
    std::fs::write(first.file(), "an answer").unwrap();
    let dir = first.0.clone();
    assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
    drop(first);
    assert!(!dir.exists(), "{} is removed", dir.display());
    assert!(second.0.is_dir());
}

#[test]
fn answer_dir_skips_stale_directories_and_handles_creation_errors() {
    let parent = tempfile::tempdir().unwrap();
    // Pre-create stale directories matching the first two candidate names.
    std::fs::create_dir(parent.path().join("stale-0")).unwrap();
    std::fs::create_dir(parent.path().join("stale-1")).unwrap();
    let mut attempt = 0usize;
    let created = AnswerDir::create_unique(parent.path(), |_| {
        let name = match attempt {
            0 => "stale-0".to_string(),
            1 => "stale-1".to_string(),
            _ => "fresh-2".to_string(),
        };
        attempt += 1;
        name
    })
    .expect("retries past stale directories");
    assert_eq!(attempt, 3);
    assert_eq!(created.path(), parent.path().join("fresh-2"));
    assert!(created.path().is_dir());
    drop(created);
    assert!(!parent.path().join("fresh-2").exists());
    // Stale directories left by another process are untouched.
    assert!(parent.path().join("stale-0").is_dir());

    // `new_in` includes a random nonce alongside the pid and counter so stale
    // `arc-loaded-<pid>-<n>` directories cannot collide with it.
    let pid = std::process::id();
    for n in 0..8 {
        std::fs::create_dir(parent.path().join(format!("arc-loaded-{pid}-{n}"))).unwrap();
    }
    let fresh = AnswerDir::new_in(parent.path()).expect("nonce avoids stale pid directories");
    let second = AnswerDir::new_in(parent.path()).expect("second dir gets its own nonce");
    let nonce_of = |dir: &AnswerDir| {
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(&format!("arc-loaded-{pid}-")), "{name}");
        let parts: Vec<&str> = name.split('-').collect();
        assert_eq!(
            parts.len(),
            5,
            "expected arc-loaded-<pid>-<n>-<nonce>: {name}"
        );
        assert_eq!(parts[4].len(), 16, "16-hex-digit nonce: {name}");
        parts[4].to_string()
    };
    let nonce_a = nonce_of(&fresh);
    let nonce_b = nonce_of(&second);
    assert_ne!(
        nonce_a, nonce_b,
        "each directory carries a fresh random nonce"
    );

    // Exhausting all attempts on colliding paths returns None cleanly.
    let mut tries = 0usize;
    let exhausted = AnswerDir::create_unique(parent.path(), |_| {
        tries += 1;
        "stale-0".to_string()
    });
    assert!(exhausted.is_none());
    assert_eq!(tries, MAX_ANSWER_DIR_ATTEMPTS);

    // A non-AlreadyExists error (missing parent) returns None on the first try.
    let missing = parent.path().join("does-not-exist");
    let mut missing_tries = 0usize;
    let failed = AnswerDir::create_unique(&missing, |_| {
        missing_tries += 1;
        "candidate".to_string()
    });
    assert!(failed.is_none());
    assert_eq!(missing_tries, 1);
}

#[test]
fn skips_core_installs_of_statically_linked_extensions_and_preserves_lines() {
    let dir = tempfile::tempdir().unwrap();
    let engine = mock::MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("spatial".into());
    engine
        .statically_linked
        .borrow_mut()
        .insert("sqlite".into());

    let cases = [
        (
            "same line",
            "INSTALL spatial; LOAD spatial; SELECT ST_Point(1, 2);\n",
            "                 LOAD spatial; SELECT ST_Point(1, 2);\n",
            vec![("spatial", "INSTALL spatial;", 1usize, [0usize, 16usize])],
        ),
        (
            "from core and comments",
            "-- setup\nINSTALL /* ext */ SPATIAL FROM core; -- ok\nLOAD spatial;\n",
            "-- setup\n                                     -- ok\nLOAD spatial;\n",
            vec![(
                "spatial",
                "INSTALL /* ext */ SPATIAL FROM core;",
                2,
                [9, 45],
            )],
        ),
        (
            "quoted and single-quoted names",
            "INSTALL \"spatial\";\nINSTALL `sqlite`;\nINSTALL 'spatial' FROM core;\nSELECT 1;\n",
            "                  \n                 \n                            \nSELECT 1;\n",
            vec![
                ("spatial", "INSTALL \"spatial\";", 1, [0, 18]),
                ("sqlite", "INSTALL `sqlite`;", 2, [19, 36]),
                ("spatial", "INSTALL 'spatial' FROM core;", 3, [37, 65]),
            ],
        ),
        (
            "mixed statically linked and external",
            "INSTALL spatial;\nINSTALL excel;\nLOAD spatial;\n",
            "                \nINSTALL excel;\nLOAD spatial;\n",
            vec![("spatial", "INSTALL spatial;", 1, [0, 16])],
        ),
        (
            "unterminated last statement",
            "SELECT 1;\nINSTALL spatial",
            "SELECT 1;\n               ",
            vec![("spatial", "INSTALL spatial", 2, [10, 25])],
        ),
    ];

    for (i, (label, sql, expected_sql, expected_skips)) in cases.into_iter().enumerate() {
        let file = format!("s{i}.sql");
        let path = dir.path().join(&file);
        std::fs::write(&path, sql).unwrap();
        let source = ProtocolSql {
            place: format!("step 's{i}'"),
            step: Some(format!("s{i}")),
            file: file.clone(),
            path: path.clone(),
            inline: None,
        };
        let mut recheck = ExtensionRecheck::default();
        let (warnings, prepared) = recheck.check_and_prepare(&engine, &source).unwrap();
        assert!(warnings.is_empty(), "[{label}] {warnings:?}");
        assert!(prepared.is_copy(), "[{label}] should run a copy");
        assert_eq!(
            std::fs::read_to_string(prepared.path()).unwrap(),
            expected_sql,
            "[{label}] rewritten SQL"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            sql,
            "[{label}] Protocol file stays unchanged"
        );
        let actual: Vec<(&str, &str, usize, [usize; 2])> = recheck
            .skipped_installs()
            .iter()
            .map(|s| {
                (
                    s.extension.as_str(),
                    s.statement.as_str(),
                    s.line,
                    s.byte_range,
                )
            })
            .collect();
        assert_eq!(actual, expected_skips, "[{label}] recorded skips");
        for skip in recheck.skipped_installs() {
            assert_eq!(skip.place, source.place, "[{label}]");
            assert_eq!(skip.step, source.step, "[{label}]");
            assert_eq!(skip.file, source.file, "[{label}]");
        }
        let copy_path = prepared.path().to_path_buf();
        drop(prepared);
        assert!(!copy_path.exists(), "[{label}] temp copy removed on drop");
    }
}

#[test]
fn does_not_skip_force_other_repo_version_non_builtin_or_runtime_installs() {
    let dir = tempfile::tempdir().unwrap();
    let engine = mock::MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("spatial".into());
    engine.statically_linked.borrow_mut().insert("zipfs".into());

    // Statements that pass check_extension_installs and must NOT be skipped.
    let kept = [
        ("force install", "FORCE INSTALL spatial;\n"),
        (
            "force install from core",
            "FORCE INSTALL spatial FROM core;\n",
        ),
        ("from community", "INSTALL zipfs FROM community;\n"),
        ("versioned install", "INSTALL spatial VERSION 'v1.0.0';\n"),
        (
            "versioned install from core",
            "INSTALL spatial FROM core VERSION 'v1.0.0';\n",
        ),
        ("not statically linked", "INSTALL excel;\n"),
        ("inside comment", "-- INSTALL spatial;\nSELECT 1;\n"),
        ("inside string", "SELECT 'INSTALL spatial;';\n"),
        ("inside query()", "FROM query('INSTALL spatial');\n"),
        ("after explain", "EXPLAIN INSTALL spatial;\n"),
    ];

    for (i, (label, sql)) in kept.into_iter().enumerate() {
        let file = format!("k{i}.sql");
        let path = dir.path().join(&file);
        std::fs::write(&path, sql).unwrap();
        let source = ProtocolSql {
            place: format!("step 'k{i}'"),
            step: Some(format!("k{i}")),
            file,
            path: path.clone(),
            inline: None,
        };
        let mut recheck = ExtensionRecheck::default();
        let (_, prepared) = recheck.check_and_prepare(&engine, &source).unwrap();
        assert!(!prepared.is_copy(), "[{label}] must not skip");
        assert_eq!(prepared.path(), path.as_path(), "[{label}]");
        assert!(recheck.skipped_installs().is_empty(), "[{label}]");
    }

    // Statements that check_extension_installs refuses must also never match as candidates.
    for (label, sql) in [
        ("unvetted community", "INSTALL spatial FROM community;\n"),
        ("other repo alias", "INSTALL spatial FROM core_nightly;\n"),
        (
            "address",
            "INSTALL spatial FROM 'https://example.org/ext';\n",
        ),
        ("path", "INSTALL '/tmp/spatial.duckdb_extension';\n"),
    ] {
        let tokens = engine.tokenize(sql.as_bytes()).unwrap();
        assert!(
            core_install_candidates(sql.as_bytes(), &tokens).is_empty(),
            "[{label}] must not be a candidate"
        );
    }
}

#[test]
fn statically_linked_extensions_is_asked_lazily_and_cached_across_steps_and_retries() {
    let dir = tempfile::tempdir().unwrap();
    let engine = mock::MockEngine::new();
    engine
        .statically_linked
        .borrow_mut()
        .insert("spatial".into());

    let sql = sources(
        dir.path(),
        &[
            ("step 'plain'", "SELECT 1;"),
            ("step 'a'", "INSTALL spatial; LOAD spatial;"),
            ("step 'b'", "INSTALL spatial FROM core; LOAD spatial;"),
        ],
    );
    let mut recheck = ExtensionRecheck::default();

    // A step with no INSTALL asks nothing.
    let (_, prepared) = recheck.check_and_prepare(&engine, &sql[0]).unwrap();
    assert!(!prepared.is_copy());
    assert_eq!(*engine.statically_linked_asks.borrow(), 0);

    // First step with a candidate INSTALL asks once; second step reuses the cached answer.
    let (_, prepared_a) = recheck.check_and_prepare(&engine, &sql[1]).unwrap();
    assert!(prepared_a.is_copy());
    assert_eq!(*engine.statically_linked_asks.borrow(), 1);
    let (_, prepared_b) = recheck.check_and_prepare(&engine, &sql[2]).unwrap();
    assert!(prepared_b.is_copy());
    assert_eq!(*engine.statically_linked_asks.borrow(), 1);
    assert_eq!(recheck.skipped_installs().len(), 2);

    // Retrying step 'a' replaces its skip entry rather than duplicating it.
    let (_, prepared_a2) = recheck.check_and_prepare(&engine, &sql[1]).unwrap();
    assert!(prepared_a2.is_copy());
    assert_eq!(*engine.statically_linked_asks.borrow(), 1);
    assert_eq!(recheck.skipped_installs().len(), 2);
}

#[test]
fn query_farm_keys_and_setup_sql_pass_the_guard() {
    assert_eq!(ExtensionSource::Community.alias(), "community");
    assert_eq!(
        ExtensionSource::Community.description(),
        "the community registry"
    );
    assert_eq!(ExtensionSource::QueryFarm.alias(), "query_farm");
    assert_eq!(
        ExtensionSource::QueryFarm.description(),
        "Query.Farm's repository"
    );
    assert_eq!(
        vetted_entry("zipfs").map(|e| e.source),
        Some(ExtensionSource::Community)
    );
    for name in [
        "json_schema",
        "minijinja",
        "rapidfuzz",
        "stochastic",
        "textplot",
    ] {
        assert_eq!(
            vetted_entry(name).map(|e| e.source),
            Some(ExtensionSource::QueryFarm),
            "{name}"
        );
    }
    assert!(vetted_entry("shellfs").is_none());
    assert!(vetted_entry("http_client").is_none());

    // Normalisation handles bare base64, PEM headers, and ASCII whitespace.
    let pem = format!(
        "  -----BEGIN PUBLIC KEY-----\r\n{}\n-----END PUBLIC KEY-----  ",
        QUERY_FARM_PUBLIC_KEYS[0]
    );
    assert_eq!(normalize_public_key(&pem), QUERY_FARM_PUBLIC_KEYS[0]);
    assert_eq!(
        normalize_public_key(QUERY_FARM_PUBLIC_KEYS[1]),
        QUERY_FARM_PUBLIC_KEYS[1]
    );

    let setup = query_farm_setup_sql();
    assert!(setup.contains("SET allow_extension_repositories = 'allowed';"));
    assert!(setup.contains(QUERY_FARM_PREFIX));
    assert!(setup.contains(QUERY_FARM_PUBLIC_KEYS[0]));
    assert!(setup.contains(QUERY_FARM_PUBLIC_KEYS[1]));
}

#[test]
fn scan_validates_create_extension_repository_statements() {
    let k1 = QUERY_FARM_PUBLIC_KEYS[0];
    let k2 = QUERY_FARM_PUBLIC_KEYS[1];
    let pem1 = format!("-----BEGIN PUBLIC KEY-----\n{k1}\n-----END PUBLIC KEY-----");
    let pem2 = format!("-----BEGIN PUBLIC KEY-----\n{k2}\n-----END PUBLIC KEY-----");

    // Admitted forms: OR REPLACE, IF NOT EXISTS, swapped keys, KEYS plural, PEM format, EXPLAIN ANALYZE.
    for sql in [
        format!(
            "CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
        ),
        format!(
            "CREATE EXTENSION REPOSITORY IF NOT EXISTS query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEYS '{k2}', '{k1}';"
        ),
        format!(
            "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{pem1}', '{pem2}';"
        ),
        format!(
            "EXPLAIN ANALYZE CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
        ),
    ] {
        let findings = scan_tokens_direct(&sql);
        assert_eq!(
            findings,
            vec![ExtensionSql::ExtensionRepository(RepoStatement::Admitted)],
            "[{sql}]"
        );
    }

    // Non-repository CREATE statements and DROP EXTENSION REPOSITORY are not flagged.
    assert_eq!(scan_tokens_direct("CREATE TABLE t (x INT);"), vec![]);
    assert_eq!(
        scan_tokens_direct("DROP EXTENSION REPOSITORY query_farm;"),
        vec![]
    );

    // Refused forms: wrong repo, unreadable name, missing/wrong prefix, missing/partial/duplicate/extra/invalid keys, trailing tokens.
    for (label, sql, needle) in [
        (
            "other repo",
            format!(
                "CREATE EXTENSION REPOSITORY evil WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
            ),
            "only query_farm is vetted",
        ),
        (
            "unreadable name",
            format!(
                "CREATE EXTENSION REPOSITORY 'query_farm' WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}';"
            ),
            "unreadable name",
        ),
        (
            "missing prefix clause",
            "CREATE EXTENSION REPOSITORY query_farm;".to_string(),
            "without WITH PREFIX",
        ),
        (
            "non-string prefix",
            "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX 123;".to_string(),
            "without WITH PREFIX",
        ),
        (
            "wrong prefix",
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX 'https://evil.example' USING PUBLIC KEY '{k1}', '{k2}';"
            ),
            "with prefix 'https://evil.example'",
        ),
        (
            "trailing slash prefix",
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}/' USING PUBLIC KEY '{k1}', '{k2}';"
            ),
            "must use",
        ),
        (
            "missing USING PUBLIC KEY",
            format!("CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}';"),
            "without pinning both Query.Farm public keys with USING PUBLIC KEY",
        ),
        (
            "only one key",
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}';"
            ),
            "without pinning both Query.Farm public keys",
        ),
        (
            "duplicate single key",
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k1}';"
            ),
            "without pinning both Query.Farm public keys",
        ),
        (
            "extra foreign key",
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}', 'EVILKEY';"
            ),
            "without pinning both Query.Farm public keys",
        ),
        (
            "non-string key argument",
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY 42;"
            ),
            "invalid USING PUBLIC KEY arguments",
        ),
        (
            "trailing tokens after keys",
            format!(
                "CREATE EXTENSION REPOSITORY query_farm WITH PREFIX '{QUERY_FARM_PREFIX}' USING PUBLIC KEY '{k1}', '{k2}' EXTRA;"
            ),
            "unexpected tokens after USING PUBLIC KEY",
        ),
        (
            "temp modifier on evil repo",
            format!("CREATE TEMP EXTENSION REPOSITORY evil WITH PREFIX '{QUERY_FARM_PREFIX}';"),
            "only query_farm is vetted",
        ),
        (
            "explain option before create repo",
            format!(
                "EXPLAIN (ANALYZE, FORMAT TEXT) CREATE EXTENSION REPOSITORY evil WITH PREFIX '{QUERY_FARM_PREFIX}';"
            ),
            "only query_farm is vetted",
        ),
    ] {
        let findings = scan_tokens_direct(&sql);
        match findings.as_slice() {
            [ExtensionSql::ExtensionRepository(RepoStatement::Refused(msg))] => {
                assert!(
                    msg.contains(needle),
                    "[{label}] expected {needle:?} in {msg:?}"
                );
            }
            other => panic!("[{label}] expected Refused, got {other:?}"),
        }
    }
}

/// Tokenise simple single-line test SQL directly into `Tok`s (for pure unit tests of
/// `scan_tokens` that do not depend on the recorded DuckDB token fixture).
fn scan_tokens_direct(sql: &str) -> Vec<ExtensionSql> {
    let mut toks = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'\'' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                let s = sql[start..i].to_string();
                toks.push((
                    Tok::Str {
                        text: s.clone(),
                        raw: s,
                    },
                    1,
                ));
                if i < bytes.len() {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                toks.push((
                    Tok::Word {
                        text: sql[start..i].to_string(),
                        quoted: true,
                    },
                    1,
                ));
                if i < bytes.len() {
                    i += 1;
                }
            }
            b if b.is_ascii_alphanumeric() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                toks.push((
                    Tok::Word {
                        text: sql[start..i].to_string(),
                        quoted: false,
                    },
                    1,
                ));
            }
            b => {
                toks.push((Tok::Other(b as char), 1));
                i += 1;
            }
        }
    }
    scan_tokens(&toks).into_iter().map(|(f, _)| f).collect()
}

#[test]
fn scan_reads_load_from_at_statement_start_without_false_positives() {
    assert_eq!(
        scan_tokens_direct("LOAD textplot FROM query_farm;"),
        vec![ExtensionSql::Load {
            name: "textplot".into(),
            from: InstallFrom::QueryFarm,
        }]
    );
    assert_eq!(
        scan_tokens_direct("SELECT 1; LOAD shellfs FROM query_farm;"),
        vec![ExtensionSql::Load {
            name: "shellfs".into(),
            from: InstallFrom::QueryFarm,
        }]
    );
    assert_eq!(
        scan_tokens_direct("EXPLAIN (FORMAT TEXT) ANALYZE LOAD http_client FROM query_farm;"),
        vec![ExtensionSql::Load {
            name: "http_client".into(),
            from: InstallFrom::QueryFarm,
        }]
    );
    assert_eq!(
        scan_tokens_direct("LOAD '/tmp/a.duckdb_extension' FROM query_farm;"),
        vec![ExtensionSql::LoadPath("/tmp/a.duckdb_extension".into())]
    );
    assert_eq!(
        scan_tokens_direct("LOAD zipfs FROM community; LOAD httpfs FROM core;"),
        vec![
            ExtensionSql::Load {
                name: "zipfs".into(),
                from: InstallFrom::Community,
            },
            ExtensionSql::Load {
                name: "httpfs".into(),
                from: InstallFrom::Core,
            },
        ]
    );
    assert_eq!(
        scan_tokens_direct("LOAD textplot FROM other_repo; LOAD textplot FROM 'https://x';"),
        vec![
            ExtensionSql::Load {
                name: "textplot".into(),
                from: InstallFrom::Alias("other_repo".into()),
            },
            ExtensionSql::Load {
                name: "textplot".into(),
                from: InstallFrom::Address("https://x".into()),
            },
        ]
    );
    // Bare LOAD, column alias `SELECT load x FROM t`, and `EXPLAIN SELECT load x FROM t`
    // are not `LOAD ... FROM`.
    assert_eq!(scan_tokens_direct("LOAD zipfs;"), vec![]);
    assert_eq!(scan_tokens_direct("SELECT load x FROM my_table;"), vec![]);
    assert_eq!(
        scan_tokens_direct("EXPLAIN SELECT load x FROM my_table;"),
        vec![]
    );
    assert_eq!(
        scan_tokens_direct("SET extension_repository_directory = '/tmp/repos';"),
        vec![ExtensionSql::Setting(
            "extension_repository_directory".into()
        )]
    );
}

#[test]
fn scan_reads_install_and_load_variants_without_bypass() {
    assert_eq!(
        scan_tokens_direct("INSTALL AND LOAD anofox_forecast FROM community;"),
        vec![ExtensionSql::Install {
            name: "anofox_forecast".into(),
            from: InstallFrom::Community,
        }]
    );
    assert_eq!(
        scan_tokens_direct("INSTALL /* c */ AND LOAD shellfs FROM query_farm;"),
        vec![ExtensionSql::Install {
            name: "shellfs".into(),
            from: InstallFrom::QueryFarm,
        }]
    );
    assert_eq!(
        scan_tokens_direct("FORCE INSTALL AND LOAD anofox_forecast FROM community;"),
        vec![ExtensionSql::Install {
            name: "anofox_forecast".into(),
            from: InstallFrom::Community,
        }]
    );
    assert_eq!(
        scan_tokens_direct("INSTALL AND LOAD '/tmp/x.duckdb_extension';"),
        vec![ExtensionSql::InstallPath("/tmp/x.duckdb_extension".into())]
    );
    assert_eq!(
        scan_tokens_direct("INSTALL AND LOAD webbed FROM community;"),
        vec![ExtensionSql::Install {
            name: "webbed".into(),
            from: InstallFrom::Community,
        }]
    );
    assert_eq!(
        scan_tokens_direct("INSTALL AND LOAD textplot FROM query_farm;"),
        vec![ExtensionSql::Install {
            name: "textplot".into(),
            from: InstallFrom::QueryFarm,
        }]
    );
}

#[test]
fn resolve_repo_extension_path_follows_duckdb_directory_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let make_ext = |root: &Path| {
        let file = root
            .join("v2.0.0")
            .join("osx_arm64")
            .join("repositories")
            .join("query_farm")
            .join("textplot.duckdb_extension");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"ext").unwrap();
        file
    };

    // 1. A main-directory file beside repositories/query_farm/ is ignored; only the
    //    `repositories/query_farm/` file is returned.
    let home = dir.path().join("home");
    let missing = dir.path().join("missing");
    let stale_main = home
        .join("custom_ext")
        .join("v2.0.0")
        .join("osx_arm64")
        .join("textplot.duckdb_extension");
    std::fs::create_dir_all(stale_main.parent().unwrap()).unwrap();
    std::fs::write(&stale_main, b"stale community stub").unwrap();
    let second = make_ext(&home.join("custom_ext"));
    let answers = vec![
        "version\tv2.0.0".to_string(),
        "platform\tosx_arm64".to_string(),
        format!("ext_dir\t{}", missing.display()),
        "ext_dir\t~/custom_ext".to_string(),
        format!("env_home\t{}", home.display()),
    ];
    assert_eq!(
        resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
        Some(second)
    );

    // 3. Deprecated `extension_directory` when `extension_directories` is empty.
    let legacy_root = dir.path().join("legacy");
    let legacy_file = make_ext(&legacy_root);
    let answers = vec![
        "version\tv2.0.0".to_string(),
        "platform\tosx_arm64".to_string(),
        format!("ext_dir_legacy\t{}", legacy_root.display()),
    ];
    assert_eq!(
        resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
        Some(legacy_file)
    );

    // 4. `home_directory` setting -> `<home_directory>/.duckdb/extensions`.
    let home_setting = dir.path().join("home_setting");
    let home_file = make_ext(&home_setting.join(".duckdb/extensions"));
    let answers = vec![
        "version\tv2.0.0".to_string(),
        "platform\tosx_arm64".to_string(),
        format!("home_dir\t{}", home_setting.display()),
    ];
    assert_eq!(
        resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
        Some(home_file)
    );

    // 5. `env_home` fallback -> `<HOME>/.duckdb/extensions`, and bare `~` expansion.
    let env_home = dir.path().join("env_home");
    let env_file = make_ext(&env_home.join(".duckdb/extensions"));
    let answers = vec![
        "version\tv2.0.0".to_string(),
        "platform\tosx_arm64".to_string(),
        format!("env_home\t{}", env_home.display()),
    ];
    assert_eq!(
        resolve_repo_extension_path(&answers, QUERY_FARM_ALIAS, "textplot"),
        Some(env_file)
    );
    assert_eq!(expand_home_dir("~", Some("/h")), PathBuf::from("/h"));

    // 6. Missing version, platform, home, or file returns None.
    assert_eq!(
        resolve_repo_extension_path(&["version\tv2.0.0".into()], QUERY_FARM_ALIAS, "textplot"),
        None
    );
    assert_eq!(
        resolve_repo_extension_path(
            &["version\tv2.0.0".into(), "platform\tosx_arm64".into()],
            QUERY_FARM_ALIAS,
            "textplot"
        ),
        None
    );
    assert_eq!(
        resolve_repo_extension_path(
            &[
                "version\tv2.0.0".into(),
                "platform\tosx_arm64".into(),
                format!("env_home\t{}", dir.path().join("empty").display()),
            ],
            QUERY_FARM_ALIAS,
            "textplot"
        ),
        None
    );
}

#[test]
fn check_extension_pins_uses_query_farm_source_wording_and_verifies_hash() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("textplot.duckdb_extension");
    std::fs::write(&file, b"textplot binary").unwrap();
    let hash = crate::fetch_cache::hash_file(&file).unwrap();

    // Unpinned Query.Farm extension names Query.Farm's repository.
    let engine = mock::MockEngine::new();
    let (pinned, warnings) = check_extension_pins(
        &engine,
        &["textplot".into()],
        &ExtensionPins::new(),
        Some(&v("2.0.0")),
    )
    .unwrap();
    assert!(pinned.is_empty());
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("Query.Farm's repository")
            && warnings[0].contains("arc upgrade textplot"),
        "{}",
        warnings[0]
    );

    // Pinned Query.Farm extension passes on match and refuses on mismatch.
    engine.set_install("textplot", Ok(Some(file.clone())));
    let mut pins = ExtensionPins::new();
    pins.entry("textplot".into())
        .or_default()
        .entry("v2.0.0".into())
        .or_default()
        .insert("linux_amd64".into(), hash.clone());
    let (pinned, warnings) =
        check_extension_pins(&engine, &["textplot".into()], &pins, Some(&v("2.0.0"))).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].path, file);

    let mut bad_pins = ExtensionPins::new();
    bad_pins
        .entry("textplot".into())
        .or_default()
        .entry("v2.0.0".into())
        .or_default()
        .insert("linux_amd64".into(), "0".repeat(64));
    let refused = pin_refusals(check_extension_pins(
        &engine,
        &["textplot".into()],
        &bad_pins,
        Some(&v("2.0.0")),
    ));
    assert_eq!(refused.len(), 1);
    assert!(
        refused[0].contains("Query.Farm's repository")
            && refused[0].contains("arc upgrade textplot"),
        "{}",
        refused[0]
    );
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's test-duckdb-lineage job runs it"]
fn real_duckdb_reports_statically_linked_extensions() {
    let set = statically_linked_extensions_of(&record_program());
    for built_in in ["autocomplete", "core_functions", "icu", "json", "parquet"] {
        assert!(set.contains(built_in), "{built_in} in {set:?}");
    }
    assert!(
        !set.contains("spatial"),
        "spatial is not statically linked on release: {set:?}"
    );
    assert!(
        !set.contains("httpfs"),
        "httpfs is not statically linked on release: {set:?}"
    );
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's test-duckdb-lineage job runs it"]
fn real_duckdb_extension_catalog_and_classifier() {
    let catalog = extension_catalog_of(&record_program()).expect("read DuckDB catalog");
    assert_eq!(
        classify_extension("fts", &catalog),
        Ok(ExtensionSource::Core)
    );
    assert_eq!(
        classify_extension("json", &catalog),
        Ok(ExtensionSource::Core)
    );
    assert_eq!(
        classify_extension("sqlite", &catalog),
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
    assert!(
        classify_extension("anofox_forecast", &catalog).is_err(),
        "anofox_forecast must be refused even if installed locally"
    );
    assert!(
        classify_extension("shellfs", &catalog).is_err(),
        "shellfs must be refused"
    );
}

#[test]
fn query_farm_is_the_first_pinned_repository_and_its_setup_is_unchanged() {
    let first = &PINNED_REPOSITORIES[0];
    assert_eq!(first.alias, QUERY_FARM_ALIAS);
    assert_eq!(first.prefix, QUERY_FARM_PREFIX);
    assert_eq!(first.public_keys, &QUERY_FARM_PUBLIC_KEYS[..]);
    // Each entry is registered by alias and prefix, never by a host name, and holds
    // full keys as `USING PUBLIC KEY` takes them.
    for repo in PINNED_REPOSITORIES {
        assert!(!repo.alias.contains('.'), "{}", repo.alias);
        assert!(repo.prefix.starts_with("https://"), "{}", repo.prefix);
        assert!(!repo.public_keys.is_empty());
        for key in repo.public_keys {
            assert_eq!(normalize_public_key(key), *key);
            assert!(!key.starts_with("sha256:") && key.len() > 64, "{key}");
        }
        assert!(semver::Version::parse(repo.min_duckdb).is_ok());
    }
    // No key for the AWS extension repository is pinned yet.
    assert!(PINNED_REPOSITORIES.iter().all(|repo| repo.alias != "aws"));
    assert_eq!(
        query_farm_setup_sql(),
        format!(
            "SET allow_extension_repositories = 'allowed'; \
                 CREATE OR REPLACE EXTENSION REPOSITORY query_farm WITH PREFIX \
                 'https://duckdb-extensions.query.farm' USING PUBLIC KEY '{}', '{}';",
            QUERY_FARM_PUBLIC_KEYS[0], QUERY_FARM_PUBLIC_KEYS[1]
        )
    );
}

fn required(name: &str, repository: &str, min_duckdb: Option<&str>) -> RequiredExtension {
    RequiredExtension {
        name: name.into(),
        repository: repository.into(),
        min_duckdb: min_duckdb.map(str::to_string),
        connection: format!("{name}_conn"),
    }
}

fn guard_refusals(
    required: &[RequiredExtension],
    version: Option<&semver::Version>,
) -> Vec<String> {
    let engine = mock::MockEngine::new();
    match check_connection_extensions(required, version, &ExtensionPins::new(), &engine) {
        Err(Error::ExtensionRefused { refusals }) => refusals,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn connection_extension_guard_gates_community_and_vendor_repos() {
    // Core extensions pass on the oldest DuckDB arc accepts, and ask the engine nothing.
    let engine = mock::MockEngine::new();
    let core = [
        required("postgres", "core", None),
        required("mysql", "core", None),
        required("sqlite", "core", None),
        required("aws", "core", None),
        required("httpfs", "core", None),
    ];
    let (pinned, warnings) =
        check_connection_extensions(&core, Some(&v("2.0.0")), &ExtensionPins::new(), &engine)
            .unwrap();
    assert!(pinned.is_empty() && warnings.is_empty(), "{warnings:?}");
    assert!(engine.calls.borrow().is_empty());

    // Community extensions off the vetted list are refused, naming the connection.
    let refused = guard_refusals(
        &[required("snowflake", "community", None)],
        Some(&v("2.0.1")),
    );
    assert_eq!(refused.len(), 1);
    assert!(
        refused[0].contains("connection 'snowflake_conn'")
            && refused[0].contains("snowflake is not on the vetted list"),
        "{}",
        refused[0]
    );

    // A vetted community extension goes through the pin check: with no pin it is
    // let through with the pin check's warning.
    for name in ["h3", "bigquery"] {
        let engine = mock::MockEngine::new();
        let (pinned, warnings) = check_connection_extensions(
            &[required(name, "community", None)],
            Some(&v("2.0.1")),
            &ExtensionPins::new(),
            &engine,
        )
        .unwrap();
        assert!(pinned.is_empty());
        assert!(
            warnings
                .iter()
                .any(|w| w.contains(&format!("{name} has no pin"))),
            "{warnings:?}"
        );
    }

    // The AWS repository's extensions are refused on every version: below 2.0.1 for
    // the version, from 2.0.1 on for the key arc has not pinned.
    for name in ["athena", "redshift"] {
        let ext = [required(name, "aws", Some("2.0.1"))];
        let old = guard_refusals(&ext, Some(&v("2.0.0")));
        assert!(
            old[0].contains(&format!("connection '{name}_conn'"))
                && old[0].contains(">=2.0.1")
                && old[0].contains("2.0.0"),
            "{}",
            old[0]
        );
        let unknown = guard_refusals(&ext, None);
        assert!(unknown[0].contains(">=2.0.1"), "{}", unknown[0]);
        for version in ["2.0.1", "2.1.0"] {
            let new = guard_refusals(&ext, Some(&v(version)));
            assert!(
                new[0]
                    .contains("arc has pinned no public key for the AWS extension repository yet"),
                "{}",
                new[0]
            );
        }
    }

    // A version floor arc cannot read refuses rather than being dropped.
    let refused = guard_refusals(
        &[required("athena", "aws", Some("two point one"))],
        Some(&v("9.0.0")),
    );
    assert!(
        refused[0].contains(">=two point one") && refused[0].contains("cannot read"),
        "{}",
        refused[0]
    );

    // Any repository with no entry in the pinned table is refused.
    let refused = guard_refusals(&[required("x", "nightly", None)], Some(&v("2.0.1")));
    assert!(
        refused[0].contains("pinned no public key") && refused[0].contains("nightly"),
        "{}",
        refused[0]
    );

    // Every refusal is reported at once, one line each.
    let refused = guard_refusals(
        &[
            required("snowflake", "community", None),
            required("athena", "aws", Some("2.0.1")),
            required("postgres", "core", None),
        ],
        Some(&v("2.0.1")),
    );
    assert_eq!(refused.len(), 2, "{refused:?}");
}

#[test]
#[ignore = "starts the DuckDB 2.0 build ARC_DUCKDB_RECORD_BIN names; ci.yml's test-duckdb-lineage job runs it"]
fn real_duckdb_install_and_load_guard_and_static_skip() {
    let program = record_program();
    let source = ProtocolSql {
        place: "step 's'".into(),
        step: Some("s".into()),
        file: "models/s.sql".into(),
        path: PathBuf::from("models/s.sql"),
        inline: None,
    };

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
            "force install and load",
            "FORCE INSTALL AND LOAD anofox_forecast FROM community;",
            "anofox_forecast",
        ),
        (
            "path install and load",
            "INSTALL AND LOAD '/tmp/x.duckdb_extension';",
            "/tmp/x.duckdb_extension",
        ),
    ] {
        let tokens = tokenize_file(&program, sql.as_bytes()).expect("DuckDB tokenizes SQL");
        let check = check_file(&source, &tokens);
        assert!(
            check.refusals.iter().any(|r| r.contains(needle)),
            "[{label}] expected {needle:?} in {:?}",
            check.refusals
        );
    }

    let sql = "INSTALL AND LOAD json FROM core;\nSELECT 1;\n";
    let tokens = tokenize_file(&program, sql.as_bytes()).expect("DuckDB tokenizes SQL");
    let candidates = core_install_candidates(sql.as_bytes(), &tokens);
    let static_set = statically_linked_extensions_of(&program);
    let (rewritten, skipped) =
        strip_statically_linked_installs(&source, sql.as_bytes(), candidates, &static_set)
            .expect("json is statically linked in DuckDB v2.0.1");
    assert_eq!(
        String::from_utf8(rewritten).unwrap(),
        "            LOAD json FROM core;\nSELECT 1;\n"
    );
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].extension, "json");
    assert_eq!(skipped[0].statement, "INSTALL AND LOAD json FROM core;");
}

#[test]
fn secret_extensions_refuse_unvetted_community_and_admit_core_and_vetted() {
    use crate::secrets::RequiredSecretExtension;

    let engine = mock::MockEngine::new();

    // Unvetted community extension (`ai`) is refused before step 1.
    let unvetted = vec![RequiredSecretExtension {
        name: "ai".to_string(),
        repository: "community".to_string(),
        secrets: vec!["openai".to_string()],
    }];
    let err = check_extension_installs_with_secrets(&[], &unvetted, Some(&v("2.0.1")), &engine)
        .expect_err("unvetted community secret extension must be refused");
    match err {
        Error::ExtensionRefused { refusals } => {
            assert_eq!(refusals.len(), 1);
            assert!(
                refusals[0].contains("secrets.openai")
                    && refusals[0].contains("not on the vetted list"),
                "{}",
                refusals[0]
            );
        }
        other => panic!("expected ExtensionRefused, got {other:?}"),
    }

    // Core extensions (`httpfs`, `azure`) are admitted without requiring a community pin
    // and without pre-recording extensions that no SQL step has installed or loaded yet.
    let core = vec![
        RequiredSecretExtension {
            name: "httpfs".to_string(),
            repository: "core".to_string(),
            secrets: vec!["private_lake".to_string()],
        },
        RequiredSecretExtension {
            name: "azure".to_string(),
            repository: "core".to_string(),
            secrets: vec!["az_store".to_string()],
        },
    ];
    let installs = check_extension_installs_with_secrets(&[], &core, Some(&v("2.0.1")), &engine)
        .expect("core secret extensions are allowed");
    assert!(installs.installed.is_empty());
    assert!(installs.recorded.is_empty());

    // A vetted community extension flows into `installed` so `check_extension_pins` verifies it.
    let vetted_comm = vec![RequiredSecretExtension {
        name: "zipfs".to_string(),
        repository: "community".to_string(),
        secrets: vec!["zip_secret".to_string()],
    }];
    let installs =
        check_extension_installs_with_secrets(&[], &vetted_comm, Some(&v("2.0.1")), &engine)
            .expect("vetted community extension admitted");
    assert_eq!(installs.installed, vec!["zipfs"]);
    assert_eq!(installs.recorded, vec!["zipfs"]);
}

#[test]
fn answer_dir_write_private_file_sets_modes_and_refuses_overwrite_or_missing_dir() {
    let dir = AnswerDir::new().unwrap();
    let path = dir
        .write_private_file("auth.json", b"{\"ok\":true}")
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"{\"ok\":true}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
    // Refuses overwriting an existing file (`create_new`).
    assert!(dir.write_private_file("auth.json", b"second").is_err());

    // Refuses when the directory has been removed (`set_permissions` error propagates).
    let gone = AnswerDir::new().unwrap();
    std::fs::remove_dir_all(gone.path()).unwrap();
    assert!(gone.write_private_file("auth.json", b"nope").is_err());
}
