//! Operators that run a Python script arc carries: splink, ydf, statsforecast, surprise, dlt and frictionless.

use super::*;

#[test]
fn splink_declares_every_input_and_the_model_as_reads() {
    let with: Value = serde_yaml::from_str(
        "inputs:\n  - {role: left, path: a.parquet}\n  - {role: right, path: b.parquet}\nmodel: m.json\nout: o.parquet",
    )
    .unwrap();
    let a = assets_for("splink", Some(&with)).unwrap();
    assert_eq!(a.reads, vec!["a.parquet", "b.parquet", "m.json"]);
    assert_eq!(a.produces, vec!["o.parquet".to_string()]);
}

fn splink_with(extra: &str) -> Value {
    serde_yaml::from_str(&format!("model: m.json\nout: o.parquet\n{extra}")).unwrap()
}

#[test]
fn splink_refuses_a_role_given_twice() {
    let with = splink_with("inputs: [{role: a, path: x}, {role: a, path: y}]");
    let err = assets_for("splink", Some(&with)).unwrap_err().to_string();
    assert!(err.contains("inputs") && err.contains("\"a\""), "{err}");
}

#[test]
fn splink_refuses_both_thresholds() {
    let with = splink_with(
        "inputs: [{role: a, path: x}]\nthreshold_match_probability: 0.5\nthreshold_match_weight: 2",
    );
    let err = assets_for("splink", Some(&with)).unwrap_err().to_string();
    assert!(err.contains("threshold_match_probability"), "{err}");
    assert!(err.contains("threshold_match_weight"), "{err}");
}

#[test]
fn splink_refuses_no_inputs() {
    let with = splink_with("inputs: []");
    let err = assets_for("splink", Some(&with)).unwrap_err().to_string();
    assert!(err.contains("inputs"), "{err}");
}

#[test]
fn splink_refuses_a_role_or_probability_the_script_would() {
    let inf = splink_with("inputs: [{role: a, path: x}]\nthreshold_match_weight: .inf");
    assert!(assets_for("splink", Some(&inf)).is_err());
    let bad_role = splink_with("inputs: [{role: Left, path: x}]");
    assert!(assets_for("splink", Some(&bad_role)).is_err());
    for p in ["1", "-0.1", "1.5"] {
        let with = splink_with(&format!(
            "inputs: [{{role: a, path: x}}]\nthreshold_match_probability: {p}"
        ));
        assert!(assets_for("splink", Some(&with)).is_err(), "{p}");
    }
    let zero = splink_with("inputs: [{role: a, path: x}]\nthreshold_match_probability: 0");
    assert!(assets_for("splink", Some(&zero)).is_ok());
}

#[test]
fn splink_resolves_by_semver() {
    assert!(resolve("splink").is_ok());
    assert!(resolve("splink@1").is_ok());
    assert!(resolve("splink@2").is_err());
}

#[test]
fn splink_argv_carries_each_input_and_one_threshold() {
    let dir = Path::new("proto");
    let with = splink_with(
        "inputs: [{role: left, path: a.parquet}, {role: right, path: b.parquet}]\nthreshold_match_probability: 0.9",
    );
    let cfg = SplinkConfig::parse(&with).unwrap();
    let argv = splink_invocation(&cfg, dir).unwrap();
    assert_eq!(&argv[..2], ["run", "--script"]);
    assert_eq!(
        &argv[3..],
        [
            "--input",
            "left=proto/a.parquet",
            "--input",
            "right=proto/b.parquet",
            "--model",
            "proto/m.json",
            "--out",
            "proto/o.parquet",
            "--threshold-match-probability",
            "0.9",
        ]
    );
    let with = splink_with("inputs: [{role: a, path: x}]\nthreshold_match_weight: -2.5");
    let argv = splink_invocation(&SplinkConfig::parse(&with).unwrap(), dir).unwrap();
    assert_eq!(
        &argv[argv.len() - 2..],
        ["--threshold-match-weight", "-2.5"]
    );
    assert!(!argv.iter().any(|a| a == "--threshold-match-probability"));
    let none = splink_with("inputs: [{role: a, path: x}]");
    let argv = splink_invocation(&SplinkConfig::parse(&none).unwrap(), dir).unwrap();
    assert!(!argv.iter().any(|a| a.starts_with("--threshold")));
}

// ── ydf ──────────────────────────────────────────────────────────────────

fn ydf_with(extra: &str) -> Value {
    serde_yaml::from_str(&format!(
        "train: build/train.parquet\nlabel: kind\nout: build/out.parquet\n{extra}"
    ))
    .unwrap()
}

fn ydf_refusal(extra: &str) -> String {
    assets_for("ydf", Some(&ydf_with(extra)))
        .expect_err("the step is refused")
        .to_string()
}

#[test]
fn ydf_reads_the_tables_and_writes_the_predictions_and_the_model_directory() {
    let a = assets_for(
        "ydf",
        Some(&ydf_with(
            "score: build/new.parquet\nmodel: build/kind_model",
        )),
    )
    .unwrap();
    assert_eq!(a.reads, vec!["build/train.parquet", "build/new.parquet"]);
    assert_eq!(a.produces, vec!["build/out.parquet", "build/kind_model"]);
    assert_eq!(
        a.kinds["build/kind_model"],
        crate::asset_kind::AssetKind::Directory
    );
    let bare = assets_for("ydf", Some(&ydf_with(""))).unwrap();
    assert_eq!(bare.reads, vec!["build/train.parquet"]);
    assert_eq!(bare.produces, vec!["build/out.parquet"]);
}

