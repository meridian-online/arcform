//! Which steps run again: changed files, deleted files and forced runs.

use super::*;

// ---- v0.3 Staleness Tests ----

// Fresh SQL step is skipped on second run.
#[test]
fn test_v03_fresh_step_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    let sql = "CREATE TABLE t(v TEXT);";
    setup_project(dir.path(), yaml, &[("models/s1.sql", sql)]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run — step executes.
    run(dir.path(), &engine, &state, false).unwrap();
    let calls_after_first = engine.calls.borrow().len();
    assert_eq!(calls_after_first, 2); // preflight + 1 sql

    // Second run — step should be skipped (hash unchanged).
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    // Only preflight, no SQL execution.
    assert_eq!(calls.len(), 1, "fresh step should be skipped on second run");
    assert!(matches!(calls[0], MockCall::Preflight));
}

// Stale SQL step re-runs after edit.
#[test]
fn test_v03_stale_step_reruns() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run.
    run(dir.path(), &engine, &state, false).unwrap();

    // Edit the SQL file.
    fs::write(dir.path().join("models/s1.sql"), "SELECT 2;").unwrap();

    // Second run — step should re-execute (hash changed).
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    assert_eq!(
        calls.len(),
        2,
        "stale step should re-run: preflight + 1 sql"
    );
}

// A step's own SQL/config hash can be unchanged while the FILE it declares as
// `produces:` was edited directly on disk — arc must not skip it in that case.
// Mutation proof: reverting `is_hash_stale`'s artifact-hash check (folding
// `config_stale` straight into the returned `Ok(...)` it replaced, dropping the
// `produced_artifact_hash` comparison) turns this red — the third run stays at 1
// call (preflight only) instead of 2, because the edited file goes undetected and
// the step is skipped `hash_clean` with the edited bytes left in place.
#[test]
fn test_produced_file_change_forces_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/out.csv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n").unwrap();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run — always stale (no prior state).
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "first run: preflight + 1 sql"
    );

    // Second run, nothing touched — the positive control. Config unchanged AND the
    // produced file unchanged must still skip, or the fix has regressed the warm
    // path this defect was supposed to leave alone.
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "unchanged produced file should stay skipped (preflight only)"
    );

    // Edit the produced file directly — the manifest and its SQL never change.
    fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n3,4\n").unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "edited produced file must force a re-run: preflight + 1 sql"
    );
}

// Same defect, but via truncation rather than an edit — a second way the
// produced file can go stale without the step's own hash changing.
#[test]
fn test_produced_file_truncated_forces_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/out.csv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n").unwrap();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    // Truncate to 0 bytes — content_hash of empty input differs from the recorded
    // hash of the non-empty original, so this must not be mistaken for "unchanged".
    fs::write(dir.path().join("build/out.csv"), "").unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "truncated produced file must force a re-run: preflight + 1 sql"
    );
}

// Same defect again, but the file is gone outright rather than just changed, so
// `produced_artifact_hash` has to treat "cannot read" as a change rather than
// silently degrading to "nothing to compare."
#[test]
fn test_produced_file_deleted_forces_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/out.csv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/out.csv"), "a,b\n1,2\n").unwrap();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    fs::remove_file(dir.path().join("build/out.csv")).unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "deleted produced file must force a re-run: preflight + 1 sql"
    );
}

