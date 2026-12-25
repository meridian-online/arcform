//! `datapackage_describe`: finetype's version floors, merging overrides and refusing them.

use super::*;

// ── datapackage_describe: native-Rust merge + version gate ──────────────────

#[test]
fn parse_finetype_version_extracts_first_dotted_triple() {
    assert_eq!(parse_finetype_version("finetype 0.6.53"), Some((0, 6, 53)));
    assert_eq!(parse_finetype_version("v12.0.1-rc1"), Some((12, 0, 1)));
}

#[test]
fn parse_finetype_version_none_when_absent() {
    assert_eq!(parse_finetype_version("no version here"), None);
}

#[test]
fn require_exact_finetype_version_matching_does_not_raise() {
    require_exact_finetype_version("0.6.60", "0.6.60").expect("exact match must pass");
}

#[test]
fn require_exact_finetype_version_newer_than_expected_still_refused() {
    // A pin is exact, not a floor — 0.6.61 does not satisfy "expect 0.6.60" even
    // though it would satisfy "min 0.6.60".
    let err = require_exact_finetype_version("0.6.61", "0.6.60")
        .expect_err("a pin is exact, a newer release must still be refused");
    let msg = err.to_string();
    assert!(msg.contains("0.6.61"));
    assert!(msg.contains("0.6.60"));
}

/// The floor is INCLUSIVE ("no older than") — a resolved version EQUAL to
/// MIN_FINETYPE_VERSION must pass, not just anything strictly newer. A `<=`
/// typo in the comparison would refuse exactly this case.
///
/// PURE — no subprocess, no PATH, no tempdir. `require_finetype_at_exact_floor_
/// passes` used to drive this through a REAL spawned `finetype` fake on an
/// isolated PATH; under a heavily loaded machine that spawn was observed to
/// occasionally fail on its own (`StepFailed { code: 1, stderr: "" }`, nothing
/// to do with version comparison), making the test flake for a reason that had
/// nothing to do with what it was pinning. `check_finetype_floor` is the exact
/// same comparison `require_finetype` runs, extracted so this boundary is
/// testable without forking anything.
#[test]
fn check_finetype_floor_at_exact_floor_passes() {
    let got = parse_finetype_version(MIN_FINETYPE_VERSION).unwrap();
    check_finetype_floor(got, MIN_FINETYPE_VERSION)
        .expect("a finetype exactly at the floor must pass, not be refused");
}

#[test]
fn check_finetype_floor_one_patch_below_is_refused() {
    let (major, minor, patch) = parse_finetype_version(MIN_FINETYPE_VERSION).unwrap();
    let below = (major, minor, patch - 1);
    let err = check_finetype_floor(below, MIN_FINETYPE_VERSION)
        .expect_err("one patch below the floor must be refused");
    assert!(err.to_string().contains("older"));
}

/// The nominations floor replaces the general one for a step that declares
/// `nominations:`, so it has to sit at or above it: below, a step with
/// nominations would admit a binary the general floor exists to refuse.
#[test]
fn the_nominations_floor_is_not_below_the_general_floor() {
    assert!(
        parse_finetype_version(MIN_FINETYPE_NOMINATIONS_VERSION).unwrap()
            >= parse_finetype_version(MIN_FINETYPE_VERSION).unwrap()
    );
}

#[test]
fn check_nominations_floor_at_exact_floor_passes() {
    let got = parse_finetype_version(MIN_FINETYPE_NOMINATIONS_VERSION).unwrap();
    check_nominations_floor(got, MIN_FINETYPE_NOMINATIONS_VERSION)
        .expect("the release that carries `--nominations` must pass its own floor");
}

#[test]
fn check_nominations_floor_one_patch_below_is_refused_naming_both_versions() {
    let (major, minor, patch) = parse_finetype_version(MIN_FINETYPE_NOMINATIONS_VERSION).unwrap();
    let below = (major, minor, patch - 1);
    let msg = check_nominations_floor(below, MIN_FINETYPE_NOMINATIONS_VERSION)
        .expect_err("one patch below the nominations release must be refused")
        .to_string();
    assert!(msg.contains(MIN_FINETYPE_NOMINATIONS_VERSION), "{msg}");
    assert!(
        msg.contains(&format!("{major}.{minor}.{}", patch - 1)),
        "{msg}"
    );
    assert!(msg.contains("--nominations"), "{msg}");
}

