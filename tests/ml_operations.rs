//! The modelling and statistical-test operations of `src/record/ml_ops.rs`
//! (`train-linear-model`, `apply-model`, `cluster-rows`, `test-means`,
//! `test-groups` and `test-counts`), recorded and run through the `arc` binary
//! and compared with scikit-learn's and SciPy's answers on the same rows, which
//! `tests/fixtures/ml/reference.py` writes.
//!
//! What needs only DuckDB's own SQL runs unconditionally. A test that installs
//! `stats_duck` is `#[ignore]`d and run by the DuckDB 2.0.1 step of
//! `.github/workflows/ci.yml`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use serde_json::Value;

const FEATURES: &str = "features=sepal_length,sepal_width,petal_length,petal_width";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ml")
        .join(name)
}

fn reference() -> Value {
    serde_json::from_slice(&std::fs::read(fixture("reference.json")).unwrap()).unwrap()
}

fn numbers(value: &Value) -> Vec<f64> {
    let list = value.as_array().expect("a reference list");
    list.iter().map(|v| v.as_f64().unwrap()).collect()
}

fn texts(value: &Value) -> Vec<String> {
    let list = value.as_array().expect("a reference list");
    list.iter().map(|v| v.as_str().unwrap().into()).collect()
}

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    duckdb: Option<PathBuf>,
}

impl Protocol {
    /// A Protocol whose first step, `seed`, runs `seed`.
    fn new(seed: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("proto");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        for name in ["iris.csv", "iris_scores.csv", "moons.csv"] {
            std::fs::copy(fixture(name), dir.join(name)).unwrap();
        }
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: ml\nengine: duckdb\ndb: ml.duckdb\n\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(dir.join("models/01_seed.sql"), seed).unwrap();
        Protocol {
            _root: root,
            dir,
            duckdb: None,
        }
    }

    fn iris() -> Self {
        Self::new("CREATE OR REPLACE TABLE iris AS FROM 'iris.csv' ORDER BY id;\n")
    }

    fn live(mut self) -> Self {
        self.duckdb = Some(live_duckdb());
        self
    }

    fn arc(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", self.dir.join("../history"))
            .args(args);
        if let Some(bin) = &self.duckdb {
            cmd.env("ARC_DUCKDB_BIN", bin);
        }
        cmd.output().expect("spawn arc")
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.arc(args);
        assert!(
            out.status.success(),
            "arc {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(!out.status.success(), "arc {args:?} succeeded");
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn record_args<'a>(op: &'a str, on: &'a str, name: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["operation", "record", op, "--on", on, "--name", name];
        for pair in rest {
            match pair.strip_prefix("read:") {
                Some(read) => args.extend(["--read", read]),
                None => args.extend(["--arg", pair]),
            }
        }
        args
    }

    fn record(&self, op: &str, on: &str, name: &str, rest: &[&str]) -> Output {
        self.ok(&Self::record_args(op, on, name, rest))
    }

    fn refuses(&self, op: &str, on: &str, rest: &[&str]) -> String {
        self.fails(&Self::record_args(op, on, "refused", rest))
    }

    fn db(&self) -> duckdb::Connection {
        duckdb::Connection::open(self.dir.join("ml.duckdb")).unwrap()
    }

    fn column<T: duckdb::types::FromSql>(&self, sql: &str) -> Vec<T> {
        let db = self.db();
        let mut statement = db.prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

fn live_duckdb() -> PathBuf {
    static READY: OnceLock<PathBuf> = OnceLock::new();
    READY
        .get_or_init(|| {
            let bin = std::env::var_os("ARC_DUCKDB_RECORD_BIN")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                        .map(|dir| dir.join("duckdb"))
                        .find(|bin| bin.is_file())
                })
                .expect("a DuckDB 2.0.1 command line");
            let out = Command::new(env!("CARGO_BIN_EXE_arc"))
                .env("ARC_DUCKDB_BIN", &bin)
                .args(["extensions", "ensure", "--ext", "stats_duck"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            bin
        })
        .clone()
}

fn close(what: &str, got: &[f64], want: &[f64], tolerance: f64) {
    assert_eq!(got.len(), want.len(), "{what}: {got:?} against {want:?}");
    for (at, (g, w)) in got.iter().zip(want).enumerate() {
        assert!(
            (g - w).abs() <= tolerance * w.abs().max(1.0),
            "{what}[{at}]: {g} against {w}"
        );
    }
}

/// That two labellings split the rows alike, whatever each calls its clusters. The
/// reference marks a row in no cluster `-1`, and arc leaves its number out.
fn same_clusters(what: &str, got: &[Option<i64>], want: &Value) {
    let want: Vec<i64> = want
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    assert_eq!(got.len(), want.len(), "{what}");
    let mut names = std::collections::BTreeMap::new();
    let mut back = std::collections::BTreeMap::new();
    for (at, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g.is_none(), *w == -1, "{what}: row {at} is {g:?} and {w}");
        if let Some(g) = g {
            assert_eq!(names.entry(*g).or_insert(*w), w, "{what}: row {at}");
            assert_eq!(back.entry(*w).or_insert(*g), g, "{what}: row {at}");
        }
    }
    // Clusters are numbered from 1 in the order they first appear.
    let mut first = Vec::new();
    for g in got.iter().flatten() {
        if !first.contains(g) {
            first.push(*g);
        }
    }
    assert!(
        first.iter().copied().eq(1..=first.len() as i64),
        "{first:?}"
    );
}

#[test]
fn cluster_rows_matches_scikit_learn_and_scipy() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE iris AS FROM 'iris.csv' ORDER BY id;\n\
         CREATE OR REPLACE TABLE moons AS FROM 'moons.csv' ORDER BY id;\n",
    );
    let cases: [(&str, &str, &str, &[&str]); 9] = [
        ("kmeans", "iris", FEATURES, &["clusters=3"]),
        ("dbscan", "iris", FEATURES, &["method=dbscan", "radius=0.5"]),
        (
            "moons_dbscan",
            "moons",
            "features=a,b",
            &["method=dbscan", "radius=0.3"],
        ),
        (
            "hierarchical_average",
            "iris",
            FEATURES,
            &["method=hierarchical", "clusters=3"],
        ),
        (
            "hierarchical_complete",
            "iris",
            FEATURES,
            &["method=hierarchical", "clusters=3", "linkage=complete"],
        ),
        (
            "hierarchical_single",
            "iris",
            FEATURES,
            &["method=hierarchical", "clusters=3", "linkage=single"],
        ),
        (
            "moons_average",
            "moons",
            "features=a,b",
            &["method=hierarchical", "clusters=3"],
        ),
        (
            "moons_complete",
            "moons",
            "features=a,b",
            &["method=hierarchical", "clusters=3", "linkage=complete"],
        ),
        (
            "moons_single",
            "moons",
            "features=a,b",
            &["method=hierarchical", "clusters=3", "linkage=single"],
        ),
    ];
    for (name, on, features, rest) in cases {
        let mut args = vec![features];
        args.extend(rest);
        p.record("cluster-rows", on, name, &args);
    }
    p.ok(&["run"]);
    let reference = reference();
    for (name, ..) in cases {
        let got = p.column::<Option<i64>>(&format!("SELECT cluster FROM {name} ORDER BY id"));
        same_clusters(name, &got, &reference[name]);
    }
}