// Regression: an independent verifier reproduced this live against `dd1ea78` on a
// real case-sensitive APFS volume (`hdiutil create -fs "Case-sensitive APFS"`),
// mirroring exactly what the real `extract_ncen_*` steps do —
// `archive_extract@1` with `members: [REGISTRANT.tsv, ...]` writes that case
// preserved to disk, while the op-declared and explicit-`produces:` lowercasing
// call sites in `asset.rs`, and every operator's `assets()` under `operator/`,
// normalize the graph's produces node to `.../registrant.tsv` (needed so two
// differently-cased spellings of the same case-insensitive DuckDB *table* land on
// one graph node — see `resolve_on_disk_case`'s doc for why that stays; SQL
// introspection's own produces/reads, by contrast, are captured verbatim from the
// SQL text and are not part of this). On a case-SENSITIVE filesystem
// (`ubuntu-latest`, which both `ci.yml` and the publish runner use) the pre-fix
// `dir.join(lowercased_name)` never finds the real, mixed-case file — not on the
// baseline run, not after a mutation — so it hashes to the same `MISSING` sentinel
// both times and `is_hash_stale`'s comparison can never fire. That is the original
// defect, reachable through the one shape the real manifest actually uses.
//
// These three only exercise the bug on a filesystem that distinguishes case — the
// default macOS temp dir does not (case-preserving but case-INsensitive), so both
// the broken and fixed code resolve the same bytes there regardless of which name
// is queried. They are unfiltered — no `#[ignore]` — so they execute as part of
// `cargo nextest run --workspace` in `ci.yml`'s `test-default` job on `ubuntu-latest`, and that
// job on PR #54 at `a9a81d1` (which added them, fixed) is SUCCESS — confirming
// they run there, not that a red run was ever observed. The actual redden-on-
// reverted-code proof below was measured locally against a
// `hdiutil create -fs "Case-sensitive APFS"` volume mounted and used as `$TMPDIR`,
// not by watching CI turn red.
#[test]
fn test_case_mismatched_produced_file_change_forces_rerun() {
    let dir = tempfile::tempdir().unwrap();
    // Declared with the real member's case, matching `members: [REGISTRANT.tsv]`;
    // the graph node the manifest's `produces:` list feeds is lowercased.
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    // Written case-preserved, exactly as archive_extract's extract_members does.
    fs::write(dir.path().join("build/REGISTRANT.tsv"), "cik\tlei\n1\tX\n").unwrap();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "first run: preflight + 1 sql"
    );

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "unchanged case-mismatched file should stay skipped (preflight only)"
    );

    fs::write(
        dir.path().join("build/REGISTRANT.tsv"),
        "cik\tlei\n1\tX\n2\tY\n",
    )
    .unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "edited case-mismatched produced file must force a re-run: preflight + 1 sql"
    );
}

#[test]
fn test_case_mismatched_produced_file_truncated_forces_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/REGISTRANT.tsv"), "cik\tlei\n1\tX\n").unwrap();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    fs::write(dir.path().join("build/REGISTRANT.tsv"), "").unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "truncated case-mismatched produced file must force a re-run: preflight + 1 sql"
    );
}

#[test]
fn test_case_mismatched_produced_file_deleted_forces_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/REGISTRANT.tsv"), "cik\tlei\n1\tX\n").unwrap();

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();

    fs::remove_file(dir.path().join("build/REGISTRANT.tsv")).unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "deleted case-mismatched produced file must force a re-run: preflight + 1 sql"
    );
}

// Round 4, the actual fix Hugh chose: carry the declared, case-preserved spelling
// alongside the lowercased graph node, and resolve a produced/read file against
// THAT — never by counting how many files happen to share a name
// case-insensitively on disk right now. Round 3's "exactly one candidate, so the
// code is confident" heuristic was unsound with no collision ever required:
// deleting the declared artifact resolves the ambiguity by removing one of the
// two candidates, and the guess resumes — silently, no warning — on exactly the
// state that matters. A verifier drove this end to end against `14050f2`
// (probe2/probe6) and reproduced precisely that.
//
// Two `produces:` declarations differing only by case is now refused when the
// manifest loads — a manifest defect independent of anything on disk, closed at
// the source rather than tolerated at runtime. Proof: reverting
// `AssetGraph::validate_no_case_collisions` to `Ok(())` unconditionally turns
// this red — `run(...)` then succeeds instead of returning
// `Err(ManifestValidation)`.
#[test]
fn test_produces_case_collision_refused_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/Report.csv]\n  - name: s2\n    sql: models/s2.sql\n    produces: [build/report.csv]\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/s1.sql", "SELECT 1;"),
            ("models/s2.sql", "SELECT 2;"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("collision") && msg.contains("case"),
        "expected a case-collision refusal, got: {msg}"
    );
    // preflight (an engine-availability check, unrelated to manifest validity)
    // runs before the asset graph is even built, so it is the one call this
    // refusal cannot pre-empt — no step executes.
    assert!(
        matches!(engine.calls.borrow().as_slice(), [MockCall::Preflight]),
        "a refused manifest must not execute any step: {:?}",
        engine.calls.borrow()
    );
    assert!(
        state.runs.borrow().is_empty(),
        "a refused manifest left a run: {:?}",
        state.runs.borrow()
    );
    assert!(
        !*state.init_called.borrow(),
        "the refused run set up its state"
    );
}

