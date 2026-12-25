//! Files and folders a step writes, hashed by their contents.

use super::*;

// The real edgar_gleif shape: `models/load.sql` reads
// `read_csv('build/ncen/*/REGISTRANT.tsv', …)`, and SQL introspection captures
// that glob verbatim as a `reads` entry. Nothing produces the literal string
// `build/ncen/*/REGISTRANT.tsv` (only concrete per-quarter files do), so it took
// the external-read branch of `produced_artifact_hash` — and a string-based
// classifier that only asked "does this contain `/`" said yes, so `fs::read` on
// a literal `*` always failed and this step was `None` (forced stale) on every
// single run, forever, silently, no `--force` in sight. Confirmed against the
// real manifest: `load` re-ran on runs 2 through 5 with nothing else touched.
//
// SQL introspection now classifies a lifted path literal containing a glob
// metacharacter as `AssetKind::Pattern` at the point it lifts it (see
// `introspect.rs`'s `is_glob`), and `is_hashable_kind` excludes `Pattern`
// (alongside `Table`) before this step's hashed-names list is even built — proven
// here by the ordinary "unchanged, stays skipped" assertion, which a step with a
// permanently-`None` artifact hash could never reach.
#[test]
fn test_sql_introspected_glob_does_not_force_perpetual_staleness() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[(
            "models/load.sql",
            "CREATE TABLE ncen_registrant AS SELECT * FROM read_csv('build/ncen/*/REGISTRANT.tsv');",
        )],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(engine.calls.borrow().len(), 2, "run 1: preflight + 1 sql");

    // Run 2, 3: nothing touched. A step whose staleness check was still trying
    // (and always failing) to hash the literal glob string would re-run every
    // time; this must settle into skip instead.
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "run 2: unchanged SQL (including its glob) must skip, not re-run forever \
             because a glob was mistaken for a hashable file"
    );

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "run 3: same again — must stay skipped, not resume re-running"
    );
}

// Round 7 pin #1: `missing_declared_produces` had zero regression protection —
// returning `Vec::new()` unconditionally would have reddened nothing, and it is
// the only legibility this whole change adds for a step that certifies success
// over work it did not do (probe6's shape). Calls it directly rather than
// capturing stderr, since the warning text is downstream of this and testing
// the source of the claim is the more direct pin.
#[test]
fn test_missing_declared_produces_names_the_gap_and_closes_when_fixed() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    // build/REGISTRANT.tsv is never written.

    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let asset_graph = AssetGraph::build(&manifest, dir.path());
    let step = manifest
        .top_level_steps()
        .iter()
        .find(|s| s.name == "s1")
        .unwrap();

    let missing = missing_declared_produces(step, dir.path(), &asset_graph);
    assert_eq!(
        missing,
        vec!["build/REGISTRANT.tsv".to_string()],
        "a declared produces: file that was never written must be named"
    );

    // Write it — the gap must close, not stay reported forever.
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/REGISTRANT.tsv"), "now it exists\n").unwrap();
    let missing = missing_declared_produces(step, dir.path(), &asset_graph);
    assert!(
        missing.is_empty(),
        "declared file now exists — must not still be reported missing: {missing:?}"
    );
}

// Round 7 pin #2: the gate exemption's soundness rests on one unpinned line —
// `produced_artifact_hash`'s own `!all_produced.contains(..)` filter over its
// `reads`. Dropping it is exactly round 5's perpetual re-execution returning: a
// reader (`consume`, mirroring `load`'s hand-written depends_on:) would try to
// hash ITS OWN, differently-cased spelling of an asset a producer already owns —
// a path that does not exist on a case-sensitive filesystem — and never settle
// into skip. The gate's exemption argument depends on this filter meaning the
// reader's spelling is never consulted at all; this proves that half.
//
// Case-sensitivity dependent — self-skips on a filesystem that folds
// build/REGISTRANT.tsv and build/registrant.tsv into one entry, since then there
// is nothing to distinguish.
#[test]
fn test_reader_case_mismatch_settles_to_skip_not_perpetual_staleness() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: produce\n    sql: models/produce.sql\n    produces: [build/REGISTRANT.tsv]\n  - name: consume\n    sql: models/consume.sql\n    depends_on: [build/registrant.tsv]\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/produce.sql", "SELECT 1;"),
            ("models/consume.sql", "SELECT 2;"),
        ],
    );
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/REGISTRANT.tsv"), "real content\n").unwrap();

    if dir.path().join("build/registrant.tsv").exists() {
        eprintln!(
            "skipping test_reader_case_mismatch_settles_to_skip_not_perpetual_staleness: \
                 {} does not distinguish case, so build/registrant.tsv already exists via \
                 folding",
            dir.path().display()
        );
        return;
    }

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(engine.calls.borrow().len(), 3, "run 1: preflight + 2 sql");

    // Run 2, 3: nothing touched. "consume" must settle to skip — a reader still
    // hashing its own case-mismatched spelling directly would find that path
    // missing every time and never stop re-running.
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "run 2: both steps unchanged, must settle to preflight only"
    );

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "run 3: same again — must stay settled, not resume re-running"
    );
}

