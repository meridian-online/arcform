# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "highspy==1.16.1",
#   "numpy==2.5.5",
#   "pyarrow==26.0.1",
# ]
# ///
"""Run optimise.py end to end on published worked examples: `uv run operators/optimise/test_optimise_e2e.py`."""
from __future__ import annotations

import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

sys.path.insert(0, str(Path(__file__).resolve().parent))
import optimise as script

TERMS = ("row", "name", "a")
LIMITS = {"constraint": "row", "constraint-lower": "least", "constraint-upper": "most",
          "coefficient": "a"}


def variables(**held) -> pa.Table:
    """`name=(objective, lower, upper, type)`."""
    rows = [(n, *v) for n, v in held.items()]
    return pa.table({key: pa.array([r[at] for r in rows], kind) for at, (key, kind) in enumerate((
        ("name", pa.string()), ("cost", pa.float64()), ("low", pa.float64()),
        ("high", pa.float64()), ("kind", pa.string())))})


def limits(**held) -> dict:
    """`row=(least, {name: a}, most)` as the constraints and coefficients tables."""
    return {
        "constraints": pa.table({"row": pa.array(list(held), pa.string()),
                                 "least": pa.array([v[0] for v in held.values()], pa.float64()),
                                 "most": pa.array([v[2] for v in held.values()], pa.float64())}),
        "coefficients": pa.table(dict(zip(TERMS, map(list, zip(
            *[(r, n, float(a)) for r, v in held.items() for n, a in v[1].items()]))))),
    }


def curve(*terms) -> pa.Table:
    return pa.table(dict(zip(("name", "other", "a"), map(list, zip(*terms)))))


REAL = (0, None, "continuous")
YES_NO = (None, None, "binary")

# The Wyndor Glass Co. problem, the first example of Hillier and Lieberman, "Introduction to
# Operations Research" (chapter 3): make 2 batches of doors and 6 of windows, for 36.
WYNDOR = (variables(doors=(3, *REAL), windows=(5, *REAL)),
          limits(plant1=(None, {"doors": 1}, 4), plant2=(None, {"windows": 2}, 12),
                 plant3=(None, {"doors": 3, "windows": 2}, 18)))
# The California Manufacturing Co. problem, from the same book's chapter on integer
# programming: build both factories and neither warehouse, for 14.
FACTORIES = (variables(factory_la=(9, *YES_NO), factory_sf=(5, *YES_NO),
                       warehouse_la=(6, *YES_NO), warehouse_sf=(4, *YES_NO)),
             limits(capital=(None, {"factory_la": 6, "factory_sf": 3, "warehouse_la": 5,
                                    "warehouse_sf": 2}, 10),
                    one_warehouse=(None, {"warehouse_la": 1, "warehouse_sf": 1}, 1),
                    la=(None, {"warehouse_la": 1, "factory_la": -1}, 0),
                    sf=(None, {"warehouse_sf": 1, "factory_sf": -1}, 0)))
# The quadratic programming example of the same book's chapter on nonlinear programming:
# maximise 15a + 30b + 4ab - 2a^2 - 4b^2 with a + 2b <= 30, which a = 12, b = 9 does, for 270.
CONCAVE = (variables(a=(15, *REAL), b=(30, *REAL)), limits(only=(None, {"a": 1, "b": 2}, 30)),
           curve(("a", "b", 4.0), ("a", "a", -2.0), ("b", "b", -4.0)))
# Example 16.4 of Nocedal and Wright, "Numerical Optimization" (second edition): minimise
# (x - 1)^2 + (y - 2.5)^2, which x = 1.4, y = 1.7 does, for 0.8 (7.25 of it the constant).
NOCEDAL = (variables(x=(-2, *REAL), y=(-5, *REAL)),
           limits(one=(-2, {"x": 1, "y": -2}, None), two=(-6, {"x": -1, "y": -2}, None),
                  three=(-2, {"x": -1, "y": 2}, None)),
           curve(("x", "x", 1.0), ("y", "y", 1.0)))