/// PURE, same rationale as `check_finetype_floor_at_exact_floor_passes` above:
/// `resolve_finetype_version` is the exact parse-or-refuse step `require_finetype`
/// runs on `finetype --version`'s stdout, extracted so the unparseable-output
/// refusal is testable without spawning anything.
#[test]
fn resolve_finetype_version_unparseable_fails_closed() {
    let err = resolve_finetype_version("finetype (unknown build)")
        .expect_err("an unparseable `finetype --version` must stop the run, not default silently");
    assert!(err.to_string().contains("could not parse"));
}

/// A base with two plain columns, `id` and `name`.
fn describe_base() -> serde_json::Value {
    base_descriptor(vec![
        field("id", serde_json::json!({"type": "string"})),
        field("name", serde_json::json!({"type": "string"})),
    ])
}

fn base_descriptor(fields: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "name": "widgets",
        "resources": [{
            "name": "widgets",
            "path": "build/widgets.parquet",
            "schema": { "fields": fields }
        }]
    })
}

#[test]
fn merge_datapackage_package_level_overrides_win() {
    let base = base_descriptor(vec![field("a", serde_json::json!({}))]);
    let overrides = serde_json::json!({ "title": "Widgets — curated" });
    let merged = merge_datapackage(base, &overrides).unwrap();
    assert_eq!(merged["title"], "Widgets — curated");
    // finetype's own package-level key, not mentioned by the override, survives.
    assert_eq!(merged["name"], "widgets");
}

#[test]
fn merge_datapackage_field_override_is_a_shallow_replace_not_a_wipe() {
    let base = base_descriptor(vec![field(
        "cik",
        serde_json::json!({ "type": "integer", "x-finetype-label": "identifier" }),
    )]);
    let overrides = serde_json::json!({
        "fields": { "cik": { "description": "the CIK" } }
    });
    let merged = merge_datapackage(base, &overrides).unwrap();
    let f = &merged["resources"][0]["schema"]["fields"][0];
    assert_eq!(f["description"], "the CIK");
    // Keys the override did not name survive from finetype's half — this is the
    // override-precedence rule's OTHER half: overrides win where declared, and
    // finetype supplies everything the sidecar does not mention.
    assert_eq!(f["type"], "integer");
    assert_eq!(f["x-finetype-label"], "identifier");
}

#[test]
fn merge_datapackage_primary_key_referencing_real_column_passes() {
    let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
    let overrides = serde_json::json!({ "primaryKey": ["id"] });
    let merged = merge_datapackage(base, &overrides).unwrap();
    assert_eq!(merged["resources"][0]["schema"]["primaryKey"][0], "id");
}

#[test]
fn merge_datapackage_primary_key_referencing_missing_column_hard_fails() {
    let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
    let overrides = serde_json::json!({ "primaryKey": ["not_a_real_column"] });
    let err = merge_datapackage(base, &overrides)
        .expect_err("a curated key naming an absent column must be refused, not published");
    let msg = err.to_string();
    assert!(msg.contains("not_a_real_column"));
    assert!(msg.contains("drifted"));
}

#[test]
fn merge_datapackage_foreign_key_referencing_missing_column_hard_fails() {
    let base = base_descriptor(vec![field("lei", serde_json::json!({}))]);
    let overrides = serde_json::json!({
        "foreignKeys": [{ "fields": ["ghost_column"], "reference": { "resource": "gleif", "fields": ["lei"] } }]
    });
    let err = merge_datapackage(base, &overrides)
        .expect_err("a foreignKey naming an absent column must be refused");
    assert!(err.to_string().contains("ghost_column"));
}

