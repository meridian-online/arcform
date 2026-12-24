//! `umap_project` and `text_embed`: their settings, their scripts and what they declare.

use super::*;

#[test]
fn umap_project_is_in_catalog_and_versioned() {
    let op = resolve("umap_project@1").expect("umap_project is in the catalog");
    assert_eq!(op.name(), "umap_project");
    assert_eq!(op.version(), semver::Version::new(1, 2, 1));
    // No feature gate: a consumer built without `http-fetch` still resolves it.
    assert!(
        catalog().iter().any(|o| o.name() == "umap_project"),
        "umap_project must be in the catalog unconditionally"
    );
}

/// 1.1.0 added `nominations:`; 1.2.0 holds the descriptor to the data, refuses an
/// overrides entry it did not apply and marks curated constraints. `@1` must still resolve, which is what keeps the
/// four published Protocols and every manifest string in the tests loading.
#[test]
fn datapackage_describe_is_in_catalog_and_versioned() {
    let op = resolve("datapackage_describe@1").expect("datapackage_describe@1 resolves");
    assert_eq!(op.name(), "datapackage_describe");
    assert_eq!(op.version(), semver::Version::new(1, 2, 0));
}

#[test]
fn text_embed_is_in_catalog_and_versioned() {
    let op = resolve("text_embed@1").expect("text_embed is in the catalog");
    assert_eq!(op.name(), "text_embed");
    assert_eq!(op.version(), semver::Version::new(1, 0, 0));
    assert!(
        catalog().iter().any(|o| o.name() == "text_embed"),
        "text_embed must be in the catalog unconditionally"
    );
}

/// The merged name is GONE, not aliased. It named two jobs, so a manifest asking
/// for it cannot be served correctly by either half — and an alias that quietly
/// resolved to one of them would hand a Protocol a step it did not ask for. The
/// refusal is the operator-unknown one, which names the catalog.
#[test]
fn the_name_that_covered_two_jobs_resolves_to_nothing() {
    for reference in ["embed_project", "embed_project@1"] {
        // `expect_err` needs `Debug` on the Ok side and `&dyn Operator` has none,
        // so the success case is spelled out — which also lets it report WHICH
        // operator answered to the merged name.
        let err = match resolve(reference) {
            Ok(op) => panic!(
                "`{reference}` named two jobs and must no longer resolve, but it \
                     resolved to `{}`",
                op.name()
            ),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("unknown operator 'embed_project'"),
            "the refusal names the operator that is gone: {err}"
        );
    }
    assert!(
        !catalog().iter().any(|o| o.name() == "embed_project"),
        "no catalog entry may still carry the merged name"
    );
}

/// The load-time half of the no-model guarantee, and the half CI can run: the projection declares an
/// input and an output and NOTHING ELSE. No model asset appears in the graph
/// because none is needed — a step that placed numbers on a map by way of a model
/// would still be two jobs.
#[test]
fn umap_project_declares_one_input_and_one_output_and_no_model() {
    let with: Value = serde_yaml::from_str(
        "input: build/homes.parquet\ncolumns: [longitude, latitude]\nout: build/mapped.parquet",
    )
    .unwrap();
    let assets = assets_for("umap_project", Some(&with)).unwrap();
    assert_eq!(assets.reads, vec!["build/homes.parquet"]);
    assert_eq!(assets.produces, vec!["build/mapped.parquet"]);
    assert_eq!(
        assets.kinds.get("build/homes.parquet"),
        Some(&crate::asset_kind::AssetKind::File)
    );
    assert_eq!(
        assets.kinds.get("build/mapped.parquet"),
        Some(&crate::asset_kind::AssetKind::File)
    );
    assert!(
        !assets
            .kinds
            .values()
            .any(|k| *k == crate::asset_kind::AssetKind::Directory),
        "the projection reads no model directory — it takes numbers that already \
             exist: {:?}",
        assets.kinds
    );
}

/// The same no-model guarantee at the config level. `deny_unknown_fields` is what makes this a refusal
/// rather than a field silently ignored: a manifest carried over from the merged
/// operator stops at load, naming the field, instead of quietly projecting
/// without embedding anything.
#[test]
fn umap_project_refuses_the_fields_that_belonged_to_the_other_job() {
    let base = "input: i.parquet\ncolumns: [lon, lat]\nout: o.parquet\n";
    for orphan in ["text_column: description", "model: models/potion"] {
        let with: Value = serde_yaml::from_str(&format!("{base}{orphan}")).unwrap();
        let err = assets_for("umap_project", Some(&with))
            .expect_err(&format!("`{orphan}` is meaningless to a projection"));
        let field = orphan.split(':').next().unwrap();
        assert!(
            err.to_string().contains(field),
            "the refusal names the field that does not belong: {err}"
        );
    }
}

/// The embedding step carries no projection knob, for the same reason: a field
/// that cannot change what the step produces must not be settable on it.
#[test]
fn text_embed_refuses_the_fields_that_belonged_to_the_other_job() {
    let base = "input: i.parquet\ntext_column: t\nextension: e\nout: o.parquet\n";
    for orphan in ["neighbors: 15", "min_dist: 0.1", "metric: cosine"] {
        let with: Value = serde_yaml::from_str(&format!("{base}{orphan}")).unwrap();
        let err = assets_for("text_embed", Some(&with))
            .expect_err(&format!("`{orphan}` is meaningless to an embedding"));
        let field = orphan.split(':').next().unwrap();
        assert!(
            err.to_string().contains(field),
            "the refusal names the field that does not belong: {err}"
        );
    }
}

#[test]
fn umap_project_rejects_bad_config() {
    for missing in [
        "columns: [lon]\nout: o",
        "input: i\nout: o",
        "input: i\ncolumns: [lon]",
    ] {
        let with: Value = serde_yaml::from_str(missing).unwrap();
        assert!(
            assets_for("umap_project", Some(&with)).is_err(),
            "a `with:` block missing a required field must not load: {missing}"
        );
    }
    let bogus: Value = serde_yaml::from_str("input: i\ncolumns: [lon]\nout: o\nbogus: 1").unwrap();
    assert!(assets_for("umap_project", Some(&bogus)).is_err());
    // `columns:` is a list of names, not one name.
    let scalar: Value = serde_yaml::from_str("input: i\ncolumns: lon\nout: o").unwrap();
    assert!(
        assets_for("umap_project", Some(&scalar)).is_err(),
        "`columns:` takes a sequence — a bare string must not load"
    );
}