#[test]
fn cluster_rows_keeps_rows_it_cannot_place_and_scales_when_asked() {
    // `big` swamps `small` unless each is scaled first.
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE t AS SELECT * FROM (VALUES
           (1, 0.0, 1000.0, 'x'), (2, 0.1, 5000.0, 'y'), (3, NULL, 0.0, 'z'),
           (4, 9.0, 1100.0, 'x'), (5, 9.1, 4900.0, 'y')) v(id, small, big, v);\n",
    );
    let clusters = |name: &str| {
        p.column::<Option<i64>>(&format!("SELECT \"group no\" FROM {name} ORDER BY id"))
    };
    let base = [
        "features=small,big",
        "clusters=2",
        "cluster_column=group no",
    ];
    p.record("cluster-rows", "t", "raw", &base);
    p.record("cluster-rows", "t", "again", &base);
    p.ok(&["run"]);
    assert_eq!(clusters("raw"), [Some(1), Some(2), None, Some(1), Some(2)]);
    assert_eq!(clusters("raw"), clusters("again"));
    assert_eq!(
        p.column::<String>("SELECT v FROM raw ORDER BY id").concat(),
        "xyzxy",
        "a column named like the step's own working names is kept"
    );

    // Four corners split either way at two clusters once both features weigh alike,
    // so ask for four and for the tightest pair.
    p.record(
        "cluster-rows",
        "t",
        "scaled",
        &[
            "features=small,big",
            "method=dbscan",
            "radius=1",
            "min_points=1",
            "standardise=true",
            "cluster_column=group no",
        ],
    );
    p.ok(&["run"]);
    assert_eq!(
        clusters("scaled"),
        [Some(1), Some(2), None, Some(3), Some(4)]
    );
}

#[test]
fn cluster_rows_refuses_what_it_cannot_do() {
    let p = Protocol::iris();
    for (rest, says) in [
        (
            &["features=petal_width"][..],
            "needs the argument `clusters`",
        ),
        (
            &["features=petal_width", "method=dbscan"],
            "needs the argument `radius`",
        ),
        (
            &["features=petal_width", "clusters=2", "radius=1"],
            "takes no `radius`",
        ),
        (
            &[
                "features=petal_width",
                "method=hierarchical",
                "clusters=2",
                "seed=3",
            ],
            "takes no `seed`",
        ),
        (&["features=petal_width,Petal_Width", "clusters=2"], "etal_"),
    ] {
        let err = p.refuses("cluster-rows", "iris", rest);
        assert!(err.contains(says), "{rest:?}: {err}");
    }
    p.record(
        "cluster-rows",
        "iris",
        "many",
        &["features=petal_width", "clusters=100"],
    );
    let err = p.fails(&["run"]);
    assert!(
        err.contains("100 clusters need at least 100 different rows and the table holds 22"),
        "{err}"
    );
}

