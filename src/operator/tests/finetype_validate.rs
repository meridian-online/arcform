//! `finetype_validate`: drift, its samples and finding the extension.

use super::*;

// ── finetype_validate ───────────────────────────────────────────────────

#[test]
fn finetype_validate_is_in_catalog_and_versioned() {
    assert!(resolve("finetype_validate").is_ok());
    assert!(resolve("finetype_validate@1").is_ok());
    assert!(resolve("finetype_validate@^1.0").is_ok());
    assert!(resolve("finetype_validate@2").is_err()); // version not satisfied
}

#[test]
fn finetype_validate_declares_reads_and_no_produces() {
    // Gate: reads [parquet, schema] (parquet first → downstream of its producer),
    // produces nothing (check-only leaves the terminal Parquet byte-identical).
    let with: Value =
        serde_yaml::from_str("parquet: build/edgar_gleif.parquet\nschema: schema.finetype.json")
            .unwrap();
    let a = assets_for("finetype_validate", Some(&with)).unwrap();
    assert_eq!(
        a.reads,
        vec![
            "build/edgar_gleif.parquet".to_string(),
            "schema.finetype.json".to_string(),
        ]
    );
    assert!(a.produces.is_empty());
}

#[test]
fn finetype_validate_rejects_bad_config() {
    // missing required `schema`
    let no_schema: Value = serde_yaml::from_str("parquet: p.parquet").unwrap();
    assert!(assets_for("finetype_validate", Some(&no_schema)).is_err());
    // missing required `parquet`
    let no_parquet: Value = serde_yaml::from_str("schema: s.json").unwrap();
    assert!(assets_for("finetype_validate", Some(&no_parquet)).is_err());
    // unknown field rejected (deny_unknown_fields)
    let bogus: Value = serde_yaml::from_str("parquet: p\nschema: s\nbogus: 1").unwrap();
    assert!(assets_for("finetype_validate", Some(&bogus)).is_err());
}

/// A drift contract that was deleted or never written must fail the gate before
/// DuckDB opens or the extension loads. The refusal is non-retryable (a missing file
/// will still be missing on the next attempt) and names the path it looked at. No
/// finetype extension is needed: the schema is checked before the extension is resolved.
#[test]
fn finetype_validate_fails_when_its_schema_file_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("a_directory.json")).unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(dir.path(), &env);
    let op = resolve("finetype_validate").unwrap();

    for schema in ["schema.finetype.json", "a_directory.json"] {
        let with: Value =
            serde_yaml::from_str(&format!("parquet: build/data.parquet\nschema: {schema}"))
                .unwrap();
        match op.run(&with, &ctx) {
            Err(Error::StepExecution { step, source }) => {
                assert_eq!(step, "finetype_validate");
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
                let msg = source.to_string();
                let expected = dir.path().join(schema).display().to_string();
                assert!(msg.contains(&expected), "must name {expected}; got:\n{msg}");
                assert!(
                    msg.contains(&dir.path().display().to_string()),
                    "must name the Protocol folder; got:\n{msg}"
                );
            }
            other => panic!(
                "{schema}: expected a non-retryable StepExecution, got {:?}",
                other.map(|_| ())
            ),
        }
    }
}

/// The finetype DuckDB extension the in-engine gate LOADs, or `None` to skip.
///
/// `ci.yml` stages the extension pinned by `FINETYPE_EXT_VERSION`, release.yml the
/// community build, and both set `ARCFORM_REQUIRE_FINETYPE_EXT=1`. With that set a missing extension PANICS
/// instead of skipping: a staging step that is deleted, renamed or silently starts
/// resolving nothing would otherwise turn every test below back into a skip, and a
/// skip reads as `ok` to everything except a human counting the test summary.
fn finetype_ext_or_skip() -> Option<String> {
    match std::env::var("FINETYPE_DUCKDB_EXT") {
        Ok(p) if std::path::Path::new(&p).exists() => Some(p),
        found => {
            assert!(
                std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
                "ARCFORM_REQUIRE_FINETYPE_EXT is set, so this run promised a staged \
                     finetype extension, but FINETYPE_DUCKDB_EXT is {found:?} — the \
                     staging step is gone or points at nothing"
            );
            eprintln!("skipping finetype_validate: FINETYPE_DUCKDB_EXT unset or missing");
            None
        }
    }
}