#[test]
fn merge_datapackage_refuses_an_entry_naming_no_column() {
    let base = describe_base();
    let overrides = serde_json::json!({"fields": {"renamed": {"constraints": {"maxLength": 4}}}});
    let err = merge_datapackage(base, &overrides).unwrap_err().to_string();
    assert!(
        err.contains("'renamed' names no column of the Parquet"),
        "{err}"
    );
    // The same entry under the column's real name applies.
    let overrides = serde_json::json!({"fields": {"id": {"constraints": {"maxLength": 4}}}});
    assert!(merge_datapackage(describe_base(), &overrides).is_ok());
}

#[test]
fn merge_datapackage_refuses_entries_it_could_not_apply() {
    for (overrides, want) in [
        (
            serde_json::json!({"fields": {"id": "a description"}}),
            "'id' is not a JSON object",
        ),
        (
            serde_json::json!({"fields": [{"name": "id"}]}),
            "`fields` must be a JSON object",
        ),
        (
            serde_json::json!({"resource": "x.parquet"}),
            "`resource` must be a JSON object",
        ),
        (
            serde_json::json!({"fields": {"id": {"x-curated-constraints": ["maxLength"]}}}),
            "sets 'x-curated-constraints'",
        ),
        (
            serde_json::json!({"fields": {"id": {"x-finetype-pattern-fit": {"outcome": "widened", "canonical": "^[0-9]+$"}}}}),
            "sets 'x-finetype-pattern-fit'",
        ),
    ] {
        let err = merge_datapackage(describe_base(), &overrides)
            .unwrap_err()
            .to_string();
        assert!(err.contains(want), "{overrides}: {err}");
    }
    // A field setting both machine-managed marks reports both in one error, even when
    // it also sets constraints.
    let both = serde_json::json!({"fields": {"id": {
        "constraints": {"pattern": "^[0-9]+$"},
        "x-curated-constraints": ["pattern"],
        "x-finetype-pattern-fit": {"outcome": "widened", "canonical": "^[0-9]+$"}
    }}});
    let err = merge_datapackage(describe_base(), &both)
        .unwrap_err()
        .to_string();
    assert!(err.contains("sets 'x-curated-constraints'"), "{err}");
    assert!(err.contains("sets 'x-finetype-pattern-fit'"), "{err}");
}

#[test]
fn merge_datapackage_drops_pattern_fit_when_constraints_are_overridden() {
    let widened_fit = serde_json::json!({
        "canonical": "^\\d{4}\\.?\\d{2}(\\.?\\d{2}){0,2}$",
        "outcome": "widened"
    });
    let omitted_fit = serde_json::json!({
        "canonical": "^[0-9]{5}$",
        "outcome": "omitted"
    });
    let base = base_descriptor(vec![
        field(
            "code",
            serde_json::json!({
                "type": "string",
                "constraints": {"pattern": "^\\d{4}$|^[0-9]{2}$"},
                "x-finetype-pattern-fit": widened_fit,
            }),
        ),
        field(
            "naics",
            serde_json::json!({
                "type": "string",
                "constraints": {"pattern": "^[0-9]{6}$|^[0-9]{4}XX$"},
                "x-finetype-pattern-fit": widened_fit,
            }),
        ),
        field(
            "sitc",
            serde_json::json!({
                "type": "string",
                "x-finetype-pattern-fit": omitted_fit,
            }),
        ),
        field(
            "unit",
            serde_json::json!({
                "type": "string",
                "x-finetype-pattern-fit": omitted_fit,
            }),
        ),
        field(
            "code_display",
            serde_json::json!({
                "type": "string",
                "constraints": {"pattern": "^\\d{4}$|^[0-9]{2}$"},
                "x-finetype-pattern-fit": widened_fit,
            }),
        ),
        field(
            "untouched",
            serde_json::json!({
                "type": "string",
                "x-finetype-pattern-fit": omitted_fit,
            }),
        ),
    ]);
    let overrides = serde_json::json!({"fields": {
        // Curated pattern replaces finetype's widened pattern.
        "code": {"constraints": {"minLength": 2, "maxLength": 10, "pattern": "^[0-9]{2,10}$"}},
        // Curated bounds without pattern replace finetype's constraints wholesale.
        "naics": {"constraints": {"minLength": 6, "maxLength": 6}},
        // Curated pattern replaces finetype's omitted pattern.
        "sitc": {"constraints": {"pattern": "^[0-9]{3}[0-9X]{2}$"}},
        // Empty curated constraints replace finetype's constraints wholesale.
        "unit": {"constraints": {}},
        // Prose-only override leaves finetype's constraints and pattern-fit intact.
        "code_display": {"description": "code as printed"},
    }});

    let merged = merge_datapackage(base, &overrides).unwrap();
    let fields = merged["resources"][0]["schema"]["fields"]
        .as_array()
        .unwrap();
    let by = |name: &str| fields.iter().find(|f| f["name"] == name).unwrap();

    for name in ["code", "naics", "sitc", "unit"] {
        assert_eq!(
            by(name).get("x-finetype-pattern-fit"),
            None,
            "{name}: x-finetype-pattern-fit must be dropped when overrides replace constraints"
        );
    }
    assert_eq!(by("code")["constraints"]["pattern"], "^[0-9]{2,10}$");
    assert_eq!(
        by("code")["x-curated-constraints"],
        serde_json::json!(["maxLength", "minLength", "pattern"])
    );
    assert_eq!(by("code_display")["x-finetype-pattern-fit"], widened_fit);
    assert_eq!(by("untouched")["x-finetype-pattern-fit"], omitted_fit);
}

