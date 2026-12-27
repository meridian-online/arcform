//! Folders made for a step's outputs, and paths under the home directory.

use super::*;

#[test]
fn ensure_sql_output_parents_creates_only_local_file_and_dir_parents() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = Manifest::from_yaml_str(
        "name: parents\nsteps:\n  - name: export\n    sql: models/export.sql\n",
    )
    .unwrap();
    let step = &manifest.top_level_steps()[0];

    let mut sa = StepAssets::default();
    let mut insert_created = |raw: &str, kind: AssetKind| {
        let lowered = raw.to_lowercase();
        sa.creates.insert(lowered.clone());
        sa.produces.insert(lowered.clone());
        sa.declared_case
            .entry(lowered.clone())
            .or_default()
            .insert(raw.to_string());
        sa.declared_kind.insert(lowered, kind);
    };
    // Local File: creates nested parent, never the leaf file.
    insert_created("exports/Nested/Orders.csv", AssetKind::File);
    // Local Directory (with and without trailing slash): creates only parent, never leaf dir.
    insert_created("parts/ByRegion", AssetKind::Directory);
    insert_created("trailing/ByYear/", AssetKind::Directory);
    // Non-local / non-literal kinds: must never touch disk.
    insert_created("remote_dir/sub", AssetKind::Table);
    insert_created("s3://bucket/sub/out.parquet", AssetKind::Remote);
    insert_created("glob_dir/sub/*.parquet", AssetKind::Pattern);
    // Ambiguous declared_case: must be skipped without creating anything.
    insert_created("ambig/Sub/a.csv", AssetKind::File);
    sa.declared_case
        .entry("ambig/sub/a.csv".to_string())
        .or_default()
        .insert("ambig/sub/a.csv".to_string());

    let mut graph = AssetGraph::build(&manifest, dir.path());
    graph.steps.insert(step.name.clone(), sa);

    ensure_sql_output_parents(step, dir.path(), &graph).unwrap();

    assert!(dir.path().join("exports/Nested").is_dir());
    assert!(!dir.path().join("exports/Nested/Orders.csv").exists());
    assert!(dir.path().join("parts").is_dir());
    assert!(!dir.path().join("parts/ByRegion").exists());
    assert!(dir.path().join("trailing").is_dir());
    assert!(!dir.path().join("trailing/ByYear").exists());
    assert!(!dir.path().join("remote_dir").exists());
    assert!(!dir.path().join("s3:").exists());
    assert!(!dir.path().join("glob_dir").exists());
    assert!(!dir.path().join("ambig").exists());
}

#[test]
fn ensure_sql_output_parents_surfaces_step_execution_error_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    // Block the parent path with a regular file so create_dir_all fails.
    let blocker = dir.path().join("blocked");
    std::fs::write(&blocker, b"not a dir").unwrap();

    let manifest = Manifest::from_yaml_str(
        "name: parents\nsteps:\n  - name: export_fail\n    sql: models/export.sql\n",
    )
    .unwrap();
    let step = &manifest.top_level_steps()[0];

    let mut sa = StepAssets::default();
    let lowered = "blocked/nested/out.csv".to_string();
    sa.creates.insert(lowered.clone());
    sa.produces.insert(lowered.clone());
    sa.declared_case
        .entry(lowered.clone())
        .or_default()
        .insert(lowered.clone());
    sa.declared_kind.insert(lowered, AssetKind::File);

    let mut graph = AssetGraph::build(&manifest, dir.path());
    graph.steps.insert(step.name.clone(), sa);

    let err = ensure_sql_output_parents(step, dir.path(), &graph).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, Error::StepExecution { ref step, .. } if step == "export_fail"),
        "expected StepExecution for export_fail, got {err:?}"
    );
    assert!(
        msg.contains("export_fail") && msg.contains("blocked"),
        "error should name both step and parent directory: {msg}"
    );
}

