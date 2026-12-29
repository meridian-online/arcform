# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "scikit-learn==1.10.0",
#   "skops==0.16.0",
#   "numpy==2.5.5",
#   "pandas==3.1.2",
#   "pyarrow==26.0.1",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "narwhals==2.31.0",
#   "packaging==26.4",
#   "prettytable==3.19.0",
#   "python-dateutil==4.0.0",
#   "threadpoolctl==3.8.0",
#   "tzdata==2026.6",
#   "wcwidth==0.9.6",
# ]
# ///
"""Run sklearn_mlp.py end to end on tables scikit-learn ships, and hold its networks to the
ones scikit-learn trains by itself: `uv run operators/sklearn_mlp/test_sklearn_mlp_e2e.py`."""
from __future__ import annotations

import contextlib
import hashlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
import warnings
from pathlib import Path

import numpy as np
import pandas as pd
import pyarrow as pa
import pyarrow.parquet as pq
import skops.io
from sklearn.datasets import load_diabetes, load_wine
from sklearn.neural_network import MLPClassifier, MLPRegressor
from sklearn.preprocessing import StandardScaler

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import sklearn_mlp as script

WINE = load_wine(as_frame=True).frame.rename(columns={"target": "cultivar"})
DIABETES = load_diabetes(as_frame=True, scaled=False).frame


