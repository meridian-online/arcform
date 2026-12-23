# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Cover what rules.py decides with the standard library alone: every refusal made from the
settings and the column types, how a condition is written as SQL, and a rule's measures."""
from __future__ import annotations

import io
import sys
import unittest
from contextlib import redirect_stderr
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import rules as op

TABLE = {"size": "double", "colour": "string", "big": "bool", "n": "int32", "kind": "string"}


def options(**changed):
    settings = dict(label="kind", features=[], max_rules=None, max_conditions=None, bins=10, seed=1)
    return op.option_problems(**settings | changed)


class Refusals(unittest.TestCase):
    def test_good_settings_have_no_problem(self):
        self.assertEqual(options(), [])
        self.assertEqual(options(features=["a"], max_rules=1, max_conditions=1, bins=2, seed=0), [])

    def test_each_bad_setting_is_refused(self):
        for changed, says in [
            ({"label": ""}, "label is empty"),
            ({"features": ["a", "a"]}, "named more than once"),
            ({"features": ["kind"]}, "'kind' is the label"),
            ({"max_rules": 0}, "max_rules 0"),
            ({"max_conditions": 0}, "max_conditions 0"),
            ({"bins": 1}, "bins 1"),
            ({"seed": -1}, "seed -1"),
        ]:
            (problem,) = options(**changed)
            self.assertIn(says, problem)

    def test_main_refuses_before_it_reads_a_file(self):
        said = io.StringIO()
        with redirect_stderr(said):
            code = op.main(["--input", "absent", "--label", "y", "--positive", "1", "--out", "o", "--bins", "1"])
        self.assertEqual((code, said.getvalue()), (2, "rules: bins 1 must be at least 2\n"))

    def test_columns_must_be_there_and_usable(self):
        self.assertEqual(op.table_problems(TABLE, "kind", []), [])
        for label in ("n", "big"):
            self.assertEqual(op.table_problems(TABLE, label, ["size"]), [])
        for table, label, features, says in [
            (TABLE, "nope", ["size"], "no label column 'nope'"),
            (TABLE, "size", ["n"], "a label names a group"),
            (TABLE, "kind", ["weight"], "no feature column 'weight'"),
            ({"kind": "string"}, "kind", [], "no column but the label"),
            (TABLE | {"day": "date32[day]"}, "kind", [], "'day' is date32[day]"),
        ]:
            (problem,) = op.table_problems(table, label, features)
            self.assertIn(says, problem)


class Conditions(unittest.TestCase):
    def test_a_test_is_written_as_sql(self):
        for test, sql in [
            (("eq", "red"), "\"a\" = 'red'"),
            (("eq", "it's"), "\"a\" = 'it''s'"),
            (("eq", True), '"a" = true'),
            (("eq", False), '"a" = false'),
            (("eq", 3), '"a" = 3'),
            (("missing",), '"a" IS NULL'),
            (("range", None, 1.5), '"a" <= 1.5'),
            (("range", 1.5, None), '"a" > 1.5'),
            (("range", -2, 1.5), '"a" > -2 AND "a" <= 1.5'),
        ]:
            self.assertEqual(op.predicate("a", test), sql)
        self.assertEqual(op.predicate('a "b"', ("eq", 1)), '"a ""b""" = 1')
        self.assertEqual(op.predicate("a", ("eq", 0.1), single=True), '"a" = CAST(0.1 AS DOUBLE)')

    def test_a_label_is_matched_as_the_step_spells_it(self):
        self.assertEqual([op.label_text(v) for v in (True, False, 1, "Yes")], ["true", "false", "1", "Yes"])

    def test_the_measures(self):
        got = op.measures(rows=20, positives=15, all_rows=100, all_positives=30)
        want = {"rows": 20, "positives": 15, "support": 0.2, "precision": 0.75, "recall": 0.5, "lift": 2.5,
                "quality": 0.09}
        self.assertEqual(got.keys(), want.keys())
        for key in want:
            self.assertAlmostEqual(got[key], want[key], msg=key)
        self.assertEqual(op.measures(0, 0, 100, 30)["precision"], 0.0)


if __name__ == "__main__":
    unittest.main()