/// Write a Parquet from a `SELECT` and return its path — the gate reads Parquet via
/// `read_parquet`, so the fixtures are materialised by DuckDB itself.
fn write_parquet(dir: &Path, name: &str, select: &str) -> PathBuf {
    let path = dir.join(name);
    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "COPY ({select}) TO '{}' (FORMAT parquet);",
        sql_lit(&path.display().to_string())
    ))
    .unwrap();
    path
}

/// Run `finetype_validate` over `parquet` against `schema`, returning the stderr the
/// runner surfaces (`StepFailed.stderr`, which is what `Error`'s Display prints) or
/// the `StepOutput` of a clean run.
fn run_validate(
    dir: &Path,
    ext: &str,
    parquet: &str,
    schema: &str,
) -> std::result::Result<StepOutput, String> {
    let env = HashMap::new();
    let ctx = test_ctx(dir, &env);
    let op = resolve("finetype_validate").unwrap();
    let with: Value = serde_yaml::from_str(&format!(
        "parquet: {parquet}\nschema: {schema}\nextension: {ext}"
    ))
    .unwrap();
    match op.run(&with, &ctx) {
        Ok(out) => Ok(out),
        Err(Error::StepFailed { stderr, .. }) => Err(stderr),
        other => panic!("expected Ok or StepFailed, got {:?}", other.map(|_| ())),
    }
}

