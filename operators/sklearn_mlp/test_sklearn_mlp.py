# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Cover what sklearn_mlp.py decides with the standard library alone.

scikit-learn and pyarrow load inside `run()`, so every refusal made from the settings and
the column types, and what a saved model may replace, is testable here without them.
"""
from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sklearn_mlp as op

TRAIN = {"id": "int64", "size": "double", "colour": "string", "kind": "string"}


def options(**changed):
    settings = dict(label="kind", features=[], hidden_layers=[10], solver="adam", max_iter=200,
                    validation_fraction=None, seed=1, score=None, out="o", prediction_column="p")
    return op.option_problems(**settings | changed)


def tables(train=TRAIN, score=None, label="kind", features=(), task="classification", column="prediction"):
    return op.table_problems(dict(train), score, label, list(features), task, column)


class Options(unittest.TestCase):
    def test_good_settings_have_no_problem(self):
        self.assertEqual(options(), [])
        self.assertEqual(options(validation_fraction=0.2, score="s", features=["a", "b"]), [])
        self.assertEqual(options(out=None), [])

    def test_each_bad_setting_is_refused(self):
        for changed, says in [
            ({"label": ""}, "label is empty"),
            ({"features": ["a", "a"]}, "'a' is named more than once"),
            ({"features": ["kind"]}, "'kind' is the label"),
            ({"hidden_layers": [10, 0]}, "hidden_layers holds 0"),
            ({"max_iter": 0}, "max_iter 0"),
            ({"validation_fraction": 0.0}, "between 0 and 1"),
            ({"validation_fraction": 1.0}, "between 0 and 1"),
            ({"validation_fraction": 0.2, "solver": "lbfgs"}, "holds none back"),
            ({"seed": -1}, "seed -1"),
            ({"seed": 2**32}, "seed 4294967296"),
            ({"score": "s", "out": None}, "score is set without out"),
            ({"prediction_column": ""}, "prediction_column is empty"),
        ]:
            (problem,) = options(**changed)
            self.assertIn(says, problem)

    def test_main_refuses_before_it_reads_a_file(self):
        said = io.StringIO()
        with tempfile.TemporaryDirectory() as d, redirect_stderr(said):
            code = op.main(["--train", "absent", "--label", "y", "--model", os.path.join(d, "m"),
                            "--max-iter", "0"])
        self.assertEqual((code, said.getvalue()), (2, "sklearn_mlp: max_iter 0 must be at least 1\n"))


class Tables(unittest.TestCase):
    def test_good_tables_have_no_problem(self):
        self.assertEqual(tables(), [])
        self.assertEqual(tables(score={"id": "int64", "size": "double", "colour": "string"}), [])
        self.assertEqual(tables(label="size", task="regression"), [])
        self.assertEqual(tables(label="id"), [])

    def test_the_label_must_suit_the_task(self):
        for given, says in [
            ({"label": "nope"}, "no label column 'nope'"),
            ({"task": "regression"}, "regression needs a numeric label"),
            ({"label": "size"}, "cast it to text or an integer"),
            ({"train": {"a": "int64", "b": "bool"}, "label": "b", "task": "regression"}, "needs a numeric label"),
        ]:
            self.assertIn(says, tables(**given)[0])

    def test_each_feature_must_be_there_and_usable(self):
        self.assertIn("no column but the label", tables(train={"kind": "string"})[0])
        self.assertIn("no feature column 'weight'", tables(features=["weight"])[0])
        self.assertIn("'day' is date32[day]", tables(train=TRAIN | {"day": "date32[day]"})[0])
        found = tables(score={"id": "int64", "size": "string"})
        self.assertEqual(len(found), 2)
        self.assertIn("'size' is double in the training table and string", found[0])
        self.assertIn("table to score has no feature column 'colour'", found[1])

    def test_a_prediction_column_already_there_is_refused_whatever_its_case(self):
        held = TRAIN | {"Prediction": "string", "prediction_probability": "double"}
        self.assertEqual(len(tables(score=held)), 2)
        self.assertEqual(len(tables(score=held, label="size", task="regression")), 1)
        self.assertEqual(tables(score=held, column="guess"), [])


class ModelDirectory(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def saved(self, name: str, library: str = op.LIBRARY) -> Path:
        model = self.dir / name
        model.mkdir()
        (model / op.MODEL_FILE).write_text(name)
        (model / op.RECORD_FILE).write_text(json.dumps({"library": library}))
        return model

    def test_only_nothing_an_empty_directory_or_an_earlier_model_may_be_replaced(self):
        self.assertIsNone(op.model_dir_problem(str(self.dir / "absent")))
        (self.dir / "empty").mkdir()
        self.assertIsNone(op.model_dir_problem(str(self.dir / "empty")))
        model = self.saved("model")
        self.assertIsNone(op.model_dir_problem(f"{model}/"))

        other = self.saved("another-library", "mlpack")
        self.assertIn("something other than a model", op.model_dir_problem(str(other)))
        (model / "notes.txt").write_text("mine")
        self.assertIn("something other than a model", op.model_dir_problem(str(model)))
        (self.dir / "file").write_text("x")
        self.assertIn("is not a directory", op.model_dir_problem(str(self.dir / "file")))
        os.symlink(self.dir / "empty", self.dir / "link")
        self.assertIn("is not a directory", op.model_dir_problem(f"{self.dir / 'link'}/"))

    def test_a_replacement_lands_whole_and_a_failed_one_puts_the_old_model_back(self):
        final = self.saved("final")
        op._replace_dir(str(self.saved("new")), f"{final}/")
        self.assertEqual((final / op.MODEL_FILE).read_text(), "new")
        with self.assertRaises(OSError):
            op._replace_dir(str(self.dir / "never-staged"), str(final))
        self.assertEqual((final / op.MODEL_FILE).read_text(), "new")
        self.assertEqual([p.name for p in self.dir.iterdir()], ["final"])


if __name__ == "__main__":
    unittest.main()
