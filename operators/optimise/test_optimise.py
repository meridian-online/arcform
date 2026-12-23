"""optimise.py's refusals, with the standard library alone: `python3 operators/optimise/test_optimise.py`."""
from __future__ import annotations

import contextlib
import io
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import optimise as script

BASE = {"variables": "v", "variable": "product", "sense": "maximise", "objective": "profit",
        "out": "o", "summary": "s"}
LIMITS = {**BASE, "constraints": "c", "constraint": "plant", "constraint-upper": "hours",
          "coefficients": "a", "coefficient": "used"}
CURVE = {**BASE, "quadratic": "q", "other-variable": "other", "coefficient": "used"}


def options(given: dict):
    return script.parse([f"--{k}={v}" for k, v in given.items() if v is not None])


class Options(unittest.TestCase):
    def problems(self, given: dict, **over) -> str:
        return "\n".join(script.option_problems(options(
            {**given, **{k.replace("_", "-"): v for k, v in over.items()}})))

    def test_sound_steps_have_no_problems(self):
        for given in (BASE, LIMITS, CURVE, {**LIMITS, **CURVE}):
            self.assertEqual(self.problems(given), "")
        self.assertEqual(self.problems(LIMITS, time_limit=1.5, mip_gap=0), "")
        # One column name may hold different things in different tables.
        self.assertEqual(self.problems(LIMITS, coefficient="profit"), "")

    def test_each_refusal(self):
        for given, over, says in (
            (BASE, {"variable": ""}, "variable is empty"),
            (BASE, {"variable": "Value"}, "'Value' has the name"),
            (BASE, {"lower": "profit"}, "objective and lower both name column 'profit'"),
            (LIMITS, {"constraint": None}, "constraints is set without constraint\n"),
            (LIMITS, {"coefficients": None}, "constraints is set without coefficients"),
            (LIMITS, {"coefficient": None}, "constraints is set without coefficient"),
            (LIMITS, {"constraint_upper": None}, "would limit nothing"),
            (LIMITS, {"coefficient": "plant"}, "constraint and coefficient both name"),
            (BASE, {"coefficients": "a"}, "coefficients is set without constraints"),
            (BASE, {"constraint_lower": "x"}, "constraint_lower is set without constraints"),
            (BASE, {"coefficient": "x"}, "coefficient is set without constraints or quadratic"),
            (BASE, {"other_variable": "x"}, "other_variable is set without quadratic"),
            (CURVE, {"other_variable": None}, "quadratic is set without other_variable"),
            (CURVE, {"other_variable": "product"}, "variable and other_variable both name"),
            (BASE, {"time_limit": 0}, "time_limit 0.0"),
            (BASE, {"time_limit": "nan"}, "time_limit nan"),
            (BASE, {"mip_gap": 1}, "mip_gap 1.0"),
            (BASE, {"mip_gap": -0.1}, "mip_gap -0.1"),
        ):
            self.assertIn(says, self.problems(given, **over) + "\n", over)

    def test_a_refusal_exits_2_before_any_package_loads(self):
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.run(options({**BASE, "mip-gap": 2}))
        self.assertEqual(code, 2)
        self.assertEqual(said.getvalue(),
                         "optimise: mip_gap 2.0 must be a fraction from 0 to below 1\n")


class Tables(unittest.TestCase):
    GOOD = {
        "variables": {"product": "string", "profit": "decimal128(9, 2)", "kind": "string"},
        "constraints": {"plant": "int32", "hours": "int64", "least": "null"},
        "coefficients": {"plant": "int64", "product": "large_string", "used": "double"},
        "quadratic": {"product": "string", "other": "string", "used": "float"},
    }

    def problems(self, **over) -> str:
        o = options({**LIMITS, **CURVE, "type": "kind", "constraint-lower": "least"})
        return "\n".join(script.table_problems(o, {**self.GOOD, **over}))

    def test_sound_tables_have_no_problems(self):
        self.assertEqual(self.problems(), "")

    def test_each_refusal(self):
        for table, column, kind, says in (
            ("variables", "product", None, "variables table has no variable column 'product'"),
            ("variables", "product", "double", "variable 'product' of the variables table is number"),
            ("variables", "profit", "string", "objective 'profit' of the variables table is text"),
            ("variables", "kind", "int64", "type 'kind' of the variables table must be text"),
            ("constraints", "hours", "bool", "constraint_upper 'hours' of the constraints table is bool"),
            ("coefficients", "plant", "string", "constraint 'plant' is text in the coefficients table"),
            ("coefficients", "used", None, "coefficients table has no coefficient column 'used'"),
            ("quadratic", "other", "int64", "other_variable 'other' is integer in the quadratic table"),
        ):
            columns = {**self.GOOD[table], column: kind}
            if kind is None:
                del columns[column]
            self.assertIn(says, self.problems(**{table: columns}))


if __name__ == "__main__":
    unittest.main()
