//! datapackage_describe (activate) — emit the Frictionless datapackage.json from the
//! built Parquet: finetype types every column (the machine half) overlaid with the
//! curated descriptor.overrides.json (the hand half; overrides win, relational keys
//! hard-checked against the Parquet).
//!
//! NATIVE RUST — no Python, no `uv`. This operator used to wrap an arcform-embedded
//! copy of describe.py via the uv-run substrate (see CHANGELOG); the JSON merge is
//! now `merge_datapackage` below, over `serde_json::Value`. A Frictionless Data
//! Package is a specification, not a runtime, and merging two JSON objects needs
//! nothing Python provided — so the machine-decidable half still comes from
//! shelling the `finetype` CLI (`finetype profile … -o datapackage`, must be on
//! PATH, exactly as before) via the shared [`run_process`] substrate, and only the
//! merge that used to run inside describe.py moved into this process. The typing
//! boundary is untouched: finetype decides what it decides, this operator still
//! forms no opinion about column types, it only plumbs the two halves together.
//!
//! Verified byte-identical to the retired uv/Python path against the real Parquet +
//! descriptor.overrides.json for all four published datasets, save the one field
//! that was ALREADY non-deterministic before this change: `created`, the per-run
//! timestamp `finetype profile` stamps into its own output on every invocation.
//! `x-finetype-version` — stamped by this operator, not by finetype — matches
//! exactly, because both runs resolve and shell the same `finetype` on PATH.
//!
//! Version deliberately NOT bumped (`1.0.0`, unchanged): the `with:` contract and
//! the produced bytes are identical, matching the precedent set when
//! `x-finetype-version` was added (also not a version bump — see CHANGELOG). The
//! reproducibility guarantee `materialize_frozen_script`'s write-if-changed cache
//! gave the embedded script — `op@<version>` addresses exact bytes, so a behaviour
//! change is a version bump and a rebuild, never a silent edit — still holds, by a
//! different and simpler mechanism: there is no separate script materialized at
//! runtime anymore, so the operator's behaviour is entirely the compiled binary,
//! exactly like every other in-process operator in this catalog
//! (`parquet_export`, `archive_extract`, `finetype_validate`) that never needed
//! `materialize_frozen_script` to make that same claim.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator, descriptor_check, fetch_failed};

/// The floor finetype version whose taxonomy types these datasets correctly. A
/// drifted, older binary on PATH once silently shipped wrong labels — the guard
/// below turns that into a stopped run. Bump this when a newer finetype is needed
/// for correct labels; a Protocol may override it with `expect_finetype_version`.
///
/// 0.6.54 is the release that stopped eight-digit numbers typing as confident
/// dates. Up to and including 0.6.53 the year-first and day-first compact date
/// leaves both validated on `^\d{8}$`, so any eight-digit token — a financial
/// figure, a surrogate key — came back as a high-confidence date WITH A `strptime`
/// TRANSFORM ATTACHED. That is worse than a wrong label: a consumer that follows
/// the transform gets a corrupted column, not a mislabelled one. 0.6.53 therefore
/// has to be refused as firmly as 0.6.52 was.
pub(super) const MIN_FINETYPE_VERSION: &str = "0.6.54";

/// The first finetype release whose `profile` subcommand takes `--nominations <FILE>`.
/// A step that sets `nominations:` is held to this floor instead of
/// `MIN_FINETYPE_VERSION`, because an older binary does not refuse the declaration
/// politely: clap rejects the unknown flag inside the subprocess, and the run dies on
/// a usage error that says nothing about which release to install. 0.6.59 has no such
/// flag and 0.6.60 is the tag that added it.
pub(super) const MIN_FINETYPE_NOMINATIONS_VERSION: &str = "0.6.60";

/// Pull the first dotted numeric version out of `text` (e.g. `"finetype 0.6.53"`).
pub(super) fn parse_finetype_version(text: &str) -> Option<(u64, u64, u64)> {
    let re = regex::Regex::new(r"(\d+)\.(\d+)\.(\d+)").ok()?;
    let caps = re.captures(text)?;
    Some((
        caps.get(1)?.as_str().parse().ok()?,
        caps.get(2)?.as_str().parse().ok()?,
        caps.get(3)?.as_str().parse().ok()?,
    ))
}

