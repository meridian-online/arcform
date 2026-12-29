//! End to end for the `sklearn_linear` operator: a real `arc run` that trains a softmax
//! regression and a linear SVM with scikit-learn, scores with `apply-model` and compares
//! the answers with scikit-learn's own, which `tests/fixtures/ml/reference.py` writes.
//!
//! It needs `uv`, which resolves scikit-learn on first use, so each test is `#[ignore]`d
//! and CI runs them with `--run-ignored all` in `test-uv-operators`.

use std::path::{Path, PathBuf};
use std::process::Command;

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
}

impl Protocol {
    /// A Protocol whose first step runs `seed`, and whose others are `steps`.
    fn new(seed: &str, steps: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("proto");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::copy(fixture("iris.csv"), dir.join("iris.csv")).unwrap();
        std::fs::write(dir.join("models/01_seed.sql"), seed).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            format!(
                "name: linear\nengine: duckdb\ndb: linear.duckdb\n\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n{steps}"
            ),
        )
        .unwrap();
        Protocol { _root: root, dir }
    }

    /// Run `arc <args>` and return `(succeeded, stdout, stderr)`.
    fn run_arc(&self, args: &[&str]) -> (bool, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", self.dir.join("../history"))
            .args(args)
            .output()
            .expect("spawn arc");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Whether `arc <args>` succeeds, and all it prints.
    fn arc(&self, args: &[&str]) -> (bool, String) {
        let (ok, stdout, stderr) = self.run_arc(args);
        (ok, format!("{stdout}{stderr}"))
    }

    fn ok(&self, args: &[&str]) {
        let (ok, said) = self.arc(args);
        assert!(ok, "arc {args:?} failed:\n{said}");
    }

    /// Record an `apply-model` step `name` that scores `table` with `model`.
    fn apply(&self, table: &str, model: &str, name: &str, probability: bool) {
        let read = format!("model={model}");
        let mut args = vec!["operation", "record", "apply-model", "--on", table];
        args.extend(["--name", name, "--read", &read]);
        if probability {
            args.extend(["--arg", "probability_column=p"]);
        }
        self.ok(&args);
    }

    fn column<T: duckdb::types::FromSql>(&self, sql: &str) -> Vec<T> {
        let db = duckdb::Connection::open(self.dir.join("linear.duckdb")).unwrap();
        let mut statement = db.prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ml")
        .join(name)
}

fn train(name: &str, table: &str, target: &str, features: &str, algorithm: &str) -> String {
    format!(
        "  - name: {name}\n    op: sklearn_linear@1\n    with:\n      table: {table}\n      target_column: {target}\n      features: [{features}]\n      algorithm: {algorithm}\n      model: {name}\n"
    )
}

const FEATURES: &str = "sepal_length, sepal_width, petal_length, petal_width";

#[test]
#[ignore = "needs `uv` and resolves scikit-learn from the network: run under ci.yml's \
            test-uv-operators job, which passes --run-ignored all"]
fn both_models_predict_iris_as_scikit_learn_does() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE iris AS FROM 'iris.csv' ORDER BY id;\n",
        &[
            train("softmax_model", "iris", "species", FEATURES, "softmax_regression"),
            train("svm_model", "iris", "species", FEATURES, "linear_svm"),
            "  - name: keep\n    op: model_store@1\n    with:\n      table: svm_model\n      store: kept/svm\n".to_string(),
        ]
        .concat(),
    );
    p.apply("iris", "softmax_model", "softmax", true);
    p.apply("iris", "svm_model", "svm", false);
    p.ok(&["run"]);

    let reference: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture("reference.json")).unwrap()).unwrap();
    for name in ["softmax", "svm"] {
        let expected: Vec<&str> = reference[name]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(expected.len(), 150);
        assert_eq!(
            p.column::<String>(&format!("SELECT prediction FROM {name} ORDER BY id")),
            expected,
            "{name}"
        );
    }
    // The numbers behind the predictions, which are only as close as training was tight.
    let svm_score = format!(
        "SELECT max(score) FROM (SELECT id, class, sum(value * CASE feature {} ELSE 1 END) AS score \
         FROM iris CROSS JOIN svm_model GROUP BY id, class) GROUP BY id ORDER BY id",
        FEATURES
            .split(", ")
            .map(|f| format!("WHEN '{f}' THEN {f}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    for (key, sql) in [
        ("softmax_probability", "SELECT p FROM softmax ORDER BY id"),
        ("svm_score", svm_score.as_str()),
    ] {
        let expected = reference[key].as_array().unwrap();
        let found = p.column::<f64>(sql);
        assert_eq!(found.len(), expected.len(), "{key}");
        for (row, (found, expected)) in found.iter().zip(expected).enumerate() {
            let expected = expected.as_f64().unwrap();
            assert!(
                (found - expected).abs() < 1e-4,
                "{key}, row {row}: {found} is not {expected}"
            );
        }
    }

    let version =
        p.column::<String>("SELECT DISTINCT library || ' ' || library_version FROM svm_model");
    assert_eq!(version.len(), 1);
    assert!(version[0].starts_with("scikit-learn "), "{version:?}");
    assert!(p.dir.join("kept/svm/model.parquet").is_file());

    p.apply("iris", "svm_model", "unsure", true);
    let (ok, said) = p.arc(&["run"]);
    assert!(!ok);
    assert!(
        said.contains("a linear_svm model gives no probability"),
        "{said}"
    );
}

/// Two classes, whose model scikit-learn holds as one row, on more rows than one DuckDB
/// vector, with a feature that never varies, one far from zero, and names that need quoting.
#[test]
#[ignore = "needs `uv` and resolves scikit-learn from the network: run under ci.yml's \
            test-uv-operators job, which passes --run-ignored all"]
fn two_classes_train_on_a_table_of_awkward_columns() {
    let columns = "'the size', year, same";
    let p = Protocol::new(
        "CREATE SCHEMA IF NOT EXISTS raw;\n\
         CREATE OR REPLACE TABLE raw.sales AS SELECT i AS id, (i * 37) % 100 AS \"the size\", \
         1000000 + i % 7 AS year, 5 AS same, (i * 37) % 100 >= 50 AS sold FROM range(5000) r(i)\n\
         UNION ALL SELECT 5000, NULL, 1000000, 5, true;\n\
         CREATE OR REPLACE TABLE to_score AS FROM raw.sales;\n",
        &[
            train(
                "softmax_model",
                "raw.sales",
                "sold",
                columns,
                "softmax_regression",
            ),
            train("svm_model", "raw.sales", "sold", columns, "linear_svm"),
        ]
        .concat(),
    );
    p.apply("to_score", "softmax_model", "softmax", true);
    p.apply("to_score", "svm_model", "svm", false);
    p.ok(&["run"]);
    for name in ["softmax", "svm"] {
        // The two classes meet at 49.5; the penalty lets the boundary sit a little off it.
        assert_eq!(
            p.column::<i64>(&format!(
                "SELECT count(*) FROM {name} WHERE prediction = sold AND \"the size\" NOT BETWEEN 48 AND 51"
            )),
            [4800],
            "{name}"
        );
        assert_eq!(
            p.column::<i64>(&format!(
                "SELECT count(*) FROM {name} WHERE prediction IS NULL AND id = 5000"
            )),
            [1],
            "{name}"
        );
    }
    assert_eq!(
        p.column::<i64>("SELECT count(*) FROM softmax WHERE p BETWEEN 0.5 AND 1"),
        [5000]
    );
}

/// What only the script can find stops the step with the script's own message, and an
/// earlier model stays.
#[test]
#[ignore = "needs `uv` and resolves scikit-learn from the network: run under ci.yml's \
            test-uv-operators job, which passes --run-ignored all"]
fn a_feature_too_large_to_scale_fails_the_step_and_keeps_the_earlier_model() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE t AS SELECT 1e200 * (i % 2) AS x, i % 2 AS y FROM range(50) r(i);\n\
         CREATE OR REPLACE TABLE model AS SELECT 'kept' AS was;\n",
        &train("model", "t", "y", "x", "linear_svm"),
    );
    let (ok, said) = p.arc(&["run"]);
    assert!(!ok, "{said}");
    assert!(said.contains("too large to scale"), "{said}");
    assert_eq!(p.column::<String>("SELECT was FROM model"), ["kept"]);
}