#[test]
fn ydf_refuses_what_the_script_would_before_uv_starts() {
    for (extra, says) in [
        ("task: ranking", "`task: ranking`"),
        ("learner: boosted", "`learner: boosted`"),
        (
            "learner: cart\nnum_trees: 10",
            "a cart learner grows one tree",
        ),
        ("num_trees: 0", "at least one tree"),
        ("features: []", "leave it out"),
        ("features: [size, kind]", "is the label"),
        ("features: [size, size]", "more than once"),
        ("prediction_column: ''", "`prediction_column` is empty"),
        ("threads: 4", "unknown field"),
        ("tune_log: build/log.parquet", "without `tune`"),
        ("tune:\n  trial: [1, 2]", "is reserved"),
        ("tune:\n  max_depth: [3, 'five']", "mixes incompatible"),
        (
            "task: regression\ntune:\n  max_depth: [3, 5]\ntune_metric: auc",
            "not valid for regression; use one of loss, rmse, mae, mse",
        ),
        (
            "task: regression\nlearner: random_forest\ntune:\n  max_depth: [3, 5]\ntune_metric: loss",
            "not produced by random_forest regression; use rmse, mae or mse",
        ),
        (
            "task: classification\nlearner: random_forest\ntune:\n  max_depth: [3, 5]\ntune_metric: loss",
            "not produced by random_forest classification; use accuracy, auc or pr-auc",
        ),
        (
            "tune:\n  max_depth: [3, 5]\ntune_trials: 0",
            "`tune_trials` must be at least 1",
        ),
        (
            "tune:\n  max_depth: [3, 5]\ntune_folds: 1",
            "`tune_folds` must be at least 2",
        ),
        (
            "features: [size]\nselect_features: backward",
            "at least two features",
        ),
        (
            "select_features: backward\nselect_metric: rmse",
            "not valid for classification",
        ),
        (
            "task: regression\nlearner: random_forest\nselect_features: backward\nselect_metric: loss",
            "not produced by random_forest regression",
        ),
        (
            "select_features: backward\nselect_removal_ratio: 0.0",
            "strictly between 0 and 1",
        ),
        (
            "select_features: backward\nselect_removal_ratio: 1.0",
            "strictly between 0 and 1",
        ),
        (
            "select_features: backward\nselect_removal_count: 0",
            "`select_removal_count` must be at least 1",
        ),
        (
            "select_features: backward\nselect_removal_ratio: 0.2\nselect_removal_count: 1",
            "at most one of",
        ),
        ("folds: 5", "without `out_of_fold`"),
        (
            "out_of_fold: build/oof.parquet\nfolds: 1",
            "`folds` must be at least 2",
        ),
        (
            "out_of_fold: build/oof.parquet\nprediction_column: FOLD",
            "`prediction_column` cannot be `fold`",
        ),
        (
            "feature_selection_log: build/fs.parquet",
            "without `select_features`",
        ),
    ] {
        let err = ydf_refusal(extra);
        assert!(err.contains(says), "{extra}: {err}");
    }
    for ok in [
        "task: regression\nlearner: gradient_boosted_trees\ntune:\n  max_depth: [3, 5]\ntune_metric: loss",
        "task: classification\nlearner: gradient_boosted_trees\ntune:\n  max_depth: [3, 5]\ntune_metric: loss",
        "task: regression\nlearner: gradient_boosted_trees\nselect_features: backward\nselect_metric: loss",
        "select_features: backward\nselect_removal_ratio: 0.5",
        "select_features: backward\nselect_removal_count: 1",
        "out_of_fold: build/oof.parquet\nfolds: 2",
    ] {
        assert!(
            assets_for("ydf", Some(&ydf_with(ok))).is_ok(),
            "{ok} should be admitted"
        );
    }
    assert!(
        assets_for(
            "ydf",
            Some(&serde_yaml::from_str("train: t.parquet\nlabel: kind").unwrap())
        )
        .is_err(),
        "`out` is required"
    );
}

/// The model directory is replaced whole on every run, so neither it nor the
/// predictions may name a path outside the Protocol, or one the step reads.
#[test]
fn ydf_writes_only_inside_the_protocol_and_never_over_what_it_reads() {
    for extra in [
        "model: ..",
        "model: /tmp/model",
        "model: build/../..",
        "model: .",
        "model: build/out.parquet",
        "model: build",
        "model: build/train.parquet",
        "score: build/out.parquet",
        "tune:\n  max_depth: [3, 5]\ntune_log: ../x.parquet",
        "tune:\n  max_depth: [3, 5]\ntune_log: build/train.parquet",
        "tune:\n  max_depth: [3, 5]\ntune_log: build/out.parquet",
        "select_features: backward\nfeature_selection_log: ../x.parquet",
        "select_features: backward\nfeature_selection_log: build/train.parquet",
        "select_features: backward\nfeature_selection_log: build/out.parquet",
        "out_of_fold: ../x.parquet",
        "out_of_fold: build/train.parquet",
        "out_of_fold: build/out.parquet",
    ] {
        assert!(
            assets_for("ydf", Some(&ydf_with(extra))).is_err(),
            "{extra} is refused"
        );
    }
    let out_over_train: Value =
        serde_yaml::from_str("train: ./t.parquet\nlabel: kind\nout: t.parquet").unwrap();
    let err = assets_for("ydf", Some(&out_over_train))
        .unwrap_err()
        .to_string();
    assert!(err.contains("which the step reads"), "{err}");
}

/// A symbolic link inside the Protocol that points out of it cannot carry the
/// predictions or the model directory, which is replaced whole, outside: the
/// step refuses before it creates a folder or starts `uv`.
#[cfg(unix)]
#[test]
fn ydf_refuses_a_write_a_symbolic_link_carries_outside_the_protocol() {
    let protocol = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("build")).unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(protocol.path(), &env);
    for (with, key) in [
        (
            "train: t.parquet\nlabel: kind\nout: build/out.parquet",
            "out",
        ),
        (
            "train: t.parquet\nlabel: kind\nout: out.parquet\nmodel: build/m/",
            "model",
        ),
        (
            "train: t.parquet\nlabel: kind\nout: out.parquet\ntune:\n  max_depth: [3, 5]\ntune_log: build/tune.parquet",
            "tune_log",
        ),
        (
            "train: t.parquet\nlabel: kind\nout: out.parquet\nselect_features: backward\nfeature_selection_log: build/fs.parquet",
            "feature_selection_log",
        ),
        (
            "train: t.parquet\nlabel: kind\nout: out.parquet\nout_of_fold: build/oof.parquet",
            "out_of_fold",
        ),
    ] {
        let with: Value = serde_yaml::from_str(with).unwrap();
        let err = Ydf.run(&with, &ctx).unwrap_err().to_string();
        assert!(
            err.contains(&format!("`{key}: ")) && err.contains("outside the Protocol"),
            "{err}"
        );
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }
    // A path inside, a folder yet to be made, passes the check.
    let inside: Value =
        serde_yaml::from_str("train: t.parquet\nlabel: kind\nout: new/out.parquet\nmodel: new/m/")
            .unwrap();
    ydf_refuse_writes_outside(&YdfConfig::parse(&inside).unwrap(), protocol.path()).unwrap();
    let argv = ydf_invocation(&YdfConfig::parse(&inside).unwrap(), Path::new("proto")).unwrap();
    assert!(argv.ends_with(&["--model".to_string(), "proto/new/m".to_string()]));
}