// The exemption path, in the one shape the two collision tests around it leave
// unexercised. Both of those collide with NO reader declared, so the
// `produces:`-only filter returns either the two colliding producer spellings or
// (inverted) the empty set — and neither has exactly one element, so both fall
// through to the refusal and an inverted filter still errors. Separating them
// needs a reader: two producer spellings plus exactly ONE reader spelling.
// Inverted, the filter then yields that single reader spelling, the
// one-producer exemption fires, and `validate_no_case_collisions` returns
// `Ok(())` on a genuine collision.
//
// Proof: rewriting the filter as `*kind != "produces:"` turns this red —
// `run(...)` returns `Ok` instead of `Err(ManifestValidation)` — while
// `test_produces_case_collision_refused_at_load` and
// `test_depends_on_case_collision_refused_at_load` both stay green, which is
// why neither of them covers this.
#[test]
fn test_produces_case_collision_is_refused_when_one_reader_matches_one_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/Report.csv]\n  - name: s2\n    sql: models/s2.sql\n    produces: [build/report.csv]\n  - name: s3\n    sql: models/s3.sql\n    depends_on: [build/report.csv]\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/s1.sql", "SELECT 1;"),
            ("models/s2.sql", "SELECT 2;"),
            ("models/s3.sql", "SELECT 3;"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("collision") && msg.contains("case"),
        "expected a case-collision refusal, got: {msg}"
    );
    assert!(
        msg.contains("build/Report.csv") && msg.contains("build/report.csv"),
        "the refusal must name both producer spellings, got: {msg}"
    );
    assert!(
        matches!(engine.calls.borrow().as_slice(), [MockCall::Preflight]),
        "a refused manifest must not execute any step: {:?}",
        engine.calls.borrow()
    );
}

// A stray, differently-cased file coexisting with the REAL declared artifact must
// never be substituted for it, and deleting the declared artifact must be caught
// even though only the decoy remains afterward — the shape round 3 missed by
// stopping its own test one run short of exactly this state. Carries probe1's full
// sequence through: baseline with a decoy present, an unchanged warm run, deletion
// of the declared file (decoy still there), and TWO runs after that — round 4's
// own regression was at the second of those: it correctly reran once (run 3) but
// then let the resulting `MISSING` baseline compare equal to itself forever
// (run 4 onward), which is the graph asserting a file is produced while nothing
// is on disk and the run reporting success. Both post-deletion runs must
// therefore re-run, not just the first.
//
// This scenario is only representable on a case-sensitive filesystem — the default
// macOS temp dir folds the two writes into one file, so it self-skips there with an
// explanation rather than failing for a reason unconnected to the code under test.
// `ubuntu-latest` (`ci.yml`'s `test-default` job and the publish runner) is case-sensitive,
// so this executes for real there.
#[test]
fn test_declared_artifact_deletion_is_caught_even_with_a_surviving_decoy() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/REGISTRANT.tsv"), "real content\n").unwrap();
    fs::write(dir.path().join("build/registrant.tsv"), "decoy content\n").unwrap();

    if fs::read_dir(dir.path().join("build")).unwrap().count() < 2 {
        eprintln!(
            "skipping test_declared_artifact_deletion_is_caught_even_with_a_surviving_decoy: \
                 {} does not distinguish case, so a genuine collision cannot be constructed here",
            dir.path().display()
        );
        return;
    }

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // Run 1: first run, always stale.
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(engine.calls.borrow().len(), 2, "run 1: preflight + 1 sql");

    // Run 2: nothing touched, decoy still sitting there. The declared file is
    // unchanged and the decoy is irrelevant — this must skip, not be treated as
    // ambiguous forever (round 3's over-caution, which this design does not need).
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "run 2: unchanged declared file must stay skipped despite the decoy"
    );

    // Delete the DECLARED file. The decoy — never tracked, never hashed — is left
    // exactly as it was.
    fs::remove_file(dir.path().join("build/REGISTRANT.tsv")).unwrap();

    // Run 3: this is the run round 3's own test stopped one short of. Round 3's
    // scan would now find exactly one candidate (the decoy) and confidently, wrongly
    // treat it as unchanged. Carrying the declared case means the lookup asks for
    // build/REGISTRANT.tsv specifically, finds it gone, and must re-run.
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "run 3: deleting the declared artifact must force a re-run even though a \
             differently-cased file survives it: preflight + 1 sql"
    );

    // Run 4: the mock step's own execution never recreates build/REGISTRANT.tsv
    // (it does not touch the filesystem), so the declared file is genuinely,
    // stably absent from here on. This must KEEP re-running, not settle into a
    // skip — round 4's own regression: "MISSING compares equal to a prior
    // MISSING" is exactly probe6's shape (a declared artifact that is never
    // actually produced reads as permanently unchanged). An absence can never be
    // evidence of sameness, run 3's or run 4's or any other run's.
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "run 4: a declared file that is STILL absent must force another re-run, \
             not certify itself unchanged against its own prior absence: \
             preflight + 1 sql"
    );
}

