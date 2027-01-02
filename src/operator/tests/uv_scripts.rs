//! The `uv` operator: what a step must declare, its pinned script and its arguments.

use super::*;

// ─────────────────────────────────────────────────────────────────────────
// uv@1 — the two refusals that make it an operator rather than a `command:`,
// the dependency pin, and the argv.
//
// Each refusal below is driven from a config that is otherwise VALID, changed
// in exactly one way. That is the shape the mutation half of this work needs:
// the passing case and the refusing case differ by the one field under test,
// so a refusal that stops firing cannot be masked by a second defect.
// ─────────────────────────────────────────────────────────────────────────

/// A `with:` block that passes every check — the base each refusal mutates.
fn uv_ok() -> Value {
    serde_yaml::from_str(
        r#"
script: scripts/derive.py
sha256: "0000000000000000000000000000000000000000000000000000000000000000"
deps: ["duckdb==1.5.5"]
args: ["--db", "build/pipeline.duckdb"]
reads: ["build/crosswalk.parquet"]
produces: ["build/coverage.json"]
"#,
    )
    .unwrap()
}

/// The base config is genuinely accepted. Without this, every refusal below
/// could be firing for a reason that has nothing to do with the field it names.
#[test]
fn uv_accepts_a_fully_declared_step() {
    let assets = Uv.assets(&uv_ok()).expect("the base config must be valid");
    assert_eq!(assets.reads, vec!["build/crosswalk.parquet".to_string()]);
    assert_eq!(assets.produces, vec!["build/coverage.json".to_string()]);
}

/// Drop `reads:` from the base config and the operator refuses, naming the
/// field. A Python step invisible to staleness is the defect `uv@1` exists to
/// close, so it must not be expressible.
#[test]
fn uv_refuses_a_step_that_declares_no_reads() {
    let mut with = uv_ok();
    with.as_mapping_mut().unwrap().remove(Value::from("reads"));
    let err = Uv.assets(&with).unwrap_err().to_string();
    assert!(
        err.contains("`reads:` declares nothing"),
        "the refusal must name the field: {err}"
    );
    assert!(err.contains("asset graph"), "and say why it matters: {err}");
}

/// The same for `produces:`, which is the half that lets a step DOWNSTREAM of
/// this one go stale.
#[test]
fn uv_refuses_a_step_that_declares_no_produces() {
    let mut with = uv_ok();
    with.as_mapping_mut()
        .unwrap()
        .remove(Value::from("produces"));
    let err = Uv.assets(&with).unwrap_err().to_string();
    assert!(
        err.contains("`produces:` declares nothing"),
        "the refusal must name the field: {err}"
    );
}

/// `reads: []` costs exactly what an absent `reads:` costs — a step with no
/// edges — so it is refused identically. A rule that reads only for the key's
/// presence is a rule with one spelling of its own defect left open.
#[test]
fn uv_refuses_an_empty_reads_list_the_same_way_as_an_absent_one() {
    for yaml in ["reads: []", r#"reads: ["", "  "]"#] {
        let mut with = uv_ok();
        let empty: Value = serde_yaml::from_str(yaml).unwrap();
        let list = empty
            .as_mapping()
            .unwrap()
            .get(Value::from("reads"))
            .unwrap()
            .clone();
        with.as_mapping_mut()
            .unwrap()
            .insert(Value::from("reads"), list);
        let err = Uv.assets(&with).unwrap_err().to_string();
        assert!(
            err.contains("`reads:` declares nothing"),
            "`{yaml}` must be refused like an absent reads:, got: {err}"
        );
    }
}

