use super::commands::{ColorArg, ProfileFormatArg, parse_query_in, parse_sample_size};
use super::run::*;
use super::*;

#[test]
fn a_relative_path_variable_is_made_absolute_and_nothing_else_is() {
    use std::ffi::OsStr;
    let abs = |var, v: &str| absolute_env_path(var, OsStr::new(v)).unwrap();
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(abs("ARCFORM_DB_DIR", "dbs"), Some(cwd.join("dbs")));
    assert_eq!(
        abs("ARC_DUCKDB_BIN", "bin/duckdb"),
        Some(cwd.join("bin/duckdb"))
    );
    assert_eq!(abs("ARCFORM_DB_DIR", "/var/dbs"), None);
    assert_eq!(abs("ARCFORM_DB_DIR", ""), None);
    assert_eq!(abs("ARCFORM_DB_DIR", "  "), None);
    // `off` is the fetch cache's switch, in any case; for any other variable it is a path.
    assert_eq!(abs("ARCFORM_FETCH_CACHE", "off"), None);
    assert_eq!(abs("ARCFORM_FETCH_CACHE", "OFF"), None);
    assert_eq!(abs("ARCFORM_FETCH_CACHE", "cache"), Some(cwd.join("cache")));
    assert_eq!(abs("ARCFORM_DB_DIR", "off"), Some(cwd.join("off")));
}

// `arc init` creates arcform.yaml, models/, sources/ and a .gitignore.
#[test]
fn test_init_creates_project_structure() {
    let base = tempfile::tempdir().unwrap();
    init_at("my_project", base.path()).unwrap();

    let project = base.path().join("my_project");
    assert!(
        project.join("arcform.yaml").is_file(),
        "arcform.yaml should exist"
    );
    assert!(project.join("models").is_dir(), "models/ should exist");
    assert!(project.join("sources").is_dir(), "sources/ should exist");
    assert!(
        project.join(IGNORE_FILENAME).is_file(),
        "the ignore list should exist"
    );
}

// Generated manifest has correct defaults.
#[test]
fn test_init_manifest_defaults() {
    let base = tempfile::tempdir().unwrap();
    init_at("analytics", base.path()).unwrap();

    let yaml_path = base.path().join("analytics/arcform.yaml");
    let content = fs::read_to_string(&yaml_path).unwrap();
    let manifest: Manifest = serde_yaml::from_str(&content).unwrap();

    assert_eq!(manifest.name, "analytics");
    assert_eq!(manifest.engine, "duckdb");
    assert_eq!(manifest.db, None, "arc init writes no db: line");
    assert!(
        !content.lines().any(|l| l.starts_with("db")),
        "arc init writes no db: line:\n{content}"
    );
    let db = manifest.db_path(&base.path().join("analytics")).unwrap();
    assert!(
        !db.starts_with(base.path().canonicalize().unwrap()),
        "and its database is not beside the manifest: {}",
        db.display()
    );
    assert!(db.ends_with("analytics.duckdb"), "{}", db.display());
    assert!(manifest.top_level_steps().is_empty());
}

// Empty project name is rejected.
#[test]
fn test_init_empty_name_rejected() {
    let base = tempfile::tempdir().unwrap();
    let err = init_at("", base.path()).unwrap_err();
    assert!(
        err.to_string().contains("empty"),
        "should reject empty name: {err}"
    );
}

// Whitespace-only project name is rejected.
#[test]
fn test_init_whitespace_name_rejected() {
    let base = tempfile::tempdir().unwrap();
    let err = init_at("   ", base.path()).unwrap_err();
    assert!(
        err.to_string().contains("empty"),
        "should reject whitespace name: {err}"
    );
}

// Init fails if project directory already exists.
#[test]
fn test_init_project_already_exists() {
    let base = tempfile::tempdir().unwrap();
    init_at("my_project", base.path()).unwrap();
    let err = init_at("my_project", base.path()).unwrap_err();
    assert!(
        err.to_string().contains("already exists"),
        "should reject existing project: {err}"
    );
}

use clap::Parser;

// `arc registry list` parses.
#[test]
fn test_registry_list_parses() {
    let cli = Cli::try_parse_from(["arc", "registry", "list"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Registry {
            cmd: RegistryCmd::List { refresh: false }
        }
    ));
}

// `arc registry list --refresh` parses.
#[test]
fn test_registry_list_refresh_parses() {
    let cli = Cli::try_parse_from(["arc", "registry", "list", "--refresh"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Registry {
            cmd: RegistryCmd::List { refresh: true }
        }
    ));
}

// `arc registry show <name>` parses.
#[test]
fn test_registry_show_parses() {
    let cli = Cli::try_parse_from(["arc", "registry", "show", "brewtrend"]).unwrap();
    match cli.command {
        Commands::Registry {
            cmd: RegistryCmd::Show { name, refresh },
        } => {
            assert_eq!(name, "brewtrend");
            assert!(!refresh);
        }
        _ => panic!("expected Show"),
    }
}

// `arc registry fetch <name> --version <ref>` parses.
#[test]
fn test_registry_fetch_with_version_parses() {
    let cli = Cli::try_parse_from(["arc", "registry", "fetch", "brewtrend", "--version", "v1.2"])
        .unwrap();
    match cli.command {
        Commands::Registry {
            cmd:
                RegistryCmd::Fetch {
                    name,
                    version,
                    latest,
                    ..
                },
        } => {
            assert_eq!(name, "brewtrend");
            assert_eq!(version.as_deref(), Some("v1.2"));
            assert!(!latest);
        }
        _ => panic!("expected Fetch"),
    }
}

// `--version` and `--latest` together are mutually exclusive at parse time.
#[test]
fn test_version_latest_mutually_exclusive() {
    let r = Cli::try_parse_from([
        "arc",
        "registry",
        "fetch",
        "brewtrend",
        "--version",
        "v1.0",
        "--latest",
    ]);
    assert!(
        r.is_err(),
        "version + latest together should error at parse time"
    );
}

// `arc registry run <name>` accepts repeated --param.
#[test]
fn test_registry_run_accepts_repeated_params() {
    let cli = Cli::try_parse_from([
        "arc",
        "registry",
        "run",
        "brewtrend",
        "--param",
        "DATE=2026-04-29",
        "--param",
        "MODE=local",
    ])
    .unwrap();
    match cli.command {
        Commands::Registry {
            cmd: RegistryCmd::Run { params, .. },
        } => {
            assert_eq!(params.len(), 2);
        }
        _ => panic!("expected Registry::Run"),
    }
}

// top-level --verbose flag is global.
#[test]
fn test_verbose_flag_is_global() {
    let cli = Cli::try_parse_from(["arc", "--verbose", "registry", "list"]).unwrap();
    assert!(cli.verbose);
}

// unknown subcommand errors.
#[test]
fn test_unknown_subcommand_errors() {
    let r = Cli::try_parse_from(["arc", "registry", "drop"]);
    assert!(r.is_err());
}