/// Everything decidable from the manifest alone is refused at load rather than an
/// hour into a run.
#[test]
fn umap_project_refuses_a_setting_that_cannot_make_a_map() {
    let base = "input: i\nout: o\n";
    for (extra, expected) in [
        ("columns: []", "is empty"),
        ("columns: [lon, lat, lon]", "more than once"),
        ("columns: [lon]\nneighbors: 1", "below 2"),
        ("columns: [lon]\nneighbors: 0", "below 2"),
        ("columns: [lon]\nmin_dist: 1.0", "outside [0, 1)"),
        ("columns: [lon]\nmin_dist: -0.1", "outside [0, 1)"),
        ("columns: [lon]\nmetric: manhattan", "euclidean or cosine"),
    ] {
        let with: Value = serde_yaml::from_str(&format!("{base}{extra}")).unwrap();
        let err = assets_for("umap_project", Some(&with))
            .expect_err(&format!("`{extra}` must be refused at load"));
        assert!(
            err.to_string().contains(expected),
            "`{extra}` must be refused naming the bound, got: {err}"
        );
    }
    // The settings that ARE usable must still load.
    for extra in [
        "columns: [lon]",
        "columns: [lon, lat]",
        "columns: [lon]\nneighbors: 2",
        "columns: [lon]\nmin_dist: 0.0",
        "columns: [lon]\nmin_dist: 0.999",
        "columns: [lon]\nmetric: euclidean",
        "columns: [lon]\nmetric: cosine",
    ] {
        let with: Value = serde_yaml::from_str(&format!("{base}{extra}")).unwrap();
        assert!(
            assets_for("umap_project", Some(&with)).is_ok(),
            "`{extra}` is a usable setting and must load"
        );
    }
}

/// Unset knobs are OMITTED from the argv entirely, so the frozen script's own
/// defaults stay the single place they are written down.
#[test]
fn umap_project_args_omit_the_knobs_the_manifest_did_not_set() {
    assert_eq!(
        umap_project_args(
            "h.parquet",
            &["longitude".to_string(), "latitude".to_string()],
            "o.parquet",
            None,
            None,
            None,
            None,
        ),
        vec![
            "--input",
            "h.parquet",
            "--column",
            "longitude",
            "--column",
            "latitude",
            "--out",
            "o.parquet",
        ],
    );
}

#[test]
fn umap_project_args_pass_every_column_and_knob_through() {
    assert_eq!(
        umap_project_args(
            "h.parquet",
            &[
                "longitude".to_string(),
                "latitude".to_string(),
                "median_income".to_string(),
            ],
            "o.parquet",
            Some("homes.fit"),
            Some(30),
            Some(0.25),
            Some("cosine"),
        ),
        vec![
            "--input",
            "h.parquet",
            "--column",
            "longitude",
            "--column",
            "latitude",
            "--column",
            "median_income",
            "--out",
            "o.parquet",
            "--fit",
            "homes.fit",
            "--neighbors",
            "30",
            "--min-dist",
            "0.25",
            "--metric",
            "cosine",
        ],
    );
}

/// What is handed to `uv`, decided without spawning it: the frozen script is
/// materialised, it is named first, and the bytes on disk are the bytes `@1`
/// addresses. This is the half of `run` a machine with no `uv` can still check.
///
/// All three optional knobs are set here, to distinct non-default values, rather
/// than left unset as an argv-builder test alone would: `umap_project_args_*`
/// already proves the pure builder emits the right flags when handed values
/// directly, but nothing before this test drove the WIRING between a parsed
/// config and that builder — `cfg.neighbors`, `cfg.min_dist` and
/// `cfg.metric.as_deref()` at the call site in `umap_project_invocation`. A config
/// with every knob unset cannot tell "threaded" from "silently dropped", because
/// omitted-and-defaulted look identical in the argv: setting all three here is
/// what makes this test redden if any one of the three is replaced with `None` or
/// a constant at that call site.
#[test]
fn umap_project_invocation_materialises_the_frozen_script_and_names_it() {
    let tmp = tempfile::tempdir().unwrap();
    let with: Value = serde_yaml::from_str(
        "input: build/homes.parquet\ncolumns: [longitude, latitude]\nout: build/mapped.parquet\nneighbors: 30\nmin_dist: 0.25\nmetric: cosine",
    )
    .unwrap();
    let cfg = UmapProjectConfig::parse(&with).unwrap();
    let args = umap_project_invocation(&cfg, tmp.path()).expect("a projection proceeds");

    assert_eq!(args[0], "run");
    assert_eq!(args[1], "--script");
    let script = std::path::Path::new(&args[2]);
    assert_eq!(
        std::fs::read_to_string(script).unwrap(),
        UMAP_PROJECT_PY,
        "`op@1` addresses the embedded bytes: what lands on disk is what is \
             compiled in, not a script found by path"
    );
    assert_eq!(
        &args[3..],
        [
            "--input",
            &tmp.path().join("build/homes.parquet").display().to_string(),
            "--column",
            "longitude",
            "--column",
            "latitude",
            "--out",
            &tmp.path()
                .join("build/mapped.parquet")
                .display()
                .to_string(),
            "--neighbors",
            "30",
            "--min-dist",
            "0.25",
            "--metric",
            "cosine",
        ],
        "every path reaches the script resolved against the protocol directory, \
             and `neighbors:`, `min_dist:` and `metric:` reach the invocation with the \
             values the manifest set — not just the values `umap_project_args` would \
             emit if handed them directly"
    );
    assert!(
        tmp.path().join("build").is_dir(),
        "the output's parent directory is created before the script is asked to \
             write into it"
    );
}