// Round 8 pin #1 — the wider, SQL-introspection-driven instance of round 7's
// directory regression. `models/export.sql`'s `COPY orders TO 'build/orders'
// (… PARTITION_BY (year))` makes SQL introspection classify `build/orders` as
// `AssetKind::Directory` from the statement's own `options`, statically, at
// graph-build time — MockEngine never actually executes the SQL, so the test
// creates the partitioned directory by hand to stand in for what a real DuckDB
// COPY would have written, exactly as other tests here fake a SQL step's file
// output. This exercises the real end-to-end `run()` path, multi-invocation,
// asserting on `engine.calls` across five runs — not a call to
// `produced_artifact_hash` or `AssetKind` directly.
//
// Round 7's `fs::metadata(&full).map(|m| m.is_dir()).unwrap_or(false)` check
// would see "still a directory" at every one of these run 3/4 boundaries and
// skip forever; `hash_directory_contents` cannot make that mistake, because it
// hashes what is inside, not merely whether something is there.
#[test]
fn test_directory_emptied_while_kept_forces_rerun_not_perpetual_skip() {
    reading_duckdbs_parse(|| {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\n";
        setup_project(
            dir.path(),
            yaml,
            &[(
                "models/export.sql",
                "COPY orders TO 'build/orders' (FORMAT parquet, PARTITION_BY (year));",
            )],
        );

        fs::create_dir_all(dir.path().join("build/orders")).unwrap();
        fs::write(
            dir.path().join("build/orders/year=2024.parquet"),
            b"partition A",
        )
        .unwrap();
        fs::write(
            dir.path().join("build/orders/year=2025.parquet"),
            b"partition B",
        )
        .unwrap();

        let engine = MockEngine::new();
        let state = MockStateBackend::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "run 1: preflight + 1 sql (no prior state, always stale)"
        );

        // Run 2: nothing touched — establishes the settled-skip baseline a
        // presence-only check and a content-manifest hash both agree on.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "run 2: unchanged directory, must settle to skip"
        );

        // Corrupt: delete every partition file, keep the directory itself present.
        fs::remove_file(dir.path().join("build/orders/year=2024.parquet")).unwrap();
        fs::remove_file(dir.path().join("build/orders/year=2025.parquet")).unwrap();
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "run 3: directory emptied while kept present must force a re-run, not \
             skip forever — round 7's regression, reproduced and closed"
        );

        // Restore (different) content — must also be detected, not compared against
        // the emptied-directory baseline and called equal by coincidence.
        fs::write(
            dir.path().join("build/orders/year=2026.parquet"),
            b"partition C",
        )
        .unwrap();
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            2,
            "run 4: restored (different) content must also force a re-run"
        );

        // Run 5: unchanged again — must settle back to skip.
        drop(engine);
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();
        assert_eq!(
            engine.calls.borrow().len(),
            1,
            "run 5: unchanged again, must settle back to skip"
        );
    });
}