#[test]
fn merge_datapackage_marks_the_constraint_keys_the_sidecar_set() {
    let overrides = serde_json::json!({"fields": {
        "id": {"constraints": {"pattern": "[0-9]+", "maxLength": 4}},
        "name": {"description": "prose only"}
    }});
    let merged = merge_datapackage(describe_base(), &overrides).unwrap();
    let fields = &merged["resources"][0]["schema"]["fields"];
    assert_eq!(
        fields[0]["x-curated-constraints"],
        serde_json::json!(["maxLength", "pattern"])
    );
    assert_eq!(fields[1].get("x-curated-constraints"), None);
}

#[test]
fn merge_datapackage_refuses_a_merge_that_dropped_an_entry() {
    // The check is on the output, so a field lacking a value its entry set is named.
    let fields = vec![serde_json::json!({"name": "id", "type": "string"})];
    let overrides = serde_json::json!({"id": {"description": "the id"}});
    let err = check_fields_applied(&fields, overrides.as_object().unwrap())
        .unwrap_err()
        .to_string();
    assert!(err.contains("'id' → 'description'"), "{err}");
    let applied = vec![serde_json::json!({"name": "id", "description": "the id"})];
    assert!(check_fields_applied(&applied, overrides.as_object().unwrap()).is_ok());
}

#[test]
fn merge_datapackage_resource_override_wins() {
    // Every production descriptor.overrides.json sets `resource.path` to the
    // public URL — finetype writes the local build path, which is never where a
    // consumer fetches the resource. This is the resource-level override path,
    // distinct from the package-level and field-level ones above it.
    let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
    let overrides = serde_json::json!({
        "resource": { "path": "https://openlake.meridian.online/widgets.parquet" }
    });
    let merged = merge_datapackage(base, &overrides).unwrap();
    assert_eq!(
        merged["resources"][0]["path"],
        "https://openlake.meridian.online/widgets.parquet"
    );
    // A resource key the override did not mention survives from finetype's half.
    assert_eq!(merged["resources"][0]["name"], "widgets");
}