/// The load-time half of the persisted fit, and the half CI can run: a Protocol
/// that sets `fit:` puts the fitted projection in the asset graph on BOTH sides of
/// the step.
///
/// Asserting membership is not enough on its own and the shape of this test says
/// why. `reads` alone would declare a dependency on a file nothing is answerable
/// for; `produces` alone would hash the bytes without saying the step consumes
/// them. So both lists are checked for the name, the `out` and `input` entries
/// are checked to still be exactly where they were (a fit that displaced the
/// output would pass a looser `contains`), and the kind is checked — a fit
/// declared as anything but a File would be hashed by the wrong branch of
/// `produced_artifact_hash` and a missing one would read as unchanged.
#[test]
fn umap_project_declares_the_fit_it_reads_and_the_fit_it_writes() {
    let with: Value = serde_yaml::from_str(
        "input: build/homes.parquet\ncolumns: [longitude, latitude]\n\
             out: build/mapped.parquet\nfit: build/homes.fit",
    )
    .unwrap();
    let assets = assets_for("umap_project", Some(&with)).unwrap();
    assert_eq!(
        assets.reads,
        vec!["build/homes.parquet", "build/homes.fit"],
        "a persisted fit is something this step CONSUMES — a second run reads it \
             rather than refitting"
    );
    assert_eq!(
        assets.produces,
        vec!["build/mapped.parquet", "build/homes.fit"],
        "and something it WRITES — the first run creates it, and deleting it has \
             to mark the step stale rather than reading as a clean run"
    );
    assert_eq!(
        assets.kinds.get("build/homes.fit"),
        Some(&crate::asset_kind::AssetKind::File),
        "the fit is one file: a Directory or Pattern kind would be hashed by a \
             branch that cannot see its bytes"
    );
}

/// The control for the test above, and the compatibility claim the version bump
/// rests on: a Protocol that sets no `fit:` declares exactly what it declared
/// before the field existed. Without this, "the fit is in the graph" could be
/// satisfied by a graph that always carries one, which would put a file no
/// Protocol asked for into every projection's artifact hash and force a permanent
/// refit.
#[test]
fn umap_project_without_a_fit_declares_no_extra_asset() {
    let with: Value = serde_yaml::from_str(
        "input: build/homes.parquet\ncolumns: [longitude, latitude]\n\
             out: build/mapped.parquet",
    )
    .unwrap();
    let assets = assets_for("umap_project", Some(&with)).unwrap();
    assert_eq!(assets.reads, vec!["build/homes.parquet"]);
    assert_eq!(assets.produces, vec!["build/mapped.parquet"]);
    assert_eq!(
        assets.kinds.len(),
        2,
        "no `fit:` is no third asset: {:?}",
        assets.kinds
    );
}

/// The other end of the same wire: `fit:` reaches the script's argv, resolved
/// against the protocol directory exactly as `input:` and `out:` are, and its
/// parent directory exists before the script is asked to write into it.
///
/// A separate directory from the output's on purpose. With both under `build/`,
/// the `create_dir_all` for `out` would make the assertion below pass whether or
/// not the fit's own parent was ever created — which is the case that bites a
/// Protocol keeping its fits somewhere other than beside its Parquet, and the
/// exact shape of a test that is green because something else did the work.
#[test]
fn umap_project_invocation_passes_the_fit_resolved_against_the_protocol_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let with: Value = serde_yaml::from_str(
        "input: build/homes.parquet\ncolumns: [longitude, latitude]\n\
             out: build/mapped.parquet\nfit: fits/homes.fit",
    )
    .unwrap();
    let cfg = UmapProjectConfig::parse(&with).unwrap();
    let args = umap_project_invocation(&cfg, tmp.path()).expect("a projection proceeds");

    let fit = tmp.path().join("fits/homes.fit").display().to_string();
    let at = args
        .iter()
        .position(|a| a == "--fit")
        .expect("a manifest that sets `fit:` reaches the script with --fit");
    assert_eq!(
        args[at + 1],
        fit,
        "the fit is resolved against the protocol directory, not passed through \
             as the manifest spelled it — a relative path would land wherever `uv` \
             happened to be started from"
    );
    assert!(
        tmp.path().join("fits").is_dir(),
        "the fit's own parent directory is created before the script is asked to \
             write into it, even when it is not the output's"
    );
}

/// The frozen-script path and the operator's own `version()` agree.
///
/// Three literals say what version this operator is — `version()`, the string
/// `umap_project_invocation` hands `materialize_frozen_script`, and the test-only
/// [`UMAP_PROJECT_CACHE_DIR`] — and nothing but this test stops them drifting. The
/// cost of drift is quiet: a bump applied to `version()` alone would leave two
/// releases of the script sharing one cache directory, which is precisely what
/// `op@<version>` addressing exact bytes exists to prevent.
#[test]
fn umap_project_materialises_its_script_under_its_own_version() {
    let tmp = tempfile::tempdir().unwrap();
    let with: Value =
        serde_yaml::from_str("input: i.parquet\ncolumns: [longitude]\nout: o.parquet").unwrap();
    let cfg = UmapProjectConfig::parse(&with).unwrap();
    let args = umap_project_invocation(&cfg, tmp.path()).expect("a projection proceeds");
    let version = resolve("umap_project@1").unwrap().version().to_string();
    let expected = format!("arcform-op-umap_project-{version}");
    assert_eq!(
        expected, UMAP_PROJECT_CACHE_DIR,
        "the cache-directory trap has to name the version the operator reports, \
             or the tests that drive the cache stop biting the real path"
    );
    assert!(
        std::path::Path::new(&args[2])
            .parent()
            .unwrap()
            .ends_with(&expected),
        "the script materialises under the operator's own version; got {}",
        args[2]
    );
}

/// A setting outside its bounds stops the step, not just the manifest load. `run`
/// re-validates rather than trusting that `assets` was called first — nothing in
/// the trait says it was.
#[test]
fn umap_project_run_refuses_an_out_of_range_knob() {
    let tmp = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(tmp.path(), &env);
    let with: Value = serde_yaml::from_str(
        "input: homes.parquet\ncolumns: [longitude]\nout: out.parquet\nneighbors: 1",
    )
    .unwrap();
    let err = UmapProject
        .run(&with, &ctx)
        .expect_err("`neighbors: 1` cannot make a map and must stop the step");
    assert!(
        err.to_string().contains("below 2"),
        "the refusal names the bound: {err}"
    );
}