#[test]
fn ensure_sql_output_parents_expands_home_relative_paths_and_skips_when_home_unset() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let manifest = Manifest::from_yaml_str(
        "name: parents\nsteps:\n  - name: export\n    sql: models/export.sql\n",
    )
    .unwrap();
    let step = &manifest.top_level_steps()[0];

    let mut sa = StepAssets::default();
    for (raw, kind) in [
        ("~/Exports/Nested/orders.csv", AssetKind::File),
        ("~/Parts/ByRegion", AssetKind::Directory),
        ("~", AssetKind::Directory),
    ] {
        let lowered = raw.to_lowercase();
        sa.creates.insert(lowered.clone());
        sa.produces.insert(lowered.clone());
        sa.declared_case
            .entry(lowered.clone())
            .or_default()
            .insert(raw.to_string());
        sa.declared_kind.insert(lowered, kind);
    }
    let mut graph = AssetGraph::build(&manifest, dir.path());
    graph.steps.insert(step.name.clone(), sa);

    // With home unset or empty, nothing is created anywhere (especially no literal `~/` in dir).
    ensure_sql_output_parents_with_home(step, dir.path(), &graph, None).unwrap();
    ensure_sql_output_parents_with_home(step, dir.path(), &graph, Some("")).unwrap();
    assert!(!dir.path().join("~").exists());
    assert!(!fake_home.path().join("Exports").exists());
    assert!(!fake_home.path().join("Parts").exists());

    // With home set, ~/ expands into fake_home and leaves no `~` under dir.
    let home_str = fake_home.path().to_str().unwrap();
    ensure_sql_output_parents_with_home(step, dir.path(), &graph, Some(home_str)).unwrap();
    assert!(fake_home.path().join("Exports/Nested").is_dir());
    assert!(!fake_home.path().join("Exports/Nested/orders.csv").exists());
    assert!(fake_home.path().join("Parts").is_dir());
    assert!(!fake_home.path().join("Parts/ByRegion").exists());
    assert!(!dir.path().join("~").exists());
}

#[test]
fn hash_pattern_matches_with_home_expands_tilde_for_sql_and_fails_stale_without_home() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let home_data = fake_home.path().join("data");
    std::fs::create_dir_all(&home_data).unwrap();
    let csv = home_data.join("a.csv");
    std::fs::write(&csv, "id\n1\n").unwrap();
    let home_str = fake_home.path().to_str().unwrap();

    // SQL step (expand_tilde = true) with unset/empty home fails stale (None).
    assert_eq!(
        hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", None, true),
        None
    );
    assert_eq!(
        hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(""), true),
        None
    );
    assert_eq!(
        hash_pattern_matches_with_home(dir.path(), "~", Some(home_str), true),
        None
    );
    assert_eq!(
        hash_pattern_matches_with_home(dir.path(), "~data/*.csv", Some(home_str), true),
        None
    );

    // SQL step with home set hashes files under HOME and detects edits.
    let h1 = hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(home_str), true)
        .expect("should hash matching files under HOME");
    std::fs::write(&csv, "id\n2\n").unwrap();
    let h2 = hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(home_str), true)
        .expect("should re-hash after edit");
    assert_ne!(h1, h2);

    // Operator step (expand_tilde = false) resolves literally under dir, ignoring HOME.
    let lit_dir = dir.path().join("~/data");
    std::fs::create_dir_all(&lit_dir).unwrap();
    std::fs::write(lit_dir.join("a.csv"), "id\n99\n").unwrap();
    let lit = hash_pattern_matches_with_home(dir.path(), "~/data/*.csv", Some(home_str), false)
        .expect("operator pattern resolves under dir");
    assert_ne!(lit, h2);

    // Absolute patterns root at `/` rather than `base` (so they match under `fake_home`,
    // not empty under `dir`).
    let abs_pattern = format!("{}/data/*.csv", fake_home.path().display());
    let abs_missing = format!("{}/data/*.none", fake_home.path().display());
    let abs_h = hash_pattern_matches_with_home(dir.path(), &abs_pattern, None, false)
        .expect("absolute pattern hashes matching files");
    let abs_empty = hash_pattern_matches_with_home(dir.path(), &abs_missing, None, false)
        .expect("absolute pattern with no matches hashes empty set");
    assert_ne!(abs_h, abs_empty);

    // `resolve_local_asset_path` mirrors the same expand_tilde / backslash / bare-tilde rules.
    assert_eq!(
        resolve_local_asset_path(dir.path(), "~\\data\\a.csv", Some(home_str), true),
        Some(fake_home.path().join("data\\a.csv"))
    );
    assert_eq!(
        resolve_local_asset_path(dir.path(), "~/data/a.csv", Some(home_str), false),
        Some(dir.path().join("~/data/a.csv"))
    );
    assert_eq!(
        resolve_local_asset_path(dir.path(), "~/data/a.csv", Some(""), true),
        None
    );
    assert_eq!(
        resolve_local_asset_path(dir.path(), "~/data/a.csv", None, true),
        None
    );
    assert_eq!(
        resolve_local_asset_path(dir.path(), "~", Some(home_str), true),
        None
    );
    assert_eq!(
        resolve_local_asset_path(dir.path(), "~draft.csv", Some(home_str), true),
        None
    );

    // `hash_asset_on_disk` exercises File, Directory, and Pattern arms with HOME.
    assert!(
        hash_asset_on_disk(
            dir.path(),
            "~/data/a.csv",
            AssetKind::File,
            Some(home_str),
            true
        )
        .is_some()
    );
    assert_eq!(
        hash_asset_on_disk(dir.path(), "~/data/a.csv", AssetKind::File, None, true),
        None
    );
    assert!(
        hash_asset_on_disk(
            dir.path(),
            "~/data",
            AssetKind::Directory,
            Some(home_str),
            true
        )
        .is_some()
    );
    assert_eq!(
        hash_asset_on_disk(dir.path(), "~/data", AssetKind::Directory, None, true),
        None
    );
    assert_eq!(
        hash_asset_on_disk(
            dir.path(),
            "~/data/*.csv",
            AssetKind::Pattern,
            Some(home_str),
            true
        ),
        Some(h2)
    );
}