/// A script renames its file over the path it is given, so a path the spec links to
/// is refused by every operator that runs one, before a folder is made or `uv` starts.
#[cfg(unix)]
#[test]
fn a_packaged_script_does_not_write_over_a_file_the_spec_links_to() {
    let protocol = tempfile::tempdir().unwrap();
    std::fs::write(protocol.path().join("spec.parquet"), "name: p\n").unwrap();
    std::os::unix::fs::symlink("spec.parquet", protocol.path().join("arcform.yaml")).unwrap();
    for (key, path) in [("out", "spec.parquet"), ("predictions", "arcform.yaml")] {
        let files = [("out", "new/out.parquet"), (key, path)];
        let err = refuse_file_writes_outside("surprise", &files, protocol.path())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("`{key}: {path}` is a Protocol's arcform.yaml")),
            "{err}"
        );
    }
    assert!(!protocol.path().join("new").exists());
}

/// A saved model is a folder, and one made where a spec or a version log goes, or where
/// one links to, would stand in the way of it.
#[cfg(unix)]
#[test]
fn ydf_saves_no_model_where_a_spec_or_a_version_log_goes() {
    let protocol = tempfile::tempdir().unwrap();
    std::fs::write(protocol.path().join("arcform.yaml"), "name: p\n").unwrap();
    std::fs::create_dir(protocol.path().join("child")).unwrap();
    let spec = protocol.path().join("child/arcform.yaml");
    std::os::unix::fs::symlink("../saved", &spec).unwrap();
    for (model, own) in [
        ("arcform.yaml", "arcform.yaml"),
        ("protocol-versions.jsonl", "protocol-versions.jsonl"),
        ("saved", "arcform.yaml"),
    ] {
        let with = format!("train: t.parquet\nlabel: kind\nout: new/out.parquet\nmodel: {model}");
        let cfg = YdfConfig::parse(&serde_yaml::from_str(&with).unwrap()).unwrap();
        let err = ydf_refuse_writes_outside(&cfg, protocol.path())
            .expect_err(model)
            .to_string();
        let says = format!("ydf: `model: {model}` is a Protocol's {own}");
        assert!(err.contains(&says), "{err}");
    }
}

/// The operators that may write outside the folder still leave the spec alone, and
/// refuse before a folder is made or `uv` starts.
#[test]
fn no_packaged_script_writes_over_the_spec() {
    let protocol = tempfile::tempdir().unwrap();
    let spec = protocol.path().join("arcform.yaml");
    std::fs::write(&spec, "name: p\n").unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(protocol.path(), &env);
    for (op, key, with) in [
        (
            "splink",
            "out",
            "inputs: [{role: a, path: a.parquet}]\nmodel: m.json\nout: arcform.yaml",
        ),
        (
            "ydf_analyze",
            "out",
            "model: m\nmode: structure\nout: arcform.yaml",
        ),
        (
            "ydf_apply",
            "out",
            "model: m\nscore: t.parquet\nout: arcform.yaml",
        ),
        (
            "hmmlearn",
            "parameters",
            "input: t.parquet\norder_by: t\nvalues: [v]\nstates: 2\nout: new/o.parquet\nparameters: arcform.yaml",
        ),
        (
            "sklearn_mlp",
            "model",
            "train: t.parquet\nlabel: y\nmodel: arcform.yaml",
        ),
        (
            "sklearn_mlp",
            "out",
            "train: t.parquet\nlabel: y\nmodel: new/net\nout: arcform.yaml",
        ),
        (
            "rules",
            "out",
            "input: t.parquet\nlabel: y\npositive: a\nout: arcform.yaml",
        ),
        (
            "umap_project",
            "out",
            "input: t.parquet\ncolumns: [a, b]\nout: arcform.yaml",
        ),
        (
            "umap_project",
            "fit",
            "input: t.parquet\ncolumns: [a, b]\nout: new/o.parquet\nfit: ./arcform.yaml",
        ),
        (
            "dlt",
            "out",
            "source: {client: {base_url: 'https://api.example.org/'}, resources: [items]}\nout: arcform.yaml",
        ),
    ] {
        let with: Value = serde_yaml::from_str(with).unwrap();
        let err = resolve(op).unwrap().run(&with, &ctx).unwrap_err();
        let err = err.to_string();
        assert!(err.contains(&format!("{op}: `{key}: ")), "{err}");
        assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");
        assert_eq!(std::fs::read_to_string(&spec).unwrap(), "name: p\n");
        assert_eq!(std::fs::read_dir(protocol.path()).unwrap().count(), 1);
    }
    let away = [("out", "../elsewhere.parquet")];
    refuse_protected_writes("splink", &away, protocol.path()).unwrap();
}