// `arc create-protocol <dir>` parses, with every option defaulted.
#[test]
fn test_create_protocol_parses() {
    let cli = Cli::try_parse_from(["arc", "create-protocol", "fieldbook"]).unwrap();
    match cli.command {
        Commands::CreateProtocol {
            dir,
            name,
            engine,
            db,
        } => {
            assert_eq!(dir, PathBuf::from("fieldbook"));
            assert!(name.is_none() && engine.is_none() && db.is_none());
        }
        _ => panic!("expected CreateProtocol"),
    }
}

// `arc edit-protocol --dir <d> replace <path> <value>` parses.
#[test]
fn test_edit_protocol_replace_parses() {
    let cli = Cli::try_parse_from([
        "arc",
        "edit-protocol",
        "--dir",
        "proto",
        "replace",
        "steps[0].command",
        "\"true\"",
    ])
    .unwrap();
    match cli.command {
        Commands::EditProtocol { dir, op } => {
            assert_eq!(dir, PathBuf::from("proto"));
            assert!(matches!(op, EditOp::Replace { .. }));
        }
        _ => panic!("expected EditProtocol"),
    }
}

// The edit-protocol directory defaults to the current directory.
#[test]
fn test_edit_protocol_dir_defaults_to_cwd() {
    let cli = Cli::try_parse_from(["arc", "edit-protocol", "delete", "steps[0]"]).unwrap();
    match cli.command {
        Commands::EditProtocol { dir, .. } => assert_eq!(dir, PathBuf::from(".")),
        _ => panic!("expected EditProtocol"),
    }
}

// The path grammar: keys, indices, the root — and the refusals.
#[test]
fn test_parse_path_grammar() {
    use PathPart::{Index, Key};
    assert_eq!(
        parse_path("steps[2].command").unwrap(),
        vec![Key("steps".into()), Index(2), Key("command".into())]
    );
    assert_eq!(
        parse_path("params.port.default").unwrap(),
        vec![
            Key("params".into()),
            Key("port".into()),
            Key("default".into())
        ]
    );
    assert_eq!(parse_path(".").unwrap(), vec![]);
    // A path may open with an index, for YAML whose root is a sequence.
    assert_eq!(
        parse_path("[0].name").unwrap(),
        vec![Index(0), Key("name".into())]
    );
    assert_eq!(
        parse_path("steps[name=load.raw].command").unwrap(),
        vec![
            Key("steps".into()),
            PathPart::Named("load.raw".into()),
            Key("command".into())
        ]
    );

    for bad in [
        "",
        "steps..command",
        "steps.",
        "steps[x]",
        "steps[0",
        "steps[0]tail",
        "steps[]",
        "steps[name=]",
        "steps[name=load",
    ] {
        let err = parse_path(bad).unwrap_err();
        assert!(
            matches!(err, Error::EditTarget { .. }),
            "{bad:?} must be refused as an edit-target error, got {err}"
        );
    }

    // Each refusal gives its own reason, not one a later check happens
    // to reach.
    for (bad, reason) in [
        ("steps[0", "unclosed `[`"),
        ("steps[name=load", "unclosed `[`"),
        ("steps[0]tail", "after `]`"),
        ("steps..command", "empty path segment"),
        ("steps[name=]", "names no item"),
        ("steps[x]", "not a number"),
    ] {
        let err = parse_path(bad).unwrap_err().to_string();
        assert!(err.contains(reason), "{bad:?}: {err}");
    }
}

// Each verb maps field-for-field onto the library's edit value — the CLI
// adds argument surface, not semantics.
#[test]
fn test_ops_map_onto_the_library_edit_values() {
    let steps_cmd = || vec!["steps".into(), 0.into(), "command".into()];
    assert_eq!(
        spec_edit_of(EditOp::Replace {
            path: "steps[0].command".into(),
            value: "v".into()
        })
        .unwrap(),
        SpecEdit::Replace {
            path: steps_cmd(),
            value: "v".into()
        }
    );
    assert_eq!(
        spec_edit_of(EditOp::Rewrite {
            path: "steps[0].command".into(),
            from: "a".into(),
            to: "b".into()
        })
        .unwrap(),
        SpecEdit::RewriteFragment {
            path: steps_cmd(),
            from: "a".into(),
            to: "b".into()
        }
    );
    assert_eq!(
        spec_edit_of(EditOp::Add {
            path: ".".into(),
            key: "engine".into(),
            value: "duckdb".into()
        })
        .unwrap(),
        SpecEdit::Add {
            path: vec![],
            key: "engine".into(),
            value: "duckdb".into()
        }
    );
    assert_eq!(
        spec_edit_of(EditOp::Append {
            path: "steps".into(),
            item: "  - name: x\n".into()
        })
        .unwrap(),
        SpecEdit::Append {
            path: vec!["steps".into()],
            item: "  - name: x\n".into()
        }
    );
    assert_eq!(
        spec_edit_of(EditOp::Delete {
            path: "steps[1]".into()
        })
        .unwrap(),
        SpecEdit::Delete {
            path: vec!["steps".into(), 1.into()]
        }
    );
    assert_eq!(
        spec_edit_of(EditOp::Reorder {
            path: "steps".into(),
            from: "1".into(),
            to: "0".into()
        })
        .unwrap(),
        SpecEdit::Reorder {
            path: vec!["steps".into()],
            from: 1,
            to: 0
        }
    );
    for (to, landing) in [
        ("before=clean", Landing::Before("clean".into())),
        ("after=clean", Landing::After("clean".into())),
    ] {
        assert_eq!(
            spec_edit_of(EditOp::Reorder {
                path: "steps".into(),
                from: "name=load".into(),
                to: to.into()
            })
            .unwrap(),
            SpecEdit::Move {
                path: vec!["steps".into()],
                name: "load".into(),
                to: landing
            }
        );
    }
    // A name with an index, either way round, and an empty name are
    // refused before any file is read.
    for (from, to) in [
        ("name=load", "0"),
        ("1", "before=clean"),
        ("name=", "before=clean"),
        ("name=load", "after="),
        ("load", "0"),
    ] {
        assert!(
            matches!(
                spec_edit_of(EditOp::Reorder {
                    path: "steps".into(),
                    from: from.into(),
                    to: to.into()
                }),
                Err(Error::EditTarget { .. })
            ),
            "{from} {to}"
        );
    }
    assert_eq!(
        spec_edit_of(EditOp::SetPackPin {
            pack_id: "clip-vit-b32".into(),
            rev: "2026-01".into(),
            sha256: "a".repeat(64),
        })
        .unwrap(),
        SpecEdit::SetPackPin {
            pack_id: "clip-vit-b32".into(),
            rev: "2026-01".into(),
            sha256: "a".repeat(64),
        }
    );
    assert_eq!(
        spec_edit_of(EditOp::RemovePackPin {
            pack_id: "clip-vit-b32".into(),
        })
        .unwrap(),
        SpecEdit::RemovePackPin {
            pack_id: "clip-vit-b32".into(),
        }
    );
}