/// The script cache is where `?` earns its keep, and both of its failure paths are
/// driven here for real rather than reasoned about — for BOTH uv-run operators
/// this change adds, through `Operator::run` rather than through the invocation
/// helper directly.
///
/// `materialize_frozen_script` fails two ways — the cache directory cannot be
/// created, or the script cannot be written inside it — and a `?` that folded
/// either into `PathBuf::default()` would hand `uv` an empty `--script` path.
/// That is not a quieter error: measured on 2026-08-24, `uv run --script ""` with
/// `current_dir` set to the Protocol directory runs `<protocol>/__main__.py` if one
/// exists and EXITS 0 — a failed step reported as a success, executing whatever is
/// in the Protocol directory, with no output written.
///
/// THROUGH `run`, and per operator, because that is what the coverage is about.
/// The helper is shared, so one test over one operator's invocation function looks
/// like enough; it is not. Each operator has its own `?` on the helper and its own
/// `?` on the invocation call inside `run`, and the mutation gate rewrote three of
/// those four lines with the suite still green when this test drove only
/// `umap_project_invocation` directly. Reaching them means entering at `run`.
///
/// IN A CHILD PROCESS, and that is the whole reason this test looks the way it
/// does. The cache path comes from `std::env::temp_dir()`, which reads `TMPDIR`;
/// `TMPDIR` is process-global and the suite is threaded, so setting it in-process
/// would reach every other test running at that moment. Re-executing this binary
/// with `TMPDIR` pointed at a booby-trapped directory is the isolation. If a trap
/// ever stops biting — because the cache path is spelled differently — the child's
/// `expect_err` fires and this goes red; it cannot go quietly green.
///
/// No child reaches `uv`: the `?` short-circuits before the spawn, which is why
/// this runs on a CI machine that has none.
#[test]
fn a_script_cache_that_cannot_be_written_stops_the_step() {
    // The child half: TMPDIR is already trapped, so materialising must fail. Which
    // operator to drive arrives in the same variable that marks this as the child.
    if let Ok(which) = std::env::var("ARC_SCRIPT_CACHE_TRAP") {
        let protocol = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let ctx = test_ctx(protocol.path(), &env);
        let (err, cache_dir) = match which.as_str() {
            "umap_project" => {
                let with: Value = serde_yaml::from_str(
                    "input: homes.parquet\ncolumns: [longitude]\nout: out.parquet",
                )
                .unwrap();
                (
                    UmapProject
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    UMAP_PROJECT_CACHE_DIR,
                )
            }
            "text_embed" => {
                // The extension check runs BEFORE the script is materialised, so it
                // has to pass or the refusal under test is never reached.
                std::fs::write(protocol.path().join("subtoken.ext"), b"not real").unwrap();
                let with: Value = serde_yaml::from_str(
                    "input: corpus.parquet\ntext_column: description\nextension: subtoken.ext\nout: out.parquet",
                )
                .unwrap();
                (
                    TextEmbed
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    TEXT_EMBED_CACHE_DIR,
                )
            }
            "splink" => {
                let with: Value = serde_yaml::from_str(
                    "inputs: [{role: left, path: in.parquet}]\nmodel: model.json\nout: out.parquet",
                )
                .unwrap();
                (
                    Splink
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    SPLINK_CACHE_DIR,
                )
            }
            "ydf" => {
                let with: Value =
                    serde_yaml::from_str("train: in.parquet\nlabel: kind\nout: out.parquet")
                        .unwrap();
                (
                    Ydf.run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    YDF_CACHE_DIR,
                )
            }
            "statsforecast" => (
                Statsforecast
                    .run(&statsforecast_with(""), &ctx)
                    .expect_err("a script cache that cannot be written must stop the step"),
                STATSFORECAST_CACHE_DIR,
            ),
            "surprise" => (
                Surprise
                    .run(&surprise_with(""), &ctx)
                    .expect_err("a script cache that cannot be written must stop the step"),
                SURPRISE_CACHE_DIR,
            ),
            "dlt" => {
                let with: Value = serde_yaml::from_str(
                    "source: {client: {base_url: 'https://api.example.org/'}, resources: [r]}\nout: out.jsonl",
                )
                .unwrap();
                (
                    Dlt.run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    DLT_CACHE_DIR,
                )
            }
            "frictionless_validate" => {
                let with: Value = serde_yaml::from_str("descriptor: datapackage.json").unwrap();
                (
                    FrictionlessValidate
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    FRICTIONLESS_VALIDATE_CACHE_DIR,
                )
            }
            other => panic!("no operator called `{other}` to drive"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains(cache_dir),
            "the refusal names the cache it could not write: {msg}"
        );
        return;
    }

    // The parent half: trap the cache two ways per operator and re-run this one
    // test under each.
    //
    // `arcform-op-<name>-1.0.0` as a regular FILE blocks `create_dir_all`; as a
    // directory holding a DIRECTORY called `<name>.py`, it lets the directory be
    // created and blocks the write instead.
    //
    // `--exact` matches the test's FULL path, so the module prefix is not optional.
    // Getting it wrong does not fail — libtest runs zero tests and exits 0 — which
    // is why the assertion below reads what the child REPORTED and not only how it
    // exited. A child that ran nothing is not a child that passed.
    const CHILD: &str = "operator::tests::umap_and_text_embed::a_script_cache_that_cannot_be_written_stops_the_step";

    for (operator, cache_dir, script) in [
        ("umap_project", UMAP_PROJECT_CACHE_DIR, "umap_project.py"),
        ("text_embed", TEXT_EMBED_CACHE_DIR, "text_embed.py"),
        ("splink", SPLINK_CACHE_DIR, "splink.py"),
        ("ydf", YDF_CACHE_DIR, YDF_SCRIPT_FILE),
        (
            "statsforecast",
            STATSFORECAST_CACHE_DIR,
            STATSFORECAST_SCRIPT_FILE,
        ),
        ("surprise", SURPRISE_CACHE_DIR, SURPRISE_SCRIPT_FILE),
        ("dlt", DLT_CACHE_DIR, DLT_SCRIPT_FILE),
        (
            "frictionless_validate",
            FRICTIONLESS_VALIDATE_CACHE_DIR,
            "frictionless_validate.py",
        ),
    ] {
        let block_the_directory = tempfile::tempdir().unwrap();
        std::fs::write(block_the_directory.path().join(cache_dir), b"in the way").unwrap();

        let block_the_write = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(block_the_write.path().join(cache_dir).join(script)).unwrap();

        for trap in [block_the_directory.path(), block_the_write.path()] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([CHILD, "--exact", "--nocapture"])
                .env("TMPDIR", trap)
                .env("ARC_SCRIPT_CACHE_TRAP", operator)
                .output()
                .expect("re-run this test binary");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                said.contains("1 passed"),
                "the child has to have RUN this test, not merely exited 0 — a filter \
                     that matches nothing reports `0 passed` and exits 0. {operator} at \
                     trap {}:\n{said}",
                trap.display(),
            );
            assert!(
                out.status.success(),
                "with {operator}'s script cache trapped at {}, materialising must \
                     fail and the step must stop:\n{said}",
                trap.display(),
            );
        }
    }
}