// Round 8 pin #2 — round 7's regression #1, reproduced against the REAL
// `parquet_export` operator (not a stand-in): a bare, no-`/`, non-allowlisted-
// extension `dest:` (`registrant.avro`) must be tracked, not silently excluded
// by a name-based guess. `op:` steps run for real (see `run()`'s dispatch —
// MockEngine only intercepts `sql:`/`command:` steps), so this drives an actual
// DuckDB `COPY` through the operator against a real, pre-seeded `customers`
// table and reads the real file it writes.
//
// `engine.calls` cannot observe an `op:` step (it never reaches the engine at
// all), so this asserts on `state.runs`'s `steps_executed` count instead — the
// one observable that is meaningful for every step kind, SQL/command/op alike,
// recorded by the same `finish_run` call `engine.calls`-based tests rely on
// indirectly. Still the real end-to-end `run()` path, multi-invocation, not a
// call to `produced_artifact_hash` or `AssetKind` directly.
#[test]
fn test_parquet_export_bare_dest_forces_rerun_on_truncate_delete_restore() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\ndb: test.duckdb\nsteps:\n  - name: export\n    op: parquet_export\n    with:\n      input: customers\n      dest: registrant.avro\n";
    setup_project(dir.path(), yaml, &[]);

    // Seed the real DuckDB file `parquet_export` opens with the table it reads —
    // op: steps run for real, so this has to be a real table, not a mocked one.
    // `db:` names it, so the run opens the file seeded here rather than one in
    // arc's data folder.
    {
        let db_path = dir.path().join("test.duckdb");
        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE customers AS SELECT 1 AS id, 'a' AS name;")
            .unwrap();
    }

    let last_steps_executed = |state: &MockStateBackend| -> usize {
        state
            .runs
            .borrow()
            .last()
            .and_then(|(_, outcome)| outcome.clone())
            .map(|(steps_executed, _)| steps_executed)
            .expect("finish_run must have recorded this run")
    };

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        last_steps_executed(&state),
        1,
        "run 1: no prior state, always stale"
    );
    let dest = dir.path().join("registrant.avro");
    assert!(
        dest.exists(),
        "parquet_export must really write the bare-named, non-allowlisted-extension file"
    );
    let original_bytes = fs::read(&dest).unwrap();
    assert!(!original_bytes.is_empty());

    // Run 2: unchanged — must settle to skip.
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        last_steps_executed(&state),
        0,
        "run 2: unchanged, must settle to skip"
    );

    // Truncate the produced file underneath an unchanged manifest — round 7's
    // exact regression shape: a bare, non-allowlisted-extension dest: went
    // untracked and a truncation like this read as unchanged forever.
    fs::write(&dest, b"").unwrap();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        last_steps_executed(&state),
        1,
        "run 3: truncated bare-named file must force a real re-run"
    );
    let rewritten_bytes = fs::read(&dest).unwrap();
    assert_eq!(
        rewritten_bytes, original_bytes,
        "the re-run really re-executed parquet_export, restoring real bytes, \
             not merely reporting success over the truncated file"
    );

    // Run 4: unchanged again (the just-restored file) — must settle to skip.
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        last_steps_executed(&state),
        0,
        "run 4: restored file unchanged, must settle to skip"
    );

    // Delete it outright — same requirement, the other direction.
    fs::remove_file(&dest).unwrap();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        last_steps_executed(&state),
        1,
        "run 5: deleted bare-named file must force a real re-run"
    );
    assert!(
        dest.exists(),
        "deleted file must be really rewritten, not just reported fixed"
    );
}

// ---- Round 9 ----------------------------------------------------------
// Round 8's design is unchanged. What follows pins the parts of it that a
// mutation could delete with the suite staying green, plus the two places it
// was still inferring rather than carrying.

/// Runs `body` with each step read from DuckDB v2.0.1's recorded parse, as `arc run`
/// reads a step by default. A `COPY`'s options are DuckDB's own, which sqlparser-rs
/// does not parse, so a test of what a `COPY` writes reads this way.
fn reading_duckdbs_parse<T>(body: impl FnOnce() -> T) -> T {
    use crate::introspect::test_reading;
    test_reading::with(test_reading::recorded, body)
}

/// Drive `run()` once and report how many engine calls it made. Every pin below
/// asserts on this across a sequence of runs rather than on a predicate's return
/// value: 2 is preflight plus one executed `sql:` step, 1 is preflight alone,
/// which is what a skip looks like from outside.
fn engine_calls_for_one_run(dir: &Path, state: &MockStateBackend) -> usize {
    let engine = MockEngine::new();
    run(dir, &engine, state, false).unwrap();
    let n = engine.calls.borrow().len();
    drop(engine);
    n
}