/// Every spelling that leaves the resolver a choice, refused **by name** — and
/// the assertion is on the reason, not on the fact of a refusal.
///
/// The distinction is the whole test. `unpinned_dependency` is a ladder of
/// guards, and deleting any rung leaves a lower one catching the same input for a
/// different reason: strike `s.contains(';')` and an environment marker is caught
/// by the second-constraint rung instead, because `python_version < '3.13'`
/// carries a `<`. A test asserting only that the entry was refused is green
/// against every one of those deletions. The mutation gate found exactly that,
/// four rungs at once, and this is the repair — each row names the rung that is
/// supposed to catch it.
///
/// The property is about time, not style: a range resolves to whatever the index
/// holds on the day it runs, so two Runs a month apart install different code
/// while the manifest, the digest and the asset graph all read as unchanged.
#[test]
fn uv_refuses_every_unpinned_dependency_spelling_for_the_right_reason() {
    for (spec, rung) in [
        ("", "names no package"),
        (
            "duckdb==1.5.5; python_version < '3.13'",
            "environment marker",
        ),
        (
            "duckdb @ https://example.invalid/duckdb.whl",
            "direct reference",
        ),
        ("duckdb", "carries no `==`"),
        ("duckdb>=1.5.5", "carries no `==`"),
        ("duckdb<2", "carries no `==`"),
        ("duckdb~=1.5.5", "carries no `==`"),
        ("duckdb!=1.5.4", "carries no `==`"),
        ("duckdb>=1.5,<2", "carries no `==`"),
        ("duckdb==1.5.5,!=1.5.4", "exactly one `==`"),
        ("duckdb===1.5.5", "exactly one `==`"),
        ("duckdb[==1.5.5", "never closed"),
        ("duckdb[]==1.5.5", "not a list of extras"),
        ("duckdb[a b]==1.5.5", "not a list of extras"),
        ("[extras]==1.5.5", "not a distribution name"),
        ("duck db==1.5.5", "not a distribution name"),
        ("duckdb==", "nothing after it"),
        ("duckdb==1.5.*", "wildcard"),
        ("duckdb==1!5.5", "not a version"),
    ] {
        let why = unpinned_dependency(spec)
            .unwrap_or_else(|| panic!("`{spec}` leaves the version open and must be refused"));
        assert!(
            why.contains(rung),
            "`{spec}` must be refused for `{rung}`, not for: {why}"
        );

        // And the refusal reaches a manifest author with the entry quoted.
        let mut with = uv_ok();
        with.as_mapping_mut().unwrap().insert(
            Value::from("deps"),
            Value::Sequence(vec![Value::from(spec)]),
        );
        let err = Uv.assets(&with).unwrap_err().to_string();
        assert!(err.contains(rung), "the reason reaches the author: {err}");
        assert!(
            err.contains("package==version"),
            "and so does the pinned form: {err}"
        );
    }
}

/// The other direction, which matters as much: a rule that bites an honest pin
/// is worse than the gap it closes. Extras, epochs-free local versions and
/// pre-releases are all legitimate pins.
#[test]
fn uv_accepts_the_pinned_spellings() {
    for spec in [
        "duckdb==1.5.5",
        "pandas==2.2.3",
        "tomli_w==1.2.0",
        "tomli-w==1.2.0",
        "pydantic[email]==2.9.2",
        "torch==2.4.0+cpu",
        "numpy==2.0.0rc1",
        "  duckdb==1.5.5  ",
    ] {
        assert_eq!(
            unpinned_dependency(spec),
            None,
            "`{spec}` is a pin and must be accepted"
        );
    }
}

/// A blank `script:` names no file, so it is refused rather than turned into a
/// `dir.join("")` that resolves to the protocol directory itself.
#[test]
fn uv_refuses_a_blank_script() {
    for spelling in ["", "   "] {
        let mut with = uv_ok();
        with.as_mapping_mut()
            .unwrap()
            .insert(Value::from("script"), Value::from(spelling));
        let err = Uv.assets(&with).unwrap_err().to_string();
        assert!(
            err.contains("`script:` is blank"),
            "a blank script must be refused, got: {err}"
        );
    }
}

/// `sha256:` is compared as text against a lowercase hex digest, so anything
/// that is not one is refused at load rather than mismatching at run.
#[test]
fn uv_refuses_a_sha256_that_is_not_lowercase_hex() {
    for (digest, expect) in [
        ("deadbeef", "64 hex characters"),
        (
            "00000000000000000000000000000000000000000000000000000000000000zz",
            "64 hex characters",
        ),
        (
            "ABCDEF0000000000000000000000000000000000000000000000000000000000",
            "lowercase",
        ),
    ] {
        let mut with = uv_ok();
        with.as_mapping_mut()
            .unwrap()
            .insert(Value::from("sha256"), Value::from(digest));
        let err = Uv.assets(&with).unwrap_err().to_string();
        assert!(
            err.contains(expect),
            "`{digest}` must be refused for {expect}, got: {err}"
        );
    }
}