/// The reproducibility contract, read off the frozen bytes `op@1` addresses: the
/// seed is in the script, and the script consults no credential and imports no
/// HTTP client — so a run's cost is the machine it runs on.
#[test]
fn umap_project_script_pins_its_seed_and_reads_no_credentials() {
    assert!(
        UMAP_PROJECT_PY.contains("SEED = 42"),
        "the seed is frozen into the script, not exposed in `with:`"
    );
    assert!(
        UMAP_PROJECT_PY.contains("random_state=SEED"),
        "the seed has to reach the projection, or two runs diverge"
    );
    for forbidden in [
        "os.getenv",
        "environ.get",
        "import requests",
        "import urllib",
        "import httpx",
        "import socket",
    ] {
        assert!(
            !UMAP_PROJECT_PY.contains(forbidden),
            "umap_project.py must not carry `{forbidden}`: the step reads no key \
                 and opens no socket"
        );
    }
}

/// [`UMAP_METRICS`] is the one place the authoring schema's `enum` (`with_schema`)
/// and this operator's `validate` both read from — those two cannot disagree with
/// each other. What they COULD still disagree with is the frozen script's own
/// tuple, which is a separate literal in a different language: narrowing one side
/// without the other lets a manifest validate a metric the script's argparse then
/// refuses (or the reverse — a manifest refused for a metric the script would
/// have accepted). Parsed out of the embedded bytes `op@1` addresses rather than
/// copied by hand, so that divergence reddens here instead of an hour into a run.
#[test]
fn umap_project_metrics_list_agrees_with_the_script() {
    // ANCHORED AT THE START OF A LINE, not merely found anywhere. A bare
    // `.find("METRICS = (")` takes the first SUBSTRING, so a comment line above
    // the real tuple reads as the tuple — `# UMAP_METRICS = ("euclidean",)` above
    // it defeated this assertion entirely — and so does the string
    // `UMAP_METRICS = (` itself, which contains the needle. A pin at the shape of
    // the source is not a pin at what the source does, and a source-text scan
    // cannot see through indirection; anchoring is the cheapest thing that makes
    // this one read the definition rather than a mention of it.
    let needle = "\nMETRICS = (";
    let start = UMAP_PROJECT_PY
        .find(needle)
        .expect("umap_project.py must define METRICS = (...) at the start of a line")
        + needle.len();
    assert!(
        UMAP_PROJECT_PY[start..].find(needle).is_none(),
        "umap_project.py defines METRICS more than once at line start; this \
             assertion would silently pin whichever came first"
    );
    let end = UMAP_PROJECT_PY[start..]
        .find(')')
        .expect("the METRICS tuple must close")
        + start;
    let script_metrics: Vec<&str> = UMAP_PROJECT_PY[start..end]
        .split(',')
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(
        script_metrics,
        UMAP_METRICS.to_vec(),
        "umap_project.py's METRICS tuple has diverged from UMAP_METRICS in \
             src/operator/umap_project.rs, which the authoring schema's `enum` and this \
             operator's `validate` both read from"
    );
}

/// The authoring schema's `metric` enum must BE [`UMAP_METRICS`], not merely
/// resemble it.
///
/// [`umap_project_metrics_list_agrees_with_the_script`] pins the frozen script's
/// tuple against that constant. Nothing pinned the third reader. Replacing
/// `"enum": UMAP_METRICS` with a hand-written literal, or deleting the key
/// outright, left the whole workspace green — and this schema is what `arc mcp`'s
/// `operator_describe` emits, so an authoring client would offer a metric set
/// that the operator's own validation then refuses.
#[test]
fn umap_project_schema_enum_is_the_metrics_constant() {
    let schema = with_schema("umap_project").expect("umap_project has a with: schema");
    let declared = schema["properties"]["metric"]["enum"]
        .as_array()
        .expect("the metric property must declare an enum, or a manifest can name anything");
    let declared: Vec<&str> = declared.iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(
        declared,
        UMAP_METRICS.to_vec(),
        "the authoring schema's metric enum has diverged from UMAP_METRICS, which \
             the operator's own validation reads from"
    );
}

/// The `neighbors` schema states the bound the input's row count sets, twice: as
/// `x-at-most`, which a program reads to work the bound out on a table without a
/// copy of the rule, and in the description, which editor completion and
/// `operator_describe` show a person. Both say the bound applies to the default as
/// well, so an unset value on a table of 10 rows reads as 9, not 15.
#[test]
fn umap_project_schema_states_the_neighbors_bound_and_the_default_rule() {
    let schema = with_schema("umap_project").expect("umap_project has a with: schema");
    let neighbors = &schema["properties"]["neighbors"];
    assert_eq!(
        neighbors["minimum"], 2,
        "the lower bound is UMAP's: {neighbors}"
    );
    assert_eq!(
        neighbors["default"], 15,
        "the default is the script's DEFAULT_NEIGHBORS: {neighbors}"
    );
    assert_eq!(
        neighbors["x-at-most"],
        serde_json::json!({ "rows_of": "input", "minus": 1, "bounds_default": true }),
        "the bound is a rule on the row count of the Parquet `input` names, and it \
             bounds the default: {neighbors}"
    );
    let described = neighbors["description"]
        .as_str()
        .expect("neighbors carries a description");
    for said in [
        "one below the input's row count",
        "refuses a value above that bound",
        "An unset value takes 15 or that bound, whichever is smaller",
    ] {
        assert!(
            described.contains(said),
            "the neighbors description must say {said:?} — an authoring client \
                 shows this string and never the README: {described}"
        );
    }
}

/// A Parquet of `rows` rows at `dir/name`, written by DuckDB in process.
fn parquet_of_rows(dir: &Path, name: &str, rows: u64) -> PathBuf {
    let path = dir.join(name);
    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT range AS id, range * 0.5 AS x FROM range({rows})) TO '{}' \
             (FORMAT parquet);",
        sql_lit(&path.display().to_string())
    ))
    .unwrap();
    path
}

