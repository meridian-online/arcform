# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Cover ydf_forest.py's decision half with the standard library alone.

ydf and pyarrow load inside `main()`, so every refusal the operator makes before
training, and how a raw prediction becomes a class and its probability, is testable
here without them.
"""
from __future__ import annotations

import importlib.util
import io
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

HERE = Path(__file__).resolve().parent


def _load():
    spec = importlib.util.spec_from_file_location("ydf_op_under_test", HERE / "ydf_forest.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


op = _load()

TRAIN = {"id": "int64", "size": "double", "colour": "string", "kind": "string"}


def problems(train=None, score="same", label="kind", features=(), task="classification",
             prediction_column="prediction"):
    train = dict(TRAIN) if train is None else train
    score = dict(train) if score == "same" else score
    return op.plan_problems(train, score, label, list(features), task, prediction_column)


class PlanProblems(unittest.TestCase):
    def test_a_good_plan_has_none(self):
        self.assertEqual(problems(), [])
        self.assertEqual(problems(features=["size", "colour"]), [])
        self.assertEqual(problems(label="size", task="regression"), [])

    def test_a_missing_label_is_refused(self):
        (p,) = problems(label="nope")
        self.assertIn("no label column 'nope'", p)

    def test_regression_needs_a_numeric_label(self):
        (p,) = problems(task="regression")
        self.assertIn("regression needs a numeric label", p)

    def test_a_float_class_label_is_refused(self):
        (p,) = problems(label="size")
        self.assertIn("cast it to text or an integer", p)

    def test_an_integer_class_label_is_accepted(self):
        self.assertEqual(problems(label="id"), [])

    def test_a_feature_named_twice_or_as_the_label_or_missing_is_refused(self):
        ps = problems(features=["size", "size", "kind", "weight"])
        self.assertTrue(any("named more than once" in p for p in ps), ps)
        self.assertTrue(any("is the label" in p for p in ps), ps)
        self.assertTrue(any("no feature column 'weight'" in p for p in ps), ps)

    def test_a_table_with_only_the_label_is_refused(self):
        (p,) = problems(train={"kind": "string"})
        self.assertIn("no column but the label", p)

    def test_the_scored_table_needs_every_feature_with_the_same_type(self):
        score = {"id": "int64", "size": "string", "kind": "string"}
        ps = problems(score=score)
        self.assertTrue(any("no feature column 'colour'" in p for p in ps), ps)
        self.assertTrue(any("'size' is double in the training table and string" in p for p in ps), ps)

    def test_the_scored_table_need_not_hold_the_label(self):
        score = {"id": "int64", "size": "double", "colour": "string"}
        self.assertEqual(problems(score=score), [])

    def test_a_prediction_column_already_there_is_refused(self):
        score = dict(TRAIN, prediction="string", prediction_probability="double")
        ps = problems(score=score)
        self.assertEqual(len(ps), 2, ps)
        self.assertTrue(all("set prediction_column" in p for p in ps), ps)
        # Regression adds no probability column, so only `prediction` is in the way.
        score = dict(TRAIN, prediction_probability="double")
        self.assertEqual(problems(score=score, label="size", task="regression"), [])
        self.assertEqual(problems(score=score, prediction_column="guess"), [])


class Predicted(unittest.TestCase):
    def test_regression_passes_the_values_through(self):
        self.assertEqual(op.predicted([1.5, 2], None), ([1.5, 2.0], None))

    def test_binary_reads_the_probability_of_the_second_class(self):
        labels, probs = op.predicted([0.9, 0.2, 0.5], ["no", "yes"])
        self.assertEqual(labels, ["yes", "no", "no"])
        self.assertEqual([round(p, 6) for p in probs], [0.9, 0.8, 0.5])

    def test_multiclass_takes_the_most_probable_and_breaks_ties_to_the_first(self):
        labels, probs = op.predicted([[0.2, 0.7, 0.1], [0.4, 0.4, 0.2]], ["a", "b", "c"])
        self.assertEqual(labels, ["b", "a"])
        self.assertEqual(probs, [0.7, 0.4])


class ModelDir(unittest.TestCase):
    def test_what_may_be_replaced(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertIsNone(op.model_dir_problem(os.path.join(d, "absent")))
            empty = os.path.join(d, "empty")
            os.mkdir(empty)
            self.assertIsNone(op.model_dir_problem(empty))
            model = os.path.join(d, "model")
            os.mkdir(model)
            for name in op.MODEL_MARKERS:
                Path(model, name).write_bytes(b"")
            self.assertIsNone(op.model_dir_problem(model))
            other = os.path.join(d, "other")
            os.mkdir(other)
            Path(other, "notes.txt").write_text("mine")
            self.assertIn("holds no YDF model", op.model_dir_problem(other))
            a_file = os.path.join(d, "file")
            Path(a_file).write_text("x")
            self.assertIn("is not a directory", op.model_dir_problem(a_file))
            link = os.path.join(d, "link")
            os.symlink(model, link)
            self.assertIn("is not a directory", op.model_dir_problem(link))
            # A trailing separator does not make the check follow the link.
            self.assertIn("is not a directory", op.model_dir_problem(link + "/"))
            file_link = os.path.join(d, "file_link")
            os.symlink(a_file, file_link)
            self.assertIn("is not a directory", op.model_dir_problem(file_link + "/"))
            dangling = os.path.join(d, "dangling")
            os.symlink(os.path.join(d, "nowhere"), dangling)
            self.assertIn("is not a directory", op.model_dir_problem(dangling + "/"))

    def test_a_model_replaced_through_a_trailing_separator_lands_at_its_path(self):
        with tempfile.TemporaryDirectory() as d:
            final = os.path.join(d, "model")
            for content in (b"first", b"second"):
                staged = tempfile.mkdtemp(dir=d)
                Path(staged, "header.pb").write_bytes(content)
                op._replace(staged, final + "/")
                self.assertEqual(Path(final, "header.pb").read_bytes(), content)
            self.assertEqual(os.listdir(d), ["model"])

    def test_a_failed_move_into_place_puts_the_old_model_back(self):
        with tempfile.TemporaryDirectory() as d:
            final = os.path.join(d, "model")
            os.mkdir(final)
            Path(final, "header.pb").write_bytes(b"old")
            missing = os.path.join(d, "never-staged")
            os.mkdir(missing)
            real_rename = os.rename

            def failing(src, dst):
                if src == missing:
                    raise OSError("refused")
                return real_rename(src, dst)

            op.os.rename = failing
            try:
                with self.assertRaises(OSError):
                    op._replace(missing, final)
            finally:
                op.os.rename = real_rename
            self.assertEqual(Path(final, "header.pb").read_bytes(), b"old")


class Arguments(unittest.TestCase):
    """Refusals `main` makes before it imports pyarrow or ydf."""

    def refused(self, *argv):
        err = io.StringIO()
        with redirect_stderr(err):
            code = op.main(list(argv))
        self.assertEqual(code, 2, err.getvalue())
        return err.getvalue()

    def test_cart_with_trees(self):
        said = self.refused(
            "--train", "t", "--label", "y", "--out", "o", "--learner", "cart", "--num-trees", "3"
        )
        self.assertIn("a cart learner grows one tree", said)

    def test_bounds(self):
        said = self.refused(
            "--train", "t", "--label", "y", "--out", "o", "--num-trees", "0",
            "--prediction-column", "",
        )
        self.assertIn("num_trees 0", said)
        self.assertIn("prediction_column is empty", said)

    def test_a_directory_that_is_not_a_model(self):
        with tempfile.TemporaryDirectory() as d:
            Path(d, "keep.txt").write_text("mine")
            said = self.refused("--train", "t", "--label", "y", "--out", "o", "--model", d)
            self.assertIn("holds no YDF model", said)
            self.assertTrue(Path(d, "keep.txt").exists())


if __name__ == "__main__":
    unittest.main()