/// A spec may be kept behind a link that leads outside the folder, or in a nested
/// Protocol a path reaches by stepping back out of a linked folder.
#[cfg(unix)]
#[test]
fn a_packaged_script_does_not_write_over_a_spec_reached_through_a_link() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    let shared = root.path().join("shared");
    std::fs::create_dir_all(dir.join("nested/child")).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("spec.yaml"), "name: p\n").unwrap();
    symlink("../shared/spec.yaml", dir.join("arcform.yaml")).unwrap();
    symlink("../shared", dir.join("linked")).unwrap();
    std::fs::write(dir.join("nested/target.parquet"), "name: n\n").unwrap();
    symlink("target.parquet", dir.join("nested/arcform.yaml")).unwrap();
    symlink("nested/child", dir.join("sub")).unwrap();
    for path in [
        "arcform.yaml",
        "../shared/spec.yaml",
        "linked/spec.yaml",
        "linked/arcform.yaml",
        "sub/../target.parquet",
    ] {
        let err = refuse_protected_writes("splink", &[("out", path)], &dir)
            .expect_err(path)
            .to_string();
        assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");
    }
    for path in ["linked/other.parquet", "target.parquet"] {
        refuse_protected_writes("splink", &[("out", path)], &dir).expect(path);
    }
}

#[test]
fn ydf_resolves_by_semver() {
    assert!(resolve("ydf").is_ok());
    assert!(resolve("ydf@1").is_ok());
    assert!(resolve("ydf@2").is_err());
}

#[test]
fn ydf_argv_carries_each_feature_in_order_and_only_the_keys_set() {
    let dir = Path::new("proto");
    let with = ydf_with(
        "task: regression\nlearner: random_forest\nfeatures: [size, colour]\nnum_trees: 50\nseed: 7\nscore: build/new.parquet\nprediction_column: guess\nmodel: build/m",
    );
    let argv = ydf_invocation(&YdfConfig::parse(&with).unwrap(), dir).unwrap();
    assert_eq!(&argv[..2], ["run", "--script"]);
    assert!(argv[2].ends_with(YDF_SCRIPT_FILE), "{}", argv[2]);
    assert_eq!(
        &argv[3..],
        [
            "--train",
            "proto/build/train.parquet",
            "--label",
            "kind",
            "--task",
            "regression",
            "--learner",
            "random_forest",
            "--feature",
            "size",
            "--feature",
            "colour",
            "--num-trees",
            "50",
            "--seed",
            "7",
            "--score",
            "proto/build/new.parquet",
            "--out",
            "proto/build/out.parquet",
            "--prediction-column",
            "guess",
            "--model",
            "proto/build/m",
        ]
    );
    let argv = ydf_invocation(&YdfConfig::parse(&ydf_with("")).unwrap(), dir).unwrap();
    assert_eq!(
        &argv[3..],
        [
            "--train",
            "proto/build/train.parquet",
            "--label",
            "kind",
            "--out",
            "proto/build/out.parquet",
        ]
    );
}

#[test]
fn statsforecast_and_surprise_declare_what_they_read_and_write() {
    let a = assets_for("statsforecast@1", Some(&statsforecast_with("series: shop"))).unwrap();
    assert_eq!(a.reads, vec!["build/in.parquet"]);
    assert_eq!(a.produces, vec!["build/out.parquet"]);

    let a = assets_for("surprise@1", Some(&surprise_with(""))).unwrap();
    assert_eq!(a.reads, vec!["build/r.parquet"]);
    assert_eq!(a.produces, vec!["build/out.parquet"]);
    let a = assets_for(
        "surprise@1",
        Some(&surprise_with(
            "pairs: build/p.parquet\npredictions: build/q.parquet",
        )),
    )
    .unwrap();
    assert_eq!(a.reads, vec!["build/r.parquet", "build/p.parquet"]);
    assert_eq!(a.produces, vec!["build/out.parquet", "build/q.parquet"]);
    assert!(resolve("statsforecast@2").is_err());
    assert!(resolve("surprise@2").is_err());
}

#[test]
fn statsforecast_and_surprise_refuse_what_their_scripts_would_before_uv_starts() {
    for (op, with, says) in [
        (
            "statsforecast",
            statsforecast_with("model: prophet"),
            "`model: prophet`",
        ),
        (
            "statsforecast",
            statsforecast_with("season_length: 0"),
            "at least 1",
        ),
        (
            "statsforecast",
            statsforecast_with("model: seasonal_naive\nseason_length: 1"),
            "2 or more",
        ),
        (
            "statsforecast",
            statsforecast_with("levels: []"),
            "leave it out",
        ),
        (
            "statsforecast",
            statsforecast_with("levels: [100]"),
            "between 1 and 99",
        ),
        (
            "statsforecast",
            statsforecast_with("levels: [80, 80]"),
            "more than once",
        ),
        (
            "statsforecast",
            statsforecast_with("series: ''"),
            "`series` is empty",
        ),
        (
            "statsforecast",
            statsforecast_with("series: month"),
            "both name column",
        ),
        (
            "statsforecast",
            statsforecast_with("series: Upper_95"),
            "the step writes",
        ),
        (
            "statsforecast",
            statsforecast_with("seed: 1"),
            "unknown field",
        ),
        (
            "surprise",
            surprise_with("algorithm: als"),
            "`algorithm: als`",
        ),
        (
            "surprise",
            surprise_with("algorithm: knn\nfactors: 5"),
            "`knn` does not use it",
        ),
        ("surprise", surprise_with("top_n: 0"), "`top_n: 0`"),
        ("surprise", surprise_with("seed: 4294967296"), "at most"),
        (
            "surprise",
            surprise_with("pairs: p.parquet"),
            "without `predictions`",
        ),
    ] {
        let err = assets_for(op, Some(&with)).unwrap_err().to_string();
        assert!(err.contains(says), "{with:?}: {err}");
    }
    let no_horizon: Value =
        serde_yaml::from_str("input: i\ntime: t\nvalue: v\nhorizon: 0\nout: o").unwrap();
    assert!(assets_for("statsforecast", Some(&no_horizon)).is_err());
    let written_name: Value =
        serde_yaml::from_str("ratings: r\nuser: u\nitem: Rank\nrating: s\nout: o").unwrap();
    assert!(assets_for("surprise", Some(&written_name)).is_err());
    // A level the step does not write frees its column's name.
    assert!(
        assets_for(
            "statsforecast",
            Some(&statsforecast_with("series: upper_95\nlevels: [80]"))
        )
        .is_ok()
    );
}