// Probe6's shape, pinned on its own: a declared name that never existed on disk —
// not even for one run — while a differently-cased leftover (a stale file from
// before a fix landed, or a hand-authored copy under the wrong case) sits where
// the graph's lowercased query would have looked. This is round 4's own
// regression, reported independently of the decoy test above: `MISSING` (the
// baseline recorded after this step's first "success," since nothing — not the
// mock, not the leftover — ever writes build/REGISTRANT.tsv) compared equal to
// `MISSING` (every later run, for the same reason) forever. The graph asserts a
// file is produced by s1 while nothing is on disk, and the run reports success —
// exactly the failure mode this test exists to close. A declared artifact that has never once existed
// must force a re-run on every single invocation, not settle into a skip after
// the first: rerunning cannot itself fix anything here (the mock never writes
// the file either way), so the only honest signal is that the run keeps trying,
// visibly, rather than reporting quiet, permanent success.
//
// Also proves the leftover is genuinely never substituted for the declared
// file: mutating it changes nothing about *why* s1 reruns (still `None` —
// "absent," not "changed") or how often (every time, regardless).
//
// Representable on any filesystem in principle, but the declared name and the
// leftover fold to the same entry on one that does not distinguish case, which
// would make the leftover BE build/REGISTRANT.tsv rather than a decoy beside it —
// self-skips there rather than asserting something the setup cannot construct.
// `ubuntu-latest` is case-sensitive, so this executes for real there.
#[test]
fn test_declared_case_that_never_existed_forces_perpetual_staleness() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    // A leftover under a case nothing declares. build/REGISTRANT.tsv never exists
    // anywhere in this test.
    fs::write(
        dir.path().join("build/registrant.tsv"),
        "leftover content\n",
    )
    .unwrap();

    if dir.path().join("build/REGISTRANT.tsv").exists() {
        eprintln!(
            "skipping test_declared_case_that_never_existed_forces_perpetual_staleness: \
                 {} does not distinguish case, so the declared name and the leftover are the same file",
            dir.path().display()
        );
        return;
    }

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap(); // run 1: first run, always stale

    // Run 2: declared file still absent (the mock never writes it). Must re-run —
    // a step whose declared artifact has never existed cannot certify "unchanged."
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "run 2: declared file still absent, must force a re-run rather than \
             certify unchanged: preflight + 1 sql"
    );

    // Mutate the leftover — must not change WHY s1 reruns, only confirm it still
    // does, for the same reason.
    fs::write(
        dir.path().join("build/registrant.tsv"),
        "mutated leftover\n",
    )
    .unwrap();

    // Run 3: same again. This must never settle into a skip while the declared
    // artifact stays absent, no matter how many times it is asked, and regardless
    // of what happens to an irrelevant, differently-cased leftover.
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "run 3: still absent, still must force a re-run — an artifact that has \
             never existed cannot become 'stably unchanged'"
    );
}