fn umap_config_with_neighbors(neighbors: Option<u64>) -> UmapProjectConfig {
    UmapProjectConfig {
        input: "in.parquet".to_string(),
        columns: vec!["x".to_string()],
        out: "maps/out.parquet".to_string(),
        fit: Some("maps/fit.umap".to_string()),
        neighbors,
        min_dist: None,
        metric: None,
    }
}

/// The bound is one below the row count, exactly: on 48 rows 47 runs and 48 is
/// refused, naming the value, the bound, the row count and the input.
#[test]
fn umap_project_refuses_neighbors_above_one_below_the_input_row_count() {
    let dir = tempfile::tempdir().unwrap();
    parquet_of_rows(dir.path(), "in.parquet", 48);

    umap_config_with_neighbors(Some(47))
        .refuse_neighbors_past_the_input(dir.path())
        .expect("47 is one below 48 rows, the bound itself, and runs");

    for asked in [48, 60] {
        let err = umap_config_with_neighbors(Some(asked))
            .refuse_neighbors_past_the_input(dir.path())
            .expect_err("a neighbors above one below the row count must be refused");
        let Error::ManifestValidation(said) = &err else {
            panic!("the refusal must be ManifestValidation, which is not retried: {err:?}");
        };
        assert!(
            said.contains(&format!(
                "`neighbors: {asked}` is above 47, one below the 48 rows of in.parquet"
            )),
            "the refusal names the value, the bound, the row count and the input: {said}"
        );
    }
    assert!(
        !dir.path().join("maps").exists(),
        "the refusal writes nothing"
    );
}

/// An unset `neighbors` is not counted against the input: on 10 rows it runs, and
/// the script's clamp gives it 9. And an input that cannot be read is left to the
/// script, which fails naming it.
#[test]
fn umap_project_leaves_an_unset_neighbors_and_an_unreadable_input_to_the_script() {
    let dir = tempfile::tempdir().unwrap();
    parquet_of_rows(dir.path(), "in.parquet", 10);
    umap_config_with_neighbors(None)
        .refuse_neighbors_past_the_input(dir.path())
        .expect("an unset neighbors is never refused for the row count");

    let absent = tempfile::tempdir().unwrap();
    umap_config_with_neighbors(Some(200))
        .refuse_neighbors_past_the_input(absent.path())
        .expect("an input arc cannot read is the script's to refuse, not this check's");
}

// ── text_embed ───────────────────────────────────────────────────────────

/// The EXTENSION is an INPUT, recorded beside the corpus rather than installed —
/// this is what puts the Protocol's dependency on one particular build of the
/// embedder into the graph. It decides what a vector is, so swapping it has to
/// re-run the embedding exactly as swapping the corpus does.
#[test]
fn text_embed_declares_the_extension_as_a_read_beside_the_corpus() {
    let with: Value = serde_yaml::from_str(
        "input: build/corpus.parquet\ntext_column: description\nextension: vendor/subtoken.duckdb_extension\nout: build/embedded.parquet",
    )
    .unwrap();
    let assets = assets_for("text_embed", Some(&with)).unwrap();
    assert_eq!(
        assets.reads,
        vec!["build/corpus.parquet", "vendor/subtoken.duckdb_extension"]
    );
    assert_eq!(assets.produces, vec!["build/embedded.parquet"]);
    assert_eq!(
        assets.kinds.get("vendor/subtoken.duckdb_extension"),
        Some(&crate::asset_kind::AssetKind::File),
        "the extension is one file, hashed for staleness like the corpus"
    );
    assert_eq!(
        assets.kinds.get("build/corpus.parquet"),
        Some(&crate::asset_kind::AssetKind::File)
    );
    assert_eq!(
        assets.kinds.get("build/embedded.parquet"),
        Some(&crate::asset_kind::AssetKind::File)
    );
}

/// The model directory is OPTIONAL and, when declared, is a read like any other —
/// so editing a file inside it re-runs the step rather than leaving a check that
/// passed against bytes that are no longer there.
#[test]
fn text_embed_records_a_declared_model_as_a_directory_read_and_omits_it_otherwise() {
    let base = "input: c.parquet\ntext_column: description\nextension: e.ext\nout: o.parquet\n";
    let without: Value = serde_yaml::from_str(base).unwrap();
    assert_eq!(
        assets_for("text_embed", Some(&without)).unwrap().reads,
        vec!["c.parquet", "e.ext"],
        "no model declared means no model asset — the weights are in the extension"
    );

    let with: Value = serde_yaml::from_str(&format!(
        "{base}model: models/potion\nmodel_release: minishlab/potion-base-8M@abcdef"
    ))
    .unwrap();
    let assets = assets_for("text_embed", Some(&with)).unwrap();
    assert_eq!(assets.reads, vec!["c.parquet", "e.ext", "models/potion"]);
    assert_eq!(
        assets.kinds.get("models/potion"),
        Some(&crate::asset_kind::AssetKind::Directory),
        "a declared model is a directory, so staleness hashes what is in it"
    );
}

/// `model:` and `model_release:` are two halves of one check — the extension
/// hashes the release identity together with the files, so a directory without a
/// release names bytes whose address cannot be computed, and a release without a
/// directory names an address with nothing to compute it from. Either alone is a
/// check that silently does not happen, which is why it is refused at load.
#[test]
fn text_embed_refuses_half_a_model_declaration() {
    let base = "input: c.parquet\ntext_column: description\nextension: e.ext\nout: o.parquet\n";
    for half in [
        "model: models/potion",
        "model_release: minishlab/potion-base-8M@abcdef",
    ] {
        let with: Value = serde_yaml::from_str(&format!("{base}{half}")).unwrap();
        let err = assets_for("text_embed", Some(&with)).expect_err(&format!(
            "`{half}` alone checks nothing and must be refused"
        ));
        assert!(
            err.to_string().contains("Set both, or neither"),
            "the refusal says what to do about it: {err}"
        );
    }
    let both: Value = serde_yaml::from_str(&format!(
        "{base}model: models/potion\nmodel_release: minishlab/potion-base-8M@abcdef"
    ))
    .unwrap();
    assert!(
        assets_for("text_embed", Some(&both)).is_ok(),
        "both halves together are the point of the fields and must load"
    );
}