/// A one-step project whose SQL is `sql`, with `build/<dir_name>` pre-created and
/// seeded, standing in for what a real DuckDB COPY would have written (MockEngine
/// executes no SQL). Returns the temp dir.
fn project_with_seeded_directory(sql: &str, files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\n";
    setup_project(dir.path(), yaml, &[("models/export.sql", sql)]);
    for (rel, bytes) in files {
        let full = dir.path().join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, bytes).unwrap();
    }
    dir
}

// Round 9, C1 — `PARTITION_BY` is not the whole set of COPY options that make
// DuckDB write a directory, and the three that were missing all failed the same
// way: classified `File`, `fs::read` on a directory errors, the hash is `None`,
// and the step re-runs on every run at exit 0 while warning that it produced
// nothing — with the files on disk.
//
// Run 2 of each of these is the assertion that reddens on the parent behaviour.
// `PARTITION_BY` is in the loop as the control: it settled before this change and
// must still settle.
#[test]
fn test_every_directory_writing_copy_option_settles_and_then_notices_a_change() {
    reading_duckdbs_parse(|| {
        for option in [
            "PARTITION_BY (year)",
            "PER_THREAD_OUTPUT true",
            "FILE_SIZE_BYTES '1MB'",
            "ROW_GROUPS_PER_FILE 1",
        ] {
            let sql = format!("COPY orders TO 'build/out' (FORMAT parquet, {option});");
            let dir = project_with_seeded_directory(
                &sql,
                &[("build/out/data_0.parquet", b"first slice")],
            );
            let state = MockStateBackend::new();

            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "{option}: run 1 has no prior state and must execute"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "{option}: run 2 must settle to skip — a directory-writing COPY \
                 classified as a File cannot be read and never settles"
            );

            fs::write(dir.path().join("build/out/data_1.parquet"), b"second slice").unwrap();
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "{option}: run 3 must notice a file added to the produced directory"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "{option}: run 4 must settle again"
            );
        }
    });
}

#[test]
fn test_delta_scan_directory_hashes_contents_skips_and_reruns_on_change() {
    use crate::duckdb_lineage::Refusal;
    use crate::introspect::test_reading;

    test_reading::with(
        |_| {
            Err(Refusal::NotStarted {
                program: "duckdb".to_string(),
                reason: "mock".to_string(),
            })
        },
        || {
            let dir = tempfile::tempdir().unwrap();
            let yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n";
            setup_project(
                dir.path(),
                yaml,
                &[(
                    "models/load.sql",
                    "CREATE OR REPLACE TABLE events AS SELECT * FROM delta_scan('data/events');",
                )],
            );

            let delta_dir = dir.path().join("data/events");
            fs::create_dir_all(delta_dir.join("_delta_log")).unwrap();
            fs::write(delta_dir.join("_delta_log/00000.json"), b"{\"commit\":0}").unwrap();
            fs::write(delta_dir.join("part-0.parquet"), b"initial slice").unwrap();

            let before_hash =
                state::hash_directory_contents(&delta_dir).expect("delta directory contents hash");
            let state = MockStateBackend::new();

            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 1: no prior state must execute"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 2: unchanged delta directory must skip"
            );

            fs::write(delta_dir.join("part-0.parquet"), b"updated slice").unwrap();
            let after_hash = state::hash_directory_contents(&delta_dir)
                .expect("updated delta directory contents hash");
            assert_ne!(before_hash, after_hash);

            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "run 3: changed file inside delta directory must force rerun"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "run 4: unchanged delta directory must skip again"
            );
        },
    );
}

// The other half of the option enumeration — an option that is NOT in the
// directory-writing set, or one that is but is switched off, must leave the
// target a single file, or the perpetual re-run simply arrives from the other
// side (`hash_directory_contents` on a regular file cannot `read_dir` it,
// returns `None`, and the step never settles).
//
// The four spellings are one keyword and three that only a CAST reads as off,
// which is what DuckDB's `GetBooleanArg` does. Each wrote a single 198-byte
// parquet file when driven on the DuckDB CLI at v1.5.4 and v1.5.5. Run 2 of the
// last three is what reddens if `copy_option_is_on` goes back to matching the
// `false` keyword.
#[test]
fn test_per_thread_output_off_is_hashed_as_one_file_and_settles() {
    reading_duckdbs_parse(|| {
        for arg in ["false", "0", "'false'", "'no'"] {
            let dir = project_with_seeded_directory(
                &format!(
                    "COPY orders TO 'build/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT {arg});"
                ),
                &[("build/one.parquet", b"one file, not a directory")],
            );
            let state = MockStateBackend::new();

            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "{arg}: run 1"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "{arg}: run 2 must settle — this argument casts to false and writes \
                 one file, and treating it as a directory would make the step re-run \
                 forever"
            );

            fs::write(dir.path().join("build/one.parquet"), b"different bytes").unwrap();
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                2,
                "{arg}: run 3 — the file's bytes changed and it is really being hashed"
            );
            assert_eq!(
                engine_calls_for_one_run(dir.path(), &state),
                1,
                "{arg}: run 4 must settle again"
            );
        }
    });
}