// Proves the habitat this whole case-collision test family depends on, rather
// than assuming it: a biconditional, computed once, true on BOTH a case-sensitive
// and a folding filesystem under correct code, false only on the one state worth
// catching. It measures case-sensitivity directly (write AAA/aaa, count entries)
// and SEPARATELY measures whether the runner's own behaviour implies it — does a
// step correctly go on ignoring a decoy's mutation, which is only possible when
// the decoy and the declared file are actually two different on-disk entries —
// then asserts the two agree:
//
//   case-sensitive  ⟺  a decoy's mutation is NOT detected
//
// On a real case-sensitive habitat, correct code ignores the decoy (it is never
// looked up at all), so both sides read true/not-detected. On a filesystem that
// folds case, "the decoy" IS build/REGISTRANT.tsv — there is no separate file to
// ignore — so mutating it necessarily changes the one real file's bytes and gets
// detected, regardless of whether this fix is present or reverted; both sides
// read false/detected. It reddens only when they disagree: either the probe is
// wrong about the filesystem, or (on a genuinely case-sensitive habitat) the
// runner is substituting a decoy for a declared artifact again.
//
// Narrower than "case-sensitive ⟺ the whole family executed" would be: the other
// case-family tests still self-skip on a folding filesystem, satisfying this
// biconditional there without proving any of THEM ran — so this catches the
// runner regressing, but would not by itself catch a CI habitat that started
// folding case while everything else in the family quietly went back to skipping.
#[test]
fn test_case_sensitivity_probe_agrees_with_observed_runner_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    produces: [build/REGISTRANT.tsv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/REGISTRANT.tsv"), "declared\n").unwrap();
    fs::write(dir.path().join("build/registrant.tsv"), "decoy\n").unwrap();

    // Measured directly, once, before anything else touches the directory.
    let case_sensitive = fs::read_dir(dir.path().join("build")).unwrap().count() == 2;

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap(); // run 1: baseline

    // Mutate ONLY the decoy's name — on a folding filesystem this IS the
    // declared file; on a case-sensitive one it is a different, untracked entry.
    fs::write(dir.path().join("build/registrant.tsv"), "mutated decoy\n").unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    let mutation_detected = engine.calls.borrow().len() > 1;

    assert_eq!(
        case_sensitive,
        !mutation_detected,
        "incoherent habitat: case_sensitive={case_sensitive}, \
             mutation_detected={mutation_detected} in {} — a case-sensitive habitat \
             must ignore a decoy's mutation, and a folding one cannot have a separate \
             decoy to ignore at all",
        dir.path().display()
    );
}

// Round 5, regression 2: the collision gate checked `produces:` only, so two
// `depends_on:` entries differing only by case never reached it — one graph node,
// no warning, `declared_case` silently holding both raw spellings. With
// build/DATA.csv and build/data.csv both real and distinct, `produced_artifact_hash`
// picked one by `BTreeSet` iteration order (`DATA.csv`, 0x44, before `data.csv`,
// 0x64) — deterministic, but arbitrary with respect to which file is the real
// dependency, and the loser was never hashed, never tracked, at all. `s1` here
// does not even declare a `sql:` file that touches either name; it is the
// `depends_on:` declaration alone that must be enough to make the collision
// reachable — this is a manifest-shape defect, not a read-behaviour one.
//
// Proof (see PR for the mutation report): reverting `validate_no_case_collisions`
// to only inspect `produces:` again turns this red — `run(...)` then succeeds
// instead of returning `Err(ManifestValidation)`.
//
// Representable on any filesystem; the gate is a static check over declared
// strings and never touches disk, so unlike the read-time tests above this one
// does not need — and does not get — a case-sensitivity guard.
#[test]
fn test_depends_on_case_collision_refused_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    depends_on: [build/DATA.csv, build/data.csv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("collision") && msg.contains("depends_on:"),
        "expected a depends_on: case-collision refusal naming the manifest key, \
             got: {msg}"
    );
    assert!(
        matches!(engine.calls.borrow().as_slice(), [MockCall::Preflight]),
        "a refused manifest must not execute any step: {:?}",
        engine.calls.borrow()
    );
}