#[test]
fn text_embed_rejects_bad_config() {
    for missing in [
        "text_column: t\nextension: e\nout: o",
        "input: i\nextension: e\nout: o",
        "input: i\ntext_column: t\nout: o",
        "input: i\ntext_column: t\nextension: e",
    ] {
        let with: Value = serde_yaml::from_str(missing).unwrap();
        assert!(
            assets_for("text_embed", Some(&with)).is_err(),
            "a `with:` block missing a required field must not load: {missing}"
        );
    }
    let bogus: Value =
        serde_yaml::from_str("input: i\ntext_column: t\nextension: e\nout: o\nbogus: 1").unwrap();
    assert!(assets_for("text_embed", Some(&bogus)).is_err());
}

/// `vector_column:` names the column the vectors land in, so a blank one names
/// nothing. Refused at load rather than by DuckDB's parser inside the script.
#[test]
fn text_embed_refuses_a_vector_column_that_is_not_a_name() {
    let base = "input: i\ntext_column: t\nextension: e\nout: o\n";
    for blank in ["vector_column: \"\"", "vector_column: \"   \""] {
        let with: Value = serde_yaml::from_str(&format!("{base}{blank}")).unwrap();
        let err = assets_for("text_embed", Some(&with))
            .expect_err(&format!("`{blank}` names no column and must be refused"));
        assert!(
            err.to_string().contains("is blank"),
            "the refusal says what is wrong with it: {err}"
        );
    }
    let named: Value = serde_yaml::from_str(&format!("{base}vector_column: title_vector")).unwrap();
    assert!(
        assets_for("text_embed", Some(&named)).is_ok(),
        "a named vector column is the point of the field and must load"
    );
}

/// An unset `vector_column` is OMITTED from the argv entirely, so the frozen
/// script's own default stays the single place it is written down.
#[test]
fn text_embed_args_omit_the_vector_column_the_manifest_did_not_set() {
    assert_eq!(
        text_embed_args("c.parquet", "description", "e.ext", "o.parquet", None, None),
        vec![
            "--input",
            "c.parquet",
            "--text-column",
            "description",
            "--extension",
            "e.ext",
            "--out",
            "o.parquet"
        ],
    );
}

#[test]
fn text_embed_args_pass_the_vector_column_through() {
    assert_eq!(
        text_embed_args(
            "c.parquet",
            "description",
            "e.ext",
            "o.parquet",
            Some("title_vector"),
            None
        ),
        vec![
            "--input",
            "c.parquet",
            "--text-column",
            "description",
            "--extension",
            "e.ext",
            "--out",
            "o.parquet",
            "--vector-column",
            "title_vector"
        ],
    );
}

/// An undeclared model is OMITTED from the argv entirely rather than passed as an
/// empty string — the script's model check is skipped by its absence, and a blank
/// path would be a directory it went looking for and did not find.
#[test]
fn text_embed_args_carry_the_model_declaration_only_when_there_is_one() {
    let release = "minishlab/potion-base-8M@bf8b056651a2c21b8d2565580b8569da283cab23";
    assert_eq!(
        text_embed_args(
            "c.parquet",
            "description",
            "e.ext",
            "o.parquet",
            None,
            Some(("models/potion", release))
        ),
        vec![
            "--input",
            "c.parquet",
            "--text-column",
            "description",
            "--extension",
            "e.ext",
            "--out",
            "o.parquet",
            "--model",
            "models/potion",
            "--model-release",
            release
        ],
    );
    assert!(
        !text_embed_args("c.parquet", "description", "e.ext", "o.parquet", None, None)
            .iter()
            .any(|a| a == "--model" || a == "--model-release"),
        "no declaration means neither flag reaches the script"
    );
}

/// The check answers with the path that is absent, because that path is the
/// message: the fix is to run the step that puts it there.
#[test]
fn missing_model_part_names_the_file_that_is_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let model = tmp.path().join("model");
    assert_eq!(
        missing_model_part(&model),
        Some(model.clone()),
        "a model directory that was never fetched is named by its own path"
    );

    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("tokenizer.json"), "{}").unwrap();
    assert_eq!(
        missing_model_part(&model),
        Some(model.join("model.safetensors")),
        "a half-extracted model names the file that did not arrive"
    );

    std::fs::write(model.join("model.safetensors"), b"\0").unwrap();
    assert_eq!(
        missing_model_part(&model),
        Some(model.join("config.json")),
        "the weights and the tokenizer are not enough: the extension's model \
             address is computed over three files, and two of them cannot reproduce it"
    );

    std::fs::write(model.join("config.json"), "{}").unwrap();
    assert_eq!(
        missing_model_part(&model),
        None,
        "all three parts present — nothing is missing"
    );

    std::fs::remove_file(model.join("tokenizer.json")).unwrap();
    assert_eq!(
        missing_model_part(&model),
        Some(model.join("tokenizer.json")),
        "the tokenizer is checked too, not just the weights"
    );

    // A `model:` that is there but is NOT a directory passes this check and is
    // left to the script to read. The directory layout is the operator's
    // contract; a caller pointing at something else gets the script's reading of
    // it rather than a guess made here about what it should have contained.
    let single_file = tmp.path().join("model.bin");
    std::fs::write(&single_file, b"\0").unwrap();
    assert_eq!(
        missing_model_part(&single_file),
        None,
        "a model path that exists and is not a directory is not this check's to \
             refuse"
    );
}

/// Without a `uv` on PATH: the step refuses on the missing extension and never
/// gets as far as anything that could be mistaken for a fetch or an install.
#[test]
fn text_embed_refuses_a_missing_extension_before_it_spawns_uv() {
    let tmp = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(tmp.path(), &env);
    let with: Value = serde_yaml::from_str(
        "input: corpus.parquet\ntext_column: description\nextension: vendor/subtoken.duckdb_extension\nout: build/embedded.parquet",
    )
    .unwrap();
    let err = TextEmbed
        .run(&with, &ctx)
        .expect_err("an extension that is not on disk must stop the step");
    assert!(
        matches!(err, Error::StepExecution { .. }),
        "a missing extension is deterministic, so it must be the NON-retryable \
             kind rather than a StepFailed the engine would back off and re-attempt: \
             {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("vendor/subtoken.duckdb_extension"),
        "the refusal names the declared extension: {msg}"
    );
    assert!(
        msg.contains("does not download one"),
        "the refusal says the artifact is the Protocol's job, not the operator's: \
             {msg}"
    );
    assert!(
        msg.contains("does not install one from a registry"),
        "an extension has a second way to arrive by itself, and the refusal has \
             to close that one too: {msg}"
    );
}

