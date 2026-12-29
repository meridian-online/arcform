# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Cover ydf_analyze.py's decision half with the standard library alone."""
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
    spec = importlib.util.spec_from_file_location("ydf_analyze_under_test", HERE / "ydf_analyze.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


op = _load()


class OptionProblems(unittest.TestCase):
    def check(self, **kwargs):
        defaults = dict(
            mode="importance",
            data_path=None,
            features=[],
            num_bins=None,
            permutation_rounds=None,
            max_trees=None,
            max_depth=None,
        )
        defaults.update(kwargs)
        return op.option_problems(**defaults)

    def test_valid_option_combinations_have_no_problems(self):
        self.assertEqual(self.check(mode="importance"), [])
        self.assertEqual(self.check(mode="importance", data_path="d.parquet", permutation_rounds=3), [])
        self.assertEqual(
            self.check(mode="partial_dependence", data_path="d.parquet", features=["x1"], num_bins=10),
            [],
        )
        self.assertEqual(self.check(mode="shap", data_path="d.parquet"), [])
        self.assertEqual(self.check(mode="structure", max_trees=5, max_depth=4), [])

    def test_required_and_forbidden_data(self):
        self.assertTrue(any("requires `data`" in p for p in self.check(mode="partial_dependence")))
        self.assertTrue(any("requires `data`" in p for p in self.check(mode="shap")))
        self.assertTrue(
            any("takes no `data`" in p for p in self.check(mode="structure", data_path="d.parquet"))
        )

    def test_mode_scoped_options_and_bounds(self):
        self.assertTrue(
            any("named more than once" in p for p in self.check(mode="partial_dependence", data_path="d", features=["x", "x"]))
        )
        self.assertTrue(
            any("at least 2" in p for p in self.check(mode="partial_dependence", data_path="d", num_bins=1))
        )
        self.assertTrue(
            any("at least 1" in p for p in self.check(mode="importance", data_path="d", permutation_rounds=0))
        )
        self.assertTrue(
            any("at least 1" in p for p in self.check(mode="structure", max_trees=0))
        )
        self.assertTrue(
            any("at least 1" in p for p in self.check(mode="structure", max_depth=0))
        )


class DataProblems(unittest.TestCase):
    MODEL = {"size": "NUMERICAL", "colour": "CATEGORICAL"}
    DATA = {"size": "double", "colour": "string", "kind": "string"}

    def test_missing_feature_or_wrong_type_is_refused(self):
        ps = op.data_problems(
            mode="shap",
            model_features=self.MODEL,
            label="kind",
            data_schema={"size": "string"},
            requested_features=[],
            num_rows=10,
        )
        self.assertTrue(any("learned it as numerical" in p for p in ps), ps)
        self.assertTrue(any("no feature column 'colour'" in p for p in ps), ps)

    def test_importance_needs_label_in_data(self):
        ps = op.data_problems(
            mode="importance",
            model_features=self.MODEL,
            label="kind",
            data_schema={"size": "double", "colour": "string"},
            requested_features=[],
            num_rows=10,
        )
        self.assertTrue(any("no label column 'kind'" in p for p in ps), ps)

    def test_partial_dependence_checks_requested_features_and_non_empty(self):
        ps = op.data_problems(
            mode="partial_dependence",
            model_features=self.MODEL,
            label="kind",
            data_schema={"size": "double", "colour": "string"},
            requested_features=["bogus"],
            num_rows=0,
        )
        self.assertTrue(any("not an input feature" in p for p in ps), ps)
        self.assertTrue(any("data has no rows" in p for p in ps), ps)


class Arguments(unittest.TestCase):
    def refused(self, *argv):
        err = io.StringIO()
        with redirect_stderr(err):
            code = op.main(list(argv))
        self.assertEqual(code, 2, err.getvalue())
        return err.getvalue()

    def test_missing_model_directory_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            said = self.refused("--model", os.path.join(d, "nope"), "--mode", "structure", "--out", "o")
            self.assertIn("not a directory holding a YDF model", said)


if __name__ == "__main__":
    unittest.main()