// The other half of regression 2's fix: even with the gate above, a
// `declared_case` entry holding more than one raw spelling must never be resolved
// by picking one — that IS the exact ambiguity the gate exists to abolish, and
// "the gate already checked it" must not be the only thing standing between an
// ambiguous declaration and a silent, iteration-order-dependent choice. The gate
// refuses this shape before a real `run()` ever reaches `produced_artifact_hash`,
// so this bypasses `run()` and the gate entirely, hand-injecting the ambiguous
// graph state the gate exists to prevent, to prove the read-time refusal holds
// on its own rather than depending on the gate never having a gap.
#[test]
fn test_ambiguous_declared_case_forces_staleness_not_iteration_order_pick() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    depends_on: [build/data.csv]\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);
    fs::create_dir_all(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/DATA.csv"), "from DATA.csv\n").unwrap();
    fs::write(dir.path().join("build/data.csv"), "from data.csv\n").unwrap();

    if fs::read_dir(dir.path().join("build")).unwrap().count() < 2 {
        eprintln!(
            "skipping test_ambiguous_declared_case_forces_staleness_not_iteration_order_pick: \
                 {} does not distinguish case, so a genuine collision cannot be constructed here",
            dir.path().display()
        );
        return;
    }

    let manifest = crate::manifest::Manifest::load(dir.path()).unwrap();
    let mut asset_graph = AssetGraph::build(&manifest, dir.path());
    asset_graph
        .steps
        .get_mut("s1")
        .unwrap()
        .declared_case
        .get_mut("build/data.csv")
        .unwrap()
        .insert("build/DATA.csv".to_string());

    let step = manifest
        .top_level_steps()
        .iter()
        .find(|s| s.name == "s1")
        .unwrap();
    let all_produced = all_produced_assets(&asset_graph);
    let result = produced_artifact_hash(
        step,
        dir.path(),
        &asset_graph,
        &all_produced,
        Unreadable::for_step(step),
    );
    assert_eq!(
        result, None,
        "an ambiguous declared_case entry (2+ raw spellings) must never be \
             resolved by picking one — it must force staleness (None), not silently \
             choose build/DATA.csv over build/data.csv by BTreeSet iteration order"
    );
}

// The "(external source)" shape, evidenced 2026-08-12: a
// file a step *reads* (`depends_on:`) that nothing in the manifest produces. No
// step owns marking itself stale for this file via `produces:`, so
// `produced_artifact_hash` has to fold a step's *unproduced* direct reads in too,
// not just what it produces — otherwise this exact shape stays unfixed.
#[test]
fn test_external_unproduced_file_change_forces_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n    depends_on: [external.csv]\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/s1.sql", "SELECT 1;"),
            ("external.csv", "a,b\n1,2\n"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "first run: preflight + 1 sql"
    );

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        1,
        "unchanged external input should stay skipped (preflight only)"
    );

    // Nothing produces external.csv — it is edited directly, the only way an input
    // like this ever changes.
    fs::write(dir.path().join("external.csv"), "a,b\n1,2\n3,4\n").unwrap();

    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();
    assert_eq!(
        engine.calls.borrow().len(),
        2,
        "changed external input must force a re-run: preflight + 1 sql"
    );
}

// Downstream propagation — stale upstream makes dependents stale.
#[test]
fn test_v03_downstream_propagation() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: step-a\n    sql: models/a.sql\n  - name: step-b\n    sql: models/b.sql\n  - name: step-c\n    sql: models/c.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/a.sql", "CREATE TABLE x (id INT);"),
            ("models/b.sql", "CREATE TABLE y AS SELECT * FROM x;"),
            ("models/c.sql", "CREATE TABLE z AS SELECT * FROM y;"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run — all execute.
    run(dir.path(), &engine, &state, false).unwrap();

    // Edit only step-a's SQL.
    fs::write(
        dir.path().join("models/a.sql"),
        "CREATE TABLE x (id INT, name TEXT);",
    )
    .unwrap();

    // Second run — all three should re-run (a is stale, b and c are downstream).
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        3,
        "all 3 steps should re-run due to downstream propagation"
    );
}

// Failed step always re-runs.
#[test]
fn test_v03_failed_step_reruns() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    engine.set_fail_on_call(0, 1, "error");
    let state = MockStateBackend::new();

    // First run — fails.
    let _ = run(dir.path(), &engine, &state, false);

    // Verify state records failure.
    let step_state = state.get_step_state("s1").unwrap().unwrap();
    assert_eq!(step_state.status, StepStatus::Failed);

    // Second run — should re-execute (failed = always stale).
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(sql_calls.len(), 1, "failed step should re-run");
}