// create-protocol writes a loadable spec through the gate, derives the
// name from the directory, and refuses a second create.
#[test]
fn test_create_protocol_writes_once_through_the_gate() {
    let base = tempfile::tempdir().unwrap();
    let history = LocalHistory::at_root(base.path().join("history"));
    let dir = base.path().join("notes");
    create_protocol(&dir, None, None, None, &history).unwrap();

    let m = Manifest::load(&dir).unwrap();
    assert_eq!(m.name, "notes");
    assert!(m.top_level_steps().is_empty());

    // No --db: the file carries no db line, and the database is <name>.duckdb in
    // arc's data folder rather than beside the manifest.
    let text = fs::read_to_string(dir.join("arcform.yaml")).unwrap();
    assert!(
        !text.lines().any(|l| l.starts_with("db")),
        "no db line without --db:\n{text}"
    );
    let db = m.db_path(&dir).unwrap();
    assert!(
        !db.starts_with(dir.canonicalize().unwrap()),
        "{}",
        db.display()
    );
    assert!(db.ends_with("notes.duckdb"), "{}", db.display());

    let err = create_protocol(&dir, None, None, None, &history).unwrap_err();
    assert!(
        err.to_string().contains("already exists"),
        "an existing spec must be refused, never overwritten: {err}"
    );
}

// --name / --engine / --db override the derived defaults.
#[test]
fn test_create_protocol_applies_overrides() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("anything");
    create_protocol(
        &dir,
        Some("tides".to_string()),
        Some("sqlite3".to_string()),
        Some("state/tides.db".to_string()),
        &LocalHistory::at_root(base.path().join("history")),
    )
    .unwrap();

    let m = Manifest::load(&dir).unwrap();
    assert_eq!(m.name, "tides");
    assert_eq!(m.engine, "sqlite3");
    assert_eq!(m.db.as_deref(), Some("state/tides.db"));
    let text = fs::read_to_string(dir.join("arcform.yaml")).unwrap();
    assert!(
        text.lines().any(|l| l == "db: state/tides.db"),
        "--db writes the line:\n{text}"
    );
}

// A directory with no usable file name needs --name.
#[test]
fn test_create_protocol_requires_a_derivable_name() {
    let base = tempfile::tempdir().unwrap();
    let history = LocalHistory::at_root(base.path().join("history"));
    let err = create_protocol(Path::new("."), None, None, None, &history).unwrap_err();
    assert!(err.to_string().contains("--name"), "{err}");
}

// edit-protocol refuses when there is no spec to edit.
#[test]
fn test_edit_protocol_requires_a_spec() {
    let base = tempfile::tempdir().unwrap();
    let err = edit_protocol(
        base.path(),
        EditOp::Delete {
            path: "steps[0]".into(),
        },
        &LocalHistory::at_root(base.path().join("history")),
    )
    .unwrap_err();
    assert!(matches!(err, Error::ManifestNotFound), "{err}");
}

// `arc history list` / `show <id>` / `restore <id>` parse, with the
// directory defaulting to the cwd and no file unless `--file` names one.
#[test]
fn test_history_subcommands_parse() {
    let cli = Cli::try_parse_from(["arc", "history", "list"]).unwrap();
    match cli.command {
        Commands::History {
            cmd: HistoryCmd::List { dir, file, .. },
        } => {
            assert_eq!(dir, PathBuf::from("."));
            assert_eq!(file, None);
        }
        _ => panic!("expected History/List"),
    }

    let cli = Cli::try_parse_from(["arc", "history", "list", "--file", "charts/a.yaml"]).unwrap();
    match cli.command {
        Commands::History {
            cmd: HistoryCmd::List { file, .. },
        } => assert_eq!(file, Some(PathBuf::from("charts/a.yaml"))),
        _ => panic!("expected History/List"),
    }

    let cli = Cli::try_parse_from([
        "arc",
        "history",
        "show",
        "1700000000000-000-save",
        "--file",
        "charts/a.yaml",
    ])
    .unwrap();
    match cli.command {
        Commands::History {
            cmd: HistoryCmd::Show { id, file, .. },
        } => {
            assert_eq!(id, "1700000000000-000-save");
            assert_eq!(file, Some(PathBuf::from("charts/a.yaml")));
        }
        _ => panic!("expected History/Show"),
    }

    let cli = Cli::try_parse_from([
        "arc",
        "history",
        "restore",
        "1700000000000-000-save",
        "--dir",
        "notes",
    ])
    .unwrap();
    match cli.command {
        Commands::History {
            cmd: HistoryCmd::Restore { id, dir, file },
        } => {
            assert_eq!(id, "1700000000000-000-save");
            assert_eq!(dir, PathBuf::from("notes"));
            assert_eq!(file, None);
        }
        _ => panic!("expected History/Restore"),
    }

    let cli = Cli::try_parse_from([
        "arc",
        "history",
        "restore",
        "1700000000000-000-save",
        "--file",
        "charts/a.yaml",
    ])
    .unwrap();
    match cli.command {
        Commands::History {
            cmd: HistoryCmd::Restore { file, .. },
        } => assert_eq!(file, Some(PathBuf::from("charts/a.yaml"))),
        _ => panic!("expected History/Restore"),
    }
}

// The numbers a user reads in `arc history --help` must be the numbers
// the store enforces. This fails when the policy constants move without
// the stated policy moving with them.
#[test]
fn test_the_stated_policy_matches_the_enforced_policy() {
    use clap::CommandFactory;
    let cmd = Cli::command();
    let about = cmd
        .find_subcommand("history")
        .expect("history subcommand exists")
        .get_long_about()
        .expect("history carries a long about")
        .to_string();
    assert!(
        about.contains(&format!("{} snapshots", crate::spec::HISTORY_MAX_ENTRIES)),
        "the stated bound drifted from HISTORY_MAX_ENTRIES:
{about}"
    );
    assert!(
        about.contains(&format!(
            "{} seconds",
            crate::spec::HISTORY_MERGE_WINDOW.as_secs()
        )),
        "the stated merge window drifted from HISTORY_MERGE_WINDOW:
{about}"
    );
}

// The CLI surface end to end: create records the first save, an edit
// checkpoints the state it replaces, list prints the policy beside the
// entries, show hands back exact bytes, restore rolls back and reports.
/// A writer that refuses the line `arc history list` writes about the log,
/// and takes every other.
struct RefusesTheVersionLine(Vec<u8>);