#[test]
fn hierarchical_clustering_refuses_a_table_too_large_for_every_pair() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE t AS SELECT i::DOUBLE AS x FROM range(10001) r(i);\n",
    );
    p.record(
        "cluster-rows",
        "t",
        "c",
        &["features=x", "method=hierarchical", "clusters=2"],
    );
    let err = p.fails(&["run"]);
    assert!(
        err.contains("at most 10000 rows and the table holds 10001"),
        "{err}"
    );
}

#[test]
fn naive_bayes_trains_and_applies_as_scikit_learn_does() {
    let p = Protocol::iris();
    let args = ["target_column=species", FEATURES, "algorithm=naive_bayes"];
    p.record("train-linear-model", "iris", "model", &args);
    p.record(
        "apply-model",
        "iris",
        "scored",
        &["read:model=model", "probability_column=certainty"],
    );
    p.ok(&["run"]);
    let reference = reference();
    assert_eq!(
        p.column::<String>("SELECT prediction FROM scored ORDER BY id"),
        texts(&reference["naive_bayes"])
    );
    close(
        "probability",
        &p.column::<f64>("SELECT certainty FROM scored ORDER BY id"),
        &numbers(&reference["naive_bayes_probability"]),
        1e-9,
    );
    // The published class means of petal length.
    close(
        "means",
        &p.column::<f64>("SELECT value FROM model WHERE parameter = 'mean' AND feature = 'petal_length' ORDER BY class"),
        &[1.462, 4.26, 5.552],
        1e-12,
    );
    assert_eq!(
        p.column::<String>(
            "SELECT DISTINCT library || ' ' || target || ' ' || target_type FROM model"
        ),
        ["duckdb species VARCHAR"]
    );
}

/// `apply-model` numbers rows in a column of its own, which a column of that name in the
/// table scored would stand in for.
#[test]
fn apply_model_refuses_a_table_holding_its_working_column() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE train AS SELECT i::DOUBLE AS a, i > 20 AS late FROM range(41) r(i);
         CREATE OR REPLACE TABLE fresh AS SELECT 2.0 AS a, 'kept' AS __arc_rn;\n",
    );
    p.record(
        "train-linear-model",
        "train",
        "m",
        &["target_column=late", "features=a", "algorithm=naive_bayes"],
    );
    p.record("apply-model", "fresh", "scored", &["read:model=m"]);
    let said = p.fails(&["run"]);
    assert!(
        said.contains("apply-model: the table fresh already has a column called __arc_rn,"),
        "{said}"
    );
}

/// A model scores rows of a table that never held its target, matches features
/// whatever their case or place, keeps a row it cannot score, and predicts in the
/// target's own type.
#[test]
fn apply_model_scores_new_rows_without_the_training_table() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE train AS
           SELECT i, i::DOUBLE AS a, (i % 5)::DOUBLE AS \"b c\", i % 2 AS odd, i > 20 AS late, 10 + (i > 20)::INT AS code,
                  CASE WHEN i > 20 THEN 170141183460469231731687303715884105727 ELSE 7 END::HUGEINT AS total
           FROM range(41) r(i);
         CREATE OR REPLACE TABLE fresh AS SELECT * FROM (VALUES
           ('low', 2.0, 3), ('gone', 1.0, NULL), ('high', 0.0, 39)) v(\"name\", \"B C\", A);\n",
    );
    for target in ["late", "code", "total"] {
        let target_arg = format!("target_column={target}");
        let model = format!("{target}_model");
        p.record(
            "train-linear-model",
            "train",
            &model,
            &[&target_arg, "features=a,b c", "algorithm=naive_bayes"],
        );
        let read = format!("read:model={model}");
        p.record(
            "apply-model",
            "fresh",
            &format!("{target}_scored"),
            &[&read, "prediction_column=says"],
        );
    }
    p.ok(&["run"]);
    assert_eq!(
        p.column::<Option<bool>>("SELECT says FROM late_scored"),
        [Some(false), None, Some(true)]
    );
    assert_eq!(
        p.column::<Option<i64>>("SELECT says FROM code_scored"),
        [Some(10), None, Some(11)]
    );
    // A `sum` of whole numbers is a HUGEINT, wider than a BIGINT holds.
    assert_eq!(
        p.column::<Option<String>>("SELECT typeof(says) || ' ' || says FROM total_scored"),
        [
            Some("HUGEINT 7".to_string()),
            None,
            Some("HUGEINT 170141183460469231731687303715884105727".to_string())
        ]
    );
    assert_eq!(
        p.column::<String>("SELECT column_name FROM information_schema.columns WHERE table_name = 'late_scored' ORDER BY ordinal_position"),
        ["name", "B C", "A", "says"]
    );

    p.ok(&[
        "operation",
        "record",
        "hide-column",
        "--on",
        "fresh",
        "--name",
        "narrow",
        "--arg",
        "column=A",
    ]);
    p.record(
        "apply-model",
        "narrow",
        "lacking",
        &["read:model=late_model"],
    );
    let err = p.fails(&["run"]);
    assert!(
        err.contains("lacks columns the model learned from: a"),
        "{err}"
    );
}