// A hand-declared `produces:` name the step's own SQL never mentions is still a
// path, and the step therefore re-runs on every run: `<dir>/raw_tables` cannot be
// read, `produced_artifact_hash` returns `None`, staleness is forced, and
// propagation drags the consumer along. That cost is the trade taken over the
// alternative measured in round 9 — classifying such a name `Table`, which drops
// it out of the staleness path and lets a step that really did write bytes under
// that name skip over a truncated or deleted artifact at exit 0.
//
// Runs 2, 3 and 4 are what redden if that alternative comes back: each would
// report 1 (preflight only). `tests/bare_produces_ordering_token.rs` pins the
// other half of "loud" — the warning on stderr — which no engine-call count can
// see. `test_external_unproduced_file_change_forces_rerun` is the guard on the
// reads side: a bare `depends_on:` name that nothing produces is a real file and
// is really hashed.
#[test]
fn test_bare_produces_ordering_token_reruns_rather_than_settling() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    produces: [raw_tables]\n  - name: consume\n    sql: models/consume.sql\n    depends_on: [raw_tables]\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            // Neither model creates anything called `raw_tables`: an ordering
            // token, not a table.
            (
                "models/load.sql",
                "CREATE OR REPLACE TABLE naics_raw AS SELECT 1;",
            ),
            (
                "models/consume.sql",
                "CREATE OR REPLACE TABLE naics_norm AS SELECT 2;",
            ),
        ],
    );
    let state = MockStateBackend::new();

    for run in 1..=4 {
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            3,
            "run {run}: `raw_tables` is a declared path with nothing at it, so the \
                 producer must stay stale and drag its consumer with it — preflight \
                 plus both sql steps, every run"
        );
    }

    // The control: a `produces:` name the step's work DOES write settles, so the
    // re-running above is this configuration and not every configuration.
    let settling = tempfile::tempdir().unwrap();
    let settling_yaml = "name: test\nsteps:\n  - name: load\n    sql: models/load.sql\n    produces: [build/loaded.txt]\n";
    setup_project(
        settling.path(),
        settling_yaml,
        &[(
            "models/load.sql",
            "CREATE OR REPLACE TABLE naics_raw AS SELECT 1;",
        )],
    );
    fs::create_dir_all(settling.path().join("build")).unwrap();
    fs::write(settling.path().join("build/loaded.txt"), b"written").unwrap();
    let settling_state = MockStateBackend::new();
    assert_eq!(
        engine_calls_for_one_run(settling.path(), &settling_state),
        2,
        "control run 1"
    );
    assert_eq!(
        engine_calls_for_one_run(settling.path(), &settling_state),
        1,
        "control run 2: a declared produces: name that IS on disk settles"
    );
}

// An `assets:` override is by definition the escape hatch for an asset arcform
// cannot discover — no SQL introspection, no operator config, nothing but the
// string. So the default decides every one of them, which makes this the path
// most likely to be re-guessed. It must hash the file's BYTES.
//
// Runs 3 and 6 are what redden if the override's default stops being a path:
// both would report 1 (preflight only), certifying an artifact that is deleted
// and then one whose contents changed underneath.
#[test]
fn test_assets_override_naming_a_real_file_is_hashed_and_notices_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\nassets:\n  build/side.csv:\n    produced_by: export\n";
    setup_project(
        dir.path(),
        yaml,
        // The SQL creates a table and never mentions build/side.csv — the
        // discovery gap the `assets:` block exists to close.
        &[(
            "models/export.sql",
            "CREATE OR REPLACE TABLE orders AS SELECT 1;",
        )],
    );
    let side = dir.path().join("build/side.csv");
    fs::create_dir_all(side.parent().unwrap()).unwrap();
    fs::write(&side, b"id\n1\n").unwrap();
    let state = MockStateBackend::new();

    assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        1,
        "run 2: nothing changed, so the step settles"
    );

    fs::remove_file(&side).unwrap();
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        2,
        "run 3: the overridden asset was DELETED — a run that skips here reports \
             success over an artifact that is gone"
    );

    fs::write(&side, b"id\n1\n").unwrap();
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        2,
        "run 4: restored after an unreadable run, so still stale"
    );
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        1,
        "run 5: settles again on the restored bytes"
    );

    // Same path, same length, different bytes — presence is not enough.
    fs::write(&side, b"id\n9\n").unwrap();
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        2,
        "run 6: the overridden asset's BYTES changed under an unchanged path"
    );
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        1,
        "run 7: settles on the new contents"
    );
}

