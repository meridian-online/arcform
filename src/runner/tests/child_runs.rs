//! Running a Protocol inside another, with its inputs, overrides and retries.

use super::*;

#[test]
fn runner_stages_inputs_sets_env_handles_fallback_same_file_and_missing_required() {
    // 1. Supplying --input raw=<src> links without copying, sets ARC_INPUT_RAW to
    // <dir>/<input.path>, and directory inputs symlink and re-stage cleanly.
    let src_dir = tempfile::tempdir().unwrap();
    let src_file = src_dir.path().join("external_raw.csv");
    fs::write(&src_file, "id,val\n1,a\n").unwrap();
    let src_parts = src_dir.path().join("ext_parts");
    fs::create_dir_all(&src_parts).unwrap();
    fs::write(src_parts.join("p1.txt"), "part1").unwrap();

    let proto = tempfile::tempdir().unwrap();
    let yaml = "\
name: child
db: build/child.duckdb
inputs:
  raw:
    path: build/raw.csv
  parts:
    path: build/parts
    kind: directory
    required: false
steps:
  - name: process
    command: echo ok
    depends_on: [build/raw.csv, build/parts]
    produces: [build/out.txt]
    preconditions:
      - modified_after:
          path: build/out.txt
          period: 24h
";
    setup_project(proto.path(), yaml, &[]);

    let engine = MockEngine::new();
    engine.set_command_writes("echo ok", &proto.path().join("build/out.txt"), b"done");
    let state = MockStateBackend::new();
    run_with_overrides(
        proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                ("raw".to_string(), src_file.clone()),
                ("parts".to_string(), src_parts.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    let staged_file = proto.path().join("build/raw.csv");
    let staged_parts = proto.path().join("build/parts");
    assert_eq!(fs::read_to_string(&staged_file).unwrap(), "id,val\n1,a\n");
    assert_eq!(
        fs::read_to_string(staged_parts.join("p1.txt")).unwrap(),
        "part1"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let src_meta = fs::metadata(&src_file).unwrap();
        let dst_meta = fs::metadata(&staged_file).unwrap();
        assert_eq!(
            (src_meta.dev(), src_meta.ino()),
            (dst_meta.dev(), dst_meta.ino()),
            "file input should be hardlinked without copying bytes"
        );
        assert!(
            fs::symlink_metadata(&staged_parts)
                .unwrap()
                .file_type()
                .is_symlink(),
            "directory input should be symlinked"
        );
    }

    let calls = engine.calls.borrow();
    let env = match &calls[0] {
        MockCall::Command { env, .. } => env,
        other => panic!("expected command call, got {other:?}"),
    };
    assert_eq!(
        env.get("ARC_INPUT_RAW"),
        Some(&staged_file.to_string_lossy().into_owned()),
        "ARC_INPUT_RAW must point to <dir>/<input.path>, not the external path"
    );
    assert_eq!(
        env.get("ARC_INPUT_PARTS"),
        Some(&staged_parts.to_string_lossy().into_owned())
    );
    drop(calls);

    // Unchanged re-run skips as fresh.
    let engine_clean = MockEngine::new();
    engine_clean.set_command_writes("echo ok", &proto.path().join("build/out.txt"), b"done");
    run_with_overrides(
        proto.path(),
        &engine_clean,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                ("raw".to_string(), src_file.clone()),
                ("parts".to_string(), src_parts.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        engine_clean.calls.borrow().is_empty(),
        "unchanged inputs must skip step as fresh"
    );

    // Re-running with a different directory input cleanly replaces the previous symlink
    // and invalidates the step via Directory content hash.
    let src_parts2 = src_dir.path().join("ext_parts_2");
    fs::create_dir_all(&src_parts2).unwrap();
    fs::write(src_parts2.join("p2.txt"), "part2").unwrap();
    let engine2 = MockEngine::new();
    engine2.set_command_writes("echo ok", &proto.path().join("build/out.txt"), b"done2");
    run_with_overrides(
        proto.path(),
        &engine2,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                ("raw".to_string(), src_file.clone()),
                ("parts".to_string(), src_parts2.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        engine2.calls.borrow().len(),
        1,
        "changed dir input must trigger re-run"
    );
    assert_eq!(
        fs::read_to_string(staged_parts.join("p2.txt")).unwrap(),
        "part2"
    );

    // 2. Same-file --input raw=<dir>/<input.path> preserves contents without deleting.
    let same_proto = tempfile::tempdir().unwrap();
    setup_project(
        same_proto.path(),
        "name: same\ndb: build/s.duckdb\ninputs:\n  raw:\n    path: build/raw.csv\nsteps:\n  - name: s\n    command: echo ok\n",
        &[("build/raw.csv", "keep,me\n1,2\n")],
    );
    let in_place = same_proto.path().join("build/raw.csv");
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run_with_overrides(
        same_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![("raw".to_string(), in_place.clone())],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&in_place).unwrap(), "keep,me\n1,2\n");

    // 3. Omitted --input uses existing file on disk and omits ARC_INPUT_* for absent optional.
    let fallback_proto = tempfile::tempdir().unwrap();
    setup_project(
        fallback_proto.path(),
        "name: fb\ndb: build/fb.duckdb\ninputs:\n  raw:\n    path: build/raw.csv\n  opt:\n    path: build/opt.csv\n    required: false\nsteps:\n  - name: s\n    command: echo ok\n",
        &[("build/raw.csv", "already,here\n")],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run_with_overrides(
        fallback_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides::default(),
    )
    .unwrap();
    let calls = engine.calls.borrow();
    let env = match &calls[0] {
        MockCall::Command { env, .. } => env,
        other => panic!("expected command call, got {other:?}"),
    };
    assert_eq!(
        env.get("ARC_INPUT_RAW"),
        Some(
            &fallback_proto
                .path()
                .join("build/raw.csv")
                .to_string_lossy()
                .into_owned()
        )
    );
    assert!(
        !env.contains_key("ARC_INPUT_OPT"),
        "absent optional input must not set ARC_INPUT_OPT"
    );

    // 4. Omitted required --input fails before step 1, naming slot and path.
    let missing_proto = tempfile::tempdir().unwrap();
    setup_project(
        missing_proto.path(),
        "name: miss\ndb: build/m.duckdb\ninputs:\n  raw:\n    path: build/raw.csv\nsteps:\n  - name: s\n    command: echo ok\n",
        &[],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run_with_overrides(
        missing_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("raw") && err.contains("build/raw.csv"),
        "{err}"
    );
    assert!(engine.calls.borrow().is_empty(), "must fail before step 1");

    // 5. Undeclared --input fails before step 1.
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run_with_overrides(
        fallback_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![("ghost".to_string(), src_file.clone())],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("ghost"), "{err}");
    assert!(engine.calls.borrow().is_empty(), "must fail before step 1");

    // 6. Wrong file-vs-directory kind fails before step 1.
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run_with_overrides(
        missing_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![("raw".to_string(), src_parts.clone())],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("raw"), "{err}");
    assert!(engine.calls.borrow().is_empty(), "must fail before step 1");

    // 7. Symlink escape on parent directory is refused before creating, unlinking, or linking.
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        let esc_proto = tempfile::tempdir().unwrap();
        setup_project(
            esc_proto.path(),
            "name: esc\ndb: build/e.duckdb\ninputs:\n  raw:\n    path: build/sub/raw.csv\nsteps:\n  - name: s\n    command: echo ok\n",
            &[],
        );
        std::os::unix::fs::symlink(outside.path(), esc_proto.path().join("build")).unwrap();
        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        let err = run_with_overrides(
            esc_proto.path(),
            &engine,
            &state,
            false,
            &[],
            false,
            false,
            AssetRunOptions::default(),
            None,
            RunOverrides {
                inputs: vec![("raw".to_string(), src_file.clone())],
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("raw") || err.contains("escape"), "{err}");
        assert!(!outside.path().join("sub").exists());
    }
}

#[test]
fn runner_honours_no_publish_no_notify_and_db_override() {
    // 1. --no-notify skips send_notify and leaves contract.run.notify None.
    let notify_proto = tempfile::tempdir().unwrap();
    setup_project(
        notify_proto.path(),
        "\
name: ntest
db: original.duckdb
notify:
  webhook: UNSET_TEST_WEBHOOK
  on: [pass, warn, fail]
steps:
  - name: step1
    sql: models/s1.sql
",
        &[("models/s1.sql", "CREATE TABLE items AS SELECT 42 AS n;\n")],
    );
    let override_db = notify_proto.path().join("isolated/child.duckdb");
    let state = state::DuckDbStateBackend::new(&override_db);
    run_with_overrides(
        notify_proto.path(),
        &crate::engine::DuckDbEngine,
        &state,
        false,
        &[],
        true,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            no_publish: true,
            no_notify: true,
            db_override: Some(override_db.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    assert!(
        !notify_proto.path().join("original.duckdb").exists(),
        "manifest.db must not be created when db_override is set"
    );
    assert!(override_db.is_file(), "isolated override db must exist");

    let conn = crate::scratch_duckdb::open(&override_db).unwrap();
    let val: i64 = conn
        .query_row("SELECT n FROM items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(val, 42);
    let state_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM _arcform_state WHERE step_name = 'step1' AND status = 'success'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state_count, 1);

    let contract = only_contract(notify_proto.path());
    assert!(
        contract.run.notify.is_none(),
        "no_notify must suppress webhook delivery"
    );

    // 1b. When manifest.db is unset, db_override writes nothing to ARCFORM_DB_DIR / ~/.arcform/db.
    let unset_proto = tempfile::tempdir().unwrap();
    setup_project(
        unset_proto.path(),
        "name: unset_child\nsteps:\n  - name: step1\n    sql: models/s1.sql\n",
        &[("models/s1.sql", "CREATE TABLE items AS SELECT 7 AS n;\n")],
    );
    let unset_manifest = crate::manifest::Manifest::load(unset_proto.path()).unwrap();
    let default_db =
        crate::working_db::locate(&unset_manifest.working_db_name(), unset_proto.path())
            .unwrap()
            .path;
    let _ = fs::remove_file(&default_db);
    let isolated_unset_db = unset_proto.path().join("isolated/unset.duckdb");
    let unset_state = state::DuckDbStateBackend::new(&isolated_unset_db);
    run_with_overrides(
        unset_proto.path(),
        &crate::engine::DuckDbEngine,
        &unset_state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            db_override: Some(isolated_unset_db.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(isolated_unset_db.is_file());
    assert!(
        !default_db.exists(),
        "db_override must not create a file in ARCFORM_DB_DIR / default db dir: {}",
        default_db.display()
    );

    // 2. --no-publish skips publishing operators with SkipReason::ChildPublishDisabled
    // and suppresses ARC_PUBLISH even when publish=true and target requires publish.
    #[cfg(feature = "http-fetch")]
    {
        let pub_proto = tempfile::tempdir().unwrap();
        let pub_yaml = "\
name: pubchild
db: original.duckdb
targets:
  prod:
    db: prod.duckdb
    publish: required
steps:
  - name: check_env
    command: echo ok
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/t.ducklake
      data_path: lake/
      local_catalog: build/lake/t.ducklake
      tables:
        - table: demo.t
          from: build/t.parquet
          descriptor: t.datapackage.json
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: KID
          secret: SEC
          account_id: ACC
";
        setup_project(pub_proto.path(), pub_yaml, &[]);
        let engine = MockEngine::new();
        let pub_db = pub_proto.path().join("isolated/pub.duckdb");
        let state = state::DuckDbStateBackend::new(&pub_db);
        run_with_overrides(
            pub_proto.path(),
            &engine,
            &state,
            false,
            &[],
            true,
            false,
            AssetRunOptions::default(),
            Some("prod"),
            RunOverrides {
                no_publish: true,
                no_notify: true,
                db_override: Some(pub_db),
                ..Default::default()
            },
        )
        .unwrap();

        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 1);
        let env = match &calls[0] {
            MockCall::Command { env, .. } => env,
            other => panic!("expected command call, got {other:?}"),
        };
        assert!(
            !env.contains_key(PUBLISH_ENV),
            "no_publish must suppress ARC_PUBLISH even with publish=true and target publish: required"
        );

        let contract = only_contract(pub_proto.path());
        let pub_step = contract
            .steps
            .iter()
            .find(|s| s.name == "publish")
            .expect("publish step in contract");
        assert_eq!(pub_step.status.state, "skipped");
        assert_eq!(
            pub_step.status.skip_reason,
            Some(SkipReason::ChildPublishDisabled)
        );
        assert!(!pub_proto.path().join("original.duckdb").exists());
        assert!(!pub_proto.path().join("prod.duckdb").exists());
    }
}

#[cfg(unix)]
#[test]
fn runner_accepts_omitted_input_for_arc_staged_symlink_and_refuses_planted_external_symlink() {
    // (a) Stage a directory input via --input, then re-run omitting --input: arc recognises
    // the symlink it recorded in build/.arcform/staged-inputs.json and sets ARC_INPUT_PARTS
    // to <dir>/<input.path>.
    let ext = tempfile::tempdir().unwrap();
    let ext_parts = ext.path().join("ext_parts");
    fs::create_dir_all(&ext_parts).unwrap();
    fs::write(ext_parts.join("part.txt"), "hello").unwrap();

    let proto = tempfile::tempdir().unwrap();
    setup_project(
        proto.path(),
        "\
name: child
db: build/child.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
    depends_on: [build/parts]
",
        &[],
    );

    let engine1 = MockEngine::new();
    let state = MockStateBackend::new();
    run_with_overrides(
        proto.path(),
        &engine1,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![("parts".to_string(), ext_parts.clone())],
            ..Default::default()
        },
    )
    .unwrap();

    let staged_parts = proto.path().join("build/parts");
    assert!(
        fs::symlink_metadata(&staged_parts)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        proto
            .path()
            .join("build/.arcform/staged-inputs.json")
            .is_file(),
        "arc must record staged symlink in build/.arcform/staged-inputs.json"
    );

    let engine2 = MockEngine::new();
    run_with_overrides(
        proto.path(),
        &engine2,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides::default(),
    )
    .unwrap();
    let calls = engine2.calls.borrow();
    assert_eq!(calls.len(), 1);
    let env = match &calls[0] {
        MockCall::Command { env, .. } => env,
        other => panic!("expected command call, got {other:?}"),
    };
    assert_eq!(
        env.get("ARC_INPUT_PARTS"),
        Some(&staged_parts.to_string_lossy().into_owned())
    );

    // Also verify replacing the arc-staged symlink on disk with an unrecorded symlink target
    // is refused when --input is omitted.
    let rogue_ext = tempfile::tempdir().unwrap();
    let rogue_dir = rogue_ext.path().join("rogue");
    fs::create_dir_all(&rogue_dir).unwrap();
    fs::remove_file(&staged_parts).unwrap();
    std::os::unix::fs::symlink(&rogue_dir, &staged_parts).unwrap();
    let engine_tampered = MockEngine::new();
    let err = run_with_overrides(
        proto.path(),
        &engine_tampered,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("parts") || err.contains("escape"), "{err}");
    assert!(engine_tampered.calls.borrow().is_empty());

    // (b) A manually planted external symlink at <dir>/<input.path> with no --input is refused.
    let planted_proto = tempfile::tempdir().unwrap();
    setup_project(
        planted_proto.path(),
        "\
name: planted
db: build/p.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
",
        &[],
    );
    fs::create_dir_all(planted_proto.path().join("build")).unwrap();
    std::os::unix::fs::symlink(&ext_parts, planted_proto.path().join("build/parts")).unwrap();
    let engine3 = MockEngine::new();
    let state3 = MockStateBackend::new();
    let err = run_with_overrides(
        planted_proto.path(),
        &engine3,
        &state3,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("parts") || err.contains("escape"), "{err}");
    assert!(engine3.calls.borrow().is_empty());
}

#[test]
fn runner_refuses_overwriting_preexisting_user_inputs_and_allows_restaging_arc_staged_inputs() {
    let ext = tempfile::tempdir().unwrap();
    let ext_file1 = ext.path().join("notes_1.csv");
    let ext_file2 = ext.path().join("notes_2.csv");
    let ext_parts1 = ext.path().join("parts_1");
    let ext_parts2 = ext.path().join("parts_2");
    fs::write(&ext_file1, "ext-1\n").unwrap();
    fs::write(&ext_file2, "ext-2\n").unwrap();
    fs::create_dir_all(&ext_parts1).unwrap();
    fs::write(ext_parts1.join("p.txt"), "p1\n").unwrap();
    fs::create_dir_all(&ext_parts2).unwrap();
    fs::write(ext_parts2.join("p.txt"), "p2\n").unwrap();

    // 1. Pre-existing user-authored directory AND file at input paths must be refused and kept intact.
    let user_proto = tempfile::tempdir().unwrap();
    setup_project(
        user_proto.path(),
        "\
name: protect_user
db: build/p.duckdb
inputs:
  notes:
    path: data/notes.csv
  parts:
    path: data/parts/
    kind: directory
steps:
  - name: s
    command: echo ok
",
        &[
            ("data/notes.csv", "user-notes-keep\n"),
            ("data/parts/keep.txt", "user-dir-keep\n"),
        ],
    );
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err_file = run_with_overrides(
        user_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                ("notes".to_string(), ext_file1.clone()),
                ("parts".to_string(), ext_parts1.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err_file.contains("notes.csv"), "{err_file}");
    assert!(engine.calls.borrow().is_empty());
    assert_eq!(
        fs::read_to_string(user_proto.path().join("data/notes.csv")).unwrap(),
        "user-notes-keep\n"
    );
    assert_eq!(
        fs::read_to_string(user_proto.path().join("data/parts/keep.txt")).unwrap(),
        "user-dir-keep\n"
    );

    // If notes is supplied with same canonical path (not recorded in staged-inputs.json),
    // parts alone still refuses and leaves data/parts/keep.txt untouched.
    let err_dir = run_with_overrides(
        user_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                (
                    "notes".to_string(),
                    user_proto.path().join("data/notes.csv"),
                ),
                ("parts".to_string(), ext_parts1.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err_dir.contains("parts"), "{err_dir}");
    assert_eq!(
        fs::read_to_string(user_proto.path().join("data/parts/keep.txt")).unwrap(),
        "user-dir-keep\n"
    );
    // Same-canonical user file must NOT have been recorded into staged-inputs.json, so
    // removing data/parts and passing --input notes=<ext> next still protects data/notes.csv.
    fs::remove_dir_all(user_proto.path().join("data/parts")).unwrap();
    let err_still_protected = run_with_overrides(
        user_proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                ("notes".to_string(), ext_file1.clone()),
                ("parts".to_string(), ext_parts1.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err_still_protected.contains("notes.csv"),
        "{err_still_protected}"
    );
    assert_eq!(
        fs::read_to_string(user_proto.path().join("data/notes.csv")).unwrap(),
        "user-notes-keep\n"
    );

    // 2. Arc-staged hardlink and symlink CAN be re-staged on a second run, and legacy string
    //    entries in staged-inputs.json still read cleanly.
    let staged_proto = tempfile::tempdir().unwrap();
    setup_project(
        staged_proto.path(),
        "\
name: restage
db: build/r.duckdb
inputs:
  notes:
    path: data/notes.csv
  parts:
    path: data/parts/
    kind: directory
steps:
  - name: s
    command: echo ok
",
        &[],
    );
    let engine_s = MockEngine::new();
    let state_s = MockStateBackend::new();
    run_with_overrides(
        staged_proto.path(),
        &engine_s,
        &state_s,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                ("notes".to_string(), ext_file1.clone()),
                ("parts".to_string(), ext_parts1.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(staged_proto.path().join("data/notes.csv")).unwrap(),
        "ext-1\n"
    );
    assert_eq!(
        fs::read_to_string(staged_proto.path().join("data/parts/p.txt")).unwrap(),
        "p1\n"
    );
    let staged_map = read_staged_inputs(staged_proto.path());
    assert!(matches!(
        staged_map.get("notes"),
        Some(StagedInputRecord::Hardlink { .. })
    ));
    assert!(matches!(
        staged_map.get("parts"),
        Some(StagedInputRecord::Symlink { .. })
    ));

    // Omitted --input on an intermediate run keeps staged-inputs.json entries intact.
    run_with_overrides(
        staged_proto.path(),
        &engine_s,
        &state_s,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides::default(),
    )
    .unwrap();

    // Second run with new --input targets replaces both hardlinked file and symlinked dir.
    run_with_overrides(
        staged_proto.path(),
        &engine_s,
        &state_s,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![
                ("notes".to_string(), ext_file2.clone()),
                ("parts".to_string(), ext_parts2.clone()),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(staged_proto.path().join("data/notes.csv")).unwrap(),
        "ext-2\n"
    );
    assert_eq!(
        fs::read_to_string(staged_proto.path().join("data/parts/p.txt")).unwrap(),
        "p2\n"
    );
    // Original ext_file1 untouched.
    assert_eq!(fs::read_to_string(&ext_file1).unwrap(), "ext-1\n");

    // Replacing the staged hardlink manually with a user-authored file refuses on next --input.
    let staged_notes = staged_proto.path().join("data/notes.csv");
    fs::remove_file(&staged_notes).unwrap();
    fs::write(&staged_notes, "user-replacement-contents\n").unwrap();
    let err_replaced = run_with_overrides(
        staged_proto.path(),
        &engine_s,
        &state_s,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![("notes".to_string(), ext_file1.clone())],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err_replaced.contains("notes.csv"), "{err_replaced}");
    assert_eq!(
        fs::read_to_string(&staged_notes).unwrap(),
        "user-replacement-contents\n"
    );

    // Legacy bare-string entry in staged-inputs.json deserialises as Symlink.
    let legacy: std::collections::BTreeMap<String, StagedInputRecord> =
        serde_json::from_str(r#"{"parts": "/tmp/old_parts"}"#).unwrap();
    assert_eq!(
        legacy.get("parts"),
        Some(&StagedInputRecord::Symlink {
            target: "/tmp/old_parts".to_string()
        })
    );
}

#[test]
fn runner_refuses_overlapping_ancestor_or_descendant_input_without_destroying_data() {
    // 1. Supplying a subdirectory of an existing real destination directory
    // (--input parts=build/parts/2024 when build/parts/2024/data.csv exists) must error
    // and leave build/parts/2024/data.csv untouched.
    let proto = tempfile::tempdir().unwrap();
    setup_project(
        proto.path(),
        "\
name: overlap
db: build/o.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
",
        &[("build/parts/2024/data.csv", "a,b\n1,2\n")],
    );
    let sub_src = proto.path().join("build/parts/2024");
    let data_file = sub_src.join("data.csv");
    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run_with_overrides(
        proto.path(),
        &engine,
        &state,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![("parts".to_string(), sub_src.clone())],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("2024") && err.contains("parts"),
        "error should name src and dst: {err}"
    );
    assert!(
        data_file.is_file(),
        "build/parts/2024/data.csv must still exist"
    );
    assert_eq!(fs::read_to_string(&data_file).unwrap(), "a,b\n1,2\n");
    assert!(engine.calls.borrow().is_empty());

    // 2. Supplying an ancestor directory of dst (--input parts=build when dst is build/parts)
    // must error without creating a self-referencing cyclic symlink.
    let anc_proto = tempfile::tempdir().unwrap();
    setup_project(
        anc_proto.path(),
        "\
name: ancestor
db: build/a.duckdb
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: work
    command: echo ok
",
        &[],
    );
    let build_dir = anc_proto.path().join("build");
    fs::create_dir_all(&build_dir).unwrap();
    let dst_parts = build_dir.join("parts");
    let engine2 = MockEngine::new();
    let state2 = MockStateBackend::new();
    let err = run_with_overrides(
        anc_proto.path(),
        &engine2,
        &state2,
        false,
        &[],
        false,
        false,
        AssetRunOptions::default(),
        None,
        RunOverrides {
            inputs: vec![("parts".to_string(), build_dir.clone())],
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("build") && err.contains("parts"),
        "error should name src and dst: {err}"
    );
    assert!(
        fs::symlink_metadata(&dst_parts).is_err(),
        "must not create a cyclic symlink at build/parts"
    );
    assert!(engine2.calls.borrow().is_empty());
}

#[test]
fn runner_does_not_retry_non_retryable_child_check_failure_and_records_child_run() {
    let tmp = tempfile::tempdir().unwrap();
    let child = tmp.path().join("child");
    fs::create_dir_all(&child).unwrap();
    setup_project(
        &child,
        "name: child\nsteps:\n  - name: c\n    command: echo ok\n",
        &[],
    );
    let parent = tmp.path().join("parent");
    fs::create_dir_all(&parent).unwrap();
    setup_project(
        &parent,
        "\
name: parent
db: build/parent.duckdb
defaults:
  retry:
    max_attempts: 3
    backoff_sec: 0.0
hooks:
  on_failure:
    name: fail_hook
    command: echo failed_hook
  on_exit:
    name: exit_hook
    command: echo exit_hook
steps:
  - name: sub
    op: run_protocol@1
    with:
      protocol: ../child
",
        &[],
    );

    let child_check = contract::CheckSection {
        name: "no_dups".to_string(),
        risk: "duplicate ids".to_string(),
        severity: "error".to_string(),
        success: false,
        rows_returned: 4,
        sample: Vec::new(),
        sample_columns: Vec::new(),
        error: None,
    };
    let child_info = contract::ChildRunInfo {
        protocol: "../child".to_string(),
        protocol_name: "child".to_string(),
        revision: None,
        source_hash: "deadbeef".to_string(),
        run_id: "child-run-1".to_string(),
        log_path: "build/.arcform/subflows/sub-123/work/build/.arcform/runs/child-run-1.json"
            .to_string(),
        outcome: "error".to_string(),
        checks: contract::ChecksSummary {
            passed: 1,
            warned: 1,
            failed: 1,
        },
        flagged_checks: vec![child_check],
        failed_step: Some("no_dups".to_string()),
    };

    let attempts_observed = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let attempts_clone = std::rc::Rc::clone(&attempts_observed);
    let info_clone = child_info.clone();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = crate::operator::test_run_hook::with(
        move |_with, ctx| {
            attempts_clone.set(attempts_clone.get() + 1);
            assert_eq!(ctx.step_name, "sub");
            Err(Error::ChildRunFailed {
                step: ctx.step_name.to_string(),
                code: 2,
                message: "child check failed".to_string(),
                child_run: Some(Box::new(info_clone.clone())),
                retryable: false,
            })
        },
        || run(&parent, &engine, &state, false),
    )
    .unwrap_err();

    assert!(matches!(err, Error::ChildRunFailed { .. }), "{err:?}");
    assert_eq!(
        attempts_observed.get(),
        1,
        "non-retryable child check failure must run only once despite defaults.retry"
    );

    // Run contract records StepEntry.child_run and folds child checks into parent.run.checks.
    let contract_raw = fs::read_to_string(parent.join("build/.arcform/runs/run-1.json")).unwrap();
    let run_contract: contract::Contract = serde_json::from_str(&contract_raw).unwrap();
    assert_eq!(run_contract.run.outcome, "error");
    assert_eq!(run_contract.steps[0].attempts, 1);
    assert_eq!(run_contract.steps[0].status.state, "failed");
    assert_eq!(
        run_contract.steps[0].child_run.as_ref(),
        Some(&child_info),
        "StepEntry.child_run must record the child run summary on failure"
    );
    assert_eq!(
        run_contract.run.checks,
        contract::ChecksSummary {
            passed: 1,
            warned: 1,
            failed: 1,
        },
        "parent.run.checks must fold child checks"
    );

    // .jsonl stream contains failed step and run_complete error.
    let jsonl = fs::read_to_string(parent.join("build/.arcform/runs/run-1.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = jsonl
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["step"] == "sub" && l["state"] == "failed"),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l["event"] == "run_complete" && l["outcome"] == "error"),
        "{lines:?}"
    );

    // Step state in DuckDB state backend records StepStatus::Failed.
    assert_eq!(
        state.get_step_state("sub").unwrap().map(|s| s.status),
        Some(StepStatus::Failed)
    );

    // on_failure and on_exit receive ARC_FAILED_STEP=sub and ARC_EXIT_CODE=check.
    let calls = engine.calls.borrow();
    for cmd_name in ["echo failed_hook", "echo exit_hook"] {
        let env = calls
            .iter()
            .find_map(|c| match c {
                MockCall::Command { command, env, .. } if command == cmd_name => Some(env),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected hook command {cmd_name}"));
        assert_eq!(env.get("ARC_FAILED_STEP").map(String::as_str), Some("sub"));
        assert_eq!(env.get("ARC_EXIT_CODE").map(String::as_str), Some("check"));
    }
}

#[test]
fn runner_always_runs_for_and_extra_config_hash_always_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let child = tmp.path().join("child");
    fs::create_dir_all(&child).unwrap();
    setup_project(
        &child,
        "name: child\noutputs:\n  - build/child.txt\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        &[("models/s.sql", "SELECT 1;\n")],
    );
    let parent = tmp.path().join("parent");
    fs::create_dir_all(&parent).unwrap();
    setup_project(
        &parent,
        "\
name: parent
steps:
  - name: check_only
    op: run_protocol@1
    with:
      protocol: ../child
  - name: publisher
    op: run_protocol@1
    with:
      protocol: ../child
      allow_publish: true
      outputs:
        build/child.txt: build/pub.txt
  - name: producer
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/prod.txt
  - name: registry_producer
    op: run_protocol@1
    with:
      protocol: acme/child@v1.0.0
      outputs:
        build/child.txt: build/reg.txt
",
        &[
            ("build/pub.txt", "pub"),
            ("build/prod.txt", "prod"),
            ("build/reg.txt", "reg"),
        ],
    );

    let manifest = crate::manifest::Manifest::load(&parent).unwrap();
    let graph = AssetGraph::build(&manifest, &parent);
    let all_produced = all_produced_assets(&graph);
    let check_only = &manifest.top_level_steps()[0];
    let publisher = &manifest.top_level_steps()[1];
    let producer = &manifest.top_level_steps()[2];
    let registry_producer = &manifest.top_level_steps()[3];

    // always_runs_for controls always_runs() and step_can_skip().
    assert!(always_runs(check_only));
    assert!(!step_can_skip(check_only));
    assert!(always_runs(publisher));
    assert!(!step_can_skip(publisher));
    assert!(!always_runs(producer));
    assert!(step_can_skip(producer));
    assert!(!always_runs(registry_producer));
    assert!(step_can_skip(registry_producer));

    // Record a settled prior run for every step.
    let state = MockStateBackend::new();
    for step in manifest.top_level_steps() {
        let artifact = produced_artifact_hash(
            step,
            &parent,
            &graph,
            &all_produced,
            Unreadable::for_step(step),
        )
        .unwrap();
        let config = op_config_hash(step, &parent).unwrap_or_default();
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

    let env = HashMap::new();
    let no_secrets = std::collections::BTreeSet::new();
    let staleness = compute_staleness(
        &manifest,
        &parent,
        &parent,
        &state,
        &graph,
        &all_produced,
        false,
        Some(&env),
        &no_secrets,
        None,
        &env,
        &PackPlan::default(),
    )
    .unwrap();

    assert!(staleness.stale.contains("check_only"));
    assert!(staleness.stale.contains("publisher"));
    assert!(
        !staleness.stale.contains("producer"),
        "data-producing local child with unchanged tree and output should skip"
    );
    assert!(
        staleness.stale.contains("registry_producer"),
        "ExtraConfigHash::AlwaysStale must force staleness even with matching prior state"
    );

    assert_eq!(
        staleness.op_config_hashes.get("registry_producer"),
        Some(&None),
        "compute_staleness must cache None for AlwaysStale op steps"
    );
    assert_eq!(
        staleness.op_config_hashes.get("producer"),
        Some(&op_config_hash(producer, &parent)),
        "compute_staleness must cache Digest op_config_hash"
    );

    // When dir != source_dir (isolated workspace mirror), is_hash_stale resolves child
    // against source_dir (`&parent`), not `dir`.
    let mirror_work = tmp.path().join("mirror/subflow/work");
    fs::create_dir_all(mirror_work.join("build")).unwrap();
    fs::write(mirror_work.join("build/prod.txt"), "prod").unwrap();
    assert_eq!(
        is_hash_stale(
            &manifest,
            &[],
            producer,
            &mirror_work,
            &parent,
            &state,
            &graph,
            &all_produced,
            true,
            None,
        )
        .unwrap(),
        HashCheck::Fresh,
        "is_hash_stale must resolve relative child protocol against source_dir"
    );

    // Editing the child's SQL file invalidates the transitive Digest and forces staleness.
    fs::write(child.join("models/s.sql"), "SELECT 2;\n").unwrap();
    assert_eq!(
        is_hash_stale(
            &manifest,
            &[],
            producer,
            &mirror_work,
            &parent,
            &state,
            &graph,
            &all_produced,
            true,
            None,
        )
        .unwrap(),
        HashCheck::Stale
    );
}

#[test]
fn runner_retries_retryable_child_failure_passes_real_context_and_folds_checks_on_success() {
    let tmp = tempfile::tempdir().unwrap();
    let child = tmp.path().join("child");
    fs::create_dir_all(&child).unwrap();
    setup_project(
        &child,
        "name: child\noutputs:\n  - build/child.txt\nsteps:\n  - name: c\n    command: echo ok\n",
        &[],
    );
    let orig_source = tmp.path().join("orig_parent");
    fs::create_dir_all(&orig_source).unwrap();
    let parent = tmp.path().join("parent");
    fs::create_dir_all(&parent).unwrap();
    setup_project(
        &parent,
        "\
name: parent
db: build/parent.duckdb
defaults:
  retry:
    max_attempts: 2
    backoff_sec: 0.0
steps:
  - name: sub_one
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/out1.txt
  - name: sub_two
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/child.txt: build/out2.txt
",
        &[("build/out1.txt", "1"), ("build/out2.txt", "2")],
    );

    let warn_check = contract::CheckSection {
        name: "warn_rows".to_string(),
        risk: "soft warning".to_string(),
        severity: "warn".to_string(),
        success: false,
        rows_returned: 2,
        sample: Vec::new(),
        sample_columns: Vec::new(),
        error: None,
    };
    let ok_info = contract::ChildRunInfo {
        protocol: "../child".to_string(),
        protocol_name: "child".to_string(),
        revision: None,
        source_hash: "h".to_string(),
        run_id: "child-ok".to_string(),
        log_path: "build/.arcform/subflows/sub_one/work/build/.arcform/runs/child-ok.json"
            .to_string(),
        outcome: "success".to_string(),
        checks: contract::ChecksSummary {
            passed: 2,
            warned: 1,
            failed: 0,
        },
        flagged_checks: vec![warn_check],
        failed_step: None,
    };

    // 1. Retryable ChildRunFailed on attempt 1 retries, succeeds on attempt 2, shares one
    //    forwarded_secrets Mutex across steps, passes real OpContext flags, and triggers
    //    ChecksWarned under fail_on_warn=true.
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let calls_ref = std::rc::Rc::clone(&calls);
    let orig_source_expected = orig_source.clone();
    let ok_info_clone = ok_info.clone();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = crate::operator::test_run_hook::with(
        move |_with, ctx| {
            calls_ref.borrow_mut().push(ctx.step_name.to_string());
            assert_eq!(ctx.source_dir, orig_source_expected.as_path());
            assert!(ctx.force);
            assert!(ctx.publish);
            assert!(!ctx.no_publish);
            assert!(ctx.offline);
            assert!(ctx.assets.no_download);
            assert!(ctx.assets.offline);
            assert!(ctx.assets.verify_assets);

            if ctx.step_name == "sub_one" && calls_ref.borrow().len() == 1 {
                return Err(Error::ChildRunFailed {
                    step: ctx.step_name.to_string(),
                    code: 7,
                    message: "transient child error".to_string(),
                    child_run: None,
                    retryable: true,
                });
            }
            let mut guard = ctx.forwarded_secrets.lock().unwrap();
            if ctx.step_name == "sub_one" {
                guard.push("forwarded-secret-123".to_string());
                return Ok(crate::engine::StepOutput {
                    stderr: String::new(),
                    stdout: None,
                    report: None,
                    child_run: Some(ok_info_clone.clone()),
                });
            }
            assert!(
                guard.contains(&"forwarded-secret-123".to_string()),
                "forwarded_secrets must persist across steps in one run: {guard:?}"
            );
            Ok(crate::engine::StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: None,
            })
        },
        || {
            run_with_overrides(
                &parent,
                &engine,
                &state,
                true,
                &[],
                true,
                true,
                AssetRunOptions {
                    no_download: true,
                    offline: true,
                    verify_assets: true,
                    ..Default::default()
                },
                None,
                RunOverrides {
                    source_dir: Some(orig_source.clone()),
                    ..Default::default()
                },
            )
        },
    )
    .unwrap_err();

    assert!(
        matches!(err, Error::ChecksWarned { warned: 1 }),
        "child warned check must trigger --fail-on-warn: {err:?}"
    );
    assert_eq!(
        calls.borrow().as_slice(),
        &["sub_one", "sub_one", "sub_two"]
    );

    let contract_raw = fs::read_to_string(parent.join("build/.arcform/runs/run-1.json")).unwrap();
    let run_contract: contract::Contract = serde_json::from_str(&contract_raw).unwrap();
    assert_eq!(run_contract.run.outcome, "success");
    assert_eq!(run_contract.steps[0].attempts, 2);
    assert_eq!(run_contract.steps[0].child_run.as_ref(), Some(&ok_info));
    assert_eq!(
        run_contract.run.checks,
        contract::ChecksSummary {
            passed: 2,
            warned: 1,
            failed: 0,
        }
    );

    // 2. When no_publish=true overrides publish=true, OpContext sees publish=false and no_publish=true.
    //    And when retryable ChildRunFailed exhausts retries with checks.failed == 0,
    //    on_failure/on_exit receive ARC_EXIT_CODE=<code> (not "check").
    let parent2 = tmp.path().join("parent2");
    fs::create_dir_all(&parent2).unwrap();
    setup_project(
        &parent2,
        "\
name: parent2
db: build/parent2.duckdb
defaults:
  retry:
    max_attempts: 2
    backoff_sec: 0.0
hooks:
  on_failure:
    name: fail_hook
    command: echo fail_hook
  on_exit:
    name: exit_hook
    command: echo exit_hook
steps:
  - name: reg_sub
    op: run_protocol@1
    with:
      protocol: acme/child@v1.0.0
      outputs:
        build/child.txt: build/out.txt
",
        &[("build/out.txt", "x")],
    );
    let engine2 = MockEngine::new();
    let state2 = MockStateBackend::new();
    let err2 = crate::operator::test_run_hook::with(
        move |_with, ctx| {
            assert!(
                !ctx.publish,
                "no_publish must force OpContext.publish=false"
            );
            assert!(ctx.no_publish);
            assert!(ctx.assets.no_download);
            assert!(!ctx.assets.offline);
            assert_eq!(
                ctx.offline,
                crate::local_assets::run_plan::offline_from_env()
            );
            Err(Error::ChildRunFailed {
                step: ctx.step_name.to_string(),
                code: 7,
                message: "exhausted retryable child failure".to_string(),
                child_run: Some(Box::new(contract::ChildRunInfo {
                    protocol: "acme/child@v1.0.0".to_string(),
                    protocol_name: "child".to_string(),
                    revision: None,
                    source_hash: "h".to_string(),
                    run_id: "c1".to_string(),
                    log_path: "build/.arcform/subflows/reg/work/build/.arcform/runs/c1.json"
                        .to_string(),
                    outcome: "error".to_string(),
                    checks: contract::ChecksSummary::default(),
                    flagged_checks: Vec::new(),
                    failed_step: Some("s".to_string()),
                })),
                retryable: true,
            })
        },
        || {
            run_with_overrides(
                &parent2,
                &engine2,
                &state2,
                false,
                &[],
                true,
                false,
                AssetRunOptions {
                    no_download: true,
                    ..Default::default()
                },
                None,
                RunOverrides {
                    no_publish: true,
                    ..Default::default()
                },
            )
        },
    )
    .unwrap_err();
    assert!(matches!(err2, Error::ChildRunFailed { code: 7, .. }));
    let step_state = state2.get_step_state("reg_sub").unwrap().unwrap();
    assert_eq!(step_state.status, StepStatus::Failed);
    assert_eq!(
        step_state.sql_hash, "",
        "AlwaysStale op_config_hash must store empty sql_hash"
    );
    let calls2 = engine2.calls.borrow();
    for cmd_name in ["echo fail_hook", "echo exit_hook"] {
        let env = calls2
            .iter()
            .find_map(|c| match c {
                MockCall::Command { command, env, .. } if command == cmd_name => Some(env),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            env.get("ARC_FAILED_STEP").map(String::as_str),
            Some("reg_sub")
        );
        assert_eq!(env.get("ARC_EXIT_CODE").map(String::as_str), Some("7"));
    }
}

#[test]
fn runner_ignores_arc_subflow_source_dir_env_and_reuses_cached_op_config_hash() {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct EnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl EnvGuard {
        fn set(val: &Path) -> Self {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: serialised by ENV_LOCK; no production code reads ARC_SUBFLOW_SOURCE_DIR.
            unsafe { std::env::set_var("ARC_SUBFLOW_SOURCE_DIR", val) };
            Self { _lock }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: serialised by ENV_LOCK; cleared before lock drops.
            unsafe { std::env::remove_var("ARC_SUBFLOW_SOURCE_DIR") };
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let leaked_parent_src = tmp.path().join("leaked_parent_src");
    fs::create_dir_all(&leaked_parent_src).unwrap();
    let child = tmp.path().join("child");
    fs::create_dir_all(&child).unwrap();
    setup_project(
        &child,
        "name: child\noutputs:\n  - build/out.txt\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        &[("models/s.sql", "SELECT 1;\n")],
    );
    let parent = tmp.path().join("parent");
    fs::create_dir_all(&parent).unwrap();
    setup_project(
        &parent,
        "\
name: parent
db: build/parent.duckdb
steps:
  - name: step_one
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/out.txt: build/one.txt
  - name: step_two
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/out.txt: build/two.txt
",
        &[("build/one.txt", "1"), ("build/two.txt", "2")],
    );

    let manifest = crate::manifest::Manifest::load(&parent).unwrap();
    let graph = AssetGraph::build(&manifest, &parent);
    let all_produced = all_produced_assets(&graph);
    let state = MockStateBackend::new();

    // Settle both steps, then delete step_two's output so compute_staleness hashes both
    // steps during Phase 1 and marks step_two stale via produced_artifact_hash (not config).
    let hash_before = op_config_hash(&manifest.top_level_steps()[1], &parent).unwrap();
    for step in manifest.top_level_steps() {
        let artifact = produced_artifact_hash(
            step,
            &parent,
            &graph,
            &all_produced,
            Unreadable::for_step(step),
        )
        .unwrap();
        state
            .record_step(
                &step.name,
                RanWith {
                    sql_hash: &op_config_hash(step, &parent).unwrap(),
                    artifact_hash: &artifact,
                    ..RanWith::default()
                },
                StepStatus::Success,
            )
            .unwrap();
    }
    fs::remove_file(parent.join("build/two.txt")).unwrap();
    // Also force step_one stale via output deletion so step_one executes first.
    fs::remove_file(parent.join("build/one.txt")).unwrap();

    let _env_guard = EnvGuard::set(&leaked_parent_src);
    let child_sql = child.join("models/s.sql");
    let expected_dir = parent.clone();
    let leaked_expected = leaked_parent_src.clone();

    let engine = MockEngine::new();
    crate::operator::test_run_hook::with(
        move |_with, ctx| {
            assert_ne!(
                ctx.source_dir,
                leaked_expected.as_path(),
                "ARC_SUBFLOW_SOURCE_DIR env must be ignored when --source-dir is absent"
            );
            assert_eq!(ctx.source_dir, expected_dir.as_path());
            if ctx.step_name == "step_one" {
                // Mutate child's SQL during step_one: if step_two re-hashed at sql_hash
                // capture instead of reusing compute_staleness's cache, step_two would
                // record the post-mutation hash instead of `hash_before`.
                fs::write(&child_sql, "SELECT 999;\n").unwrap();
            }
            Ok(crate::engine::StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: None,
            })
        },
        || {
            run_with_overrides(
                &parent,
                &engine,
                &state,
                false,
                &[],
                false,
                false,
                AssetRunOptions::default(),
                None,
                RunOverrides::default(),
            )
        },
    )
    .unwrap();

    assert_eq!(
        state.get_step_state("step_two").unwrap().unwrap().sql_hash,
        hash_before,
        "sql_hash capture must reuse compute_staleness's cached op_config_hash"
    );
}