#[test]
fn modelling_operations_refuse_a_table_they_cannot_use() {
    let p = Protocol::iris();
    for (op, rest, says) in [
        ("apply-model", &["read:model=iris"][..], "are both `iris`"),
        (
            "apply-model",
            &["read:model=seed", "probability_column=Prediction"],
            "same column",
        ),
        (
            "train-linear-model",
            &["target_column=species", "features=petal_width,species"],
            "species",
        ),
    ] {
        let err = p.refuses(op, "iris", rest);
        assert!(err.contains(says), "{op} {rest:?}: {err}");
    }
    p.record(
        "train-linear-model",
        "iris",
        "one_class",
        &[
            "target_column=kind",
            "features=petal_width",
            "algorithm=naive_bayes",
        ],
    );
    std::fs::write(
        p.dir.join("models/01_seed.sql"),
        "CREATE OR REPLACE TABLE iris AS SELECT *, 'flower' AS kind FROM 'iris.csv';\n",
    )
    .unwrap();
    let err = p.fails(&["run"]);
    assert!(
        err.contains("needs at least two classes and the target holds 1"),
        "{err}"
    );
}

#[test]
fn each_operation_declares_the_extension_its_sql_loads() {
    let p = Protocol::iris();
    let train = |algorithm| vec!["target_column=species", "features=petal_width", algorithm];
    for (name, op, args, extension) in [
        (
            "m1",
            "train-linear-model",
            vec!["target_column=petal_width", "features=petal_length"],
            Some("stats_duck"),
        ),
        (
            "m2",
            "train-linear-model",
            train("algorithm=logistic_regression"),
            Some("stats_duck"),
        ),
        (
            "m3",
            "train-linear-model",
            train("algorithm=naive_bayes"),
            None,
        ),
        (
            "t1",
            "test-means",
            vec!["value_column=petal_width", "kind=one_sample"],
            Some("stats_duck"),
        ),
        (
            "t2",
            "test-groups",
            vec!["value_column=petal_width", "group_column=species"],
            Some("stats_duck"),
        ),
        (
            "t3",
            "test-counts",
            vec!["category_column=species", "kind=goodness_of_fit"],
            Some("stats_duck"),
        ),
    ] {
        p.record(op, "iris", name, &args);
        let manifest = arcform::spec::Manifest::load(&p.dir).unwrap();
        let step = manifest
            .top_level_steps()
            .iter()
            .find(|s| s.name == name)
            .unwrap();
        assert_eq!(
            step.extensions,
            Vec::from_iter(extension.map(String::from)),
            "{name}"
        );
        let sql = std::fs::read_to_string(p.dir.join(step.sql.as_deref().unwrap())).unwrap();
        assert_eq!(
            extension.is_some(),
            sql.contains(&format!("\nLOAD {};\n", extension.unwrap_or("none"))),
            "{name}:\n{sql}"
        );
        let read = p.ok(&["operation", "read", name]);
        let read: Value = serde_json::from_slice(&read.stdout).unwrap();
        assert_eq!(read["operation"], op);
        assert_eq!(read["as_recorded"], true, "{name}");
    }
}

#[test]
fn a_statistical_test_refuses_arguments_of_another_kind() {
    let p = Protocol::iris();
    for (op, rest, says) in [
        (
            "test-means",
            &["value_column=petal_width"][..],
            "needs the argument `group_column`",
        ),
        (
            "test-means",
            &["value_column=petal_width", "kind=paired"],
            "needs the argument `other_column`",
        ),
        (
            "test-means",
            &[
                "value_column=petal_width",
                "kind=one_sample",
                "equal_variances=true",
            ],
            "takes no `equal_variances`",
        ),
        (
            "test-means",
            &["value_column=petal_width", "group_column=species", "mean=1"],
            "takes no `mean`",
        ),
        (
            "test-groups",
            &["value_column=petal_width", "group_column=petal_width"],
            "petal_width",
        ),
        (
            "test-counts",
            &["category_column=species"],
            "needs the argument `other_column`",
        ),
        (
            "test-counts",
            &[
                "category_column=species",
                "kind=goodness_of_fit",
                "other_column=id",
            ],
            "takes no `other_column`",
        ),
    ] {
        let err = p.refuses(op, "iris", rest);
        assert!(err.contains(says), "{op} {rest:?}: {err}");
    }
}