/// `run` validates again rather than trusting that manifest load did.
///
/// It is not redundant and it is not covered by the load-time tests: those call
/// `assets`, and neutering `run`'s own `cfg.validate()?` left all of them green.
/// A caller that reaches `run` without going through manifest validation — a
/// generated step, a future embedding of the engine — would otherwise spawn `uv`
/// on a config the operator has already decided is not expressible.
#[test]
fn uv_run_refuses_an_invalid_config_rather_than_spawning() {
    let mut with = uv_ok();
    with.as_mapping_mut().unwrap().remove(Value::from("reads"));
    let tmp = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let err = Uv
        .run(&with, &test_ctx(tmp.path(), &env))
        .expect_err("run must refuse a config assets() would have refused");
    assert!(
        err.to_string().contains("`reads:` declares nothing"),
        "and refuse it for the same reason: {err}"
    );
    assert!(
        matches!(err, Error::ManifestValidation(_)),
        "a config defect is a validation error wherever it is caught"
    );
}

/// A Run whose script bytes differ from the pin refuses BEFORE `uv` is spawned,
/// and the message carries the step, the digest expected and the digest found —
/// so re-pinning is a copy-paste rather than a hunt.
#[test]
fn uv_refuses_a_script_whose_bytes_do_not_match_the_pin() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
    let body = b"print('hello')\n";
    std::fs::write(tmp.path().join("scripts/derive.py"), body).unwrap();
    let real = crate::state::content_hash(body);

    let cfg = UvConfig::parse(&uv_ok()).unwrap();
    let err = uv_invocation(&cfg, tmp.path()).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("uv"), "names the step: {msg}");
    assert!(
        msg.contains(&"0".repeat(64)),
        "names the digest the manifest pinned: {msg}"
    );
    assert!(msg.contains(&real), "names the digest found: {msg}");

    // Non-retryable: a script whose bytes disagree with the manifest will
    // disagree again, so a Protocol carrying `defaults.retry` must not pay its
    // backoff three times to be told the same thing.
    assert!(
        matches!(err, Error::StepExecution { .. }),
        "a digest mismatch is deterministic, so it is not a retryable failure"
    );

    // And with the digest corrected, the same config builds an invocation.
    let mut with = uv_ok();
    with.as_mapping_mut()
        .unwrap()
        .insert(Value::from("sha256"), Value::from(real.as_str()));
    let cfg = UvConfig::parse(&with).unwrap();
    uv_invocation(&cfg, tmp.path()).expect("the pin now matches the bytes");
}

/// The hole a byte digest structurally cannot close: `uv run --script` reads the
/// script's OWN PEP 723 header and installs what it names, in addition to every
/// `--with`. So a step declaring no `deps:` at all, with its script pinned
/// byte-for-byte, could resolve an unpinned package on the day it ran — because
/// the unpinned declaration is part of the bytes the digest pins.
///
/// Reproduced end to end before this test existed, with a header reading
/// `dependencies = ["iniconfig"]`: `arc run` installed one and succeeded.
#[test]
fn uv_refuses_an_unpinned_dependency_declared_inside_the_script() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
    let body = "# /// script\n# requires-python = \">=3.12\"\n# dependencies = [\n#   \"iniconfig\",\n# ]\n# ///\nprint('hi')\n";
    std::fs::write(tmp.path().join("scripts/derive.py"), body).unwrap();

    let mut with = uv_ok();
    with.as_mapping_mut().unwrap().insert(
        Value::from("sha256"),
        Value::from(crate::state::content_hash(body.as_bytes())),
    );
    // No `deps:` at all — the manifest is silent, which is exactly the case the
    // digest was assumed to cover.
    with.as_mapping_mut().unwrap().remove(Value::from("deps"));
    let cfg = UvConfig::parse(&with).unwrap();
    let err = uv_invocation(&cfg, tmp.path()).unwrap_err().to_string();
    assert!(err.contains("iniconfig"), "names the entry: {err}");
    assert!(err.contains("PEP 723"), "and where it came from: {err}");

    // And a PINNED one in the same place is accepted, so the rule is about the pin
    // rather than about the block.
    let pinned = body.replace("\"iniconfig\"", "\"iniconfig==2.0.0\"");
    std::fs::write(tmp.path().join("scripts/derive.py"), &pinned).unwrap();
    let mut with = uv_ok();
    with.as_mapping_mut().unwrap().insert(
        Value::from("sha256"),
        Value::from(crate::state::content_hash(pinned.as_bytes())),
    );
    with.as_mapping_mut().unwrap().remove(Value::from("deps"));
    let cfg = UvConfig::parse(&with).unwrap();
    uv_invocation(&cfg, tmp.path()).expect("a pinned PEP 723 dependency is fine");
}