/// A failed step's row holds the hash of what failed, whether its attempts ran out or it
/// failed in a way no retry can help.
#[test]
fn a_failed_steps_row_holds_the_hash_of_what_it_ran() {
    let blocked = "COPY orders TO 'out/orders.parquet' (FORMAT parquet);\n";
    for (sql, retryable) in [("SELECT 1;\n", true), (blocked, false)] {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        // `out` is a file, so the folder the COPY needs cannot be made.
        setup_project(
            dir.path(),
            yaml,
            &[("models/s1.sql", sql), ("out", "a file\n")],
        );
        let engine = MockEngine::new();
        if retryable {
            engine.set_failure(1, "error");
        }
        let state = MockStateBackend::new();
        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert_eq!(
            matches!(err, Error::StepFailed { .. }),
            retryable,
            "{err:?}"
        );
        let row = state.get_step_state("s1").unwrap().unwrap();
        assert_eq!(row.status, StepStatus::Failed);
        assert_eq!(
            row.sql_hash,
            crate::state::content_hash(sql.as_bytes()),
            "{sql}"
        );
    }
}

// Command steps always re-run.
#[test]
fn test_v03_command_always_reruns() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: greet\n    command: echo hello\n";
    setup_project(dir.path(), yaml, &[]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run.
    run(dir.path(), &engine, &state, false).unwrap();

    // Second run — command should still execute.
    drop(engine);
    let engine = MockEngine::new();
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    assert_eq!(calls.len(), 1, "command step should always re-run");
}

// --force runs all steps regardless of staleness.
#[test]
fn test_v03_force_runs_all() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run.
    run(dir.path(), &engine, &state, false).unwrap();

    // Second run with --force — should execute even though fresh.
    {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, true).unwrap();

        let calls = engine.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(sql_calls.len(), 1, "--force should run fresh step");
    }

    // Third run without --force — should skip (--force recorded new state).
    {
        let engine = MockEngine::new();
        run(dir.path(), &engine, &state, false).unwrap();

        let calls = engine.calls.borrow();
        let sql_calls: Vec<_> = calls
            .iter()
            .filter(|c| matches!(c, MockCall::Sql { .. }))
            .collect();
        assert_eq!(sql_calls.len(), 0, "after --force, step should be fresh");
    }
}

// First run treats all steps as stale.
#[test]
fn test_v03_first_run_all_stale() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n  - name: s2\n    sql: models/s2.sql\n";
    setup_project(
        dir.path(),
        yaml,
        &[
            ("models/s1.sql", "SELECT 1;"),
            ("models/s2.sql", "SELECT 2;"),
        ],
    );

    let engine = MockEngine::new();
    let state = MockStateBackend::new();

    // First run — no prior state, all should execute.
    run(dir.path(), &engine, &state, false).unwrap();

    let calls = engine.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(sql_calls.len(), 2, "first run should execute all steps");
}

// A block's list and its condition are read when the run reaches the block, so asked
// without running, a block and the steps inside it are undecided, not stale: nothing says
// yet whether they would run. A wait asks on every run.
#[test]
fn a_block_and_its_steps_are_undecided_before_a_run() {
    let dir = tempfile::tempdir().unwrap();
    setup_project(
        dir.path(),
        "name: test\ndb: state.duckdb\nsteps:\n  - name: gate\n    only_if: \"SELECT true\"\n    \
         steps:\n      - name: inner\n        sql: models/inner.sql\n  \
         - name: ready\n    wait:\n      for: { sec: 1 }\n",
        &[("models/inner.sql", "CREATE TABLE t AS SELECT 1 AS n;")],
    );
    let manifest = Manifest::load(dir.path()).unwrap();
    let graph = AssetGraph::build(&manifest, dir.path());
    let would = would_run(&manifest, dir.path(), &graph).unwrap();
    for name in ["gate", "inner"] {
        assert!(
            would.undecided.contains(name),
            "{name}: {:?}",
            would.undecided
        );
        assert!(!would.stale.contains(name), "{name}: {:?}", would.stale);
    }
    assert!(would.stale.contains("ready"), "{:?}", would.stale);
    assert!(!would.undecided.contains("ready"), "{:?}", would.undecided);
}