impl std::io::Write for RefusesTheVersionLine {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.starts_with(b"versions: ") {
            return Err(std::io::Error::other("the log line is refused"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// The line saying where the folder's log is fails the listing when it
// cannot be written, as every other line of the listing does.
#[test]
fn a_log_line_the_listing_cannot_write_fails_the_listing() {
    let base = tempfile::tempdir().unwrap();
    let history = LocalHistory::at_root(base.path().join("history"));
    let dir = base.path().join("notes");
    create_protocol(&dir, None, None, None, &history).unwrap();

    let mut out = RefusesTheVersionLine(Vec::new());
    let refused = history_list(&dir, None, &history, &mut out);
    let written = String::from_utf8(out.0).unwrap();
    assert!(written.contains("policy: "), "{written}");
    assert!(
        refused.is_err(),
        "the refused line went unreported:\n{written}"
    );
}

// The human listing without `--file` carries each recorded entry, so a
// listing that read no entries would fail here.
#[test]
fn the_human_listing_without_a_file_names_every_recorded_entry() {
    let base = tempfile::tempdir().unwrap();
    let history = LocalHistory::at_root(base.path().join("history"));
    let dir = base.path().join("notes");
    create_protocol(&dir, None, None, None, &history).unwrap();
    edit_protocol(
        &dir,
        EditOp::Replace {
            path: "name".into(),
            value: "renamed".into(),
        },
        &history,
    )
    .unwrap();
    let entries = history.entries(&dir).unwrap();
    assert!(!entries.is_empty());

    let mut listed = Vec::new();
    history_list(&dir, None, &history, &mut listed).unwrap();
    let listed = String::from_utf8(listed).unwrap();
    for entry in &entries {
        assert!(
            listed.contains(&entry.id),
            "{} missing:\n{listed}",
            entry.id
        );
    }
    assert!(
        listed.contains(&format!("({} recorded state(s)", entries.len())),
        "{listed}"
    );
}

#[test]
fn test_history_cli_round_trip() {
    let base = tempfile::tempdir().unwrap();
    let history = LocalHistory::at_root(base.path().join("history"));
    let dir = base.path().join("notes");
    create_protocol(&dir, None, None, None, &history).unwrap();
    let created = fs::read_to_string(dir.join("arcform.yaml")).unwrap();

    edit_protocol(
        &dir,
        EditOp::Replace {
            path: "name".into(),
            value: "renamed".into(),
        },
        &history,
    )
    .unwrap();
    let edited = fs::read_to_string(dir.join("arcform.yaml")).unwrap();
    assert_ne!(created, edited);

    let mut listed = Vec::new();
    history_list(&dir, None, &history, &mut listed).unwrap();
    let listed = String::from_utf8(listed).unwrap();
    assert!(listed.contains("save"), "{listed}");
    assert!(
        listed.contains("policy:"),
        "the policy prints under the listing: {listed}"
    );

    // The pre-edit state is recorded; show returns its exact bytes.
    let entries = history.entries(&dir).unwrap();
    let pre_edit = entries
        .iter()
        .find(|e| history.read(&dir, &e.id).unwrap() == created)
        .expect("the created state is recorded");
    let mut shown = Vec::new();
    history_show(&dir, None, &pre_edit.id, &history, &mut shown).unwrap();
    assert_eq!(String::from_utf8(shown).unwrap(), created);

    // Restore rolls the file back and says so.
    let mut out = Vec::new();
    history_restore(&dir, None, &pre_edit.id.clone(), &history, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("restored"), "{out}");
    assert_eq!(
        fs::read_to_string(dir.join("arcform.yaml")).unwrap(),
        created
    );

    // An unknown id is refused by name.
    let mut sink = Vec::new();
    let err = history_restore(&dir, None, "not-an-id", &history, &mut sink).unwrap_err();
    assert!(matches!(err, Error::HistoryEntryNotFound { .. }), "{err}");
}

#[test]
fn history_show_text_reads_spec_and_file_and_refuses_outside_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("proto");
    let history = LocalHistory::at_root(tmp.path().join("history"));
    create_protocol(&dir, Some("demo".into()), None, None, &history).unwrap();
    let spec_entries = history.entries(&dir).unwrap();
    let spec_id = &spec_entries[0].id;
    assert_eq!(
        history_show_text(&dir, None, spec_id, &history).unwrap(),
        fs::read_to_string(dir.join("arcform.yaml")).unwrap()
    );

    let chart = dir.join("charts").join("c.yaml");
    fs::create_dir_all(chart.parent().unwrap()).unwrap();
    let chart_id = history
        .record_save_for_file(&chart, "mark: lineY\n")
        .unwrap()
        .expect("recorded")
        .id;
    assert_eq!(
        history_show_text(&dir, Some(Path::new("charts/c.yaml")), &chart_id, &history).unwrap(),
        "mark: lineY\n"
    );

    let err = history_show_text(&dir, Some(Path::new("../escape.yaml")), &chart_id, &history)
        .unwrap_err();
    assert!(
        err.to_string().contains("outside the Protocol folder"),
        "{err}"
    );
}

// module documentation contains the four vocabulary anchors.
#[test]
fn test_registry_module_doc_contains_anchors() {
    let body = include_str!("../registry/mod.rs");
    let lower = body.to_lowercase();
    for anchor in ["asset", "two-tier", "transport", "sister work"] {
        assert!(
            lower.contains(anchor),
            "registry/mod.rs doc should mention '{anchor}'"
        );
    }
}

// ------------------------------------------------------ arc operation

/// A writer whose every write fails, standing in for a closed pipe or a
/// full disk on stdout.
struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("stdout is closed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// A listing that could not be written is an error, not an empty success:
// an agent reading a truncated list must be told it is truncated.
#[test]
fn operation_list_reports_a_failed_write_in_both_forms() {
    for json in [false, true] {
        let err = operation_list(json, &mut FailingWriter).unwrap_err();
        assert!(
            err.to_string().contains("stdout is closed"),
            "json={json}: {err}"
        );
    }
}

#[test]
fn operation_describe_carries_title_sentence_and_aliases() {
    let mut out = Vec::new();
    operation_describe("fill-nulls", &mut out).expect("describe succeeds");
    let described: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(described["title"], "Fill in missing values");
    assert_eq!(described["kind"], "operation");
    assert!(
        described["sentence"]
            .as_str()
            .is_some_and(|s| s.ends_with('.')),
        "{described}"
    );
    let aliases = described["aliases"].as_array().expect("aliases is a list");
    assert!(
        aliases.contains(&serde_json::json!({ "word": "fill_null", "source": "Polars" })),
        "{described}"
    );
    // A word whose tool goes unnamed has no `source` key at all.
    assert!(
        aliases
            .iter()
            .all(|a| a.get("source").is_none_or(serde_json::Value::is_string)),
        "{described}"
    );
}

#[test]
fn operation_list_json_carries_the_title() {
    let mut out = Vec::new();
    operation_list(true, &mut out).expect("list succeeds");
    let listed: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    let fill = listed
        .as_array()
        .expect("an array")
        .iter()
        .find(|e| e["long_name"] == "fill-nulls")
        .expect("fill-nulls is listed");
    assert_eq!(fill["title"], "Fill in missing values");
    assert_eq!(fill["stage"], "shape");
    assert_eq!(fill["kind"], "operation");

    let entries = listed.as_array().expect("an array");
    let export = entries
        .iter()
        .find(|e| e["long_name"] == "parquet_export")
        .expect("parquet_export is listed");
    assert_eq!(export["kind"], "operator");
    assert_eq!(export["stage"], "publish");
    assert_eq!(export["title"], "Export to Parquet");

    for internal in ["html_link_discover", "ducklake_write", "lake_descriptor"] {
        assert!(
            entries.iter().all(|e| e["long_name"] != internal),
            "internal operator `{internal}` must not appear in operation list"
        );
    }
    let operator_count = entries.iter().filter(|e| e["kind"] == "operator").count();
    assert_eq!(
        operator_count,
        crate::operator::explorer_facing_names().len()
    );
}

#[test]
fn operation_search_names_how_each_hit_matched() {
    let mut out = Vec::new();
    operation_search("keep only", true, &mut out).expect("search succeeds");
    let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    let hits = hits.as_array().expect("an array");
    assert!(
        hits.contains(&serde_json::json!({
            "long_name": "filter-rows",
            "kind": "operation",
            "title": "Filter rows",
            "tier": 3,
            "matched": "alias",
            "word": "Keep Only",
        })),
        "{hits:?}"
    );
    // A title, long-name or sentence match carries no word and no source.
    let mut out = Vec::new();
    operation_search("fill-nulls", true, &mut out).expect("search succeeds");
    let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(
        hits[0],
        serde_json::json!({
            "long_name": "fill-nulls",
            "kind": "operation",
            "title": "Fill in missing values",
            "tier": 1,
            "matched": "long_name",
        })
    );
    // An operator hit carries `"kind": "operator"`.
    let mut out = Vec::new();
    operation_search("parquet export", true, &mut out).expect("search succeeds");
    let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(
        hits[0],
        serde_json::json!({
            "long_name": "parquet_export",
            "kind": "operator",
            "title": "Export to Parquet",
            "tier": 1,
            "matched": "long_name",
        })
    );
}

#[test]
fn operation_search_json_carries_an_aliases_source() {
    let mut out = Vec::new();
    operation_search("fill_null", true, &mut out).expect("search succeeds");
    let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(
        hits[0],
        serde_json::json!({
            "long_name": "fill-nulls",
            "kind": "operation",
            "title": "Fill in missing values",
            "tier": 3,
            "matched": "alias",
            "word": "fill_null",
            "source": "Polars",
        })
    );
}

#[test]
fn operation_search_text_reads_as_the_palette() {
    let mut out = Vec::new();
    operation_search("fill_null", false, &mut out).expect("search succeeds");
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
        text.lines().next(),
        Some("Fill in missing values  fill_null in Polars"),
        "{text}"
    );
    let mut out = Vec::new();
    operation_search("keep only", false, &mut out).expect("search succeeds");
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.lines()
            .any(|l| l == "Filter rows  also known as \u{201c}Keep Only\u{201d}"),
        "{text}"
    );
}

#[test]
fn operation_search_with_no_hit_prints_nothing_and_succeeds() {
    for json in [false, true] {
        let mut out = Vec::new();
        operation_search("zzzzqqqq", json, &mut out).expect("search succeeds");
        let text = String::from_utf8(out).unwrap();
        if json {
            assert_eq!(text.trim(), "[]");
        } else {
            assert!(text.is_empty(), "{text}");
        }
    }
}

#[test]
fn operation_search_reports_a_failed_write_in_both_forms() {
    for json in [false, true] {
        let err = operation_search("filter", json, &mut FailingWriter).unwrap_err();
        assert!(
            err.to_string().contains("stdout is closed"),
            "json={json}: {err}"
        );
    }
}

#[test]
fn operation_describe_carries_the_stage() {
    for (long_name, stage) in [
        ("read-file", "connect"),
        ("fill-nulls", "shape"),
        ("join-tables", "model"),
    ] {
        let mut out = Vec::new();
        operation_describe(long_name, &mut out).expect("describe succeeds");
        let described: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(described["stage"], stage, "{described}");
    }
}

#[test]
fn operation_describe_reports_a_failed_write() {
    let err = operation_describe("filter-rows", &mut FailingWriter).unwrap_err();
    assert!(err.to_string().contains("stdout is closed"), "{err}");
}

#[test]
fn operation_describe_operator_carries_metadata_and_with_schema() {
    let mut out = Vec::new();
    operation_describe("parquet_export", &mut out).expect("describe succeeds");
    let described: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(described["kind"], "operator");
    assert_eq!(described["stage"], "publish");
    assert_eq!(described["version"], "1");
    assert!(described["with_schema"]["properties"]["input"].is_object());
    assert!(described["with_schema"]["properties"]["dest"].is_object());
    assert!(described["parameters"]["properties"].get("input").is_none());
    assert!(described["parameters"]["properties"].get("dest").is_none());
    assert_eq!(described["title"], "Export to Parquet");
    assert!(described["sentence"].is_string());
    assert!(described["aliases"].is_array());
}

#[test]
fn operator_check_succeeds_on_valid_with_and_fails_with_faults_on_invalid() {
    let mut out = Vec::new();
    dispatch_operator(
        OperatorCmd::Check {
            operator: "parquet_export@1".to_string(),
            with: r#"{"input":"orders","dest":"build/orders.parquet"}"#.to_string(),
            json: true,
        },
        &mut out,
    )
    .expect("valid check succeeds");
    let got: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(got["valid"], true);
    assert_eq!(got["faults"], serde_json::json!([]));
    assert_eq!(
        got["assets"],
        serde_json::json!({
            "reads": [{ "name": "orders", "kind": "table" }],
            "produces": [{ "name": "build/orders.parquet", "kind": "file" }],
        })
    );

    let mut text_out = Vec::new();
    dispatch_operator(
        OperatorCmd::Check {
            operator: "parquet_export@1".to_string(),
            with: r#"{"input":"orders","dest":"build/orders.parquet"}"#.to_string(),
            json: false,
        },
        &mut text_out,
    )
    .expect("valid text check succeeds");
    let text = String::from_utf8(text_out).unwrap();
    assert!(text.contains("ok: parquet_export@1"), "{text}");
    assert!(text.contains("orders (table)"), "{text}");
    assert!(text.contains("build/orders.parquet (file)"), "{text}");

    let mut bad_out = Vec::new();
    let err = dispatch_operator(
        OperatorCmd::Check {
            operator: "parquet_export@1".to_string(),
            with: r#"{"input":"orders"}"#.to_string(),
            json: true,
        },
        &mut bad_out,
    )
    .unwrap_err();
    assert!(matches!(err, Error::ManifestValidation(_)), "{err:?}");
    let bad: serde_json::Value = serde_json::from_slice(&bad_out).expect("fault JSON");
    assert_eq!(bad["valid"], false);
    assert_eq!(bad["faults"][0]["path"], "with.dest");
    assert!(bad["assets"].is_null());

    let mut unsat_out = Vec::new();
    let err = dispatch_operator(
        OperatorCmd::Check {
            operator: "parquet_export@99".to_string(),
            with: "{}".to_string(),
            json: true,
        },
        &mut unsat_out,
    )
    .unwrap_err();
    assert!(matches!(err, Error::ManifestValidation(_)), "{err:?}");
    assert!(unsat_out.is_empty());
}

#[test]
fn operator_describe_lists_every_operator_the_build_holds() {
    let mut out = Vec::new();
    dispatch_operator(OperatorCmd::Describe { operator: None }, &mut out)
        .expect("listing succeeds");
    let listed: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(
        listed,
        serde_json::json!({ "operators": crate::operator::catalog_names() })
    );
    assert!(
        listed["operators"]
            .as_array()
            .is_some_and(|ops| ops.iter().any(|op| op == "http_fetch")),
        "{listed}"
    );
}

#[test]
fn operator_describe_prints_an_operators_with_schema() {
    let mut out = Vec::new();
    dispatch_operator(
        OperatorCmd::Describe {
            operator: Some("http_fetch".to_string()),
        },
        &mut out,
    )
    .expect("describe succeeds");
    let schema: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
    assert_eq!(
        Some(schema.clone()),
        crate::operator::with_schema("http_fetch")
    );
    assert_eq!(schema["type"], "object", "{schema}");
}

#[test]
fn operator_describe_refuses_an_unknown_operator_writing_nothing() {
    let mut out = Vec::new();
    let err = dispatch_operator(
        OperatorCmd::Describe {
            operator: Some("no_such_operator".to_string()),
        },
        &mut out,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("no operator called `no_such_operator`"),
        "{err}"
    );
    assert!(out.is_empty());
}

#[test]
fn operator_update_cli_refuses_conflicting_description_flags() {
    let parsed = Cli::try_parse_from([
        "arc",
        "operator",
        "update",
        "--step",
        "export",
        "--with",
        r#"{"input":"orders","dest":"build/orders.parquet"}"#,
        "--description",
        "why",
        "--clear-description",
    ]);
    assert!(
        parsed.is_err(),
        "passing both --description and --clear-description must be refused by CLI parser"
    );

    let mut out = Vec::new();
    let err = dispatch_operator(
        OperatorCmd::Update {
            step: "export".to_string(),
            with: r#"{"input":"orders","dest":"build/orders.parquet"}"#.to_string(),
            description: Some("why".to_string()),
            clear_description: true,
            dir: PathBuf::from("."),
        },
        &mut out,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("--description")
            && err.to_string().contains("--clear-description"),
        "{err}"
    );
    assert!(out.is_empty());

    // Leading-hyphen values on `--with` and `--description` must be accepted
    // (kills `allow_hyphen_values` mutations).
    let hyphen = Cli::try_parse_from([
        "arc",
        "operator",
        "update",
        "--step",
        "export",
        "--with",
        "-1",
        "--description",
        "- tuned neighbours",
    ])
    .expect("allow_hyphen_values accepts leading-hyphen --with and --description");
    match hyphen.command {
        Commands::Operator {
            cmd:
                OperatorCmd::Update {
                    step,
                    with,
                    description,
                    clear_description,
                    ..
                },
        } => {
            assert_eq!(step, "export");
            assert_eq!(with, "-1");
            assert_eq!(description.as_deref(), Some("- tuned neighbours"));
            assert!(!clear_description);
        }
        _ => panic!("expected OperatorCmd::Update"),
    }
}

#[test]
fn sql_recognise_reports_a_failed_write() {
    let cmd = SqlCmd::Recognise {
        sql: "SELECT * FROM orders WHERE amount > 100".to_string(),
    };
    let err = dispatch_sql(cmd, &mut FailingWriter).unwrap_err();
    assert!(err.to_string().contains("stdout is closed"), "{err}");
}

#[test]
fn sql_query_reports_a_failed_write() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nengine: duckdb\ndb: data.duckdb\nsteps: []\nassets: {}\n",
    )
    .unwrap();
    crate::scratch_duckdb::open(&dir.path().join("data.duckdb")).unwrap();
    let cmd = SqlCmd::Query {
        sql: "SELECT 1".to_string(),
        dir: dir.path().to_path_buf(),
        limit: 100,
        target: None,
    };
    let err = dispatch_sql(cmd, &mut FailingWriter).unwrap_err();
    assert!(err.to_string().contains("stdout is closed"), "{err}");
}