#[test]
fn statsforecast_and_surprise_write_only_inside_the_protocol_and_never_over_what_they_read() {
    for out in ["../o", "/tmp/o", "build/../..", "./in", "in/x"] {
        for (op, with) in [
            (
                "statsforecast",
                format!("input: in\ntime: t\nvalue: v\nhorizon: 1\nout: {out}"),
            ),
            (
                "surprise",
                format!("ratings: in\nuser: u\nitem: i\nrating: r\nout: {out}"),
            ),
            (
                "surprise",
                format!(
                    "ratings: r\npairs: in\nuser: u\nitem: i\nrating: r\nout: o\npredictions: {out}"
                ),
            ),
        ] {
            let with: Value = serde_yaml::from_str(&with).unwrap();
            assert!(assets_for(op, Some(&with)).is_err(), "{op} {with:?}");
        }
    }
    let both = surprise_with("predictions: ./build/out.parquet");
    assert!(assets_for("surprise", Some(&both)).is_err());
}

/// As for `ydf`: refused before a folder is made or `uv` starts.
#[cfg(unix)]
#[test]
fn statsforecast_and_surprise_refuse_a_write_a_symbolic_link_carries_outside() {
    let protocol = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("away")).unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(protocol.path(), &env);
    let forecast: Value =
        serde_yaml::from_str("input: i\ntime: t\nvalue: v\nhorizon: 1\nout: away/new/o.parquet")
            .unwrap();
    let recommend: Value = serde_yaml::from_str(
        "ratings: r\nuser: u\nitem: i\nrating: s\nout: new/o\npredictions: away/new/p.parquet",
    )
    .unwrap();
    for (err, key) in [
        (Statsforecast.run(&forecast, &ctx).unwrap_err(), "`out: "),
        (
            Surprise.run(&recommend, &ctx).unwrap_err(),
            "`predictions: ",
        ),
    ] {
        let err = err.to_string();
        assert!(
            err.contains(key) && err.contains("outside the Protocol"),
            "{err}"
        );
    }
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    assert!(!protocol.path().join("new").exists());
}

#[test]
fn statsforecast_and_surprise_argv_carries_only_the_keys_set() {
    let dir = Path::new("proto");
    let argv = |with: &Value| {
        statsforecast_invocation(&StatsforecastConfig::parse(with).unwrap(), dir).unwrap()[3..]
            .to_vec()
    };
    assert_eq!(
        argv(&statsforecast_with(
            "series: -shop\nmodel: ets\nseason_length: 12\nlevels: [50, 90]"
        )),
        [
            "--input=proto/build/in.parquet",
            "--series=-shop",
            "--time=month",
            "--value=sales",
            "--horizon=3",
            "--model=ets",
            "--season-length=12",
            "--level=50",
            "--level=90",
            "--out=proto/build/out.parquet",
        ]
    );
    assert_eq!(argv(&statsforecast_with("")).len(), 5);

    let argv = |with: &Value| {
        surprise_invocation(&SurpriseConfig::parse(with).unwrap(), dir).unwrap()[3..].to_vec()
    };
    assert_eq!(
        argv(&surprise_with(
            "algorithm: nmf\nfactors: 4\nepochs: 9\nseed: 7\ntop_n: 2\npairs: p\npredictions: ./q"
        )),
        [
            "--ratings=proto/build/r.parquet",
            "--user=person",
            "--item=film",
            "--rating=stars",
            "--algorithm=nmf",
            "--factors=4",
            "--epochs=9",
            "--seed=7",
            "--top-n=2",
            "--out=proto/build/out.parquet",
            "--pairs=proto/p",
            "--predictions=proto/q",
        ]
    );
    assert_eq!(argv(&surprise_with("")).len(), 5);
}

// ── dlt ──────────────────────────────────────────────────────────────────

/// A step paging a cursor API whose query keys carry brackets and whose page size
/// is an integer, with every optional key set.
const DLT_STEP: &str = r#"
source:
  client:
    base_url: https://api.example.org/v1/
    paginator: { type: json_link, next_url_path: links.next }
  resources:
    - name: records
      endpoint:
        path: records
        data_selector: data
        params:
          "filter[entity.kind]": ABC
          "page[size]": 200
          "page[cursor]": "*"
expect_total: { path: meta.total, tolerance: 5 }
page_delay_seconds: 0.25
out: build/records.jsonl
"#;

/// The step with only its required keys.
const DLT_MINIMAL_STEP: &str = r#"
source:
  client: { base_url: https://api.example.org/v1/ }
  resources: [records]
out: build/records.jsonl
"#;

fn dlt_argv(yaml: &str, dir: &Path) -> Vec<String> {
    let with: Value = serde_yaml::from_str(yaml).unwrap();
    dlt_invocation(&DltConfig::parse(&with).unwrap(), dir, None).unwrap()
}

/// The value the argv passes after `flag`, if it passes `flag`.
fn dlt_flag<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter()
        .position(|a| a == flag)
        .map(|at| argv[at + 1].as_str())
}

/// The refusal manifest load gives `yaml`, which has to be a `dlt: ` validation
/// error; and `run` gives the same refusal before it spawns anything.
fn dlt_refusal(yaml: &str) -> String {
    let with: Value = serde_yaml::from_str(yaml).unwrap();
    let at_load = match assets_for("dlt@1", Some(&with)) {
        Err(Error::ManifestValidation(m)) => m,
        other => panic!("manifest load must refuse {yaml}: {other:?}"),
    };
    assert!(at_load.starts_with("dlt: "), "{at_load}");
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let ctx = OpContext {
        dir: dir.path(),
        db_path: &dir.path().join("p.duckdb"),
        env: &env,
        dotenv: no_dotenv(),
        timeout: None,
        cache: None,
        packs: HashMap::new(),
        step_name: "dlt",
        workspace_key: None,
        source_dir: dir.path(),
        force: false,
        publish: false,
        no_publish: false,
        offline: false,
        assets: crate::local_assets::run_plan::AssetRunOptions::default(),
        forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
        rotated_secrets: None,
        secrets: ResolvedStepSecrets::empty(),
        strip_env: no_strip_env(),
        scrubber: no_scrubber(),
        parent_inputs: no_parent_inputs(),
        connection: None,
    };
    match Dlt.run(&with, &ctx) {
        Err(Error::ManifestValidation(m)) => assert_eq!(m, at_load),
        other => panic!("run must refuse {yaml} before spawning uv: {other:?}"),
    }
    at_load
}