/// Fail closed unless the `finetype` on PATH is `>= min_version`.
///
/// Column typing is only as good as the installed binary, and a stale one is
/// invisible here — its output is still valid JSON. So assert the version before
/// profiling rather than trust whatever PATH resolves to.
///
/// Returns the resolved dotted version string (e.g. `"0.6.60"`) on success — the
/// SAME string this call already parsed to check the floor, reused by the caller
/// both to stamp `x-finetype-version` and to check `expect_finetype_version`.
/// Resolving the version once and threading it through means the stamp can only
/// ever name the binary this run actually asserted and ran, never a second,
/// independent lookup that could in principle disagree with the first.
///
/// `nominations` is whether this step passes `--nominations`. When it does, the
/// nominations floor is checked FIRST: it sits above `MIN_FINETYPE_VERSION`, so a
/// binary below both is refused with the reason that actually applies to this step
/// rather than with the general one.
fn require_finetype(min_version: &str, nominations: bool, ctx: &OpContext) -> Result<String> {
    let out = run_process(
        "finetype",
        &["--version".to_string()],
        ctx,
        OutputMode::Capture,
        "datapackage_describe",
    )?;
    let stdout = out.stdout.unwrap_or_default();
    let got = resolve_finetype_version(&stdout)?;
    if nominations {
        check_nominations_floor(got, MIN_FINETYPE_NOMINATIONS_VERSION)?;
    }
    check_finetype_floor(got, min_version)?;
    Ok(format!("{}.{}.{}", got.0, got.1, got.2))
}

/// Parse `finetype --version`'s stdout into the resolved dotted version, or the
/// refusal for output that does not contain one — PURE, no subprocess. Split out
/// of `require_finetype` so the unparseable-output refusal is testable without
/// spawning anything: a test pinning "output with no dotted triple is refused"
/// has no business depending on whether a fork/exec succeeds, and coupling it to
/// one made the test vulnerable to transient spawn flakiness under a loaded
/// machine that has nothing to do with the behaviour being pinned.
pub(super) fn resolve_finetype_version(stdout: &str) -> Result<(u64, u64, u64)> {
    parse_finetype_version(stdout).ok_or_else(|| {
        fetch_failed(format!(
            "datapackage_describe: could not parse a version from `finetype --version` ({:?}).",
            stdout
        ))
    })
}

/// Fail closed unless `got` is `>= min_version` — PURE, no subprocess. Split out of
/// `require_finetype` for the same reason `resolve_finetype_version` is: the floor
/// is a boundary condition (an EXACT match must pass), and a test for it should
/// exercise only the comparison, not a real `finetype` spawn.
pub(super) fn check_finetype_floor(got: (u64, u64, u64), min_version: &str) -> Result<()> {
    let want = parse_finetype_version(min_version)
        .expect("MIN_FINETYPE_VERSION must itself parse as a dotted version");
    if got < want {
        return Err(fetch_failed(format!(
            "datapackage_describe: finetype {}.{}.{} on PATH is older than the required {}; \
             its labels are not trustworthy for these datasets. Update it \
             (e.g. `cargo install --path crates/finetype-cli --force`) and re-run.",
            got.0, got.1, got.2, min_version
        )));
    }
    Ok(())
}

/// Fail closed unless `got` is `>= min_version`, for a step that declares
/// `nominations:` — PURE, no subprocess, and split from `check_finetype_floor` for
/// its message: that one says the labels are untrustworthy, and a binary that merely
/// predates `--nominations` is refused for a different reason, which is the one a
/// maintainer needs to read. The message names both versions.
pub(super) fn check_nominations_floor(got: (u64, u64, u64), min_version: &str) -> Result<()> {
    let want = parse_finetype_version(min_version)
        .expect("MIN_FINETYPE_NOMINATIONS_VERSION must itself parse as a dotted version");
    if got < want {
        return Err(fetch_failed(format!(
            "datapackage_describe: this step declares `nominations:`, which needs finetype \
             {} or newer — the first release whose `profile` takes `--nominations` — but \
             finetype {}.{}.{} on PATH is older and would reject the flag. Update it \
             (e.g. `cargo install --path crates/finetype-cli --force`) or remove \
             `nominations:` from the step.",
            min_version, got.0, got.1, got.2
        )));
    }
    Ok(())
}