/// A minimal Parquet + a JSON Schema it satisfies, then a schema it violates — the
/// two halves of the in-engine gate. Needs the built finetype DuckDB extension: the
/// verify harness exports `FINETYPE_DUCKDB_EXT` to point at it; if it is unset or
/// absent (e.g. CI without the extension) the test SKIPS rather than false-fails.
#[test]
fn finetype_validate_passes_clean_and_fails_on_drift() {
    let Some(ext) = finetype_ext_or_skip() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    // Build a tiny Parquet with one column `code` holding two 2-letter values — the
    // gate reads Parquet via `read_parquet`, so materialise it with DuckDB itself.
    let parquet = dir.path().join("data.parquet");
    {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT 'US' AS code UNION ALL SELECT 'GB') TO '{}' (FORMAT parquet);",
            sql_lit(&parquet.display().to_string())
        ))
        .unwrap();
    }
    // PASS schema: a closed enum containing BOTH values — 0 rejects.
    std::fs::write(
        dir.path().join("pass.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"code":{"type":"string","minLength":2,"maxLength":2,"enum":["US","GB"]}}}"#,
    )
    .unwrap();
    // DRIFT schema: a closed enum that does NOT contain "GB" — the second row
    // violates it, so finetype_validate reports a reject and the gate must fail closed.
    std::fs::write(
        dir.path().join("drift.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"code":{"type":"string","enum":["US"]}}}"#,
    )
    .unwrap();

    // Wire the extension through the per-step `extension:` config field — the same
    // resolution path the env var feeds, without mutating process-global env.
    let ext_yaml = format!("\nextension: {}", ext);
    let env = HashMap::new();
    let ctx = test_ctx(dir.path(), &env);
    let op = resolve("finetype_validate").unwrap();

    let pass_with: Value = serde_yaml::from_str(&format!(
        "parquet: data.parquet\nschema: pass.json{ext_yaml}"
    ))
    .unwrap();
    match op.run(&pass_with, &ctx) {
        Ok(_) => {} // clean → gate passes
        other => panic!("clean validate should pass, got {:?}", other.map(|_| ())),
    }

    let drift_with: Value = serde_yaml::from_str(&format!(
        "parquet: data.parquet\nschema: drift.json{ext_yaml}"
    ))
    .unwrap();
    match op.run(&drift_with, &ctx) {
        // Fail-closed: a row violates the contract → rejects > 0 → StepFailed.
        Err(Error::StepFailed { .. }) => {}
        other => panic!("drift must fail the gate, got {:?}", other.map(|_| ())),
    }
}

/// A real refusal, end to end, asserted on the stderr the runner surfaces — not on
/// what a formatting function returns.
///
/// The fixture has TWO columns and only one of them drifts, so the assertions pin
/// WHICH column is named and WHICH value is quoted, rather than that some name and
/// some value are present. A sample drawn from the wrong column reddens this on both
/// halves: the drifted value goes missing and the clean column's value appears.
///
/// It runs the accepting schema FIRST and requires it to pass. Without that pairing
/// the whole test is satisfied by a validator that refuses every run for the wrong
/// reason.
#[test]
fn finetype_validate_drift_names_the_column_the_clause_and_the_value() {
    let Some(ext) = finetype_ext_or_skip() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_parquet(
        dir.path(),
        "data.parquet",
        "SELECT * FROM (VALUES \
               ('ISSUED', 'Acme Holdings'), \
               ('ISSUED', 'Beta Trading'), \
               ('PENDING_ARCHIVAL', 'Globex Systems')) t(reg_status, legal_name)",
    );
    // Accepting contract: the enum lists both statuses, the name is unconstrained
    // beyond a length floor. Zero rejects.
    std::fs::write(
        dir.path().join("pass.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "reg_status":{"type":"string","enum":["ISSUED","PENDING_ARCHIVAL"]},
                 "legal_name":{"type":"string","minLength":1}}}"#,
    )
    .unwrap();
    // The same contract with ONE value dropped from the enum — the shape of the
    // real drift: a live upstream status the committed enum never listed.
    std::fs::write(
        dir.path().join("drift.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "reg_status":{"type":"string","enum":["ISSUED"]},
                 "legal_name":{"type":"string","minLength":1}}}"#,
    )
    .unwrap();

    // The pairing: the accepting run must pass, and pass SILENTLY — no new
    // output on the happy path, same empty StepOutput as before. Without it a
    // validator that refuses every run satisfies everything below.
    let clean = run_validate(dir.path(), &ext, "data.parquet", "pass.json")
        .expect("the accepting contract must pass");
    // Two assertions, not one conjunction: `&&` folded to `||` is a real mutation
    // of this line, and it leaves an assertion that passes when either half holds.
    assert!(
        clean.stderr.is_empty(),
        "a passing validate run writes no stderr, got {clean:?}"
    );
    assert!(
        clean.stdout.is_none(),
        "a passing validate run writes no stdout, got {clean:?}"
    );

    let stderr = run_validate(dir.path(), &ext, "data.parquet", "drift.json")
        .expect_err("the drifted contract must refuse");

    assert!(
        stderr.contains("reg_status"),
        "the refusal must name the drifted column; got:\n{stderr}"
    );
    assert!(
        stderr.contains("PENDING_ARCHIVAL"),
        "the refusal must quote the offending value; got:\n{stderr}"
    );
    assert!(
        stderr.contains("[enum]"),
        "the refusal must name the clause the value failed; got:\n{stderr}"
    );
    // Value, the rows carrying it, and the clause as ONE rendered unit — three
    // separate `contains` would be satisfied by three facts about three
    // different columns.
    assert!(
        stderr.contains("'PENDING_ARCHIVAL' ×1 [enum]"),
        "the value, its row count and its clause belong together; got:\n{stderr}"
    );
    assert!(
        stderr.contains("1/3 row(s) reject"),
        "the refusal must retain the rejecting-row count; got:\n{stderr}"
    );
    assert!(
        stderr.contains("1 of 1 distinct"),
        "the refusal must say how many distinct offenders it found; got:\n{stderr}"
    );
    // Nothing was cut here, so nothing may claim it was — the truncation notice
    // has to track the truncation rather than always print.
    assert!(
        !stderr.contains("list cut"),
        "a complete list must not be announced as cut; got:\n{stderr}"
    );
    // The clean column and its values are the control. A sample that draws from
    // the wrong column, or a message that names every column rather than the
    // offenders, trips one of these.
    assert!(
        !stderr.contains("legal_name"),
        "the refusal must not name a column that did not drift; got:\n{stderr}"
    );
    assert!(
        !stderr.contains("Globex"),
        "the refusal must not quote a value from a column that did not drift; \
             got:\n{stderr}"
    );
}

