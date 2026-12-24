//! The DuckDB versions a run accepts.

use super::*;

// ---- Local-Remote Parity Tests ----

// Version mismatch blocks execution before any step runs.
#[test]
fn test_lrp_version_mismatch_blocks_execution() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "name: test\nengine_version: '>=2.1'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    // 2.0.0 is inside arc's range, so only the manifest's >=2.1 can refuse it.
    engine.set_version(Some(semver::Version::new(2, 0, 0)));
    let state = MockStateBackend::new();

    let result = run(dir.path(), &engine, &state, false);
    assert!(result.is_err(), "should fail due to version mismatch");

    // Verify no steps executed — only preflight was called.
    let calls = engine.calls.borrow();
    assert_eq!(calls.len(), 1, "only preflight should be called");
    assert!(matches!(calls[0], MockCall::Preflight));
}

// Version mismatch error contains both required and found versions.
#[test]
fn test_lrp_error_contains_both_versions() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "name: test\nengine_version: '>=2.1'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    engine.set_version(Some(semver::Version::new(2, 0, 0)));
    let state = MockStateBackend::new();

    let err = run(dir.path(), &engine, &state, false).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(">=2.1"),
        "error should contain constraint: {msg}"
    );
    assert!(
        msg.contains("2.0.0"),
        "error should contain detected version: {msg}"
    );
}

// No engine_version still meets arc's own range: an engine outside it is refused
// before any step runs, on either side of the range.
#[test]
fn test_lrp_no_version_constraint_still_meets_the_supported_range() {
    for (major, minor, patch) in [(3, 0, 0), (1, 5, 6)] {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
        setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

        let engine = MockEngine::new();
        engine.set_version(Some(semver::Version::new(major, minor, patch)));
        let state = MockStateBackend::new();

        let err = run(dir.path(), &engine, &state, false).unwrap_err();
        assert!(
            matches!(
                err,
                Error::UntestedEngine { .. } | Error::EngineTooOld { .. }
            ),
            "{major}.{minor}.{patch}: expected a refusal by arc's range, got {err:?}"
        );
        let calls = engine.calls.borrow();
        assert_eq!(calls.len(), 1, "only preflight should be called");
        assert!(matches!(calls[0], MockCall::Preflight));
    }
}

// In range with no constraint runs the step.
#[test]
fn test_lrp_no_version_constraint_in_range_runs() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "name: test\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    engine.set_version(Some(semver::Version::new(2, 0, 0)));
    let state = MockStateBackend::new();

    run(dir.path(), &engine, &state, false).unwrap();
    let calls = engine.calls.borrow();
    assert!(calls.iter().any(|c| matches!(c, MockCall::Sql { .. })));
}

fn v(s: &str) -> semver::Version {
    semver::Version::parse(s).unwrap()
}

// The range's two ends, with no manifest constraint and no override. Below the oldest
// release the refusal is the one that names it; above the range, and for a pre-release
// of the oldest release, it is the untested one.
#[test]
fn test_check_engine_version_range_bounds() {
    for ok in ["2.0.0", "2.0.1", "2.99.99"] {
        assert!(
            check_engine_version(Some(&v(ok)), None, false)
                .unwrap()
                .is_empty(),
            "{ok} is in range and must pass without a warning"
        );
    }
    for older in ["1.5.6", "1.99.99", "1.2.0"] {
        let err = check_engine_version(Some(&v(older)), None, false).unwrap_err();
        assert!(
            matches!(&err, Error::EngineTooOld { found, oldest, .. }
                if found == older && *oldest == OLDEST_ENGINE),
            "{older}: expected EngineTooOld, got {err:?}"
        );
    }
    for refused in ["3.0.0", "3.1.0", "2.0.0-dev1"] {
        let err = check_engine_version(Some(&v(refused)), None, false).unwrap_err();
        assert!(
            matches!(err, Error::UntestedEngine { .. }),
            "{refused}: expected UntestedEngine, got {err:?}"
        );
    }
}

// The two constants say the same thing: the range starts at the oldest release, and the
// last release before it is outside.
#[test]
fn test_supported_range_starts_at_the_oldest_engine() {
    let range = semver::VersionReq::parse(SUPPORTED_ENGINE_RANGE).unwrap();
    assert!(range.matches(&v(OLDEST_ENGINE)), "{SUPPORTED_ENGINE_RANGE}");
    assert!(!range.matches(&v("1.99.99")), "{SUPPORTED_ENGINE_RANGE}");
    assert_eq!(OLDEST_ENGINE, "2.0.0");
}