#[test]
fn collect_written_outputs_with_home_reports_tilde_file_and_directory() {
    let dir = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let home_str = fake_home.path().to_str().unwrap();

    let home_file = fake_home.path().join("exports/out.csv");
    std::fs::create_dir_all(home_file.parent().unwrap()).unwrap();
    std::fs::write(&home_file, b"id\n1\n").unwrap();

    let home_dir = fake_home.path().join("parts/region=north");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::write(home_dir.join("data.parquet"), b"pq").unwrap();

    let manifest = Manifest::from_yaml_str(
        "name: written\nsteps:\n  - name: export\n    sql: models/export.sql\n",
    )
    .unwrap();
    let step = &manifest.top_level_steps()[0];
    let mut sa = StepAssets::default();
    for (raw, kind) in [
        ("~/exports/out.csv", AssetKind::File),
        ("~/parts", AssetKind::Directory),
    ] {
        let lowered = raw.to_lowercase();
        sa.produces.insert(lowered.clone());
        sa.declared_case
            .entry(lowered.clone())
            .or_default()
            .insert(raw.to_string());
        sa.declared_kind.insert(lowered, kind);
    }
    let mut graph = AssetGraph::build(&manifest, dir.path());
    graph.steps.insert(step.name.clone(), sa);

    // With home set, both File and Directory outputs under HOME are reported with details.
    let found = collect_written_outputs_with_home(step, dir.path(), &graph, None, Some(home_str));
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].kind, "file");
    assert_eq!(found[0].name, "~/exports/out.csv");
    assert!(found[0].detail.is_some());
    assert_eq!(found[1].kind, "dir");
    assert_eq!(found[1].name, "~/parts");
    assert_eq!(found[1].detail.as_deref(), Some("1 entry"));

    // With home unset, neither ~/ output is resolved.
    let empty = collect_written_outputs_with_home(step, dir.path(), &graph, None, None);
    assert!(empty.is_empty(), "{empty:?}");
}

#[test]
fn upstream_inputs_uses_producer_step_tilde_policy_not_sibling_step() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = Manifest::from_yaml_str(
        r#"name: upstream_tilde
steps:
  - name: op_writer
    op: parquet_export@1
    with:
      input: seed
      dest: ~/op_only/data.parquet
  - name: sql_reader
    sql: models/read.sql
"#,
    )
    .unwrap();
    // Write only the literal operator output under dir/~/op_only/data.parquet.
    let op_file = dir.path().join("~/op_only/data.parquet");
    std::fs::create_dir_all(op_file.parent().unwrap()).unwrap();
    std::fs::write(&op_file, b"parquet-bytes").unwrap();

    let mut writer_sa = StepAssets::default();
    writer_sa.produces.insert("~/op_only/data.parquet".into());
    writer_sa
        .declared_case
        .entry("~/op_only/data.parquet".into())
        .or_default()
        .insert("~/op_only/data.parquet".into());
    writer_sa
        .declared_kind
        .insert("~/op_only/data.parquet".into(), AssetKind::File);

    let mut reader_sa = StepAssets::default();
    reader_sa.reads.insert("~/op_only/data.parquet".into());
    reader_sa
        .declared_case
        .entry("~/op_only/data.parquet".into())
        .or_default()
        .insert("~/op_only/data.parquet".into());
    reader_sa
        .declared_kind
        .insert("~/op_only/data.parquet".into(), AssetKind::File);

    let mut graph = AssetGraph::build(&manifest, dir.path());
    graph.steps.insert("op_writer".into(), writer_sa);
    graph.steps.insert("sql_reader".into(), reader_sa);

    let all_produced = all_produced_assets(&graph);
    let state = crate::state::mock::MockStateBackend::new();
    let inputs = upstream_inputs(
        &manifest.top_level_steps()[1],
        manifest.top_level_steps(),
        dir.path(),
        &state,
        &graph,
        &all_produced,
    )
    .unwrap();
    assert!(
        inputs.is_some(),
        "upstream_inputs must use op_writer's literal policy, not sql_reader's tilde policy"
    );
}