/// Fail closed unless the already-resolved `resolved` version equals `expect` — the
/// manifest's `expect_finetype_version` pin.
///
/// `MIN_FINETYPE_VERSION` is a floor: anything newer passes, because a newer
/// finetype only ever has a taxonomy at least as good. `expect_finetype_version`
/// is a pin: a caller that wants THIS EXACT release run (reproducing a prior
/// descriptor, or holding a pipeline to a release under evaluation) asks for that
/// directly, since "newer is fine" is not always true for a pinned pipeline — the
/// engine that describes a dataset changing out from under it, silently, is
/// exactly the failure `x-finetype-version` exists to make visible, and refusing
/// up front is cheaper than discovering it by reading the stamp after the fact.
pub(super) fn require_exact_finetype_version(resolved: &str, expect: &str) -> Result<()> {
    if resolved != expect {
        return Err(fetch_failed(format!(
            "datapackage_describe: finetype on PATH reports {}, but the manifest's \
             `expect_finetype_version` requested exactly {}. Resolve which binary should \
             produce this descriptor before running (e.g. `cargo install --path \
             crates/finetype-cli --force` for a specific tag, or adjust \
             `expect_finetype_version` if a newer release is intended).",
            resolved, expect
        )));
    }
    Ok(())
}

/// Run `finetype profile -f <parquet> -o datapackage` and parse its stdout as the
/// Frictionless Data Package finetype computed from the built Parquet directly
/// (including the resource `bytes` / `hash` / `format` / `mediatype`).
///
/// `nominations`, when present, is appended as `--nominations <FILE>`, resolved
/// against the manifest directory by the caller exactly as `parquet` is, so the argv
/// names one file on its own rather than one that depends on `run_process` also
/// setting the child's working directory, and so an error finetype prints about the
/// file names the path that was actually opened.
fn finetype_datapackage(
    parquet: &Path,
    nominations: Option<&Path>,
    ctx: &OpContext,
) -> Result<serde_json::Value> {
    let mut args = vec![
        "profile".to_string(),
        "-f".to_string(),
        parquet.display().to_string(),
        "-o".to_string(),
        "datapackage".to_string(),
    ];
    if let Some(nominations) = nominations {
        args.push("--nominations".to_string());
        args.push(nominations.display().to_string());
    }
    let out = run_process(
        "finetype",
        &args,
        ctx,
        OutputMode::Capture,
        "datapackage_describe",
    )?;
    let stdout = out.stdout.unwrap_or_default();
    serde_json::from_str(&stdout).map_err(|e| {
        fetch_failed(format!(
            "datapackage_describe: could not parse finetype output as JSON: {}",
            e
        ))
    })
}

/// Top-level override keys handled structurally — everything else is copied to the
/// package root as-is (title / description / homepage / licenses / sources / …).
pub(super) const MERGE_STRUCTURAL: &[&str] = &["resource", "fields", "primaryKey", "foreignKeys"];

/// The per-field key finetype stamps on a column whose type was DECLARED in
/// `nominations.finetype.json` rather than inferred from the data. A sidecar that
/// could set it would make a hand-typed field indistinguishable from a declared one,
/// which is the exact distinction the mark exists to carry.
///
/// [`check_field_claims`] refuses it in a curated `fields` block, which is the block
/// the four published sidecars use. It does NOT see a `resource.schema` or a top-level
/// `resources` override, both of which replace the field array wholesale and can carry
/// the mark through — see the CHANGELOG entry, which names that hole rather than
/// leaving a reader to infer from this guard that the whole class is closed.
const NOMINATED_KEY: &str = "x-finetype-nominated";

/// The per-field key describe writes on a field whose `constraints` came from the curated
/// sidecar: the constraint keys the sidecar set on it, sorted. A later publish reads it
/// from the descriptor the lake holds, so a constraint a person set cannot be dropped
/// from the next descriptor without the publish noticing, whether or not the sidecar
/// that set it, or its history, is still to hand. Like [`NOMINATED_KEY`], it is the
/// step's to write and never the sidecar's.
const CURATED_KEY: &str = "x-curated-constraints";

/// The per-field key finetype writes when it widens or omits a type's canonical
/// `pattern` to fit observed values (`{"canonical": ..., "outcome": "widened"|"omitted"}`).
/// When `descriptor.overrides.json` replaces a field's `constraints`, finetype's pattern
/// decision no longer describes the field, so describe drops this key; a sidecar may not
/// set it either.
const PATTERN_FIT_KEY: &str = "x-finetype-pattern-fit";

/// The per-field keys that state a typing verdict: the type itself, the taxonomy
/// label behind it and the engine's confidence in it. On a nominated field these are
/// the nomination's to set; on any field the sidecar setting one is pre-empting
/// finetype's typing rather than curating around it.
const NOMINATION_CLAIM_KEYS: &[&str] = &["type", "x-finetype-label", "x-finetype-confidence"];