// The same escape hatch with a separator-free name — the exact spelling the
// withdrawn separator rule decided differently. A protocol whose `sql:` step
// writes `side.db` through an ATTACH is invisible to SQL introspection, so
// `assets:` is the only way to declare it, and it carries no separator.
//
// Runs 3 and 5 are what redden if a separator-free `assets:` name stops being a
// path: both would report 1 (preflight only), over a file that is deleted and
// then over one whose bytes changed.
#[test]
fn test_assets_override_with_a_separator_free_name_is_still_hashed() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\nassets:\n  side.db:\n    produced_by: export\n";
    setup_project(
        dir.path(),
        yaml,
        &[(
            "models/export.sql",
            "ATTACH IF NOT EXISTS 'side.db' AS side;\n\
                 CREATE OR REPLACE TABLE side.x AS SELECT 1;",
        )],
    );
    let side = dir.path().join("side.db");
    fs::write(&side, b"pretend duckdb file").unwrap();
    let state = MockStateBackend::new();

    assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        1,
        "run 2: nothing changed, so the step settles"
    );

    fs::remove_file(&side).unwrap();
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        2,
        "run 3: the declared artifact is GONE and the step must not certify it"
    );

    fs::write(&side, b"pretend duckdb file").unwrap();
    assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 4");
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        1,
        "run 5: settles again on the restored bytes"
    );

    fs::write(&side, b"pretend duckdb FILE").unwrap();
    assert_eq!(
        engine_calls_for_one_run(dir.path(), &state),
        2,
        "run 6: same path, same length, different bytes"
    );
}

// Round 9, P1 — the content half of the directory hash, which every existing
// directory test misses because they all move a *path*: they add or remove a
// file. Reduce `hash_directory_contents` to `(relative path, String::new())` and
// this is the only thing that notices. A release binary built with that reduction
// left a partition file's bytes changed, and truncated, both reading
// `[skip: hash_clean]` at exit 0 — exactly the defect this test exists to close, for
// the Directory kind.
//
// No path is created, removed or renamed anywhere in this test.
#[test]
fn test_directory_file_content_change_with_no_path_change_forces_rerun() {
    reading_duckdbs_parse(|| {
        let dir = project_with_seeded_directory(
            "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year));",
            &[
                ("build/parts/year=2024.parquet", b"AAAA"),
                ("build/parts/year=2025.parquet", b"BBBB"),
            ],
        );
        let state = MockStateBackend::new();
        let paths_now = || {
            let mut v: Vec<String> = fs::read_dir(dir.path().join("build/parts"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        let paths_at_start = paths_now();

        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 2: unchanged directory must settle"
        );

        // Same path, same length, different bytes.
        fs::write(dir.path().join("build/parts/year=2024.parquet"), b"ZZZZ").unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 3: a partition file's BYTES changed under an unchanged set of paths \
             — a hash over paths alone cannot see this"
        );
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 4: settles again on the new content"
        );

        // Same path, truncated to empty.
        fs::write(dir.path().join("build/parts/year=2024.parquet"), b"").unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 5: truncating a partition file must force a re-run"
        );

        assert_eq!(
            paths_now(),
            paths_at_start,
            "this test must never have added or removed a path — otherwise it is \
             pinning the same thing the existing directory tests already pin"
        );
    });
}