#[test]
fn dlt_is_ingress_and_produces_only_out() {
    let op = resolve("dlt@1").unwrap();
    assert!(
        op.ingress(),
        "dlt fetches from the network, so `arc test` needs a fixture"
    );
    let with: Value = serde_yaml::from_str(DLT_STEP).unwrap();
    let a = op.assets(&with).unwrap();
    assert_eq!(a.produces, vec!["build/records.jsonl".to_string()]);
    assert_eq!(
        a.kinds["build/records.jsonl"],
        crate::asset_kind::AssetKind::File
    );
    assert!(
        a.reads.is_empty(),
        "the API is not a graph node: {:?}",
        a.reads
    );
}

#[test]
fn dlt_argv_carries_the_source_as_json_with_bracketed_keys_and_integers_intact() {
    let dir = tempfile::tempdir().unwrap();
    let argv = dlt_argv(DLT_STEP, dir.path());
    assert_eq!(argv[..2], ["run", "--script"]);
    let source: serde_json::Value =
        serde_json::from_str(dlt_flag(&argv, "--source-json").expect("--source-json")).unwrap();
    let params = &source["resources"][0]["endpoint"]["params"];
    assert_eq!(params["filter[entity.kind]"], serde_json::json!("ABC"));
    assert_eq!(params["page[cursor]"], serde_json::json!("*"));
    assert!(
        params["page[size]"].is_u64() && params["page[size]"] == serde_json::json!(200),
        "an integer param stays an integer, not 200.0 or \"200\": {params}"
    );
    assert_eq!(
        source["client"]["paginator"],
        serde_json::json!({"type": "json_link", "next_url_path": "links.next"})
    );
    assert_eq!(
        dlt_flag(&argv, "--out"),
        Some(
            dir.path()
                .join("build/records.jsonl")
                .display()
                .to_string()
                .as_str()
        )
    );
    assert_eq!(dlt_flag(&argv, "--expect-total-path"), Some("meta.total"));
    assert_eq!(dlt_flag(&argv, "--expect-total-tolerance"), Some("5"));
    assert_eq!(dlt_flag(&argv, "--page-delay-seconds"), Some("0.25"));
}

#[test]
fn dlt_argv_omits_unset_options() {
    let dir = tempfile::tempdir().unwrap();
    let argv = dlt_argv(DLT_MINIMAL_STEP, dir.path());
    for flag in [
        "--expect-total-path",
        "--expect-total-tolerance",
        "--page-delay-seconds",
    ] {
        assert!(!argv.iter().any(|a| a == flag), "{flag} in {argv:?}");
    }
    // `expect_total` with only a path passes the tolerance it defaults to.
    let argv = dlt_argv(
        &format!("{DLT_MINIMAL_STEP}expect_total: {{ path: meta.total }}\n"),
        dir.path(),
    );
    assert_eq!(dlt_flag(&argv, "--expect-total-path"), Some("meta.total"));
    assert_eq!(dlt_flag(&argv, "--expect-total-tolerance"), Some("0"));
}

#[test]
fn dlt_refuses_an_unknown_key() {
    let top = dlt_refusal(&format!("{DLT_MINIMAL_STEP}max_pages: 2\n"));
    assert!(top.contains("max_pages"), "{top}");
    let inner = dlt_refusal(&format!(
        "{DLT_MINIMAL_STEP}expect_total: {{ path: meta.total, slack: 1 }}\n"
    ));
    assert!(inner.contains("slack"), "{inner}");
}

#[test]
fn dlt_refuses_a_source_that_is_not_a_mapping() {
    for source in ["https://api.example.org/v1/records", "[records]"] {
        let msg = dlt_refusal(&format!("source: {source}\nout: o.jsonl\n"));
        assert!(msg.contains("source"), "{msg}");
    }
}

#[test]
fn dlt_refuses_a_negative_page_delay() {
    for delay in ["-0.5", ".nan", ".inf"] {
        let msg = dlt_refusal(&format!("{DLT_MINIMAL_STEP}page_delay_seconds: {delay}\n"));
        assert!(msg.contains("page_delay_seconds"), "{msg}");
    }
    let tolerance = dlt_refusal(&format!(
        "{DLT_MINIMAL_STEP}expect_total: {{ path: meta.total, tolerance: -1 }}\n"
    ));
    assert!(tolerance.contains("tolerance"), "{tolerance}");
}

#[test]
fn dlt_refuses_source_values_json_would_alter() {
    let step = |params: &str| {
        format!(
            "source:\n  client: {{ base_url: https://api.example.org/v1/ }}\n  resources:\n    - name: r\n      endpoint:\n        params: {params}\nout: o.jsonl\n"
        )
    };
    for (params, names) in [
        (
            "{ limit: .inf }",
            "source.resources[0].endpoint.params.limit is .inf",
        ),
        (
            "{ limit: .nan }",
            "source.resources[0].endpoint.params.limit is .nan",
        ),
        (
            "{ kind: !foo bar }",
            "source.resources[0].endpoint.params.kind is a tagged value (!foo)",
        ),
        (
            "{ 200: x }",
            "source.resources[0].endpoint.params has the key 200",
        ),
        (
            "{ true: x }",
            "source.resources[0].endpoint.params has the key true",
        ),
    ] {
        let msg = dlt_refusal(&step(params));
        assert!(msg.contains(names), "{params}: {msg}");
    }
    // A quoted key and a finite float pass through.
    let with: Value = serde_yaml::from_str(&step("{ \"200\": x, ratio: 0.5 }")).unwrap();
    assert!(assets_for("dlt@1", Some(&with)).is_ok());
}