class EndToEnd(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.out, self.summary = self.dir / "plan.parquet", self.dir / "summary.parquet"

    def run_script(self, sense: str, held: pa.Table, rows: dict | None = None,
                   quadratic: pa.Table | None = None, **options) -> tuple[int, str]:
        given = {"variable": "name", "objective": "cost", "lower": "low", "upper": "high",
                 "type": "kind", "sense": sense, "out": self.out, "summary": self.summary}
        tables = {"variables": held, **(rows or {})}
        if rows:
            given |= LIMITS
        if quadratic is not None:
            tables["quadratic"] = quadratic
            given |= {"other-variable": "other", "coefficient": "a"}
        for name, table in tables.items():
            pq.write_table(table, self.dir / f"{name}.in")
            given[name] = self.dir / f"{name}.in"
        given |= {k.replace("_", "-"): v for k, v in options.items()}
        said = io.StringIO()
        with contextlib.redirect_stderr(said), contextlib.redirect_stdout(io.StringIO()):
            code = script.run(script.parse(
                [f"--{k}={v}" for k, v in given.items() if v is not None]))
        return code, said.getvalue()

    def solve(self, *problem, **options) -> tuple[dict, dict]:
        code, said = self.run_script(*problem, **options)
        self.assertEqual(code, 0, said)
        out, summary = pq.read_table(self.out), pq.read_table(self.summary)
        self.assertEqual(out.column_names, ["name", "value"])
        self.assertEqual(summary.num_rows, 1)
        return ({r["name"]: r["value"] for r in out.to_pylist()}, summary.to_pylist()[0])

    def refused(self, *problem, **options) -> str:
        code, said = self.run_script(*problem, **options)
        self.assertEqual(code, 2)
        self.assertFalse(self.out.exists() or self.summary.exists())
        return said

    def near(self, got: dict, want: dict):
        self.assertEqual(got.keys(), want.keys())
        for name, value in want.items():
            self.assertAlmostEqual(got[name], value, places=5, msg=name)

    def test_a_linear_problem_matches_its_worked_example(self):
        plan, summary = self.solve("maximise", *WYNDOR)
        self.near(plan, {"doors": 2, "windows": 6})
        self.assertAlmostEqual(summary.pop("objective"), 36)
        self.assertEqual(summary, {"status": "optimal", "sense": "maximise", "problem": "linear",
                                   "variables": 2, "constraints": 3, "mip_gap": None,
                                   "best_bound": None})

    def test_a_mixed_integer_problem_matches_its_worked_example(self):
        plan, summary = self.solve("maximise", *FACTORIES)
        self.assertEqual(plan, {"factory_la": 1, "factory_sf": 1, "warehouse_la": 0,
                                "warehouse_sf": 0})
        self.assertEqual((summary["status"], summary["problem"], summary["objective"],
                          summary["mip_gap"]), ("optimal", "mixed_integer", 14, 0))
        self.assertAlmostEqual(summary["best_bound"], 14)

    def test_quadratic_problems_match_their_worked_examples(self):
        plan, summary = self.solve("maximise", *CONCAVE)
        self.near(plan, {"a": 12, "b": 9})
        self.assertAlmostEqual(summary["objective"], 270, places=4)
        self.assertEqual((summary["status"], summary["problem"]), ("optimal", "quadratic"))
        plan, summary = self.solve("minimise", *NOCEDAL)
        self.near(plan, {"x": 1.4, "y": 1.7})
        self.assertAlmostEqual(summary["objective"] + 7.25, 0.8, places=5)

    def test_a_covariance_matrix_is_taken_whole(self):
        # Both halves of the matrix are given, so the objective is the portfolio's variance.
        # With variances 0.04 and 0.09 and covariance 0.01, the least is at (0.08, 0.03) / 0.11.
        held = variables(a=(0, *REAL), b=(0, *REAL))
        plan, summary = self.solve(
            "minimise", held, limits(all=(1, {"a": 1, "b": 1}, 1)),
            curve(("a", "a", 0.04), ("a", "b", 0.01), ("b", "a", 0.01), ("b", "b", 0.09)))
        self.near(plan, {"a": 8 / 11, "b": 3 / 11})
        self.assertAlmostEqual(summary["objective"], 0.035 / 1.1, places=7)

    def test_an_infeasible_problem_of_each_kind_says_so(self):
        both = limits(least=(5, {"x": 1, "y": 1}, None), most=(None, {"x": 1, "y": 1}, 3))
        whole = (0, None, "integer")
        for held, rows, bend in (
            (variables(x=(1, *REAL), y=(1, *REAL)), both, None),
            (variables(x=(1, *whole), y=(1, *whole)), both, None),
            (variables(x=(1, *REAL), y=(1, *REAL)), both, curve(("x", "x", 1.0), ("y", "y", 1.0))),
            # A half lies between them, and no whole number does.
            (variables(x=(1, *whole)), limits(half=(0.4, {"x": 1}, 0.6)), None),
            # The bounds of one variable cross.
            (variables(x=(1, 2, 1, "continuous")), None, None),
        ):
            plan, summary = self.solve("minimise", held, rows, bend)
            self.assertEqual(set(plan.values()), {None})
            self.assertEqual((summary["status"], summary["objective"], summary["mip_gap"],
                              summary["best_bound"]), ("infeasible", None, None, None))

    def test_an_unbounded_problem_of_each_kind_says_so(self):
        apart = limits(apart=(None, {"x": 1, "y": -1}, 3))
        whole = (0, None, "integer")
        for held, rows, bend in (
            (variables(x=(1, *REAL), y=(1, *REAL)), apart, None),
            (variables(x=(1, *whole), y=(1, *whole)), apart, None),
            (variables(x=(1, *REAL), y=(1, *REAL)), None, curve(("y", "y", -1.0))),
            (variables(x=(1, None, None, "continuous")), None, None),
        ):
            plan, summary = self.solve("maximise", held, rows, bend)
            self.assertEqual(set(plan.values()), {None})
            self.assertEqual((summary["status"], summary["objective"], summary["mip_gap"],
                              summary["best_bound"]), ("unbounded", None, None, None))

    def test_an_objective_of_small_numbers_is_solved_as_closely(self):
        # The least variance with weights adding up to 1 is at 3/4 and 1/4 at any scale.
        for size in (1.0, 1e-4, 1e-6, 1e-12):
            plan, summary = self.solve(
                "minimise", variables(a=(0, *REAL), b=(0, *REAL)),
                limits(all=(1, {"a": 1, "b": 1}, 1)),
                curve(("a", "a", size), ("b", "b", 3 * size)))
            self.near(plan, {"a": 0.75, "b": 0.25})
            self.assertAlmostEqual(summary["objective"] / size, 0.75, places=5)
        # Nor does a third variable that varies far more pull that split off.
        for size in (1e-3, 1e-6, 1e-7, 1e-8, 1e-11):
            plan, _ = self.solve(
                "minimise", variables(x=(0, *REAL), a=(0, *REAL), b=(0, *REAL)),
                limits(all=(1, {"x": 1, "a": 1, "b": 1}, 1)),
                curve(("x", "x", 1.0), ("a", "a", size), ("b", "b", 3 * size)))
            self.near(plan, {"x": 0.75 * size / (1 + 0.75 * size),
                             "a": 0.75 / (1 + 0.75 * size), "b": 0.25 / (1 + 0.75 * size)})
        # Three assets whose covariance matrix is singular, one far more variable: a and b
        # move as one, so any split of them is as good and only their total is settled.
        plan, _ = self.solve(
            "minimise", variables(x=(0, *REAL), a=(0, *REAL), b=(0, *REAL)),
            limits(all=(1, {"x": 1, "a": 1, "b": 1}, 1)),
            curve(("x", "x", 1.0), ("a", "a", 1e-10), ("b", "b", 1e-10), ("a", "b", 2e-10),
                  ("x", "a", 1e-12)))
        self.assertAlmostEqual(plan["a"] + plan["b"], 1, places=5)
        for problem in (WYNDOR, FACTORIES):
            held, rows = problem
            best, whole = self.solve("maximise", held, rows)
            small = held.set_column(1, "cost", pa.array(
                [c * 1e-9 for c in held.column("cost").to_pylist()]))
            plan, summary = self.solve("maximise", small, rows)
            self.near(plan, best)
            self.assertAlmostEqual(summary["objective"] * 1e9, whole["objective"], places=5)
            if whole["best_bound"] is not None:
                self.assertAlmostEqual(summary["best_bound"] * 1e9, whole["best_bound"], places=5)

    def test_the_order_of_the_rows_does_not_change_a_byte(self):
        # Every split of the 10 between the ten variables is as good, so the solver's path
        # decides which it returns.
        names = [f"v{i}" for i in range(10)]
        for kind in ("continuous", "integer"):
            held = variables(**{n: (1, 0, 3, kind) for n in names})
            rows = limits(all=(None, dict.fromkeys(names, 1), 10), few=(None, {"v1": 1, "v2": 1}, 2))
            self.solve("maximise", held, rows)
            first = self.out.read_bytes(), self.summary.read_bytes()

            def back(t):
                return t.take(list(range(t.num_rows))[::-1])
            self.solve("maximise", back(held), {k: back(t) for k, t in rows.items()})
            self.assertEqual(first, (self.out.read_bytes(), self.summary.read_bytes()))
        self.assertEqual(sorted(p.name for p in self.dir.iterdir()),
                         ["coefficients.in", "constraints.in", "plan.parquet", "summary.parquet",
                          "variables.in"])

    def test_what_is_left_out_takes_its_default(self):
        # No bounds: from 0 up. No type: continuous. Integer names keep their type.
        held = pa.table({"name": pa.array([7, 3], pa.int32()), "cost": [1, 2]})
        rows = {"constraints": pa.table({"row": ["r"], "least": pa.array([3], pa.int64()),
                                         "most": pa.nulls(1)}),
                "coefficients": pa.table({"row": ["r", "r"], "name": pa.array([3, 7], pa.int64()),
                                          "a": [2, 1]})}
        plan, _ = self.solve("minimise", held, rows, lower=None, upper=None, type=None)
        self.assertEqual(plan[3] * 2 + plan[7], 3)
        self.assertTrue(all(v >= 0 for v in plan.values()))
        self.assertEqual(pq.read_table(self.out).schema.field("name").type, pa.int32())

    def test_a_time_limit_is_reported(self):
        # Market split: equalities over yes/no variables, too hard to finish in no time.
        import random
        draw = random.Random(1)
        names = [f"x{i}" for i in range(40)]
        rows = {}
        for r in range(5):
            row = {n: draw.randrange(100) for n in names}
            rows[f"r{r}"] = (sum(row.values()) // 2, row, sum(row.values()) // 2)
        plan, summary = self.solve("minimise", variables(**{n: (1, *YES_NO) for n in names}),
                                   limits(**rows), time_limit=0.05)
        self.assertEqual((summary["status"], summary["objective"]), ("time_limit", None))
        self.assertEqual(set(plan.values()), {None})

    def test_refusals_after_reading_the_tables(self):
        held, rows = WYNDOR
        terms = rows["coefficients"]
        real = variables(x=(1, *REAL), y=(1, *REAL))
        for says, problem in (
            ("no rows", ("minimise", held.slice(0, 0))),
            ("more than one row for 'doors'", ("minimise", pa.concat_tables([held, held.slice(0, 1)]))),
            ("NULL 'cost'", ("minimise", variables(x=(None, *REAL)))),
            ("holds NaN", ("minimise", variables(x=(1, float("nan"), 1, "continuous")))),
            ("has type 'whole'", ("minimise", variables(x=(1, 0, 1, "whole")))),
            ("lower bound of infinity", ("minimise", variables(x=(1, float("inf"), None, "integer")))),
            ("more than one row for 'plant1' and 'doors'",
             ("maximise", held, {**rows, "coefficients": pa.concat_tables([terms, terms])})),
            ("names constraint 'plant1'",
             ("maximise", held, {**rows, "constraints": rows["constraints"].slice(1)})),
            ("names variable 'windows'", ("maximise", held.slice(0, 1), rows)),
            ("coefficient of 1e15", ("minimise", real, limits(r=(None, {"x": 1e16}, 1)))),
            ("5e-10 of variable 'x' in constraint 'r'",
             ("minimise", real, limits(r=(1, {"x": 5e-10}, None)))),
            ("from 1e-13 to 1, too far apart", ("minimise", real, None, curve(
                ("x", "x", 1.0), ("y", "y", 1e-13)))),
            ("not convex", ("minimise", real, None, curve(("x", "x", -1.0)))),
            ("not convex", ("minimise", real, None, curve(("x", "x", 1.0), ("x", "y", 3.0),
                                                          ("y", "y", 1.0)))),
            # The two small variables curve the wrong way, beside a third a long way above them.
            ("not convex", ("minimise", variables(x=(1, *REAL), y=(1, *REAL), z=(1, *REAL)), None,
                            curve(("x", "x", 1.0), ("y", "y", 1e-10), ("z", "z", 1e-10),
                                  ("y", "z", 3e-10), ("x", "y", 1e-12)))),
            ("not concave", ("maximise", real, None, curve(("x", "y", 1.0)))),
            ("mixed-integer quadratic", ("minimise", variables(x=(1, 0, 5, "integer")), None,
                                         curve(("x", "x", 1.0)))),
        ):
            self.assertIn(says, self.refused(*problem))


if __name__ == "__main__":
    unittest.main()