#[test]
#[ignore = "installs stats_duck from the community registry"]
fn regressions_match_scikit_learn_live() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE iris AS FROM 'iris.csv' ORDER BY id;\n\
         CREATE OR REPLACE TABLE two AS FROM iris WHERE species <> 'setosa' ORDER BY id;\n",
    )
    .live();
    p.record(
        "train-linear-model",
        "iris",
        "line",
        &[
            "target_column=sepal_length",
            "features=sepal_width,petal_length,petal_width",
        ],
    );
    p.record("apply-model", "iris", "lined", &["read:model=line"]);
    p.record(
        "train-linear-model",
        "two",
        "logit",
        &[
            "target_column=species",
            FEATURES,
            "algorithm=logistic_regression",
        ],
    );
    p.record(
        "apply-model",
        "two",
        "logged",
        &["read:model=logit", "probability_column=p"],
    );
    p.ok(&["run"]);
    let reference = reference();
    // `model` lists the intercept, then the features in the order they were given.
    let line = p.column::<f64>("SELECT value FROM line");
    close("linear", &line, &numbers(&reference["linear"]), 1e-8);
    close(
        "linear prediction",
        &p.column::<f64>("SELECT prediction FROM lined WHERE id = 0"),
        &[line[0] + 3.5 * line[1] + 1.4 * line[2] + 0.2 * line[3]],
        1e-12,
    );
    close(
        "logistic",
        &p.column::<f64>("SELECT value FROM logit WHERE class = 'virginica'"),
        &numbers(&reference["logistic"]),
        1e-6,
    );
    close(
        "logistic probability",
        &p.column::<f64>("SELECT p FROM logged ORDER BY id"),
        &numbers(&reference["logistic_probability"]),
        1e-6,
    );
    let version = p.column::<String>("SELECT DISTINCT library || library_version FROM line");
    assert!(version[0].starts_with("stats_duckv"), "{version:?}");

    p.record(
        "apply-model",
        "iris",
        "unsure",
        &["read:model=line", "probability_column=p"],
    );
    let err = p.fails(&["run"]);
    assert!(
        err.contains("a linear_regression model gives no probability"),
        "{err}"
    );
}

#[test]
#[ignore = "installs stats_duck from the community registry"]
fn regressions_refuse_data_they_cannot_fit_live() {
    for (rest, says) in [
        (
            &[
                "target_column=species",
                FEATURES,
                "algorithm=logistic_regression",
            ][..],
            "exactly two classes and the target holds 3",
        ),
        (
            &[
                "target_column=is_setosa",
                FEATURES,
                "algorithm=logistic_regression",
            ],
            "separate the two classes completely",
        ),
        (
            &["target_column=missing", FEATURES],
            "too few complete rows",
        ),
    ] {
        let p = Protocol::new(
            "CREATE OR REPLACE TABLE iris AS SELECT *, species = 'setosa' AS is_setosa, NULL::DOUBLE AS missing FROM 'iris.csv';\n",
        )
        .live();
        p.record("train-linear-model", "iris", "model", rest);
        let err = p.fails(&["run"]);
        assert!(err.contains(says), "{rest:?}: {err}");
    }
}