#[test]
fn upstream_inputs_tracks_earlier_db_mutators_only_for_whole_database_readers() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = Manifest::from_yaml_str(
        r#"name: whole_db_upstream
steps:
  - name: fetch_file
    op: http_fetch@1
    with:
      url: https://example.org/a.csv
      out: build/a.csv
  - name: make_t
    sql: models/make_t.sql
  - name: independent
    sql: models/independent.sql
  - name: export_db
    sql: models/export_db.sql
"#,
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    std::fs::write(
        dir.path().join("models/make_t.sql"),
        "CREATE OR REPLACE TABLE t AS SELECT 1 AS v;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("models/independent.sql"),
        "CREATE OR REPLACE TABLE other AS SELECT 2 AS v;\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("models/export_db.sql"), "SELECT 1;\n").unwrap();

    let mut graph = AssetGraph::build(&manifest, dir.path());
    graph
        .steps
        .get_mut("export_db")
        .unwrap()
        .reads_whole_database = true;
    let all_produced = all_produced_assets(&graph);
    let state = crate::state::mock::MockStateBackend::new();

    let indep_before = upstream_inputs(
        &manifest.top_level_steps()[2],
        manifest.top_level_steps(),
        dir.path(),
        &state,
        &graph,
        &all_produced,
    )
    .unwrap()
    .unwrap();
    let export_before = upstream_inputs(
        &manifest.top_level_steps()[3],
        manifest.top_level_steps(),
        dir.path(),
        &state,
        &graph,
        &all_produced,
    )
    .unwrap()
    .unwrap();

    // Recording a non-DB-mutating earlier step (`http_fetch@1`) must NOT change `export_db`'s
    // upstream fingerprint.
    state
        .record_step(
            "fetch_file",
            RanWith {
                sql_hash: "h0",
                artifact_hash: "a0",
                pack_hash: "",
                param_hash: "",
                remote_state: "",
                input_hash: "",
            },
            StepStatus::Success,
        )
        .unwrap();
    let export_after_fetch = upstream_inputs(
        &manifest.top_level_steps()[3],
        manifest.top_level_steps(),
        dir.path(),
        &state,
        &graph,
        &all_produced,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        export_before.all, export_after_fetch.all,
        "whole-database export must not depend on non-DB-mutating earlier steps"
    );

    state
        .record_step(
            "make_t",
            RanWith {
                sql_hash: "h1",
                artifact_hash: "a1",
                pack_hash: "",
                param_hash: "",
                remote_state: "",
                input_hash: "",
            },
            StepStatus::Success,
        )
        .unwrap();

    let indep_after = upstream_inputs(
        &manifest.top_level_steps()[2],
        manifest.top_level_steps(),
        dir.path(),
        &state,
        &graph,
        &all_produced,
    )
    .unwrap()
    .unwrap();
    let export_after = upstream_inputs(
        &manifest.top_level_steps()[3],
        manifest.top_level_steps(),
        dir.path(),
        &state,
        &graph,
        &all_produced,
    )
    .unwrap()
    .unwrap();

    assert_eq!(
        indep_before.all, indep_after.all,
        "independent non-export step must not depend on unrelated earlier DB mutators"
    );
    assert_ne!(
        export_before.all, export_after.all,
        "whole-database export step must depend on earlier DB mutators"
    );
}

#[test]
fn execute_hook_refuses_escaping_sql_path_at_execution_time() {
    let outer = tempfile::tempdir().unwrap();
    let proj = outer.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(outer.path().join("outside.sql"), "SELECT 1;\n").unwrap();

    let manifest = Manifest::from_yaml_str(
        r#"name: hook_exec_escape
hooks:
  on_success:
    name: after_hook
    sql: ../outside.sql
steps:
  - name: ok
    command: echo ok
"#,
    )
    .unwrap();
    let hook = manifest.hooks.on_success.as_ref().unwrap();
    let engine = MockEngine::new();
    let resolver = crate::secrets::SecretResolver::new(None, HashMap::new());
    let strip_env = std::collections::BTreeSet::new();
    let scrubber = crate::secrets::SecretScrubber::new(Vec::new());
    let db_path = proj.join("db.duckdb");
    let env = HashMap::new();
    let hook_run = HookRun {
        context: StepContext {
            manifest: &manifest,
            engine: &engine,
            resolver: &resolver,
            strip_env: &strip_env,
            scrubber: &scrubber,
        },
        db_path: &db_path,
        dir: &proj,
        env: &env,
    };
    let mut session = ConnectionSession::new(&manifest, &proj, &db_path, &resolver, None);
    let mut extensions = ExtensionRecheck::default();
    let err = execute_hook("on_success", hook, &hook_run, &mut session, &mut extensions)
        .expect_err("execute_hook must refuse escaping SQL hook path")
        .to_string();
    assert!(err.contains("outside"), "{err}");
    assert!(
        engine.calls.borrow().is_empty(),
        "escaping hook SQL must never reach the engine"
    );
}