class EndToEnd(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.train = self.dir / "train.parquet"
        self.out = self.dir / "build" / "out.parquet"
        self.model = self.dir / "build" / "model"

    def write(self, table, path=None) -> str:
        if isinstance(table, pd.DataFrame):
            table = pa.Table.from_pandas(table, preserve_index=False)
        pq.write_table(table, path or self.train)
        return str(path or self.train)

    def call(self, table, label: str, *argv: str, out=True) -> tuple[int, str]:
        self.write(table)
        argv = ["--train", str(self.train), "--label", label, "--model", str(self.model), *argv]
        if out:
            argv += ["--out", str(self.out)]
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.main(argv)
        return code, said.getvalue()

    def ok(self, table, label, *argv, out=True) -> pa.Table | None:
        code, said = self.call(table, label, *argv, out=out)
        self.assertEqual((code, said), (0, ""))
        return pq.read_table(self.out) if out else None

    def refused(self, table, label, *argv, out=True) -> str:
        code, said = self.call(table, label, *argv, out=out)
        self.assertEqual(code, 2, said)
        self.assertFalse(self.out.exists() or self.model.exists())
        return said

    def test_classification_matches_scikit_learn_on_the_same_data(self):
        got = self.ok(WINE, "cultivar", "--hidden-layer", "16", "--hidden-layer", "8", "--activation", "tanh",
                      "--max-iter", "1000", "--seed", "5")
        x = StandardScaler().fit_transform(WINE.drop(columns="cultivar"))
        reference = MLPClassifier((16, 8), activation="tanh", max_iter=1000, random_state=5).fit(x, WINE.cultivar)
        self.assertEqual(got.column("prediction").to_pylist(), reference.predict(x).tolist())
        np.testing.assert_allclose(got.column("prediction_probability"), reference.predict_proba(x).max(axis=1))
        self.assertEqual(got.schema.field("prediction").type, pa.int64())
        self.assertEqual(got.drop_columns(["prediction", "prediction_probability"]).to_pandas().to_numpy().tolist(),
                         WINE.to_numpy().tolist())

    def test_regression_matches_scikit_learn_with_every_solver(self):
        x = StandardScaler().fit_transform(DIABETES.drop(columns="target"))
        scale = StandardScaler().fit(DIABETES[["target"]])
        y = scale.transform(DIABETES[["target"]]).ravel()
        for solver in script.SOLVERS:
            code, _ = self.call(DIABETES, "target", "--task", "regression", "--solver", solver,
                                "--hidden-layer", "10", "--max-iter", "50", "--seed", "2")
            self.assertEqual(code, 0)
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                reference = MLPRegressor(hidden_layer_sizes=(10,), solver=solver, max_iter=50, random_state=2).fit(x, y)
            want = scale.inverse_transform(reference.predict(x).reshape(-1, 1)).ravel()
            np.testing.assert_allclose(pq.read_table(self.out).column("prediction"), want, rtol=1e-6, err_msg=solver)

    def test_it_predicts_rows_held_back(self):
        held, known = WINE[::4], WINE[WINE.index % 4 != 0]
        score = self.write(held.drop(columns="cultivar"), self.dir / "score.parquet")
        got = self.ok(known, "cultivar", "--score", score, "--max-iter", "1000")
        right = np.mean(np.array(got.column("prediction")) == held.cultivar.to_numpy())
        self.assertGreater(right, 0.9)
        self.assertEqual(got.num_rows, len(held))

    def test_the_saved_model_loads_without_trusting_it_and_gives_the_same_answers(self):
        mixed = WINE.assign(cultivar=WINE.cultivar.map({0: "a", 1: "b", 2: "c"}),
                            shade=np.where(WINE.hue > 1, "light", "dark"), strong=WINE.alcohol > 13)
        got = self.ok(mixed, "cultivar", "--max-iter", "1000")
        record = json.loads((self.model / "model.json").read_text())
        saved = (self.model / "model.skops").read_bytes()
        self.assertEqual(record["hash"], "sha256:" + hashlib.sha256(saved).hexdigest())
        self.assertEqual((record["format"], record["library"], record["library_version"]),
                         (1, "scikit-learn", "1.10.0"))
        self.assertEqual(record["features"], [c for c in mixed.columns if c != "cultivar"])
        self.assertEqual(record["training"]["rows"], len(mixed))
        self.assertEqual(skops.io.get_untrusted_types(file=self.model / "model.skops"), [])
        model = skops.io.load(self.model / "model.skops")
        self.assertEqual(model.predict(mixed).tolist(), got.column("prediction").to_pylist())
        np.testing.assert_array_equal(model.predict_proba(mixed).max(axis=1), got.column("prediction_probability"))

        self.ok(DIABETES, "target", "--task", "regression", "--max-iter", "2000")
        self.assertEqual(skops.io.get_untrusted_types(file=self.model / "model.skops"), [])
        np.testing.assert_array_equal(skops.io.load(self.model / "model.skops").predict(DIABETES),
                                      pq.read_table(self.out).column("prediction"))
        self.assertEqual(sorted(p.name for p in self.out.parent.iterdir()), ["model", "out.parquet"])

    def test_two_runs_with_one_seed_agree_and_another_seed_does_not(self):
        self.write(WINE)
        started = {}
        for name, seed in [("a", "1"), ("b", "1"), ("c", "2")]:
            started[name] = subprocess.Popen(
                [sys.executable, str(HERE / "sklearn_mlp.py"), "--train", str(self.train), "--label", "cultivar",
                 "--model", str(self.dir / name), "--out", str(self.dir / f"{name}.parquet"), "--seed", seed,
                 "--max-iter", "1000"], stderr=subprocess.PIPE, text=True)
        for process in started.values():
            self.assertEqual((process.communicate()[1], process.returncode), ("", 0))
        a, b, c = ((self.dir / f"{n}.parquet").read_bytes() for n in "abc")
        self.assertEqual(a, b)
        self.assertNotEqual(a, c)
        weights = [skops.io.load(self.dir / n / "model.skops").named_steps["network"].coefs_ for n in "ab"]
        for ours, theirs in zip(*weights, strict=True):
            np.testing.assert_array_equal(ours, theirs)

    def test_a_validation_split_stops_training_early_and_is_recorded(self):
        self.ok(WINE, "cultivar", "--validation-fraction", "0.2", "--max-iter", "1000", out=False)
        self.assertFalse(self.out.exists())
        training = json.loads((self.model / "model.json").read_text())["training"]
        self.assertTrue(0.8 < training["validation_score"] <= 1, training)
        early = training["iterations"]
        self.ok(WINE, "cultivar", "--max-iter", "1000", out=False)
        training = json.loads((self.model / "model.json").read_text())["training"]
        self.assertIsNone(training["validation_score"])
        self.assertLess(early, training["iterations"])

    def test_training_cut_short_says_so(self):
        code, said = self.call(WINE, "cultivar", "--max-iter", "3")
        self.assertEqual(code, 0)
        self.assertIn("all 3 of max_iter", said)

    def test_each_label_type_comes_back_as_itself_and_an_unseen_text_value_is_scored(self):
        for values, kind in [(["no", "yes"], pa.string()), ([False, True], pa.bool_()), ([3, 9], pa.int16())]:
            table = pa.table({"x": [float(i % 10) for i in range(80)],
                              "c": pa.array(["p", "q"] * 40).dictionary_encode(),
                              "y": pa.array([values[i % 10 > 4] for i in range(80)], kind)})
            score = self.write(pa.table({"x": [0.0, 9.0], "c": pa.array(["new", "p"]).dictionary_encode()}),
                               self.dir / "score.parquet")
            got = self.ok(table, "y", "--score", score, "--solver", "lbfgs", "--prediction-column", "guess")
            self.assertEqual(got.column_names, ["x", "c", "guess", "guess_probability"])
            self.assertEqual(got.schema.field("guess").type, kind)
            self.assertEqual(got.column("guess").to_pylist(), values)
            empty = self.write(table.slice(0, 0).drop_columns(["y"]), self.dir / "score.parquet")
            self.assertEqual(self.ok(table, "y", "--score", empty, "--solver", "lbfgs").num_rows, 0)

    def test_refusals_after_reading_the_tables(self):
        gaps = WINE.assign(hue=WINE.hue.where(WINE.index != 3))
        self.assertIn("1 rows of the training table have a NULL 'hue'", self.refused(gaps, "cultivar"))
        self.assertIn("1 training rows have a NULL label 'hue'", self.refused(
            pa.Table.from_pandas(gaps[["hue", "ash"]]), "hue", "--task", "regression"))
        score = self.write(gaps, self.dir / "score.parquet")
        self.assertIn("1 rows of the table to score have a NULL", self.refused(WINE, "cultivar", "--score", score))
        nan = pa.table({"x": [1.0, float("nan")], "y": ["a", "b"]})
        self.assertIn("NaN or infinite 'x'", self.refused(nan, "y"))
        self.assertIn("NaN or infinite value", self.refused(nan.select(["x"]).append_column("z", [[1, 2]]), "x",
                                                            "--task", "regression"))
        self.assertIn("holds one class", self.refused(WINE[WINE.cultivar == 1], "cultivar"))
        self.assertIn("no rows", self.refused(WINE[:0], "cultivar"))
        ids = pa.table({"id": [f"n{i}" for i in range(1500)], "y": [i % 2 for i in range(1500)]})
        self.assertIn("'id' has 1500 different values", self.refused(ids, "y"))
        lone = pa.table({"x": list(range(20)), "y": ["a"] * 19 + ["b"]})
        self.assertIn("could not train", self.refused(lone, "y", "--validation-fraction", "0.2"))
        self.train.unlink()
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            self.assertEqual(script.main(["--train", str(self.train), "--label", "y", "--model", str(self.model)]), 2)
        self.assertIn("cannot be read as Parquet", said.getvalue())


if __name__ == "__main__":
    unittest.main()