/// A column where EVERY row rejects prints a bounded list and says so.
///
/// Twelve distinct values all violate `maxLength: 2`. The refusal must show the
/// five the bound allows, name the total it cut from, and leave the other seven
/// out — an unbounded sample would put the whole column into a step error.
#[test]
fn finetype_validate_drift_sample_is_bounded_and_says_it_was_cut() {
    let Some(ext) = finetype_ext_or_skip() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_parquet(
        dir.path(),
        "wide.parquet",
        "SELECT 'v' || lpad(i::VARCHAR, 2, '0') AS token FROM range(1, 13) t(i)",
    );
    std::fs::write(
        dir.path().join("short.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema",
                "properties":{"token":{"type":"string","maxLength":2}}}"#,
    )
    .unwrap();

    let stderr = run_validate(dir.path(), &ext, "wide.parquet", "short.json")
        .expect_err("every row violates maxLength, so the gate must refuse");

    let shown = (1..=12)
        .filter(|i| stderr.contains(&format!("'v{i:02}'")))
        .count();
    assert_eq!(
        shown, DRIFT_SAMPLE_LIMIT,
        "the sample is bounded at {DRIFT_SAMPLE_LIMIT} distinct values, {shown} \
             appeared; got:\n{stderr}"
    );
    assert!(
        stderr.contains("5 of 12 distinct"),
        "the reader must be told how many of the total were shown; got:\n{stderr}"
    );
    assert!(
        stderr.contains("list cut at the 5 shown"),
        "the reader must be told the list was cut; got:\n{stderr}"
    );
    assert!(
        stderr.contains("'v01' ×1 [max_length]"),
        "each sampled value carries its own row count and clause; got:\n{stderr}"
    );
    assert!(
        stderr.contains("[max_length]"),
        "the refusal must name the clause; got:\n{stderr}"
    );
    assert!(
        stderr.contains("12/12 row(s) reject"),
        "the rejecting-row count is retained alongside the bounded sample; \
             got:\n{stderr}"
    );
}