/// A DECLARED model that cannot reproduce the extension's address stops the step
/// before `uv`, naming the file that makes it impossible. The alternative — going
/// ahead and reporting that the address did not match — is true and useless: the
/// reader cannot tell a wrong model from an incomplete directory.
#[test]
fn text_embed_refuses_a_model_directory_that_cannot_reproduce_the_address() {
    let tmp = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(tmp.path(), &env);
    std::fs::write(tmp.path().join("subtoken.ext"), b"not real").unwrap();
    let model = tmp.path().join("models/potion");
    std::fs::create_dir_all(&model).unwrap();
    // The two files the operator used to want, and one short of what the address
    // is computed over.
    std::fs::write(model.join("tokenizer.json"), "{}").unwrap();
    std::fs::write(model.join("model.safetensors"), b"\0").unwrap();
    let with: Value = serde_yaml::from_str(
        "input: corpus.parquet\ntext_column: description\nextension: subtoken.ext\nout: build/embedded.parquet\nmodel: models/potion\nmodel_release: minishlab/potion-base-8M@abcdef",
    )
    .unwrap();
    let err = TextEmbed
        .run(&with, &ctx)
        .expect_err("a model directory one file short must stop the step");
    let msg = err.to_string();
    assert!(
        msg.contains("config.json"),
        "the refusal names the file that is missing, not merely that a check \
             failed: {msg}"
    );
    assert!(
        msg.contains("models/potion"),
        "the refusal names the declared model: {msg}"
    );
}

/// What is handed to `uv`, decided without spawning it — the same check the
/// projection gets, for the same reason.
///
/// `vector_column:` is set here, to a name distinct from every other string in
/// this manifest, for the same reason the projection's three knobs are set to
/// distinct values in its own version of this test: `text_embed_args_*` already
/// proves the pure builder emits `--vector-column` when handed one directly, but
/// nothing before this test drove `cfg.vector_column.as_deref()` at the call site
/// in `text_embed_invocation` — a manifest that never sets it cannot tell
/// "threaded" from "silently dropped" in the resulting argv.
#[test]
fn text_embed_invocation_materialises_the_frozen_script_and_names_it() {
    let tmp = tempfile::tempdir().unwrap();
    let model = tmp.path().join("models/potion");
    std::fs::create_dir_all(&model).unwrap();
    for part in MODEL_PARTS {
        std::fs::write(model.join(part), b"not a real model").unwrap();
    }
    let extension = tmp.path().join("vendor/subtoken.duckdb_extension");
    std::fs::create_dir_all(extension.parent().unwrap()).unwrap();
    std::fs::write(&extension, b"not a real extension").unwrap();
    let release = "minishlab/potion-base-8M@bf8b056651a2c21b8d2565580b8569da283cab23";
    let with: Value = serde_yaml::from_str(&format!(
        "input: build/corpus.parquet\ntext_column: description\nextension: vendor/subtoken.duckdb_extension\nout: build/embedded.parquet\nvector_column: description_vector\nmodel: models/potion\nmodel_release: {release}"
    ))
    .unwrap();
    let cfg = TextEmbedConfig::parse(&with).unwrap();
    let args = text_embed_invocation(&cfg, tmp.path()).expect("a complete declaration proceeds");

    assert_eq!(args[0], "run");
    assert_eq!(args[1], "--script");
    let script = std::path::Path::new(&args[2]);
    assert_eq!(
        std::fs::read_to_string(script).unwrap(),
        TEXT_EMBED_PY,
        "`op@1` addresses the embedded bytes: what lands on disk is what is \
             compiled in, not a script found by path"
    );
    assert_eq!(
        &args[3..],
        [
            "--input",
            &tmp.path()
                .join("build/corpus.parquet")
                .display()
                .to_string(),
            "--text-column",
            "description",
            "--extension",
            &extension.display().to_string(),
            "--out",
            &tmp.path()
                .join("build/embedded.parquet")
                .display()
                .to_string(),
            "--vector-column",
            "description_vector",
            "--model",
            &model.display().to_string(),
            "--model-release",
            release,
        ],
        "every path reaches the script resolved against the protocol directory, \
             and `vector_column:` reaches the invocation with the name the manifest \
             set — not just the name `text_embed_args` would emit if handed it \
             directly"
    );
}

/// The step reads no credential and opens no socket — the same scan the
/// projection gets, over the bytes `op@1` addresses.
#[test]
fn text_embed_script_reads_no_credentials() {
    for forbidden in [
        "os.getenv",
        "environ.get",
        "environ[\"OPENAI",
        "import requests",
        "import urllib",
        "import httpx",
        "import socket",
    ] {
        assert!(
            !TEXT_EMBED_PY.contains(forbidden),
            "text_embed.py must not carry `{forbidden}`: the step reads no key \
                 and opens no socket"
        );
    }
}

/// This operator is a stopgap and its own source has to say so, naming where the
/// capability is going — otherwise the next person to read it hardens a temporary
/// arrangement, which is how a second implementation of one capability becomes
/// permanent.
///
/// A string assertion, deliberately: the thing being pinned IS text, and deleting
/// the notice while keeping the operator is exactly the change this has to catch.
///
/// SCOPED TO THE OPENING OF THE DOCSTRING, not to the file, and that is the whole
/// difference between this test and a test that cannot fail. An assertion over the
/// whole file was GREEN with the notice deleted — measured 2026-08-24 by deleting
/// it — because `DuckDB extension` also occurs further down, in the paragraph
/// about the implementation order that the notice happens to sit above. What is
/// asserted here is that a reader opening this file meets the warning before
/// anything else, which is the only form of it that does any work.
#[test]
fn text_embed_marks_itself_provisional_and_names_where_it_is_going() {
    let docstring = TEXT_EMBED_PY
        .split("\"\"\"")
        .nth(1)
        .expect("text_embed.py opens with a module docstring");
    let notice = docstring.lines().take(8).collect::<Vec<_>>().join("\n");
    assert!(
        notice.contains("PROVISIONAL"),
        "text_embed.py must open by announcing that it is a stopgap:\n{notice}"
    );
    assert!(
        notice.contains("DuckDB embedding extension"),
        "the notice must name the DuckDB embedding extension as where this \
             capability is going, not merely say it is temporary:\n{notice}"
    );
    assert!(
        notice.contains("DELETED"),
        "the notice must say the operator goes away rather than being ported:\n\
             {notice}"
    );
}