#[test]
fn table_describe_reports_a_failed_write() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nengine: duckdb\ndb: data.duckdb\nsteps: []\nassets: {}\n",
    )
    .unwrap();
    crate::scratch_duckdb::open(&dir.path().join("data.duckdb"))
        .unwrap()
        .execute_batch("CREATE TABLE t AS SELECT 1 AS i")
        .unwrap();
    let cmd = TableCmd::Describe {
        table: "t".to_string(),
        dir: dir.path().to_path_buf(),
        target: None,
    };
    let err = dispatch_table(cmd, &mut FailingWriter).unwrap_err();
    assert!(err.to_string().contains("stdout is closed"), "{err}");
}

#[test]
fn operation_record_reports_a_failed_write() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop");
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(
        dir.join("arcform.yaml"),
        "name: shop\nsteps:\n  - name: orders\n    sql: models/orders.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("models/orders.sql"),
        "CREATE TABLE orders AS SELECT 1 AS amount;\n",
    )
    .unwrap();
    let arguments = operation_arguments(&["where=amount > 0".to_string()]).unwrap();
    let history = LocalHistory::at_root(root.path().join("history"));
    let request = crate::record::OperationRequest {
        long_name: "filter-rows",
        on: Some("orders"),
        reads: &serde_json::Map::new(),
        name: "big",
        arguments: &arguments,
        description: None,
        stage: None,
        group: None,
        tags: &[],
        secrets: &[],
        connection: None,
    };
    let err = operation_record(&dir, &request, &history, false, &mut FailingWriter).unwrap_err();
    assert!(err.to_string().contains("stdout is closed"), "{err}");
}