#[test]
fn dlt_resolves_by_semver() {
    assert!(resolve("dlt@1").is_ok());
    assert!(resolve("dlt@^1.0").is_ok());
    assert!(resolve("dlt@2").is_err());
}

#[test]
fn dlt_reads_the_status_its_script_prints_last() {
    let failed = |code, stderr: &str| {
        dlt_answer(Error::StepFailed {
            step: String::new(),
            code,
            stderr: stderr.to_string(),
        })
    };
    match failed(
        1,
        "error: fetch failed: HTTPError: 404\narc-source-status: 404\n",
    ) {
        Error::SourceAnswered {
            answer, message, ..
        } => {
            assert_eq!(
                answer,
                Answer::Status {
                    code: 404,
                    retry_after: None
                }
            );
            assert_eq!(message, "error: fetch failed: HTTPError: 404");
        }
        other => panic!("expected the answer, got {other:?}"),
    }
    for (code, stderr) in [
        (1, "error: fetch failed: ConnectionError: refused\n"),
        (1, "arc-source-status: 404\nerror: something after it\n"),
        (2, "arc-source-status: 404\n"),
    ] {
        assert!(
            matches!(failed(code, stderr), Error::StepFailed { .. }),
            "{stderr}"
        );
    }
}

#[test]
fn the_operators_that_report_an_answer_are_the_three_fetches() {
    let reporting: Vec<&str> = catalog()
        .iter()
        .filter(|op| op.reports_answer())
        .map(|op| op.name())
        .collect();
    assert_eq!(reporting, ["dlt", "http_fetch", "opendal_fetch"]);
}

/// The script is run from a file named for what it does, never `dlt.py`: the
/// script's own directory is first on `sys.path`, so a `dlt.py` there would be
/// what `import dlt` finds.
#[test]
fn dlt_materialises_its_script_under_a_name_that_does_not_shadow_dlt() {
    let dir = tempfile::tempdir().unwrap();
    let argv = dlt_argv(DLT_MINIMAL_STEP, dir.path());
    let script = Path::new(&argv[2]);
    assert_eq!(script.file_name().unwrap(), "rest_fetch.py");
    assert_eq!(std::fs::read_to_string(script).unwrap(), DLT_PY);
    assert!(!script.with_file_name("dlt.py").exists());
    // The test that blocks the script's folder names it with this constant.
    assert!(script.parent().unwrap().ends_with(DLT_CACHE_DIR));
    assert_eq!(DLT_CACHE_DIR, format!("arcform-op-dlt-{}", Dlt.version()));
}

// ── frictionless_validate ────────────────────────────────────────────────

fn frictionless_validate_refusal(yaml: &str) -> String {
    let with: Value = serde_yaml::from_str(yaml).unwrap();
    let at_load = match assets_for("frictionless_validate@1", Some(&with)) {
        Err(Error::ManifestValidation(m)) => m,
        other => panic!("manifest load must refuse {yaml}: {other:?}"),
    };
    assert!(at_load.starts_with("frictionless_validate: "), "{at_load}");
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(dir.path(), &env);
    match FrictionlessValidate.run(&with, &ctx) {
        Err(Error::ManifestValidation(m)) => assert_eq!(m, at_load),
        other => panic!("run must refuse {yaml} before spawning uv: {other:?}"),
    }
    at_load
}

#[test]
fn frictionless_validate_is_in_catalog_and_versioned() {
    let op = resolve("frictionless_validate@1").unwrap();
    assert_eq!(op.name(), "frictionless_validate");
    assert_eq!(op.version(), semver::Version::new(1, 0, 0));
    assert!(!op.ingress());
    assert!(!op.publishes());
    assert!(!op.always_runs());
    assert!(resolve("frictionless_validate").is_ok());
    assert!(resolve("frictionless_validate@^1.0").is_ok());
    assert!(resolve("frictionless_validate@2").is_err());
}

#[test]
fn frictionless_validate_declares_reads_and_no_produces() {
    let minimal: Value = serde_yaml::from_str("descriptor: build/datapackage.json").unwrap();
    let a = assets_for("frictionless_validate@1", Some(&minimal)).unwrap();
    assert_eq!(a.reads, vec!["build/datapackage.json".to_string()]);
    assert_eq!(
        a.kinds["build/datapackage.json"],
        crate::asset_kind::AssetKind::File
    );
    assert!(a.produces.is_empty());

    let with_rej: Value = serde_yaml::from_str(
        "descriptor: build/datapackage.json\nrejections: frictionless-rejections.json",
    )
    .unwrap();
    let a = assets_for("frictionless_validate@1", Some(&with_rej)).unwrap();
    assert_eq!(
        a.reads,
        vec![
            "build/datapackage.json".to_string(),
            "frictionless-rejections.json".to_string(),
        ]
    );
    assert_eq!(
        a.kinds["frictionless-rejections.json"],
        crate::asset_kind::AssetKind::File
    );
    assert!(a.produces.is_empty());
}

#[test]
fn frictionless_validate_refuses_bad_config() {
    frictionless_validate_refusal("{}");
    frictionless_validate_refusal("descriptor: datapackage.json\nextra: 1");
    let empty_desc = frictionless_validate_refusal("descriptor: '   '");
    assert!(empty_desc.contains("`descriptor`"), "{empty_desc}");
    let empty_rej =
        frictionless_validate_refusal("descriptor: datapackage.json\nrejections: '   '");
    assert!(empty_rej.contains("`rejections`"), "{empty_rej}");
}