#[test]
#[ignore = "installs stats_duck from the community registry"]
fn statistical_tests_match_scipy_live() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE iris AS SELECT *, sepal_length > 5.8 AS big FROM 'iris.csv';\n\
         CREATE OR REPLACE TABLE two AS FROM iris WHERE species <> 'setosa';\n\
         CREATE OR REPLACE TABLE pairs AS\n\
           SELECT a.sepal_length AS first, b.sepal_length AS second FROM iris a JOIN iris b ON b.id = a.id + 50 WHERE a.id < 50;\n\
         CREATE OR REPLACE TABLE die AS SELECT unnest([1, 2, 3, 4, 5, 6]) AS face, unnest([16, 18, 16, 14, 12, 12]) AS n;\n\
         CREATE OR REPLACE TABLE rolls AS SELECT face FROM die, range(n);\n",
    )
    .live();
    let groups = ["value_column=sepal_length", "group_column=species"];
    let with = |extra: &[&'static str]| [&groups[..], extra].concat();
    p.record("test-means", "two", "welch", &with(&["confidence=0.9"]));
    p.record(
        "test-means",
        "two",
        "student",
        &with(&["equal_variances=true"]),
    );
    p.record(
        "test-means",
        "pairs",
        "paired",
        &["value_column=first", "other_column=second", "kind=paired"],
    );
    p.record(
        "test-means",
        "pairs",
        "one_sample",
        &["value_column=first", "kind=one_sample", "mean=5.1"],
    );
    p.record(
        "test-means",
        "pairs",
        "one_sample_less",
        &[
            "value_column=first",
            "kind=one_sample",
            "mean=5.1",
            "alternative=less",
        ],
    );
    p.record(
        "test-groups",
        "iris",
        "anova",
        &["value_column=sepal_width", "group_column=species"],
    );
    p.record(
        "test-counts",
        "iris",
        "chi_square",
        &["category_column=species", "other_column=big"],
    );
    p.record(
        "test-counts",
        "two",
        "chi_square_yates",
        &[
            "category_column=species",
            "other_column=big",
            "continuity_correction=true",
        ],
    );
    p.record(
        "test-counts",
        "rolls",
        "fair",
        &["category_column=face", "kind=goodness_of_fit"],
    );
    p.ok(&["run"]);
    let reference = reference();
    let row = |columns: &str, table: &str| {
        p.column::<f64>(&format!(
            "SELECT unnest([{columns}]::DOUBLE[]) FROM {table}"
        ))
    };
    // p-values are a cumulative probability taken from 1, so good to about 1e-15.
    for name in [
        "welch",
        "student",
        "paired",
        "one_sample",
        "one_sample_less",
    ] {
        close(
            name,
            &row("t_statistic, df, p_value", name),
            &numbers(&reference[name]),
            1e-9,
        );
    }
    close(
        "interval",
        &row("ci_lower, ci_upper", "welch"),
        &numbers(&reference["welch_interval"]),
        1e-8,
    );
    close(
        "means",
        &row("first_mean, second_mean, first_n, second_n", "welch"),
        &[5.936, 6.588, 50.0, 50.0],
        1e-12,
    );
    assert_eq!(
        p.column::<String>(
            "SELECT first_side || ' ' || second_side || ' ' || alternative FROM welch"
        ),
        ["versicolor virginica two_sided"]
    );
    close(
        "anova",
        &row("f_statistic, p_value", "anova"),
        &numbers(&reference["anova"]),
        1e-9,
    );
    for name in ["chi_square", "chi_square_yates"] {
        close(
            name,
            &row("chi_square, p_value, df", name),
            &numbers(&reference[name]),
            1e-9,
        );
    }
    // SciPy's documented example of `chisquare([16, 18, 16, 14, 12, 12])`.
    close(
        "fair",
        &row("chi_square, p_value", "fair"),
        &[2.0, 0.849_145_036_084_609_6],
        1e-9,
    );

    assert_eq!(
        p.column::<Option<i64>>("SELECT second_n FROM one_sample"),
        [None]
    );
    assert_eq!(
        p.column::<String>("SELECT test FROM anova UNION ALL SELECT test FROM fair"),
        ["One-way ANOVA", "Chi-square Goodness-of-Fit (uniform)"]
    );

    p.record("test-means", "iris", "three", &groups);
    let err = p.fails(&["run"]);
    assert!(
        err.contains("exactly two groups and the column holds 3"),
        "{err}"
    );
}

#[test]
fn calibrate_confidence_refuses_bad_arguments_before_recording() {
    let p = Protocol::iris();
    let err = p.fails(&Protocol::record_args(
        "calibrate-confidence",
        "iris",
        "bad_neither",
        &["label_column=species"],
    ));
    assert!(
        err.contains("either `score_column` (binary) or `class_scores`"),
        "{err}"
    );

    let err = p.fails(&Protocol::record_args(
        "calibrate-confidence",
        "iris",
        "bad_both",
        &[
            "label_column=species",
            "score_column=sepal_length",
            r#"class_scores=[{"class":"setosa","score_column":"sepal_length"},{"class":"virginica","score_column":"petal_length"}]"#,
        ],
    ));
    assert!(
        err.contains("either `score_column` (binary) or `class_scores`"),
        "{err}"
    );

    let err = p.fails(&Protocol::record_args(
        "calibrate-confidence",
        "iris",
        "bad_same_cal",
        &[
            "read:calibration=iris",
            "label_column=species",
            "score_column=sepal_length",
        ],
    ));
    assert!(err.contains("leave out `calibration`"), "{err}");

    let err = p.fails(&Protocol::record_args(
        "calibrate-confidence",
        "iris",
        "bad_dup_class",
        &[
            "label_column=species",
            r#"class_scores=[{"class":"setosa","score_column":"sepal_length"},{"class":"setosa","score_column":"petal_length"}]"#,
        ],
    ));
    assert!(err.contains("names class `setosa` more than once"), "{err}");
}