#[test]
fn sql_record_reports_a_failed_write_for_each_kind_of_recording() {
    for sql in [
        "SELECT * FROM orders WHERE amount > 0",
        "SELECT amount FROM orders",
    ] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shop");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: shop\nsteps:\n  - name: orders\n    sql: models/orders.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/orders.sql"),
            "CREATE TABLE orders AS SELECT 1 AS amount;\n",
        )
        .unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        let request = crate::record::SqlRequest {
            sql,
            name: "big",
            description: None,
            stage: None,
            group: None,
            tags: &[],
        };
        let err = sql_record(&dir, &request, &history, &mut FailingWriter).unwrap_err();
        assert!(err.to_string().contains("stdout is closed"), "{sql}: {err}");
    }
}

#[test]
fn operation_arguments_split_each_at_its_first_equals_sign() {
    let arguments =
        operation_arguments(&["where=region = 'north'".to_string(), "label=".to_string()]).unwrap();
    assert_eq!(
        serde_json::Value::Object(arguments),
        serde_json::json!({ "where": "region = 'north'", "label": "" })
    );
}

#[test]
fn operation_arguments_refuse_an_entry_without_a_value_and_a_repeated_key() {
    let err = operation_arguments(&["where".to_string()]).unwrap_err();
    assert!(
        err.to_string().contains("`--arg where` must be KEY=VALUE"),
        "{err}"
    );
    let err =
        operation_arguments(&["where=a > 1".to_string(), "where=b > 1".to_string()]).unwrap_err();
    assert!(
        err.to_string()
            .contains("`--arg where` is given more than once"),
        "{err}"
    );
}

#[test]
fn protocol_read_reports_a_failed_write_in_both_forms() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: p\nengine: duckdb\nsteps: []\n",
    )
    .unwrap();
    for json in [false, true] {
        let err = protocol_read(dir.path(), json, &mut FailingWriter).unwrap_err();
        assert!(
            err.to_string().contains("stdout is closed"),
            "json={json}: {err}"
        );
    }
}