/// The other bound: how WIDE one value may print. A cell can hold a document, and
/// five of those would be the same defect as printing the whole column.
///
/// Two offending values, one exactly `DRIFT_VALUE_WIDTH` characters and one well
/// over it. The first must print whole and the second must not, which is what
/// separates "elide past the width" from "always elide" and from "never elide" —
/// the three ways the comparison can be written.
#[test]
fn finetype_validate_elides_a_value_wider_than_the_display_bound() {
    let Some(ext) = finetype_ext_or_skip() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let exact = "a".repeat(DRIFT_VALUE_WIDTH);
    // Past BOTH bounds: the sampled-value width and the width of finetype_validate's own
    // message, which quotes the same cell back inside a sentence.
    let over = "b".repeat(DRIFT_VALUE_WIDTH + DRIFT_MESSAGE_WIDTH);
    write_parquet(
        dir.path(),
        "wide.parquet",
        &format!(
            "SELECT * FROM (VALUES (repeat('a', {})), (repeat('b', {}))) t(blob)",
            DRIFT_VALUE_WIDTH,
            DRIFT_VALUE_WIDTH + DRIFT_MESSAGE_WIDTH
        ),
    );
    std::fs::write(
        dir.path().join("short.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema",
                "properties":{"blob":{"type":"string","maxLength":2}}}"#,
    )
    .unwrap();

    let stderr = run_validate(dir.path(), &ext, "wide.parquet", "short.json")
        .expect_err("both values violate maxLength, so the gate must refuse");

    // At the width: printed whole, closing quote straight after the last
    // character. "Always elide" puts an ellipsis there instead.
    assert!(
        stderr.contains(&format!("'{exact}' ")),
        "a value exactly at the display bound prints whole; got:\n{stderr}"
    );
    // Past the width: the head, marked as cut, and the tail nowhere.
    assert!(
        stderr.contains(&format!("'{}…'", "b".repeat(DRIFT_VALUE_WIDTH))),
        "a value past the display bound is cut to the bound and marked; \
             got:\n{stderr}"
    );
    assert!(
        !stderr.contains(&over),
        "the whole over-wide value must not reach the message; got:\n{stderr}"
    );

    // Single over-wide row: guarantees the validator's own sample message quotes `over`
    // (independent of which row `any_value` picks) and is cut at `DRIFT_MESSAGE_WIDTH`.
    write_parquet(
        dir.path(),
        "single_over.parquet",
        &format!(
            "SELECT repeat('b', {}) AS blob",
            DRIFT_VALUE_WIDTH + DRIFT_MESSAGE_WIDTH
        ),
    );
    let single_stderr = run_validate(dir.path(), &ext, "single_over.parquet", "short.json")
        .expect_err("over-wide row violates maxLength, so the gate must refuse");
    assert!(
        single_stderr.contains(&format!("\"{}…", "b".repeat(DRIFT_MESSAGE_WIDTH - 1))),
        "the validator's own message is cut at its bound; got:\n{single_stderr}"
    );
    assert!(
        !single_stderr.contains(&over),
        "the whole over-wide value must not reach the message; got:\n{single_stderr}"
    );
}

/// `finetype_validate@1` honours JSON Schema `integer`/`number` types and numeric bounds,
/// passing clean typed Parquet files and sampling out-of-range values with `[minimum]`.
#[test]
fn finetype_validate_enforces_numeric_json_schema_types_and_samples_offenders() {
    let Some(ext) = finetype_ext_or_skip() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_parquet(
        dir.path(),
        "clean.parquet",
        "SELECT * FROM (VALUES (1::BIGINT, 12.5::DOUBLE), (2::BIGINT, 0.0::DOUBLE)) t(vendor_id, fare)",
    );
    write_parquet(
        dir.path(),
        "drifted.parquet",
        "SELECT * FROM (VALUES (1::BIGINT, 12.5::DOUBLE), (2::BIGINT, -5.0::DOUBLE)) t(vendor_id, fare)",
    );
    std::fs::write(
        dir.path().join("numeric.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "vendor_id":{"type":"integer","minimum":1,"maximum":6},
                 "fare":{"type":"number","minimum":0}}}"#,
    )
    .unwrap();

    let clean = run_validate(dir.path(), &ext, "clean.parquet", "numeric.json")
        .expect("clean numeric Parquet must pass integer/number schema");
    assert!(clean.stderr.is_empty());

    let stderr = run_validate(dir.path(), &ext, "drifted.parquet", "numeric.json")
        .expect_err("negative fare must fail minimum: 0");
    assert!(stderr.contains("fare"), "must name fare; got:\n{stderr}");
    assert!(
        stderr.contains("'-5.0' ×1 [minimum]"),
        "must sample the negative value with [minimum]; got:\n{stderr}"
    );
    assert!(
        !stderr.contains("vendor_id"),
        "clean integer column must not appear as drifted; got:\n{stderr}"
    );
}