#[test]
fn calibrate_confidence_records_binary_and_multiclass_platt_sql() {
    let p = Protocol::iris();
    p.record(
        "calibrate-confidence",
        "iris",
        "cal_bin",
        &[
            "label_column=species",
            "score_column=sepal_length",
            "positive_class=virginica",
            "probability_column=p_virginica",
        ],
    );
    let bin_sql = std::fs::read_to_string(p.dir.join("models/02_cal_bin.sql")).unwrap();
    assert!(bin_sql.contains("LOAD stats_duck;"), "{bin_sql}");
    assert!(bin_sql.contains("glm_fit("), "{bin_sql}");
    assert!(bin_sql.contains("CASE WHEN ("), "{bin_sql}");
    assert!(
        bin_sql.contains("RENAME COLUMN __arc_calibrated TO p_virginica;"),
        "{bin_sql}"
    );

    p.record(
        "calibrate-confidence",
        "iris",
        "cal_mc",
        &[
            "label_column=species",
            r#"class_scores=[{"class":"setosa","score_column":"sepal_length","output_column":"p_setosa"},{"class":"virginica","score_column":"petal_length","output_column":"p_virginica"}]"#,
            "prediction_column=cal_species",
        ],
    );
    let mc_sql = std::fs::read_to_string(p.dir.join("models/03_cal_mc.sql")).unwrap();
    assert!(mc_sql.contains("LOAD stats_duck;"), "{mc_sql}");
    assert!(
        mc_sql.contains("__arc_cal_presence AS MATERIALIZED"),
        "{mc_sql}"
    );
    assert!(
        mc_sql.contains("RENAME COLUMN __arc_cal_0 TO p_setosa;"),
        "{mc_sql}"
    );
    assert!(
        mc_sql.contains("RENAME COLUMN __arc_cal_1 TO p_virginica;"),
        "{mc_sql}"
    );
    assert!(
        mc_sql.contains("RENAME COLUMN __arc_cal_pred TO cal_species;"),
        "{mc_sql}"
    );
}

#[test]
#[ignore = "needs DuckDB 2.0.1 and the community stats_duck extension: run under ci.yml's \
            DuckDB 2.0.1 job, which passes --include-ignored"]