/// Training that hits `MAX_ITER` before settling still writes the model table and warns
/// on standard error. More features than rows puts `LinearSVC` on its dual solver, where
/// duplicate rows with opposite labels and very weak regularisation exhaust all iterations
/// in a few milliseconds.
#[test]
#[ignore = "needs `uv` and resolves scikit-learn from the network: run under ci.yml's uv \
            job, which passes --include-ignored"]
fn training_that_stops_before_settling_warns_on_stderr_and_writes_the_model() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE t (y VARCHAR, a DOUBLE, b DOUBLE, c DOUBLE, d DOUBLE, e DOUBLE);\n\
         INSERT INTO t VALUES\n\
           ('a', 0, 0, 0, 0, 0),\n\
           ('b', 0, 0, 0, 0, 0),\n\
           ('a', 1, 1, 1, 1, 1),\n\
           ('b', 1, 1, 1, 1, 1);\n",
        &format!(
            "{}      regularisation: 1e-6\n",
            train("model", "t", "y", "a, b, c, d, e", "linear_svm")
        ),
    );
    let (ok, stdout, stderr) = p.run_arc(&["run"]);
    assert!(ok, "arc run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains(
            "sklearn_linear: training stopped before it settled; raise regularisation if the predictions are poor"
        ),
        "expected convergence warning on stderr:\n{stderr}"
    );
    assert_eq!(
        p.column::<String>(
            "SELECT concat_ws(' ', algorithm, target, class, coalesce(feature, '-'), parameter, library) \
             FROM model ORDER BY class, feature NULLS FIRST"
        ),
        [
            "linear_svm y a - intercept scikit-learn",
            "linear_svm y a a coefficient scikit-learn",
            "linear_svm y a b coefficient scikit-learn",
            "linear_svm y a c coefficient scikit-learn",
            "linear_svm y a d coefficient scikit-learn",
            "linear_svm y a e coefficient scikit-learn",
            "linear_svm y b - intercept scikit-learn",
            "linear_svm y b a coefficient scikit-learn",
            "linear_svm y b b coefficient scikit-learn",
            "linear_svm y b c coefficient scikit-learn",
            "linear_svm y b d coefficient scikit-learn",
            "linear_svm y b e coefficient scikit-learn",
        ]
    );
    assert_eq!(
        p.column::<i64>("SELECT count(*) FROM model WHERE isfinite(value)"),
        [12]
    );
}