// A step on a connection says so, and the Protocol's connections are listed by name,
// type and access.
#[test]
fn protocol_reading_summary_names_connections() {
    use crate::connection::{ConnectionDescriptor, ConnectionType};
    use crate::protocol_reading::{Declared, ProtocolReading, StepKind, StepReading};

    let descriptor = |name: &str, r#type, read_only| ConnectionDescriptor {
        name: name.to_string(),
        r#type,
        read_only,
        host: None,
        port: None,
        database: None,
        schema: None,
        path: None,
        options: Default::default(),
    };
    let reading = ProtocolReading {
        name: "shop".to_string(),
        steps: vec![StepReading {
            name: "recent".to_string(),
            kind: StepKind::Sql,
            block: None,
            operator: None,
            statements: Vec::new(),
            reads: vec!["app_db.orders".to_string()],
            creates: vec!["recent".to_string()],
            changes: Vec::new(),
            sources: Vec::new(),
            depends_on: Declared::Absent,
            produces: Declared::Absent,
            connection: Some("app_db".to_string()),
            stage: None,
            stage_authored: false,
            group: None,
            tags: Vec::new(),
        }],
        assets: Vec::new(),
        warnings: Vec::new(),
        connections: vec![
            descriptor("app_db", ConnectionType::Postgres, true),
            descriptor("crm", ConnectionType::Sqlite, false),
        ],
    };
    assert_eq!(
        format_protocol_reading_summary(&reading),
        "protocol: shop\nsteps (1):\n  \
             recent [sql]: on app_db; reads app_db.orders; creates recent\n\
             connections (2):\n  app_db (postgres, read-only)\n  crm (sqlite, read-write)\n"
    );
}

#[test]
fn write_protocol_reading_summary_renders_all_step_kinds_assets_and_warnings() {
    use crate::protocol_reading::{
        AssetReading, Declared, OperatorRef, ProtocolReading, StatementForm, StatementReading,
        StepKind, StepReading,
    };

    let empty = ProtocolReading {
        name: "empty".to_string(),
        steps: Vec::new(),
        assets: Vec::new(),
        warnings: Vec::new(),
        connections: Vec::new(),
    };
    assert_eq!(
        format_protocol_reading_summary(&empty),
        "protocol: empty\nsteps (0):\n"
    );

    let stmt = |index: usize| StatementReading {
        index,
        line: index,
        byte_range: None,
        form: StatementForm::Query,
        reads: Vec::new(),
        creates: Vec::new(),
        changes: Vec::new(),
        destroys: Vec::new(),
        internal: Vec::new(),
        file_destination: None,
        dynamic_table_calls: false,
        read_by: "sqlparser".to_string(),
        unread: None,
    };
    let full = ProtocolReading {
        name: "shop".to_string(),
        steps: vec![
            StepReading {
                name: "init".to_string(),
                kind: StepKind::Hook,
                block: None,
                operator: None,
                statements: Vec::new(),
                reads: Vec::new(),
                creates: Vec::new(),
                changes: Vec::new(),
                sources: Vec::new(),
                depends_on: Declared::Absent,
                produces: Declared::Absent,
                connection: None,
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            },
            StepReading {
                name: "load".to_string(),
                kind: StepKind::Sql,
                block: None,
                operator: None,
                statements: vec![stmt(1), stmt(2)],
                reads: vec!["raw_orders".to_string()],
                creates: vec!["orders".to_string()],
                changes: Vec::new(),
                sources: Vec::new(),
                depends_on: Declared::Absent,
                produces: Declared::Absent,
                connection: None,
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            },
            StepReading {
                name: "patch".to_string(),
                kind: StepKind::Sql,
                block: None,
                operator: None,
                statements: vec![stmt(1)],
                reads: Vec::new(),
                creates: Vec::new(),
                changes: vec!["orders".to_string()],
                sources: Vec::new(),
                depends_on: Declared::Names(vec!["raw_orders".to_string(), "items".to_string()]),
                produces: Declared::Empty,
                connection: None,
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            },
            StepReading {
                name: "export".to_string(),
                kind: StepKind::Op,
                block: None,
                operator: Some(OperatorRef {
                    name: "parquet_export".to_string(),
                    version: "1.0.0".to_string(),
                    known: true,
                }),
                statements: Vec::new(),
                reads: vec!["orders".to_string()],
                creates: vec!["orders.parquet".to_string()],
                changes: Vec::new(),
                sources: Vec::new(),
                depends_on: Declared::Absent,
                produces: Declared::Names(vec!["orders.parquet".to_string()]),
                connection: None,
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            },
            StepReading {
                name: "note".to_string(),
                kind: StepKind::Command,
                block: None,
                operator: None,
                statements: Vec::new(),
                reads: Vec::new(),
                creates: Vec::new(),
                changes: Vec::new(),
                sources: Vec::new(),
                depends_on: Declared::Empty,
                produces: Declared::Absent,
                connection: None,
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            },
            StepReading {
                name: "verify".to_string(),
                kind: StepKind::Check,
                block: None,
                operator: None,
                statements: vec![stmt(1)],
                reads: vec!["orders".to_string()],
                creates: Vec::new(),
                changes: Vec::new(),
                sources: Vec::new(),
                depends_on: Declared::Absent,
                produces: Declared::Absent,
                connection: None,
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            },
            StepReading {
                name: "count".to_string(),
                kind: StepKind::Measure,
                block: None,
                operator: None,
                statements: vec![stmt(1)],
                reads: vec!["orders".to_string()],
                creates: Vec::new(),
                changes: Vec::new(),
                sources: Vec::new(),
                depends_on: Declared::Absent,
                produces: Declared::Absent,
                connection: None,
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            },
        ],
        assets: vec![
            AssetReading {
                name: "orders".to_string(),
                as_written: None,
                kind: "table".to_string(),
                created_by: vec!["load".to_string()],
                changed_by: vec!["patch".to_string()],
            },
            AssetReading {
                name: "raw_orders".to_string(),
                as_written: None,
                kind: "source".to_string(),
                created_by: Vec::new(),
                changed_by: Vec::new(),
            },
        ],
        warnings: vec!["step 'load': unread statement".to_string()],
        connections: Vec::new(),
    };
    assert_eq!(
        format_protocol_reading_summary(&full),
        "\
protocol: shop
steps (7):
  init [hook]
  load [sql]: 2 statements; reads raw_orders; creates orders
  patch [sql]: 1 statement; changes orders; depends_on raw_orders, items; produces []
  export [op]: parquet_export@1.0.0; reads orders; creates orders.parquet; produces orders.parquet
  note [command]: depends_on []
  verify [check]: 1 statement; reads orders
  count [measure]: 1 statement; reads orders
assets (2):
  orders (table): created by load; changed by patch
  raw_orders (source)
warning: step 'load': unread statement
"
    );
}