#[test]
fn frictionless_validate_invocation_passes_descriptor_and_optional_rejections() {
    let dir = tempfile::tempdir().unwrap();
    let minimal = FrictionlessValidateConfig::parse(
        &serde_yaml::from_str("descriptor: build/datapackage.json").unwrap(),
    )
    .unwrap();
    let argv = frictionless_validate_invocation(&minimal, dir.path()).unwrap();
    assert_eq!(&argv[0..2], ["run", "--script"]);
    let script = Path::new(&argv[2]);
    assert_eq!(script.file_name().unwrap(), "frictionless_validate.py");
    assert_eq!(
        std::fs::read_to_string(script).unwrap(),
        FRICTIONLESS_VALIDATE_PY
    );
    assert!(!script.with_file_name("frictionless.py").exists());
    assert_eq!(
        &argv[3..],
        [
            "--descriptor",
            &dir.path()
                .join("build/datapackage.json")
                .display()
                .to_string(),
        ]
    );

    let with_rej = FrictionlessValidateConfig::parse(
        &serde_yaml::from_str(
            "descriptor: build/datapackage.json\nrejections: ../../datasets/frictionless-rejections.json",
        )
        .unwrap(),
    )
    .unwrap();
    let argv = frictionless_validate_invocation(&with_rej, dir.path()).unwrap();
    assert_eq!(
        &argv[3..],
        [
            "--descriptor",
            &dir.path()
                .join("build/datapackage.json")
                .display()
                .to_string(),
            "--rejections",
            &dir.path()
                .join("../../datasets/frictionless-rejections.json")
                .display()
                .to_string(),
        ]
    );
}

// ── find_topics ──────────────────────────────────────────────────────────

fn find_topics_with(extra: &str) -> Value {
    serde_yaml::from_str(&format!(
        "input: build/docs.parquet\ncolumn: body\ntopics: 3\nout: build/topics.parquet\nweights: build/weights.parquet\n{extra}"
    ))
    .unwrap()
}

#[test]
fn find_topics_declares_input_and_both_outputs() {
    let a = assets_for("find_topics@1", Some(&find_topics_with("id: doc_id"))).unwrap();
    assert_eq!(a.reads, vec!["build/docs.parquet"]);
    assert_eq!(
        a.produces,
        vec![
            "build/topics.parquet".to_string(),
            "build/weights.parquet".to_string(),
        ]
    );
    assert!(resolve("find_topics").is_ok());
    assert!(resolve("find_topics@1").is_ok());
    assert!(resolve("find_topics@2").is_err());
}

#[test]
fn find_topics_refuses_bad_settings_before_uv_starts() {
    for (extra, says) in [
        ("id: ''", "`id` is empty"),
        ("id: body", "both name column"),
        ("id: Topic", "written to `weights`"),
        ("id: weight", "written to `weights`"),
        ("top_words: 0", "`top_words: 0`"),
        ("max_features: 0", "`max_features: 0`"),
        ("min_df: 0", "`min_df: 0`"),
        ("max_df: 0", "must be in (0, 1]"),
        ("max_df: 1.5", "must be in (0, 1]"),
        ("stop_words: french", "`stop_words: french`"),
        ("max_iter: 0", "`max_iter: 0`"),
        ("seed: 4294967296", "at most"),
        ("extra: 1", "unknown field"),
    ] {
        let err = assets_for("find_topics", Some(&find_topics_with(extra)))
            .expect_err(extra)
            .to_string();
        assert!(err.contains(says), "{extra}: {err}");
    }
    let one_topic: Value = serde_yaml::from_str(
        "input: i.parquet\ncolumn: body\ntopics: 1\nout: t.parquet\nweights: w.parquet",
    )
    .unwrap();
    assert!(assets_for("find_topics", Some(&one_topic)).is_err());
    for bad_path in [
        "input: i.parquet\ncolumn: body\ntopics: 2\nout: ../t.parquet\nweights: w.parquet",
        "input: i.parquet\ncolumn: body\ntopics: 2\nout: t.parquet\nweights: ./i.parquet",
        "input: i.parquet\ncolumn: body\ntopics: 2\nout: t.parquet\nweights: ./t.parquet",
    ] {
        let with: Value = serde_yaml::from_str(bad_path).unwrap();
        assert!(
            assets_for("find_topics", Some(&with)).is_err(),
            "{bad_path}"
        );
    }
    assert!(
        assets_for("find_topics", Some(&find_topics_with("max_df: 1"))).is_ok(),
        "max_df: 1 is the inclusive upper bound"
    );
}

#[cfg(unix)]
#[test]
fn find_topics_refuses_a_write_a_symbolic_link_carries_outside() {
    let protocol = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), protocol.path().join("away")).unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(protocol.path(), &env);
    for (with, key) in [
        (
            "input: i.parquet\ncolumn: body\ntopics: 2\nout: away/t.parquet\nweights: w.parquet",
            "`out: ",
        ),
        (
            "input: i.parquet\ncolumn: body\ntopics: 2\nout: t.parquet\nweights: away/w.parquet",
            "`weights: ",
        ),
    ] {
        let with: Value = serde_yaml::from_str(with).unwrap();
        let err = FindTopics.run(&with, &ctx).unwrap_err().to_string();
        assert!(
            err.contains(key) && err.contains("outside the Protocol"),
            "{err}"
        );
    }
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

#[test]
fn find_topics_argv_carries_only_the_keys_set() {
    let dir = Path::new("proto");
    let argv = |with: &Value| {
        find_topics_invocation(&FindTopicsConfig::parse(with).unwrap(), dir).unwrap()[3..].to_vec()
    };
    assert_eq!(
        argv(&find_topics_with(
            "id: -doc\ntop_words: 5\nmax_features: 1000\nmin_df: 1\nmax_df: 0.8\nstop_words: none\nmax_iter: 10\nseed: 42"
        )),
        [
            "--input=proto/build/docs.parquet",
            "--column=body",
            "--id=-doc",
            "--topics=3",
            "--top-words=5",
            "--max-features=1000",
            "--min-df=1",
            "--max-df=0.8",
            "--stop-words=none",
            "--max-iter=10",
            "--seed=42",
            "--out=proto/build/topics.parquet",
            "--weights=proto/build/weights.parquet",
        ]
    );
    assert_eq!(argv(&find_topics_with("")).len(), 5);
}