/// A block this operator cannot read is refused, not ignored — what it cannot see,
/// `uv` installs anyway.
#[test]
fn uv_refuses_a_pep_723_block_it_cannot_read() {
    for (label, body) in [
        (
            "never closed",
            "# /// script\n# dependencies = [\n#   \"x==1\",\n# ]\nprint('hi')\n",
        ),
        (
            "unterminated string",
            "# /// script\n# dependencies = [\n#   \"x==1,\n# ]\n# ///\nprint('hi')\n",
        ),
        (
            "list not closed",
            "# /// script\n# dependencies = [\n#   \"x==1\",\n# ///\nprint('hi')\n",
        ),
        // The block runs to END OF FILE. This is the case the `!closed` branch
        // exists for, and it is NOT the same as the first: there the loop meets a
        // non-comment line and refuses on that, so returning an empty list at
        // end-of-file was invisible until this row. The dependency here is PINNED
        // on purpose, so the only thing that can refuse it is the unclosed block.
        (
            "closes at end of file",
            "# /// script\n# dependencies = [\n#   \"x==1\",\n# ]\n",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
        std::fs::write(tmp.path().join("scripts/derive.py"), body).unwrap();
        let mut with = uv_ok();
        with.as_mapping_mut().unwrap().insert(
            Value::from("sha256"),
            Value::from(crate::state::content_hash(body.as_bytes())),
        );
        let cfg = UvConfig::parse(&with).unwrap();
        let err = uv_invocation(&cfg, tmp.path()).unwrap_err().to_string();
        assert!(
            err.contains("PEP 723"),
            "`{label}` must be refused as an unreadable block, got: {err}"
        );
    }
}

/// The parser reads the block and only the block. Each case is a shape that would
/// let an unpinned dependency through if it were read wrongly.
#[test]
fn script_declared_dependencies_reads_the_block_and_nothing_else() {
    // No block at all.
    assert_eq!(
        script_declared_dependencies("print('hi')\n").unwrap(),
        Vec::<String>::new()
    );
    // A block with no dependencies key.
    assert_eq!(
        script_declared_dependencies("# /// script\n# requires-python = \">=3.12\"\n# ///\n")
            .unwrap(),
        Vec::<String>::new()
    );
    // The real shape, single and double quoted, across lines.
    assert_eq!(
        script_declared_dependencies(
            "# /// script\n# dependencies = [\n#   \"duckdb==1.5.5\",\n#   'numpy==2.0.0',\n# ]\n# ///\n"
        )
        .unwrap(),
        vec!["duckdb==1.5.5".to_string(), "numpy==2.0.0".to_string()]
    );
    // A mention of the opener inside prose is not the block — it is not at a line
    // start, so it is not read.
    assert_eq!(
        script_declared_dependencies("x = \"# /// script\"\n").unwrap(),
        Vec::<String>::new()
    );
    // A key that merely starts with `dependencies` is not the list.
    assert!(
        script_declared_dependencies("# /// script\n# dependencies_note = \"see below\"\n# ///\n")
            .is_err()
            || script_declared_dependencies(
                "# /// script\n# dependencies_note = \"see below\"\n# ///\n"
            )
            .unwrap()
            .is_empty()
    );
}

/// A script that is not on disk is the same class — deterministic, so
/// non-retryable — and the message says this operator does not fetch one.
#[test]
fn uv_refuses_a_script_that_is_not_on_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = UvConfig::parse(&uv_ok()).unwrap();
    let err = uv_invocation(&cfg, tmp.path()).unwrap_err();
    assert!(
        matches!(err, Error::StepExecution { .. }),
        "a missing script is not retryable"
    );
    let msg = err.to_string();
    assert!(msg.contains("scripts/derive.py"), "names the script: {msg}");
    // Pinned at the WORDING, not merely at the type. Letting the read error fall
    // through would hash empty bytes instead, and the digest mismatch that
    // followed is also a `StepExecution` that also names the script — so an
    // assertion on either of those alone cannot tell a missing file from an
    // edited one, and would tell the reader the wrong thing about their tree.
    assert!(
        msg.contains("is not readable"),
        "says the file is absent rather than reporting a digest mismatch \
             against empty bytes: {msg}"
    );
    assert!(
        !msg.contains("does not match the digest"),
        "a missing script is not a pin failure: {msg}"
    );
}