/// `finetype_validate@1` drift sampling works on both `Hybrid` (numeric +
/// check-digit label, combining `[minimum]` and `[checksum]`) and `Fallback`
/// (string + check-digit label, `[checksum]`) columns.
#[test]
fn finetype_validate_samples_offenders_for_fallback_and_hybrid_checksum_columns() {
    let Some(ext) = finetype_ext_or_skip() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_parquet(
        dir.path(),
        "clean.parquet",
        "SELECT * FROM (VALUES (9780306406157::BIGINT, '0306406152')) t(ean13, isbn10)",
    );
    write_parquet(
        dir.path(),
        "drifted.parquet",
        "SELECT * FROM (VALUES \
               (9780306406157::BIGINT, '0306406152'), \
               (9780306406158::BIGINT, '0306406153'), \
               (0::BIGINT, '0306406152')) t(ean13, isbn10)",
    );
    std::fs::write(
        dir.path().join("isbn.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{
                 "ean13":{"type":"integer","minimum":1,"x-finetype-label":"identity.commerce.isbn"},
                 "isbn10":{"type":"string","pattern":"^[0-9]{9}[0-9X]$","x-finetype-label":"identity.commerce.isbn"}}}"#,
    )
    .unwrap();

    let clean = run_validate(dir.path(), &ext, "clean.parquet", "isbn.json")
        .expect("valid ISBN-13 and ISBN-10 must pass");
    assert!(clean.stderr.is_empty());

    let stderr = run_validate(dir.path(), &ext, "drifted.parquet", "isbn.json")
        .expect_err("bad check digits and below-minimum value must refuse");
    assert!(
        stderr.contains("'9780306406158' ×1 [checksum]"),
        "hybrid column must sample bad check digit with [checksum]; got:\n{stderr}"
    );
    assert!(
        stderr.contains("'0' ×1 [minimum]"),
        "hybrid column must sample below-minimum value with [minimum]; got:\n{stderr}"
    );
    assert!(
        stderr.contains("'0306406153' ×1 [checksum]"),
        "fallback string column must sample bad check digit with [checksum]; got:\n{stderr}"
    );
    assert!(
        !stderr.contains("offending values unavailable"),
        "sampling queries must succeed; got:\n{stderr}"
    );
}

/// Counting rejects while the offending-value query finds none is a
/// disagreement, and the message says so rather than printing an empty list
/// that reads like "no values".
///
/// Asserted directly on `render` because the operator cannot be driven into that
/// state through DuckDB; the claim that the refusal reaches the operator's caller
/// at all is carried by the end-to-end tests above, not by this one.
#[test]
fn drift_sample_renders_an_empty_re_query_as_a_disagreement() {
    let empty = DriftSample {
        values: vec![],
        distinct_total: 0,
        limit: DRIFT_SAMPLE_LIMIT,
    };
    assert!(
        empty.render().contains("none re-derived"),
        "an empty sample names itself as a disagreement; got {}",
        empty.render()
    );
    let found = DriftSample {
        values: vec![("X".to_string(), "enum".to_string(), 2)],
        distinct_total: 1,
        limit: DRIFT_SAMPLE_LIMIT,
    };
    assert!(
        !found.render().contains("none re-derived"),
        "a sample that found values must not report a disagreement; got {}",
        found.render()
    );
    assert!(
        found.render().contains("'X' ×2 [enum]"),
        "got {}",
        found.render()
    );
}