// Round 9, P2 — the recursion. Real DuckDB nests: `COPY … PARTITION_BY` writes
// `build/parts/year=2024/data_0.parquet`, while the existing directory test
// hand-creates flat files directly under the target. Stop descending into
// subdirectories and the whole tree below the top level becomes invisible, so
// every run hashes the same empty manifest and the step settles over corruption.
//
// The top level of this tree holds no regular file at all, which is what makes
// run 3 the assertion that reddens.
#[test]
fn test_nested_directory_content_change_forces_rerun() {
    reading_duckdbs_parse(|| {
        let dir = project_with_seeded_directory(
            "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year, month));",
            &[
                ("build/parts/year=2024/month=01/data_0.parquet", b"jan"),
                ("build/parts/year=2024/month=02/data_0.parquet", b"feb"),
            ],
        );
        let state = MockStateBackend::new();

        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 2: unchanged nested tree must settle"
        );

        fs::write(
            dir.path()
                .join("build/parts/year=2024/month=02/data_0.parquet"),
            b"FEB",
        )
        .unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 3: bytes two levels down changed — a non-recursive walk sees an \
             empty manifest here and skips forever"
        );

        fs::remove_file(
            dir.path()
                .join("build/parts/year=2024/month=01/data_0.parquet"),
        )
        .unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 4: a nested partition deleted must force a re-run too"
        );
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 5: settles again"
        );
    });
}

// Round 9, P3 — the ordering guarantee `StepAssets::record` rests on. Phase 1
// (SQL introspection) records a real, source-derived kind; Phase 2 (a hand
// `produces:`) records a default. `or_insert` keeps the first. Change it to
// `insert` and the default wins: `build/parts` is a directory that DuckDB writes
// and a `File` to the runner, `fs::read` on it errors, and the step never
// settles.
//
// Run 2 is what reddens. This is what the four shipping `open_analytics`
// manifests' safety rests on, in the one configuration where the two phases
// disagree.
#[test]
fn test_a_hand_declaration_cannot_downgrade_sql_introspections_kind() {
    reading_duckdbs_parse(|| {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: export\n    sql: models/export.sql\n    produces: [build/parts]\n";
        setup_project(
            dir.path(),
            yaml,
            &[(
                "models/export.sql",
                "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year));",
            )],
        );
        fs::create_dir_all(dir.path().join("build/parts")).unwrap();
        fs::write(dir.path().join("build/parts/year=2024.parquet"), b"one").unwrap();
        let state = MockStateBackend::new();

        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 2: the SQL said Directory and the later hand-declaration must not \
             downgrade it to File — a File read of a directory never settles"
        );

        // Still hashing it AS a directory, not merely ignoring it: emptying it while
        // keeping it present must be noticed.
        fs::remove_file(dir.path().join("build/parts/year=2024.parquet")).unwrap();
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 3: emptied directory must force a re-run"
        );
    });
}

// Round 9, P4 — rounds 1 to 3's sentinel bug, unpinned for the Directory kind.
// `hash_directory_contents(&full)?` propagates `None` out of
// `produced_artifact_hash`, and `is_hash_stale` turns that into unconditional
// staleness. Fold it into a comparable `"MISSING"` string instead and the
// baseline recorded right after the step's own "success" already says MISSING, so
// every later run compares MISSING to MISSING and skips — the graph asserting a
// directory is produced while nothing is on disk, and the run reporting success.
//
// MockEngine executes no SQL, so `build/parts` is never created. Runs 2 and 3
// are what redden.
#[test]
fn test_absent_directory_produce_never_settles_into_skip() {
    reading_duckdbs_parse(|| {
        let dir = project_with_seeded_directory(
            "COPY orders TO 'build/parts' (FORMAT parquet, PARTITION_BY (year));",
            &[],
        );
        let state = MockStateBackend::new();

        assert!(!dir.path().join("build/parts").exists());

        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 1");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 2: a produced directory that is not there must never read as \
             unchanged, however stable the placeholder recorded for it"
        );
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            2,
            "run 3: same again"
        );

        // And it stops re-running the moment the directory really is there.
        fs::create_dir_all(dir.path().join("build/parts")).unwrap();
        fs::write(dir.path().join("build/parts/year=2024.parquet"), b"real").unwrap();
        assert_eq!(engine_calls_for_one_run(dir.path(), &state), 2, "run 4");
        assert_eq!(
            engine_calls_for_one_run(dir.path(), &state),
            1,
            "run 5: settles once the directory exists — the staleness above was the \
             absence, not a stuck step"
        );
    });
}