/// Every `--with` precedes `--script`, and the script's own arguments follow
/// the path. `uv` reads `--with` as its own flag and everything after the
/// script path as the script's, so this order is not cosmetic.
#[test]
fn uv_op_args_put_every_with_before_the_script() {
    assert_eq!(
        uv_op_args(
            "/cache/derive.py",
            &["duckdb==1.5.5".to_string(), "tomli_w==1.2.0".to_string()],
            &["--db".to_string(), "build/p.duckdb".to_string()],
        ),
        vec![
            "run",
            "--with",
            "duckdb==1.5.5",
            "--with",
            "tomli_w==1.2.0",
            "--script",
            "/cache/derive.py",
            "--db",
            "build/p.duckdb",
        ]
    );
}

/// With no dependencies the argv is exactly what the frozen-script operators
/// build, so `uv@1` is the same substrate rather than a parallel one.
#[test]
fn uv_op_args_with_no_deps_match_the_frozen_script_invocation() {
    assert_eq!(
        uv_op_args("/cache/derive.py", &[], &["--x".to_string()]),
        uv_run_args("/cache/derive.py", &["--x".to_string()])
    );
}

/// The declared names carry the kind their spelling implies — the same rule a
/// manifest `depends_on:` gets, because these are strings a human wrote with
/// no parser behind them.
#[test]
fn uv_declares_the_kind_each_name_spells() {
    let with: Value = serde_yaml::from_str(
        r#"
script: s.py
sha256: "0000000000000000000000000000000000000000000000000000000000000000"
reads: ["build/in.parquet", "build/parts/", "build/shards/*.parquet"]
produces: ["build/out.json"]
"#,
    )
    .unwrap();
    let assets = Uv.assets(&with).unwrap();
    use crate::asset_kind::AssetKind;
    assert_eq!(assets.kinds["build/in.parquet"], AssetKind::File);
    assert_eq!(assets.kinds["build/parts/"], AssetKind::Directory);
    assert_eq!(assets.kinds["build/shards/*.parquet"], AssetKind::Pattern);
    assert_eq!(assets.kinds["build/out.json"], AssetKind::File);
}

#[test]
fn uv_refuses_script_paths_outside_the_protocol_folder() {
    let root = tempfile::tempdir().unwrap();
    let proto = root.path().join("proto");
    std::fs::create_dir_all(proto.join("scripts")).unwrap();
    let body = b"print('outside')\n";
    let outside = root.path().join("outside.py");
    std::fs::write(&outside, body).unwrap();
    let digest = crate::state::content_hash(body);

    for bad_script in ["../outside.py".to_string(), outside.display().to_string()] {
        let mut with = uv_ok();
        let map = with.as_mapping_mut().unwrap();
        map.insert(Value::from("script"), Value::from(bad_script.as_str()));
        map.insert(Value::from("sha256"), Value::from(digest.as_str()));
        let cfg = UvConfig::parse(&with).unwrap();
        let err = uv_invocation(&cfg, &proto).unwrap_err().to_string();
        assert!(
            err.contains("resolves outside the Protocol folder"),
            "`{bad_script}` must be refused as outside: {err}"
        );
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, proto.join("scripts/escape.py")).unwrap();
        let mut with = uv_ok();
        let map = with.as_mapping_mut().unwrap();
        map.insert(Value::from("script"), Value::from("scripts/escape.py"));
        map.insert(Value::from("sha256"), Value::from(digest.as_str()));
        let cfg = UvConfig::parse(&with).unwrap();
        let err = uv_invocation(&cfg, &proto).unwrap_err().to_string();
        assert!(
            err.contains("cannot be resolved inside the Protocol folder"),
            "escaping symlink must be refused: {err}"
        );
    }
}