#[test]
fn resolve_finetype_ext_precedence_relative_join_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let rel = "ext/finetype.duckdb_extension";
    let ext_file = dir.path().join(rel);
    std::fs::create_dir_all(ext_file.parent().unwrap()).unwrap();
    std::fs::write(&ext_file, b"stub").unwrap();

    let env_dir = tempfile::tempdir().unwrap();
    let env_file = env_dir.path().join("finetype.duckdb_extension");
    std::fs::write(&env_file, b"stub").unwrap();

    // Neither configured (nor blank values): falls back to DuckDB's community extension.
    assert_eq!(
        resolve_finetype_ext_from(None, Some(dir.path()), None).unwrap(),
        FinetypeExtension::Community
    );
    assert_eq!(
        resolve_finetype_ext_from(Some("  "), Some(dir.path()), Some("")).unwrap(),
        FinetypeExtension::Community
    );

    // Relative `extension:` joins against the Protocol folder, not the process CWD.
    assert_eq!(
        resolve_finetype_ext_from(Some(rel), Some(dir.path()), None).unwrap(),
        FinetypeExtension::File(ext_file.clone())
    );

    // `extension:` wins over `FINETYPE_DUCKDB_EXT`, even if the env var points elsewhere.
    assert_eq!(
        resolve_finetype_ext_from(
            Some(rel),
            Some(dir.path()),
            Some("/nonexistent/finetype.duckdb_extension"),
        )
        .unwrap(),
        FinetypeExtension::File(ext_file.clone())
    );

    // Absolute `extension:` works without duplicating the Protocol folder.
    assert_eq!(
        resolve_finetype_ext_from(Some(ext_file.to_str().unwrap()), Some(dir.path()), None)
            .unwrap(),
        FinetypeExtension::File(ext_file.clone())
    );

    // `FINETYPE_DUCKDB_EXT` is used when `extension:` is omitted.
    assert_eq!(
        resolve_finetype_ext_from(None, Some(dir.path()), Some(env_file.to_str().unwrap()))
            .unwrap(),
        FinetypeExtension::File(env_file)
    );

    // Missing relative `extension:` fails closed, naming the resolved path, the
    // Protocol folder, and what to do instead.
    let (kind, msg) =
        resolve_finetype_ext_from(Some("ext/missing.duckdb_extension"), Some(dir.path()), None)
            .unwrap_err();
    assert_eq!(kind, std::io::ErrorKind::NotFound);
    assert!(
        msg.contains(
            &dir.path()
                .join("ext/missing.duckdb_extension")
                .display()
                .to_string()
        ),
        "missing relative extension error must name the resolved path; got:\n{msg}"
    );
    assert!(
        msg.contains(&dir.path().display().to_string()),
        "missing relative extension error must name the Protocol folder; got:\n{msg}"
    );
    assert!(
        msg.contains("FINETYPE_DUCKDB_EXT") && msg.contains("community"),
        "missing relative extension error must say what to do; got:\n{msg}"
    );

    // Missing absolute `extension:` fails closed and says what to do.
    let missing_abs = dir.path().join("no-such.duckdb_extension");
    let (kind, msg) =
        resolve_finetype_ext_from(Some(missing_abs.to_str().unwrap()), Some(dir.path()), None)
            .unwrap_err();
    assert_eq!(kind, std::io::ErrorKind::NotFound);
    assert!(msg.contains(&missing_abs.display().to_string()), "{msg}");
    assert!(
        msg.contains("FINETYPE_DUCKDB_EXT") && msg.contains("community"),
        "{msg}"
    );

    // Missing `FINETYPE_DUCKDB_EXT` fails closed and says what to do.
    let (kind, msg) =
        resolve_finetype_ext_from(None, Some(dir.path()), Some(missing_abs.to_str().unwrap()))
            .unwrap_err();
    assert_eq!(kind, std::io::ErrorKind::NotFound);
    assert!(msg.contains(&missing_abs.display().to_string()), "{msg}");
    assert!(
        msg.contains("FINETYPE_DUCKDB_EXT") && msg.contains("community"),
        "{msg}"
    );

    // Process env var wiring: when FINETYPE_DUCKDB_EXT is set in this process,
    // `resolve_finetype_ext(None, None)` reads it rather than dropping it.
    if let Ok(env_val) = std::env::var("FINETYPE_DUCKDB_EXT")
        && !env_val.trim().is_empty()
        && Path::new(&env_val).exists()
    {
        assert_eq!(
            resolve_finetype_ext(None, None).unwrap(),
            FinetypeExtension::File(PathBuf::from(env_val))
        );
    }
}

#[test]
fn load_finetype_community_failure_says_what_to_do() {
    let bad = tempfile::NamedTempFile::new().unwrap();
    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "SET extension_directory = '{}';",
        sql_lit(&bad.path().display().to_string())
    ))
    .unwrap();
    let err = load_finetype_community(&conn).unwrap_err();
    assert!(
        err.contains("LOAD failed:") && err.contains("INSTALL/LOAD failed:"),
        "error must include both LOAD and INSTALL/LOAD errors; got:\n{err}"
    );
    assert!(
        err.contains("INSTALL finetype FROM community"),
        "error must name the install command; got:\n{err}"
    );
    assert!(
        err.contains("FINETYPE_DUCKDB_EXT"),
        "error must name FINETYPE_DUCKDB_EXT; got:\n{err}"
    );
}