#[test]
fn merge_datapackage_structural_keys_never_leak_to_the_package_root() {
    // Every production overrides file sets `resource` and `primaryKey` at the
    // TOP LEVEL of descriptor.overrides.json — these are handled structurally
    // (folded into resources[0] / its schema) and must never ALSO land as
    // sibling keys on the package root next to title/description/etc. The
    // literal list is walked as well as the constant, so dropping a name from
    // `MERGE_STRUCTURAL` fails here rather than leaking that key to the root.
    let base = base_descriptor(vec![field("id", serde_json::json!({}))]);
    let overrides = serde_json::json!({
        "title": "Widgets",
        "resource": { "path": "https://example.com/widgets.parquet" },
        "fields": { "id": { "description": "the id" } },
        "primaryKey": ["id"],
        "foreignKeys": [{ "fields": ["id"], "reference": { "resource": "gleif", "fields": ["lei"] } }]
    });
    let merged = merge_datapackage(base, &overrides).unwrap();
    assert_eq!(merged["title"], "Widgets");
    let structural = ["resource", "fields", "primaryKey", "foreignKeys"]
        .into_iter()
        .chain(MERGE_STRUCTURAL.iter().copied());
    for key in structural {
        assert!(
            merged.get(key).is_none(),
            "`{key}` must not leak onto the package root: {merged:#}"
        );
    }
    // The foreign keys land where a reader looks for them: in the schema.
    assert_eq!(
        merged["resources"][0]["schema"]["foreignKeys"],
        overrides["foreignKeys"]
    );
}

/// Pins the serialization shape this operator's byte-identity guarantee rests on: `serde_json`'s
/// pretty printer with NO `preserve_order` in this build's dependency graph
/// (confirmed separately via `cargo tree`) means its `Map` is BTreeMap-backed,
/// so every object's keys serialize in sorted order with no explicit sort step
/// — matching Python's `json.dump(..., indent=2, sort_keys=True)` byte for
/// byte: two-space indent, keys sorted at EVERY nesting level, and an empty
/// container rendered inline (`[]`, not `[\n  ]`).
#[test]
fn json_pretty_output_matches_pythons_sort_keys_format() {
    let v = serde_json::json!({"b": 1, "a": {"z": 1, "y": 2}, "c": []});
    let text = serde_json::to_string_pretty(&v).unwrap();
    assert_eq!(
        text,
        "{\n  \"a\": {\n    \"y\": 2,\n    \"z\": 1\n  },\n  \"b\": 1,\n  \"c\": []\n}"
    );
}

#[test]
fn datapackage_describe_declares_lineage() {
    let with: Value = serde_yaml::from_str(
        "parquet: build/edgar_gleif.parquet\noverrides: descriptor.overrides.json\nout: datapackage.json",
    )
    .unwrap();
    let a = assets_for("datapackage_describe", Some(&with)).unwrap();
    // The curated sidecar is a read: an edit to it must re-describe.
    assert_eq!(
        a.reads,
        vec![
            "build/edgar_gleif.parquet".to_string(),
            "descriptor.overrides.json".to_string()
        ]
    );
    assert_eq!(a.produces, vec!["datapackage.json".to_string()]);
    // So is the nominations file, when the step declares one.
    let with_nominations: Value = serde_yaml::from_str(
        "parquet: p\noverrides: o\nout: d\nnominations: nominations.finetype.json",
    )
    .unwrap();
    let a = assets_for("datapackage_describe", Some(&with_nominations)).unwrap();
    assert_eq!(
        a.reads,
        vec![
            "p".to_string(),
            "o".to_string(),
            "nominations.finetype.json".to_string()
        ]
    );
    // unknown field rejected (deny_unknown_fields)
    let bad: Value = serde_yaml::from_str("parquet: p\noverrides: o\nout: d\nx: 1").unwrap();
    assert!(assets_for("datapackage_describe", Some(&bad)).is_err());
}

// ── umap_project ─────────────────────────────────────────────────────────
//
// The catalog entry is UNCONDITIONAL, beside the other uv-run operators and
// unlike the ureq-backed ones. arcform validates a manifest against the same
// catalog it executes from, so a feature gate named for the transport would
// force a consumer that only wants to READ a Protocol naming this step — the
// brightfield viewer — to claim the capability to RUN it.

