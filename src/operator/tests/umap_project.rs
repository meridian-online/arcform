//! `umap_project`: its settings, its script and what it declares.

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
            "ydf_analyze" => {
                let with: Value =
                    serde_yaml::from_str("model: m\nmode: structure\nout: out.parquet").unwrap();
                (
                    ydf_analyze::YdfAnalyze
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    ydf_analyze::CACHE_DIR,
                )
            }
            "ydf_apply" => {
                let with: Value =
                    serde_yaml::from_str("model: m\nscore: in.parquet\nout: out.parquet").unwrap();
                (
                    ydf_apply::YdfApply
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    ydf_apply::CACHE_DIR,
                )
            }
            "sklearn_linear" => {
                let with: Value = serde_yaml::from_str(
                    "table: t\ntarget_column: y\nfeatures: [x]\nalgorithm: linear_svm\nmodel: m",
                )
                .unwrap();
                (
                    sklearn_linear::SklearnLinear
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    sklearn_linear::CACHE_DIR,
                )
            }
            "surprise" => (
                Surprise
                    .run(&surprise_with(""), &ctx)
                    .expect_err("a script cache that cannot be written must stop the step"),
                SURPRISE_CACHE_DIR,
            ),
            "hmmlearn" => {
                let with: Value = serde_yaml::from_str(
                    "input: in.parquet\norder_by: step\nvalues: [x]\nstates: 2\nout: out.parquet",
                )
                .unwrap();
                (
                    hmmlearn::Hmmlearn
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    hmmlearn::CACHE_DIR,
                )
            }
            "highs" => {
                let with: Value = serde_yaml::from_str(
                    "variables: v.parquet\nvariable: product\nsense: maximise\nout: out.parquet\nsummary: s.parquet",
                )
                .unwrap();
                (
                    highs::Highs
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    highs::CACHE_DIR,
                )
            }
            "sklearn_mlp" => {
                let with: Value =
                    serde_yaml::from_str("train: in.parquet\nlabel: kind\nmodel: net").unwrap();
                (
                    sklearn_mlp::SklearnMlp
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    sklearn_mlp::CACHE_DIR,
                )
            }
            "rules" => {
                let with: Value = serde_yaml::from_str(
                    "input: in.parquet\nlabel: kind\npositive: a\nout: out.parquet",
                )
                .unwrap();
                (
                    rules::Rules
                        .run(&with, &ctx)
                        .expect_err("a script cache that cannot be written must stop the step"),
                    rules::CACHE_DIR,
                )
            }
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
    const CHILD: &str =
        "operator::tests::umap_project::a_script_cache_that_cannot_be_written_stops_the_step";

    for (operator, cache_dir, script) in [
        ("umap_project", UMAP_PROJECT_CACHE_DIR, "umap_project.py"),
        ("splink", SPLINK_CACHE_DIR, "splink.py"),
        ("ydf", YDF_CACHE_DIR, YDF_SCRIPT_FILE),
        ("ydf_analyze", ydf_analyze::CACHE_DIR, "ydf_analyze.py"),
        ("ydf_apply", ydf_apply::CACHE_DIR, "ydf_apply.py"),
        (
            "sklearn_linear",
            sklearn_linear::CACHE_DIR,
            "sklearn_linear.py",
        ),
        (
            "statsforecast",
            STATSFORECAST_CACHE_DIR,
            STATSFORECAST_SCRIPT_FILE,
        ),
        ("surprise", SURPRISE_CACHE_DIR, SURPRISE_SCRIPT_FILE),
        ("hmmlearn", hmmlearn::CACHE_DIR, hmmlearn::SCRIPT_FILE),
        ("highs", highs::CACHE_DIR, "highs.py"),
        ("sklearn_mlp", sklearn_mlp::CACHE_DIR, "sklearn_mlp.py"),
        ("rules", rules::CACHE_DIR, "rules.py"),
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