// The override lifts arc's range above the oldest release and never below it: a
// database the 2.0 library arc links creates cannot be opened by a 1.x command line, so
// a 1.x engine is refused with the override set, and the refusal names the way out.
#[test]
fn test_check_engine_version_override_does_not_reach_an_older_engine() {
    for older in ["1.5.6", "1.2.0", "1.1.3"] {
        let err = check_engine_version(Some(&v(older)), None, true).unwrap_err();
        assert!(
            matches!(&err, Error::EngineTooOld { found, .. } if found == older),
            "{older}: expected EngineTooOld, got {err:?}"
        );
        assert!(err.to_string().contains("0.2.1"), "{err}");
    }

    for not_older in ["3.0.0", "2.0.0-dev1"] {
        let warnings = check_engine_version(Some(&v(not_older)), None, true).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(not_older), "{warnings:?}");
    }
}

// A manifest's constraint that starts below the oldest release still loads and still
// narrows; on an engine older than the oldest release, arc's own range refuses.
#[test]
fn test_check_engine_version_manifest_below_the_oldest_does_not_widen() {
    let err = check_engine_version(Some(&v("1.5.6")), Some(">=1.0"), false).unwrap_err();
    assert!(matches!(err, Error::EngineTooOld { .. }), "got {err:?}");
    assert!(
        check_engine_version(Some(&v("2.0.0")), Some(">=1.0"), false)
            .unwrap()
            .is_empty()
    );
}

// A development build is untested: semver matches a pre-release only against a
// comparator on the same major.minor.patch. The override runs it, with a warning.
#[test]
fn test_check_engine_version_pre_release_is_untested() {
    let dev = v("2.1.0-dev123");
    let err = check_engine_version(Some(&dev), None, false).unwrap_err();
    assert!(matches!(err, Error::UntestedEngine { .. }), "got {err:?}");
    let warnings = check_engine_version(Some(&dev), None, true).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("2.1.0-dev123"), "{warnings:?}");
}

// The manifest's constraint is checked before arc's range and the override never
// lifts it: the error is the author's, not the one the override would clear.
#[test]
fn test_check_engine_version_manifest_constraint_survives_the_override() {
    for allow in [false, true] {
        let err = check_engine_version(Some(&v("2.0.0")), Some(">=2.1"), allow).unwrap_err();
        assert!(
            matches!(&err, Error::VersionMismatch { required, found }
                if required == ">=2.1" && found == "2.0.0"),
            "allow={allow}: got {err:?}"
        );
    }
    let err = check_engine_version(Some(&v("3.0.0")), Some("<3"), true).unwrap_err();
    assert!(matches!(err, Error::VersionMismatch { .. }), "got {err:?}");
}

// An unreadable version proceeds with a warning that names arc's range as well as
// the manifest's constraint, since both went unchecked.
#[test]
fn test_check_engine_version_unparseable_warns_naming_both_constraints() {
    let warnings = check_engine_version(None, Some(">=1.5"), false).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(">=1.5"), "{warnings:?}");
    assert!(warnings[0].contains(SUPPORTED_ENGINE_RANGE), "{warnings:?}");

    let warnings = check_engine_version(None, None, false).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(SUPPORTED_ENGINE_RANGE), "{warnings:?}");
}

// Version that satisfies constraint passes.
#[test]
fn test_lrp_version_satisfies_constraint() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "name: test\nengine_version: '>=2.0'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    engine.set_version(Some(semver::Version::new(2, 0, 2)));
    let state = MockStateBackend::new();

    // Should succeed — 2.0.2 >= 2.0.
    run(dir.path(), &engine, &state, false).unwrap();
}

// Unparseable version warns but pipeline continues.
#[test]
fn test_lrp_unparseable_version_warns_continues() {
    let dir = tempfile::tempdir().unwrap();
    let yaml =
        "name: test\nengine_version: '>=1.5'\nsteps:\n  - name: s1\n    sql: models/s1.sql\n";
    setup_project(dir.path(), yaml, &[("models/s1.sql", "SELECT 1;")]);

    let engine = MockEngine::new();
    // Set version to None (simulating unparseable output).
    engine.set_version(None);
    let state = MockStateBackend::new();

    // Should succeed — unparseable version skips check.
    run(dir.path(), &engine, &state, false).unwrap();

    // Verify step actually executed.
    let calls = engine.calls.borrow();
    let sql_calls: Vec<_> = calls
        .iter()
        .filter(|c| matches!(c, MockCall::Sql { .. }))
        .collect();
    assert_eq!(
        sql_calls.len(),
        1,
        "step should execute despite unparseable version"
    );
}