// -----------------------------------------------------------------------
// What the sidecar guard ASSEMBLES, asserted as a value.
//
// The end-to-end tests in tests/datapackage_describe.rs pin what the guard
// DECIDES — refuse, warn, stay silent — by searching the real `arc` binary's
// stderr. `contains` is monotone: adding a line, or swapping one rendering for
// another, leaves every substring it was asked about still present. So three
// branches whose only effect is on message content shipped unpinned, and the
// mutation gate found all three. These compare the whole string, which is not
// monotone, and the degenerate inputs those branches exist for are driven here
// because reaching them through a real `arc run` needs a base descriptor no
// pipeline would produce.
// -----------------------------------------------------------------------

/// Call the guard with a `fields` override block and an explicit map of what the
/// engine nominated, so a test states both halves of the comparison outright.
fn guard(
    overrides: serde_json::Value,
    engine_nominated: &[(&str, serde_json::Value)],
) -> Result<Vec<String>> {
    let nominated: std::collections::BTreeMap<String, serde_json::Value> = engine_nominated
        .iter()
        .map(|(name, constraints)| ((*name).to_string(), constraints.clone()))
        .collect();
    check_field_claims(overrides.as_object().expect("a JSON object"), &nominated)
}

/// The refusal text a maintainer actually reads, or a panic naming what came back
/// instead — a guard that returned the wrong error VARIANT would otherwise read as
/// a passing assertion on a message nobody sees.
fn refusal(result: Result<Vec<String>>) -> String {
    match result {
        Err(Error::StepFailed { stderr, .. }) => stderr,
        Err(other) => panic!("expected a StepFailed, got {other}"),
        Ok(warnings) => panic!("expected a refusal, got warnings: {warnings:?}"),
    }
}

const REFUSAL_HEADER: &str = "datapackage_describe: descriptor.overrides.json \
         states a type claim that is not its to state — a declared type, its label and \
         its confidence belong in nominations.finetype.json, which finetype reads, not \
         in the curated sidecar, which nothing reads back.";

#[test]
fn a_pure_forgery_refusal_carries_no_contradiction_section() {
    let text = refusal(guard(
        serde_json::json!({"note": {"x-finetype-nominated": true}}),
        &[],
    ));
    assert_eq!(
        text,
        format!("{REFUSAL_HEADER}\n  forges the nomination mark: 'note' → 'x-finetype-nominated'")
    );
}

#[test]
fn a_pure_contradiction_refusal_carries_no_forgery_section() {
    // The section headers are emitted only for the arm that fired. A refusal that
    // printed an empty "forges the nomination mark:" line here would accuse the
    // maintainer of forging nothing, on an input that forged nothing — and every
    // substring the end-to-end tests look for would still be present.
    let text = refusal(guard(
        serde_json::json!({"id": {"type": "integer"}}),
        &[("id", serde_json::json!({"minLength": 4}))],
    ));
    assert_eq!(
        text,
        format!(
            "{REFUSAL_HEADER}\n  contradicts a field finetype already nominated: 'id' → 'type'"
        )
    );
}

#[test]
fn a_refusal_that_fires_both_arms_carries_both_sections_in_order() {
    let text = refusal(guard(
        serde_json::json!({
            "note": {"x-finetype-nominated": true},
            "id": {"type": "integer", "x-finetype-label": "identifier"},
        }),
        &[("id", serde_json::json!({"minLength": 4}))],
    ));
    assert_eq!(
        text,
        format!(
            "{REFUSAL_HEADER}\n  \
                 forges the nomination mark: 'note' → 'x-finetype-nominated'\n  \
                 contradicts a field finetype already nominated: \
                 'id' → 'type', 'id' → 'x-finetype-label'"
        )
    );
}

#[test]
fn the_pre_emption_warning_is_one_exact_line_per_claimed_key() {
    let warnings = guard(
        serde_json::json!({"note": {"type": "integer", "x-finetype-confidence": 0.5}}),
        &[],
    )
    .expect("a claim on a field nobody nominated warns rather than refusing");
    assert_eq!(
        warnings,
        vec![
            "datapackage_describe: WARNING field 'note' sets 'type' in \
                 descriptor.overrides.json, pre-empting finetype's typing. Declare the \
                 type in nominations.finetype.json instead — this override will be \
                 refused once the published sidecars are clean."
                .to_string(),
            "datapackage_describe: WARNING field 'note' sets 'x-finetype-confidence' in \
                 descriptor.overrides.json, pre-empting finetype's typing. Declare the \
                 type in nominations.finetype.json instead — this override will be \
                 refused once the published sidecars are clean."
                .to_string(),
        ]
    );
}