#[test]
fn run_cli_flags_resolve_overrides_before_chdir_and_db_override_shares_state_db() {
    use crate::state::StateBackend;
    use clap::Parser;

    let cli = Cli::try_parse_from([
        "arc",
        "run",
        "--dir",
        "sub/proto",
        "--input",
        "raw=data/raw.csv",
        "--input",
        "parts=data/parts",
        "--no-publish",
        "--no-notify",
        "--source-dir",
        "src_proto",
        "--db",
        "tmp/isolated.duckdb",
        "--secrets-stdin",
        "--forwarded-secret",
        "MY_API_KEY",
        "--forwarded-secret=SECOND_VAL",
    ])
    .unwrap();

    let Commands::Run {
        dir,
        inputs,
        no_publish,
        no_notify,
        source_dir,
        db,
        secrets_stdin,
        forwarded_secrets,
        ..
    } = cli.command
    else {
        panic!("expected Commands::Run");
    };
    assert_eq!(dir, PathBuf::from("sub/proto"));
    assert!(no_publish);
    assert!(no_notify);
    assert!(secrets_stdin);
    assert_eq!(
        forwarded_secrets,
        vec!["MY_API_KEY".to_string(), "SECOND_VAL".to_string()]
    );

    let startup_cwd = tempfile::tempdir().unwrap();
    let overrides = resolve_run_overrides_at(
        startup_cwd.path(),
        &inputs,
        no_publish,
        no_notify,
        source_dir,
        db,
        forwarded_secrets,
    )
    .unwrap();
    assert_eq!(
        overrides.forwarded_secret_names,
        vec!["MY_API_KEY".to_string(), "SECOND_VAL".to_string()]
    );
    assert_eq!(
        overrides.inputs,
        vec![
            ("raw".to_string(), startup_cwd.path().join("data/raw.csv")),
            ("parts".to_string(), startup_cwd.path().join("data/parts")),
        ]
    );
    assert_eq!(
        overrides.source_dir,
        Some(startup_cwd.path().join("src_proto"))
    );
    assert_eq!(
        overrides.db_override,
        Some(startup_cwd.path().join("tmp/isolated.duckdb"))
    );

    let cli_updates =
        Cli::try_parse_from(["arc", "run", "--secret-updates", "state/rotated.json"]).unwrap();
    let Commands::Run { secret_updates, .. } = cli_updates.command else {
        panic!("expected Commands::Run");
    };
    assert_eq!(secret_updates, Some(PathBuf::from("state/rotated.json")));

    let proto = tempfile::tempdir().unwrap();
    fs::write(
        proto.path().join("arcform.yaml"),
        "name: child\ndb: manifest.duckdb\nsteps:\n  - name: s\n    command: echo ok\n",
    )
    .unwrap();
    let manifest = Manifest::load(proto.path()).unwrap();
    let isolated_db = startup_cwd.path().join("isolated/child.duckdb");
    let state = state_backend_for_run(&manifest, proto.path(), Some(&isolated_db)).unwrap();
    state.init().unwrap();
    assert!(isolated_db.is_file());
    assert!(!proto.path().join("manifest.duckdb").exists());
}

#[test]
fn test_report_subcommands_parse_and_reject_removed_run_flag() {
    let cli = Cli::try_parse_from(["arc", "report", "write"]).unwrap();
    match cli.command {
        Commands::Report {
            cmd:
                ReportCmd::Write {
                    dir,
                    file,
                    prose,
                    target,
                },
        } => {
            assert_eq!(dir, PathBuf::from("."));
            assert_eq!(file, None);
            assert_eq!(prose, None);
            assert_eq!(target, None);
        }
        _ => panic!("expected Report/Write"),
    }

    let cli = Cli::try_parse_from([
        "arc", "report", "write", "--dir", "p", "--file", "draft.md", "--target", "prod",
    ])
    .unwrap();
    match cli.command {
        Commands::Report {
            cmd:
                ReportCmd::Write {
                    dir,
                    file,
                    prose,
                    target,
                },
        } => {
            assert_eq!(dir, PathBuf::from("p"));
            assert_eq!(file, Some(PathBuf::from("draft.md")));
            assert_eq!(prose, None);
            assert_eq!(target.as_deref(), Some("prod"));
        }
        _ => panic!("expected Report/Write"),
    }

    assert!(
        Cli::try_parse_from([
            "arc",
            "report",
            "write",
            "--prose",
            "---\ntitle: Brief\n---\nBody\n"
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from(["arc", "report", "write", "--file", "a.md", "--prose", "b"]).is_err()
    );
    assert!(Cli::try_parse_from(["arc", "report", "write", "--run", "r1"]).is_err());

    let cli =
        Cli::try_parse_from(["arc", "report", "check", "--dir", "p", "--target", "prod"]).unwrap();
    match cli.command {
        Commands::Report {
            cmd: ReportCmd::Check { dir, target },
        } => {
            assert_eq!(dir, PathBuf::from("p"));
            assert_eq!(target.as_deref(), Some("prod"));
        }
        _ => panic!("expected Report/Check"),
    }
}

#[test]
fn early_scrubber_for_run_scrubs_non_secret_named_forwarded_values() {
    let dir = tempfile::tempdir().unwrap();
    let secrets_path = dir.path().join("secrets.json");
    fs::write(
        &secrets_path,
        r#"{"API_TOKEN":"tok_secret_value_12345","CUSTOM_HANDLE":"forwarded_handle_98765","PLAIN_LABEL":"plain_unforwarded_99999"}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secrets_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let input = crate::secrets::SecretInput::from_file(&secrets_path).unwrap();
    let scrubber = early_scrubber_for_run(&input, &["CUSTOM_HANDLE".to_string()]);
    let scrubbed = scrubber.scrub(
        "api=tok_secret_value_12345 custom=forwarded_handle_98765 plain=plain_unforwarded_99999",
    );
    assert!(!scrubbed.contains("tok_secret_value_12345"), "{scrubbed}");
    assert!(!scrubbed.contains("forwarded_handle_98765"), "{scrubbed}");
    assert!(scrubbed.contains("plain_unforwarded_99999"), "{scrubbed}");
}

#[test]
fn escape_terminal_control_neutralises_escape_sequences_and_keeps_plain_names() {
    assert_eq!(escape_terminal_control("orders.parquet"), "orders.parquet");
    assert_eq!(
        escape_terminal_control("safe\x1b[31mred\nline\x7f.csv"),
        r"safe\u{1b}[31mred\nline\u{7f}.csv"
    );
}

#[test]
fn cli_value_parsers_and_arg_conversions_cover_every_variant() {
    use crate::inspect::ProfileFormat;
    use crate::spec::QueryIn;
    use crate::terminal::ColorChoice;

    assert_eq!(ColorChoice::from(ColorArg::Auto), ColorChoice::Auto);
    assert_eq!(ColorChoice::from(ColorArg::Always), ColorChoice::Always);
    assert_eq!(ColorChoice::from(ColorArg::Never), ColorChoice::Never);

    assert_eq!(
        ProfileFormat::from(ProfileFormatArg::Json),
        ProfileFormat::Json
    );
    assert_eq!(
        ProfileFormat::from(ProfileFormatArg::JsonSchema),
        ProfileFormat::JsonSchema
    );

    assert_eq!(parse_query_in("database"), Ok(QueryIn::Database));
    assert_eq!(parse_query_in("duckdb"), Ok(QueryIn::DuckDb));
    let err = parse_query_in("sqlite").unwrap_err();
    assert!(
        err.contains("sqlite") && err.contains("database") && err.contains("duckdb"),
        "{err}"
    );

    assert_eq!(parse_sample_size("1"), Ok(1));
    assert_eq!(parse_sample_size("250"), Ok(250));
    let zero_err = parse_sample_size("0").unwrap_err();
    assert!(zero_err.contains("at least 1"), "{zero_err}");
    assert!(parse_sample_size("not-a-number").is_err());
}