/// Where a declared type belongs instead of the curated sidecar. Named in every
/// refusal and every warning below, because "this is wrong" without "put it here"
/// leaves the maintainer to guess.
const NOMINATIONS_FILE: &str = "nominations.finetype.json";

/// Overlay the curated `descriptor.overrides.json` sidecar onto finetype's base
/// descriptor — overrides win, finetype supplies everything the sidecar does not
/// mention. Mirrors the retired describe.py's `_merge` + `_check_relations` for the
/// four structural keys, the per-field shallow-replace semantics (an override
/// supplies a key, finetype's value for every OTHER key on that field survives) and
/// the primaryKey/foreignKey drift hard-fail, and adds one thing describe.py never
/// had: [`check_field_claims`], which refuses a sidecar that forges or contradicts a
/// finetype NOMINATION before any of that copying happens.
pub(super) fn merge_datapackage(
    mut base: serde_json::Value,
    overrides: &serde_json::Value,
) -> Result<serde_json::Value> {
    let overrides_obj = overrides.as_object().ok_or_else(|| {
        fetch_failed(
            "datapackage_describe: descriptor.overrides.json must be a JSON object".to_string(),
        )
    })?;

    // 1) Package-level curated keys (title, description, homepage, licenses, sources, …).
    {
        let base_obj = base.as_object_mut().ok_or_else(|| {
            fetch_failed(
                "datapackage_describe: finetype's profile output must be a JSON object".to_string(),
            )
        })?;
        for (key, value) in overrides_obj {
            if !MERGE_STRUCTURAL.contains(&key.as_str()) {
                base_obj.insert(key.clone(), value.clone());
            }
        }
    }

    // 2) Resource-level overrides (e.g. the published `path`; finetype writes the
    //    local build path, which is not where consumers fetch the resource).
    let resource_obj = base
        .get_mut("resources")
        .and_then(|r| r.as_array_mut())
        .and_then(|arr| arr.first_mut())
        .and_then(|r| r.as_object_mut())
        .ok_or_else(|| {
            fetch_failed("datapackage_describe: finetype's output has no resources[0]".to_string())
        })?;
    if let Some(res_overrides) = overrides_obj.get("resource") {
        let res_overrides = res_overrides.as_object().ok_or_else(|| {
            fetch_failed(
                "datapackage_describe: descriptor.overrides.json's `resource` must be a JSON \
                 object; nothing in it was applied"
                    .to_string(),
            )
        })?;
        for (key, value) in res_overrides {
            resource_obj.insert(key.clone(), value.clone());
        }
    }

    let schema = resource_obj
        .get_mut("schema")
        .and_then(|s| s.as_object_mut())
        .ok_or_else(|| fetch_failed("datapackage_describe: resource has no schema".to_string()))?;
    let fields = schema
        .get_mut("fields")
        .and_then(|f| f.as_array_mut())
        .ok_or_else(|| fetch_failed("datapackage_describe: schema has no fields".to_string()))?;

    // The columns the built Parquet actually has, per finetype — computed BEFORE
    // the per-field override loop below mutates field contents (it never touches
    // `name`), so this set stays valid for both `check_field_entries`, which refuses
    // an entry naming no column, and the relational drift check after it.
    let present: std::collections::BTreeSet<String> = fields
        .iter()
        .filter_map(|f| f.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect();

    // The columns finetype marked NOMINATED, each with the `constraints` object the
    // engine carried for it. Captured here for the same reason as `present` and one
    // more: the per-field loop below overwrites both the mark and the constraints, so
    // a guard reading them afterwards would be comparing the sidecar's claim against
    // the sidecar's own value. It has to compare against what the ENGINE declared.
    let nominated: std::collections::BTreeMap<String, serde_json::Value> = fields
        .iter()
        .filter(|f| f.get(NOMINATED_KEY).and_then(|v| v.as_bool()) == Some(true))
        .filter_map(|f| {
            let name = f.get("name").and_then(|n| n.as_str())?.to_string();
            let constraints = f
                .get("constraints")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            Some((name, constraints))
        })
        .collect();

    // 3) Per-field overrides, matched by column name (adds `description`, or
    //    corrects a `x-finetype-label`, etc.). A sidecar field that does not exist
    //    in the Parquet is a stale or renamed entry, which `check_field_entries` refuses.
    if let Some(field_overrides) = overrides_obj.get("fields") {
        let field_overrides = field_overrides.as_object().ok_or_else(|| {
            fetch_failed(
                "datapackage_describe: descriptor.overrides.json's `fields` must be a JSON \
                 object keyed by column name; nothing in it was applied"
                    .to_string(),
            )
        })?;
        // Every entry must land: an entry that names no column, or is not an object,
        // is one the step would not apply, and a constraint a person set there would
        // silently be finetype's again. Refused before anything else, so it is named
        // even when the sidecar has other problems.
        check_field_entries(field_overrides, &present)?;
        // Before any copying: a sidecar may curate around finetype's typing, never
        // over it. Refuses on a forged or contradicted nomination; warns on a claim
        // that merely pre-empts one.
        for line in check_field_claims(field_overrides, &nominated)? {
            eprintln!("{line}");
        }
        for field in fields.iter_mut() {
            let name = field
                .get("name")
                .and_then(|n| n.as_str())
                .map(str::to_string);
            let Some(name) = name else { continue };
            if let Some(field_over) = field_overrides.get(&name).and_then(|v| v.as_object()) {
                let field_obj = field
                    .as_object_mut()
                    .expect("finetype's field entries are JSON objects");
                for (key, value) in field_over {
                    field_obj.insert(key.clone(), value.clone());
                }
                // Shallow-replacing `constraints` replaces finetype's pattern (or omission)
                // wholesale, so finetype's pattern-fit record no longer describes this field.
                if field_over.contains_key("constraints") {
                    field_obj.remove(PATTERN_FIT_KEY);
                }
                // Mark the constraint keys the sidecar set, so a publish can hold the
                // next descriptor to them from the lake's copy alone.
                let curated: Vec<serde_json::Value> = field_over
                    .get("constraints")
                    .and_then(|c| c.as_object())
                    .map(|c| c.keys().cloned().map(serde_json::Value::String).collect())
                    .unwrap_or_default();
                if !curated.is_empty() {
                    field_obj.insert(CURATED_KEY.to_string(), serde_json::Value::Array(curated));
                }
            }
        }
        check_fields_applied(fields, field_overrides)?;
    }

    // 4) Relational metadata. These are hand-curated and cannot be inferred, but
    //    they MUST reference real columns — hard-fail on drift.
    for rel_key in ["primaryKey", "foreignKeys"] {
        if let Some(value) = overrides_obj.get(rel_key) {
            schema.insert(rel_key.to_string(), value.clone());
        }
    }
    check_relations(schema, &present)?;

    Ok(base)
}

/// Refuse a curated `fields` block the merge would not apply: one naming a column the
/// Parquet does not have (a column renamed past its entry, or a stale one), one that is
/// not a JSON object, one that writes [`CURATED_KEY`], which only this step writes, or
/// one that writes [`PATTERN_FIT_KEY`], which finetype writes from its own pattern fit
/// and this step drops when the sidecar replaces constraints.
fn check_field_entries(
    field_overrides: &serde_json::Map<String, serde_json::Value>,
    present: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let mut found = Vec::new();
    for (name, block) in field_overrides {
        if !present.contains(name) {
            found.push(format!(
                "'{name}' names no column of the Parquet (renamed, or a stale entry?)"
            ));
        } else if !block.is_object() {
            found.push(format!("'{name}' is not a JSON object"));
        } else {
            if block.get(CURATED_KEY).is_some() {
                found.push(format!(
                    "'{name}' sets '{CURATED_KEY}', which describe writes itself from the \
                     constraints the entry sets"
                ));
            }
            if block.get(PATTERN_FIT_KEY).is_some() {
                found.push(format!(
                    "'{name}' sets '{PATTERN_FIT_KEY}', which finetype writes from its own \
                     pattern fit and describe drops when the sidecar replaces constraints"
                ));
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let cols = present.iter().cloned().collect::<Vec<_>>().join(", ");
    Err(fetch_failed(format!(
        "datapackage_describe: descriptor.overrides.json has field entries the step would \
         not apply; a constraint set in one would silently be finetype's again. Rename or \
         remove each entry.\n  {}\n  columns: {cols}",
        found.join("\n  ")
    )))
}

/// After the merge, every key of every curated field entry holds the value the entry
/// gave it. The merge above writes each one, so this refuses only a merge whose output
/// lacks a value an entry set, such as one broken by a later change to the merge. (A
/// column listed twice gets the entry on both; `descriptor_check` refuses the repeat.)
/// It is the check that
/// the sidecar's entries were all applied, stated on the output rather than trusted
/// from the code that produced it.
pub(super) fn check_fields_applied(
    fields: &[serde_json::Value],
    field_overrides: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let mut dropped = Vec::new();
    for (name, block) in field_overrides {
        let Some(block) = block.as_object() else {
            continue;
        };
        let matching: Vec<&serde_json::Value> = fields
            .iter()
            .filter(|f| f.get("name").and_then(|n| n.as_str()) == Some(name.as_str()))
            .collect();
        for (key, value) in block {
            if matching.is_empty() || matching.iter().any(|f| f.get(key) != Some(value)) {
                dropped.push(format!("'{name}' → '{key}'"));
            }
        }
    }
    if dropped.is_empty() {
        return Ok(());
    }
    Err(fetch_failed(format!(
        "datapackage_describe: the merge did not apply these descriptor.overrides.json \
         entries, so the descriptor would not say what the sidecar says: {}",
        dropped.join(", ")
    )))
}

/// Decide, for every field block in the curated sidecar, whether it is curating
/// around finetype's typing or over it.
///
/// Three outcomes partition the input space, and the refusal outranks both warnings
/// wherever their givens also match:
///
/// * **Refuse — forgery.** The block sets `x-finetype-nominated` itself. That mark is
///   finetype's statement that a human declared this column's type in
///   `nominations.finetype.json`; a sidecar that can write it can make a hand-typed
///   field claim to be a declared one, and the mark stops meaning anything.
/// * **Refuse — contradiction.** The block sets `type`, `x-finetype-label` or
///   `x-finetype-confidence` on a column finetype already marked nominated. A
///   nomination is taken as given, so nothing downstream may overturn it — least of
///   all a file with no contract on the far side of the pipeline.
/// * **Warn — pre-emption.** The same three keys on a column nobody nominated. Nine
///   live fields across three published sidecars do exactly this today, and open-analytics
///   CI never runs `arc`, so a refusal here would not redden that repo's own gates — it
///   would fail the next rebuild of three published datasets instead. The warning is the
///   deprecation notice; the refusal follows when the last sidecar is clean.
/// * **Warn — lost bounds.** A nominated column whose `constraints` the sidecar
///   replaces, and which claims none of the three keys above. Tightening bounds under a
///   nominated label is legitimate curation, so this is not a refusal; losing the
///   nominated bounds without noticing is what the warning exists to stop, which is why
///   it prints both sets.
///
/// `nominated` maps each column finetype marked nominated to the `constraints` the
/// ENGINE carried for it, read before the merge overwrote anything.
///
/// Warnings are RETURNED rather than printed, for two reasons. A refusal aborts the
/// step, so advice about a field in a descriptor that will never be written is noise
/// and is discarded. And a returned value can be compared exactly by a test, while a
/// side effect can only be searched: every assertion on this function's output was
/// once `stderr.contains(<substring>)`, which is monotone — adding a line or swapping
/// one rendering for another leaves every substring present — so no branch whose only
/// effect is on message CONTENT could be pinned at all. Three such branches shipped
/// unpinned and the mutation gate caught all three.
pub(super) fn check_field_claims(
    field_overrides: &serde_json::Map<String, serde_json::Value>,
    nominated: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<Vec<String>> {
    let mut forged: Vec<String> = Vec::new();
    let mut contradicted: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for (name, block) in field_overrides {
        let Some(block) = block.as_object() else {
            continue;
        };
        let base_constraints = nominated.get(name);
        let claims: Vec<&str> = NOMINATION_CLAIM_KEYS
            .iter()
            .copied()
            .filter(|key| block.contains_key(*key))
            .collect();

        if block.contains_key(NOMINATED_KEY) {
            // Checked before the contradiction arm and before both warnings, so a
            // block that forges the mark AND claims a label is refused for the
            // forgery rather than warned about for the label.
            forged.push(format!("'{name}' → '{NOMINATED_KEY}'"));
            continue;
        }

        let Some(base_constraints) = base_constraints else {
            for key in &claims {
                warnings.push(format!(
                    "datapackage_describe: WARNING field '{name}' sets '{key}' in \
                     descriptor.overrides.json, pre-empting finetype's typing. Declare \
                     the type in {NOMINATIONS_FILE} instead — this override will be \
                     refused once the published sidecars are clean."
                ));
            }
            continue;
        };

        if !claims.is_empty() {
            for key in &claims {
                contradicted.push(format!("'{name}' → '{key}'"));
            }
            continue;
        }

        if let Some(sidecar_constraints) = block.get("constraints") {
            warnings.push(format!(
                "datapackage_describe: WARNING field '{name}' is nominated and \
                 descriptor.overrides.json replaces its constraints — the bounds that \
                 came with the nomination in {NOMINATIONS_FILE} are gone unless the \
                 sidecar restates them.\n  nominated: {}\n  sidecar:   {}",
                render_constraints(base_constraints),
                render_constraints(sidecar_constraints),
            ));
        }
    }

    if forged.is_empty() && contradicted.is_empty() {
        return Ok(warnings);
    }

    let mut detail = Vec::new();
    if !forged.is_empty() {
        detail.push(format!(
            "  forges the nomination mark: {}",
            forged.join(", ")
        ));
    }
    if !contradicted.is_empty() {
        detail.push(format!(
            "  contradicts a field finetype already nominated: {}",
            contradicted.join(", ")
        ));
    }
    Err(fetch_failed(format!(
        "datapackage_describe: descriptor.overrides.json states a type claim that is \
         not its to state — a declared type, its label and its confidence belong in \
         {NOMINATIONS_FILE}, which finetype reads, not in the curated sidecar, which \
         nothing reads back.\n{}",
        detail.join("\n")
    )))
}

/// Render a field's `constraints` for a warning. A field finetype gave no constraints
/// at all reads as `(none)` rather than as the bare `null` a JSON render would produce,
/// because `null` looks like a value that was set.
fn render_constraints(value: &serde_json::Value) -> String {
    if value.is_null() {
        "(none)".to_string()
    } else {
        value.to_string()
    }
}

/// Fail if a curated `primaryKey` / `foreignKeys` names a column absent from the
/// built Parquet — exactly the descriptor-drift this step exists to catch, and a
/// silent mismatch would be worse than a stopped run.
fn check_relations(
    schema: &serde_json::Map<String, serde_json::Value>,
    present: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let mut missing = Vec::new();
    if let Some(pk) = schema.get("primaryKey").and_then(|v| v.as_array()) {
        for col in pk.iter().filter_map(|v| v.as_str()) {
            if !present.contains(col) {
                missing.push(format!("primaryKey → '{col}'"));
            }
        }
    }
    if let Some(fks) = schema.get("foreignKeys").and_then(|v| v.as_array()) {
        for fk in fks {
            if let Some(cols) = fk.get("fields").and_then(|v| v.as_array()) {
                for col in cols.iter().filter_map(|v| v.as_str()) {
                    if !present.contains(col) {
                        missing.push(format!("foreignKey → '{col}'"));
                    }
                }
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let cols = present.iter().cloned().collect::<Vec<_>>().join(", ");
    Err(fetch_failed(format!(
        "datapackage_describe: curated relational metadata references columns not in the \
         built Parquet — the descriptor has drifted from package.sql. \
         Reconcile descriptor.overrides.json.\n  missing: {}\n  columns: {}",
        missing.join("; "),
        cols
    )))
}

pub(super) struct DatapackageDescribe;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct DatapackageDescribeConfig {
    /// Built Parquet finetype types (a `reads` asset — keeps `describe` downstream
    /// of the step that produces it). Resolved against ctx.dir.
    parquet: String,
    /// Curated descriptor sidecar (JSON) overlaid onto finetype's base.
    overrides: String,
    /// datapackage.json to write (the `produces` asset). Resolved against ctx.dir.
    out: String,
    /// Pin the run to one exact finetype release. When set, the step refuses —
    /// naming both versions — unless the resolved `finetype` on PATH reports
    /// exactly this version, so a pinned pipeline cannot silently describe with a
    /// different engine than the one it asked for. Independent of this operator's
    /// own `MIN_FINETYPE_VERSION` floor (unconfigurable here — it covers taxonomy
    /// correctness for every caller), which stays a "no older than" check even
    /// when this is also set.
    #[serde(default)]
    expect_finetype_version: Option<String>,
    /// Declared column types, passed to `finetype profile --nominations`. Resolved
    /// against ctx.dir, and a `reads` asset, so editing the file re-describes on the
    /// next warm run. Setting it raises the finetype floor to
    /// `MIN_FINETYPE_NOMINATIONS_VERSION`.
    #[serde(default)]
    nominations: Option<String>,
    /// The Parquet holding each resource a foreign key references, other than the
    /// described one. Each is a `reads` asset, resolved against ctx.dir.
    #[serde(default)]
    references: Vec<DescribeReference>,
}

/// One referenced resource a describe step reads to hold a foreign key to.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct DescribeReference {
    /// The name a foreign key's `reference.resource` gives.
    resource: String,
    /// The Parquet holding it.
    parquet: String,
}

impl DatapackageDescribeConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!(
                "datapackage_describe: invalid `with:` config: {}",
                e
            ))
        })
    }
    /// What the optional keys give the run, resolved against the Protocol's
    /// directory.
    pub(super) fn finetype_inputs(&self, dir: &Path) -> DescribeInputs {
        DescribeInputs {
            nominations: self.nominations.as_deref().map(|n| dir.join(n)),
            expect_version: self.expect_finetype_version.clone(),
            references: self
                .references
                .iter()
                .map(|r| (r.resource.clone(), dir.join(&r.parquet)))
                .collect(),
        }
    }
}

/// The inputs a describe step takes from its optional keys.
pub(super) struct DescribeInputs {
    /// The declared column types passed to `finetype profile --nominations`.
    pub(super) nominations: Option<PathBuf>,
    /// The one finetype release the run is pinned to.
    pub(super) expect_version: Option<String>,
    /// Each referenced resource's name and the Parquet holding it.
    pub(super) references: Vec<(String, PathBuf)>,
}

impl Operator for DatapackageDescribe {
    fn name(&self) -> &'static str {
        "datapackage_describe"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 2, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DatapackageDescribeConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.parquet.clone(), crate::asset_kind::AssetKind::File);
        // Both curated inputs are reads. Neither is produced by any step, so without
        // this the step's hash covered the Parquet and its own config and nothing
        // else: an edit to either file left `describe` hash-clean, and the written
        // descriptor kept describing the file as it was before the edit.
        assets.record_reads(cfg.overrides.clone(), crate::asset_kind::AssetKind::File);
        if let Some(nominations) = &cfg.nominations {
            assets.record_reads(nominations.clone(), crate::asset_kind::AssetKind::File);
        }
        for r in &cfg.references {
            assets.record_reads(r.parquet.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = DatapackageDescribeConfig::parse(with)?;
        super::packaged_script::refuse_protected_writes(
            "datapackage_describe",
            &[("out", &cfg.out)],
            ctx.dir,
        )?;
        let parquet = ctx.dir.join(&cfg.parquet);
        let overrides_path = ctx.dir.join(&cfg.overrides);
        let out = ctx.dir.join(&cfg.out);
        let inputs = cfg.finetype_inputs(ctx.dir);
        let nominations = inputs.nominations;
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let version = require_finetype(MIN_FINETYPE_VERSION, nominations.is_some(), ctx)?;
        if let Some(expect) = inputs.expect_version.as_deref() {
            require_exact_finetype_version(&version, expect)?;
        }

        let base = finetype_datapackage(&parquet, nominations.as_deref(), ctx)?;

        let overrides_text = std::fs::read_to_string(&overrides_path).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: read {}: {}",
                overrides_path.display(),
                e
            ))
        })?;
        let overrides: serde_json::Value = serde_json::from_str(&overrides_text).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: parse {}: {}",
                overrides_path.display(),
                e
            ))
        })?;

        let mut descriptor = merge_datapackage(base, &overrides)?;
        // Hold what the descriptor now claims to the rows it describes, before writing
        // it: a constraint, key or foreign key the data breaks stops the run here.
        let references = inputs.references.into_iter().collect();
        if let Err(found) = descriptor_check::hold(&descriptor, &parquet, &references) {
            return Err(fetch_failed(format!(
                "datapackage_describe: the descriptor does not hold over the data in {}; \
                 nothing was written. Fix the data, or the descriptor.overrides.json entry \
                 that claims more than it keeps.\n  {}",
                parquet.display(),
                found.join("\n  ")
            )));
        }
        // Stamped AFTER the merge, so a sidecar override cannot supply (or clobber)
        // the identity of the engine that actually ran — this field is machine-derived
        // like the rest of finetype's half of the descriptor, not hand-curated, and it
        // is what makes a descriptor produced by a superseded finetype distinguishable
        // from a current one just by reading the file.
        descriptor
            .as_object_mut()
            .expect("merge_datapackage always returns a JSON object")
            .insert(
                "x-finetype-version".to_string(),
                serde_json::Value::String(version),
            );

        let mut bytes = serde_json::to_vec_pretty(&descriptor).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: serialize {}: {}",
                out.display(),
                e
            ))
        })?;
        bytes.push(b'\n');
        std::fs::write(&out, &bytes).map_err(|e| {
            fetch_failed(format!(
                "datapackage_describe: write {}: {}",
                out.display(),
                e
            ))
        })?;

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}