#[test]
fn the_lost_bounds_warning_prints_both_constraint_sets() {
    let warnings = guard(
        serde_json::json!({"id": {"constraints": {"minLength": 8}}}),
        &[("id", serde_json::json!({"minLength": 4, "maxLength": 16}))],
    )
    .expect("replacing a nominated field's constraints warns rather than refusing");
    assert_eq!(
        warnings,
        vec![
            "datapackage_describe: WARNING field 'id' is nominated and \
                 descriptor.overrides.json replaces its constraints — the bounds that came \
                 with the nomination in nominations.finetype.json are gone unless the \
                 sidecar restates them.\n  \
                 nominated: {\"maxLength\":16,\"minLength\":4}\n  \
                 sidecar:   {\"minLength\":8}"
                .to_string(),
        ]
    );
}

#[test]
fn a_nomination_that_carried_no_bounds_renders_as_none_not_null() {
    // The case `render_constraints` exists for, and an ordinary one: a taxonomy
    // definition with no validation bounds nominates a column with no
    // `constraints` at all. Rendering that as the bare `null` a JSON dump would
    // produce reads as a value somebody set. Nothing drove this path before —
    // every fixture nominated a field WITH bounds — so the branch was unpinned,
    // and a substring assertion could not have pinned it in either case.
    let warnings = guard(
        serde_json::json!({"id": {"constraints": {"minLength": 8}}}),
        &[("id", serde_json::Value::Null)],
    )
    .expect("a nomination with no bounds still warns rather than refusing");
    assert_eq!(
        warnings,
        vec![
            "datapackage_describe: WARNING field 'id' is nominated and \
                 descriptor.overrides.json replaces its constraints — the bounds that came \
                 with the nomination in nominations.finetype.json are gone unless the \
                 sidecar restates them.\n  \
                 nominated: (none)\n  \
                 sidecar:   {\"minLength\":8}"
                .to_string(),
        ]
    );
}

#[test]
fn a_field_block_that_is_not_an_object_claims_nothing() {
    // `"note": "a string"` is malformed rather than hostile — the merge ignores it
    // (only `as_object()` blocks are copied), so the guard must ignore it too
    // rather than refusing a sidecar the merge would have tolerated.
    let warnings = guard(
        serde_json::json!({"note": "not an object", "id": ["nor", "this"]}),
        &[("id", serde_json::json!({"minLength": 4}))],
    )
    .expect("a non-object field block is ignored, not refused");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
}

#[test]
fn a_base_field_with_no_name_is_not_a_column_and_carries_no_nomination() {
    // A nomination is addressed by column name. finetype's own output always names
    // its fields, so this base is malformed — but the map that records what the
    // engine nominated has to DROP a nameless field rather than filing it under the
    // empty string, or a sidecar block keyed `""` inherits that field's nomination
    // and every type claim in it is refused. Driven through `merge_datapackage`
    // itself because that is where the map is built.
    let base = serde_json::json!({
        "resources": [{"schema": {"fields": [
            {"x-finetype-nominated": true, "constraints": {"minLength": 4}},
            {"name": "note", "type": "string"},
        ]}}]
    });
    let overrides = serde_json::json!({"fields": {"": {"type": "integer"}}});
    // The nameless field is not a column, so the `""` block names none and is
    // refused as an entry the step would not apply, never as a contradiction of a
    // nomination it could only have inherited by being filed under `""`.
    let err = merge_datapackage(base, &overrides)
        .expect_err("a block naming no column is refused")
        .to_string();
    assert!(err.contains("'' names no column of the Parquet"), "{err}");
    assert!(!err.contains("nominat"), "{err}");
}
