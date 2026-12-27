# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Cover ydf_apply.py's decisions with the standard library alone."""
from __future__ import annotations

import io
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ydf_apply as op

FEATURES = {"size": "NUMERICAL", "colour": "CATEGORICAL", "sold": "BOOLEAN"}
SCORE = {"id": "int64", "size": "double", "colour": "string", "sold": "bool"}


class PlanProblems(unittest.TestCase):
    def test_a_table_holding_every_feature_has_none(self):
        self.assertEqual(op.plan_problems(FEATURES, SCORE, True, "prediction"), [])
        self.assertEqual(
            op.plan_problems(FEATURES, {**SCORE, "size": "int32"}, False, "prediction"), []
        )

    def test_a_missing_or_retyped_feature_is_refused(self):
        score = {"size": "string", "colour": "double", "sold": "int64"}
        problems = op.plan_problems(FEATURES, score, True, "prediction")
        self.assertEqual(len(problems), 3, problems)
        self.assertIn("'size' is string in the table to score", problems[0])
        (missing,) = op.plan_problems({"weight": "NUMERICAL"}, SCORE, True, "prediction")
        self.assertIn("no feature column 'weight'", missing)

    def test_a_column_the_step_would_add_is_refused(self):
        score = {**SCORE, "guess": "double", "guess_probability": "double"}
        self.assertEqual(len(op.plan_problems(FEATURES, score, True, "guess")), 2)
        self.assertEqual(len(op.plan_problems(FEATURES, score, False, "guess")), 1)


class Predicted(unittest.TestCase):
    def test_binary_multiclass_and_regression(self):
        self.assertEqual(
            op.predicted([0.75, 0.5, 0.25], ["no", "yes"]),
            (["yes", "no", "no"], [0.75, 0.5, 0.75]),
        )
        self.assertEqual(
            op.predicted([[0.4, 0.4, 0.2], [0.1, 0.2, 0.7]], ["a", "b", "c"]),
            (["a", "c"], [0.4, 0.7]),
        )
        self.assertEqual(op.predicted([1, 2.5], None), ([1.0, 2.5], None))


class Refusals(unittest.TestCase):
    def test_a_directory_with_no_model_is_refused_before_ydf_loads(self):
        with tempfile.TemporaryDirectory() as d, redirect_stderr(io.StringIO()) as err:
            code = op.main(["--model", d, "--score", "s.parquet", "--out", d + "/o.parquet"])
            self.assertEqual(code, 2)
            self.assertIn("is not a directory holding a YDF model", err.getvalue())
            self.assertEqual(list(Path(d).iterdir()), [])
        self.assertNotIn("ydf", sys.modules)


if __name__ == "__main__":
    unittest.main()