/// A finetype extension already cached from a non-community origin (e.g. a mirror)
/// must still load through `LOAD finetype;` without triggering DuckDB's origin-mismatch
/// refusal from `INSTALL finetype FROM community;`.
#[test]
#[ignore = "reads the community finetype build from DuckDB's cache; release.yml runs it against the live registry"]
fn load_finetype_community_loads_cached_extension_from_other_origin() {
    let probe = crate::scratch_duckdb::open_in_memory().unwrap();
    if probe.execute_batch("LOAD finetype;").is_err() {
        assert!(
            std::env::var_os("ARCFORM_REQUIRE_FINETYPE_EXT").is_none(),
            "ARCFORM_REQUIRE_FINETYPE_EXT is set, so finetype must be cached"
        );
        return;
    }
    let (install_path, version, platform): (String, String, String) = probe
        .query_row(
            "SELECT (SELECT install_path FROM duckdb_extensions() WHERE extension_name = 'finetype'), \
                        version(), \
                        (SELECT platform FROM pragma_platform())",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let ext_src = PathBuf::from(&install_path);
    let info_src = PathBuf::from(format!("{install_path}.info"));
    if !ext_src.exists() || !info_src.exists() {
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let cache_dir = scratch.path().join(&version).join(&platform);
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::copy(&ext_src, cache_dir.join("finetype.duckdb_extension")).unwrap();
    // Rewrite the repository URL in the binary `.info` sidecar with a same-length
    // URL so DuckDB reads a valid `.info` with a non-community origin.
    let mut info_bytes = std::fs::read(&info_src).unwrap();
    let old_url = b"http://community-extensions.duckdb.org";
    let new_url = b"http://other-ext-repository.duckdb.org";
    assert_eq!(old_url.len(), new_url.len());
    let mut replaced = 0usize;
    while let Some(pos) = info_bytes.windows(old_url.len()).position(|w| w == old_url) {
        info_bytes[pos..pos + old_url.len()].copy_from_slice(new_url);
        replaced += 1;
    }
    assert!(replaced > 0, "expected community repository URL in .info");
    std::fs::write(
        cache_dir.join("finetype.duckdb_extension.info"),
        &info_bytes,
    )
    .unwrap();

    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "SET extension_directory = '{}';",
        sql_lit(&scratch.path().display().to_string())
    ))
    .unwrap();
    // Control: raw `INSTALL finetype FROM community` refuses the different origin.
    assert!(
        conn.execute_batch("INSTALL finetype FROM community;")
            .is_err(),
        "control check: DuckDB should refuse INSTALL FROM community on a non-community origin"
    );
    // Our loader tries `LOAD finetype;` first, so the cached extension loads cleanly.
    load_finetype_community(&conn).expect("cached finetype from another origin must load");
}

#[test]
fn finetype_validate_missing_relative_extension_names_protocol_folder() {
    let dir = tempfile::tempdir().unwrap();
    // The schema is checked first, so it must exist for the extension to be reached.
    std::fs::write(dir.path().join("schema.json"), "{}").unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(dir.path(), &env);
    let op = resolve("finetype_validate").unwrap();
    let with: Value = serde_yaml::from_str(
        "parquet: data.parquet\nschema: schema.json\nextension: ext/missing.duckdb_extension",
    )
    .unwrap();
    match op.run(&with, &ctx) {
        Err(Error::StepExecution { source, .. }) => {
            let msg = source.to_string();
            assert!(
                msg.contains(&dir.path().display().to_string()),
                "missing relative extension error must name the Protocol folder; got:\n{msg}"
            );
            assert!(
                msg.contains("ext/missing.duckdb_extension"),
                "missing relative extension error must name the path; got:\n{msg}"
            );
        }
        other => panic!(
            "expected non-retryable StepExecution, got {:?}",
            other.map(|_| ())
        ),
    }
}