fn calibrate_confidence_matches_scikit_learn_and_scales_past_2048_rows() {
    let reference = reference();
    let bin_scores = numbers(&reference["platt_binary_scores"]);
    let values_sql: String = bin_scores
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let cls = if i < 50 { "versicolor" } else { "virginica" };
            format!("({i}, '{cls}', {s}::DOUBLE)")
        })
        .collect::<Vec<_>>()
        .join(", ");

    let seed = format!(
        "CREATE OR REPLACE TABLE bin_scores AS \
           SELECT * FROM (VALUES {values_sql}) AS t(id, species, score) ORDER BY id;\n\
         CREATE OR REPLACE TABLE bin_apply AS \
           SELECT id, score FROM bin_scores UNION ALL SELECT 999, NULL::DOUBLE;\n\
         CREATE OR REPLACE TABLE mc_scores AS FROM 'iris_scores.csv' ORDER BY id;\n\
         CREATE OR REPLACE TABLE big_scores AS \
           SELECT i AS id, \
                  (i - 1500.0) / 600.0 AS score, \
                  CASE WHEN (i - 1500.0) / 600.0 + sin(i * 1.7) * 0.8 > 0 THEN 'pos' ELSE 'neg' END AS label \
           FROM range(3000) t(i);\n"
    );
    let p = Protocol::new(&seed).live();

    // 1. Binary Platt scaling fitted on bin_scores and applied to itself.
    p.record(
        "calibrate-confidence",
        "bin_scores",
        "cal_bin",
        &["label_column=species", "score_column=score"],
    );
    // 2. Binary Platt scaling fitted on a separate calibration table and applied to a table
    //    without the label column (and containing a NULL score).
    p.record(
        "calibrate-confidence",
        "bin_apply",
        "cal_bin_apply",
        &[
            "read:calibration=bin_scores",
            "label_column=species",
            "score_column=score",
            "positive_class=virginica",
            "probability_column=p_virginica",
        ],
    );
    // 3. Multi-class Platt scaling: one logistic regression fit per class, normalised.
    p.record(
        "calibrate-confidence",
        "mc_scores",
        "cal_mc",
        &[
            "label_column=species",
            r#"class_scores=[{"class":"setosa","score_column":"score_setosa","output_column":"p_setosa"},{"class":"versicolor","score_column":"score_versicolor","output_column":"p_versicolor"},{"class":"virginica","score_column":"score_virginica","output_column":"p_virginica"}]"#,
            "prediction_column=cal_species",
        ],
    );
    // 4. Confirm stats_duck logistic regression handles > 2,048 rows cleanly.
    p.record(
        "calibrate-confidence",
        "big_scores",
        "cal_big",
        &[
            "label_column=label",
            "score_column=score",
            "positive_class=pos",
        ],
    );
    p.ok(&["run"]);

    let expected_bin = numbers(&reference["platt_binary_probability"]);
    close(
        "binary Platt scaling",
        &p.column::<f64>("SELECT calibrated_probability FROM cal_bin ORDER BY id"),
        &expected_bin,
        1e-5,
    );

    let applied: Vec<Option<f64>> = p.column("SELECT p_virginica FROM cal_bin_apply ORDER BY id");
    assert_eq!(applied.len(), expected_bin.len() + 1);
    assert!(
        applied.last().unwrap().is_none(),
        "NULL score must stay NULL"
    );
    let non_null: Vec<f64> = applied[..expected_bin.len()]
        .iter()
        .map(|v| v.unwrap())
        .collect();
    close(
        "applied binary Platt scaling",
        &non_null,
        &expected_bin,
        1e-5,
    );

    close(
        "multiclass Platt setosa",
        &p.column::<f64>("SELECT p_setosa FROM cal_mc ORDER BY id"),
        &numbers(&reference["platt_multiclass_setosa"]),
        1e-5,
    );
    close(
        "multiclass Platt versicolor",
        &p.column::<f64>("SELECT p_versicolor FROM cal_mc ORDER BY id"),
        &numbers(&reference["platt_multiclass_versicolor"]),
        1e-5,
    );
    close(
        "multiclass Platt virginica",
        &p.column::<f64>("SELECT p_virginica FROM cal_mc ORDER BY id"),
        &numbers(&reference["platt_multiclass_virginica"]),
        1e-5,
    );
    assert_eq!(
        p.column::<String>("SELECT cal_species FROM cal_mc ORDER BY id"),
        texts(&reference["platt_multiclass_prediction"])
    );
    let sums: Vec<f64> =
        p.column("SELECT p_setosa + p_versicolor + p_virginica FROM cal_mc ORDER BY id");
    assert!(sums.iter().all(|s| (s - 1.0).abs() < 1e-12), "{sums:?}");

    let big_probs: Vec<f64> = p.column("SELECT calibrated_probability FROM cal_big ORDER BY id");
    assert_eq!(big_probs.len(), 3000);
    assert!(big_probs.iter().all(|&v| (0.0..=1.0).contains(&v)));
    // Monotonic with score: last row (highest score) has much higher probability than first.
    assert!(big_probs[2999] > 0.9 && big_probs[0] < 0.1);

    // Calibrating into an output column that already exists on the table fails the run
    // rather than silently suffixing it `_1`.
    p.record(
        "calibrate-confidence",
        "cal_bin",
        "cal_clash",
        &["label_column=species", "score_column=score"],
    );
    let err = p.fails(&["run"]);
    assert!(err.contains("calibrated_probability"), "{err}");

    // Data refusals: complete separation, missing positive_class, >2 classes without
    // positive_class, and a class_scores entry with no rows.
    let sep = Protocol::new(
        "CREATE OR REPLACE TABLE sep AS \
           SELECT i, i::DOUBLE AS score, CASE WHEN i >= 10 THEN 'hi' ELSE 'lo' END AS label \
           FROM range(20) t(i);\n",
    )
    .live();
    sep.record(
        "calibrate-confidence",
        "sep",
        "cal_sep",
        &["label_column=label", "score_column=score"],
    );
    let err = sep.fails(&["run"]);
    assert!(
        err.contains("separates the two classes completely"),
        "{err}"
    );

    let missing_pos = Protocol::new(
        "CREATE OR REPLACE TABLE t AS \
           SELECT i, (i % 5)::DOUBLE AS score, CASE WHEN i % 2 = 0 THEN 'a' ELSE 'b' END AS label \
           FROM range(20) t(i);\n",
    )
    .live();
    missing_pos.record(
        "calibrate-confidence",
        "t",
        "cal_missing_pos",
        &[
            "label_column=label",
            "score_column=score",
            "positive_class=ghost",
        ],
    );
    let err = missing_pos.fails(&["run"]);
    assert!(
        err.contains("needs both positive and negative rows"),
        "{err}"
    );

    let three_cls =
        Protocol::new("CREATE OR REPLACE TABLE mc AS FROM 'iris_scores.csv' ORDER BY id;\n").live();
    three_cls.record(
        "calibrate-confidence",
        "mc",
        "cal_three",
        &["label_column=species", "score_column=score_setosa"],
    );
    let err = three_cls.fails(&["run"]);
    assert!(
        err.contains("needs exactly two classes and the label holds 3"),
        "{err}"
    );

    let missing_mc =
        Protocol::new("CREATE OR REPLACE TABLE mc AS FROM 'iris_scores.csv' ORDER BY id;\n").live();
    missing_mc.record(
        "calibrate-confidence",
        "mc",
        "cal_missing_mc",
        &[
            "label_column=species",
            r#"class_scores=[{"class":"setosa","score_column":"score_setosa"},{"class":"ghost","score_column":"score_virginica"}]"#,
        ],
    );
    let err = missing_mc.fails(&["run"]);
    assert!(
        err.contains("class ghost needs both positive and negative rows"),
        "{err}"
    );

    let empty_mc = Protocol::new(
        "CREATE OR REPLACE TABLE mc AS FROM 'iris_scores.csv' ORDER BY id;\n\
         CREATE OR REPLACE TABLE empty_cal AS SELECT * FROM mc WHERE FALSE;\n",
    )
    .live();
    empty_mc.record(
        "calibrate-confidence",
        "mc",
        "cal_empty_mc",
        &[
            "read:calibration=empty_cal",
            "label_column=species",
            r#"class_scores=[{"class":"setosa","score_column":"score_setosa"},{"class":"versicolor","score_column":"score_versicolor"}]"#,
        ],
    );
    let err = empty_mc.fails(&["run"]);
    assert!(
        err.contains("needs both positive and negative rows to fit Platt scaling"),
        "{err}"
    );
}
