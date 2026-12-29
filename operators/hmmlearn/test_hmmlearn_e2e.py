# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "hmmlearn==0.3.3",
#   "numpy==2.5.5",
#   "pyarrow==26.0.1",
#   "scikit-learn==1.10.0",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "narwhals==2.31.0",
#   "threadpoolctl==3.8.0",
# ]
# ///
"""Run hmmlearn_states.py end to end over small Parquet tables: `uv run operators/hmmlearn/test_hmmlearn_e2e.py`."""
from __future__ import annotations

import contextlib
import datetime as dt
import io
import math
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
from hmmlearn import hmm as hmmlearn

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import hmmlearn_states as script

# The number of major earthquakes (magnitude 7 or more) in the world each year, 1900 to
# 2006: the worked example of Zucchini, MacDonald and Langrock's "Hidden Markov Models for
# Time Series", and of hmmlearn's own documentation of Poisson emissions.
EARTHQUAKES = [
    13, 14, 8, 10, 16, 26, 32, 27, 18, 32, 36, 24, 22, 23, 22, 18, 25, 21, 21, 14, 8, 11, 14, 23,
    18, 17, 19, 20, 22, 19, 13, 26, 13, 14, 22, 24, 21, 22, 26, 21, 23, 24, 27, 41, 31, 27, 35, 26,
    28, 36, 39, 21, 17, 22, 17, 19, 15, 34, 10, 15, 22, 18, 15, 20, 15, 22, 19, 16, 30, 27, 29, 23,
    20, 16, 21, 21, 25, 16, 18, 15, 18, 14, 10, 15, 8, 15, 6, 11, 8, 7, 18, 16, 13, 12, 13, 20, 15,
    16, 12, 18, 15, 16, 13, 15, 16, 11, 11,
]


def sticky(rng, lengths, stay=0.95):
    """A hidden two-state path for each length, which mostly stays where it is."""
    for n in lengths:
        path = [int(rng.integers(2))]
        while len(path) < n:
            path.append(path[-1] if rng.random() < stay else 1 - path[-1])
        yield np.array(path)


def forward(params: list[dict], states: int, density) -> float:
    """A sequence's log-likelihood worked out from the written parameters alone.
    `density(state)` is that state's log density of each row."""
    start = np.array([p["value"] for p in params if p["parameter"] == "initial"])
    move = np.zeros((states, states))
    for p in params:
        if p["parameter"] == "transition":
            move[p["state"], p["to_state"]] = p["value"]
    rows = np.column_stack([density(s) for s in range(states)])
    total, at = 0.0, start
    for n, row in enumerate(rows):
        at = (at if n == 0 else at @ move) * np.exp(row)
        total += math.log(at.sum())
        at = at / at.sum()
    return total


class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.input = self.dir / "in.parquet"
        self.out, self.params, self.scores = (
            self.dir / name for name in ("out.parquet", "params.parquet", "scores.parquet"))

    def tearDown(self):
        self.tmp.cleanup()

    def fit(self, *argv: str) -> tuple[int, str]:
        """The script's exit code and stderr, run in this process, which has already paid
        for loading hmmlearn."""
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.main(["--input", str(self.input), "--out", str(self.out),
                                "--parameters", str(self.params),
                                "--log-likelihoods", str(self.scores), *argv])
        return code, said.getvalue()

    def ok(self, table: pa.Table, *argv: str) -> tuple[pa.Table, list[dict], pa.Table]:
        pq.write_table(table, self.input)
        self.assertEqual(self.fit(*argv), (0, ""))
        return (pq.read_table(self.out), pq.read_table(self.params).to_pylist(),
                pq.read_table(self.scores))

    def refused(self, table: pa.Table, *argv: str) -> str:
        pq.write_table(table, self.input)
        code, said = self.fit(*argv)
        self.assertEqual(code, 2, said)
        self.assertFalse(self.out.exists())
        return said

    def values(self, params, parameter) -> list[float]:
        return [p["value"] for p in params if p["parameter"] == parameter]

    def test_earthquakes_match_the_published_fit_and_hmmlearn(self):
        table = pa.table({"year": range(1900, 2007), "quakes": EARTHQUAKES})
        x = np.array(EARTHQUAKES)[:, None]
        # The log-likelihoods the book gives for the maximum-likelihood fits.
        for states, published in ((2, -341.8787), (3, -328.5275)):
            out, params, scores = self.ok(table, "--order-by", "year", "--value", "quakes",
                                          "--states", str(states), "--emissions", "poisson")
            self.assertEqual(scores.column_names, ["rows", "log_likelihood"])
            self.assertEqual(scores.column("rows").to_pylist(), [107])
            self.assertAlmostEqual(scores.column("log_likelihood")[0].as_py(), published, 3)

            tries = [hmmlearn.PoissonHMM(states, n_iter=1000, tol=1e-4, random_state=s).fit(x)
                     for s in range(10)]
            best = max(tries, key=lambda m: m.score(x))
            order = np.argsort(best.lambdas_[:, 0])
            np.testing.assert_allclose(self.values(params, "rate"), best.lambdas_[order, 0],
                                       rtol=1e-2)
            np.testing.assert_allclose(self.values(params, "transition"),
                                       best.transmat_[np.ix_(order, order)].ravel(), atol=1e-2)
            np.testing.assert_array_equal(out.column("state").to_numpy(),
                                          np.argsort(order)[best.predict(x)])

    def test_gaussian_states_and_parameters_match_hmmlearn_over_sequences_of_different_lengths(self):
        rng = np.random.default_rng(3)
        lengths = [40, 1, 250, 90]
        path = np.concatenate(list(sticky(rng, lengths)))
        x = np.where(path[:, None] == 0, rng.normal([-2, 10], [1, 2], (len(path), 2)),
                     rng.normal([3, 14], [0.5, 3], (len(path), 2)))
        table = pa.table({"run": np.repeat(["d", "a", "c", "b"], lengths),
                          "step": np.concatenate([np.arange(n) for n in lengths]),
                          "u": x[:, 0], "v": x[:, 1], "note": ["kept"] * len(x)})
        # In the order the operator puts the sequences: a, b, c, d.
        bounds = np.cumsum([0, *lengths])
        parts = [x[bounds[n]:bounds[n + 1]] for n in (1, 3, 2, 0)]
        ordered, sizes = np.concatenate(parts), [len(p) for p in parts]
        for covariance in ("diag", "full", "tied"):
            out, params, scores = self.ok(
                table, "--sequence", "run", "--order-by", "step", "--value", "u", "--value", "v",
                "--states", "2", "--covariance", covariance)
            model = max((hmmlearn.GaussianHMM(2, covariance_type=covariance, n_iter=1000,
                                              tol=1e-4, random_state=s).fit(ordered, sizes)
                         for s in range(5)), key=lambda m: m.score(ordered, sizes))
            order = np.argsort(model.means_[:, 0])
            self.assertEqual(out.column_names, ["run", "step", "u", "v", "note", "state"])
            np.testing.assert_array_equal(out.column("u").to_numpy(), ordered[:, 0])
            np.testing.assert_array_equal(out.column("state").to_numpy(),
                                          np.argsort(order)[model.predict(ordered, sizes)])
            np.testing.assert_allclose(self.values(params, "mean"),
                                       model.means_[order].ravel(), rtol=1e-3)
            np.testing.assert_allclose(self.values(params, "transition"),
                                       model.transmat_[np.ix_(order, order)].ravel(), atol=1e-3)
            held = model.covars_[order]
            if covariance == "diag":
                held = np.stack([np.diag(c) for c in held])
            # Within what hmmlearn's prior, in other units here, moves a variance.
            np.testing.assert_allclose(self.values(params, "covariance"), held.ravel(), atol=1e-2)
            self.assertEqual(scores.column("run").to_pylist(), ["a", "b", "c", "d"])
            self.assertEqual(scores.column("rows").to_pylist(), [1, 90, 250, 40])
            np.testing.assert_allclose(scores.column("log_likelihood").to_numpy(),
                                       [model.score(p) for p in parts], atol=0.05)

            # The parameters, in the columns' own units, give each likelihood exactly.
            for part, found in zip(parts, scores.column("log_likelihood").to_pylist()):
                def density(s):
                    mean = np.array([p["value"] for p in params
                                     if p["parameter"] == "mean" and p["state"] == s])
                    cov = np.zeros((2, 2))
                    for p in params:
                        if p["parameter"] == "covariance" and p["state"] == s:
                            cov["uv".index(p["value_column"]), "uv".index(p["other_column"])] = p["value"]
                    off = part - mean
                    return -0.5 * (np.einsum("ij,jk,ik->i", off, np.linalg.inv(cov), off)
                                   + math.log(np.linalg.det(cov)) + 2 * math.log(2 * math.pi))
                self.assertAlmostEqual(forward(params, 2, density), found, 6)

    def test_small_values_are_fitted_as_well_as_large_ones(self):
        rng = np.random.default_rng(0)
        path = next(sticky(rng, [2000], 0.99))
        x = np.where(path == 0, rng.normal(-0.001, 0.005, 2000), rng.normal(0.001, 0.02, 2000))
        states, spreads = [], []
        for scale in (1, 1e6):
            out, params, _ = self.ok(pa.table({"t": range(2000), "x": x * scale}), "--order-by",
                                     "t", "--value", "x", "--states", "2")
            states.append(out.column("state").to_pylist())
            spreads.append([math.sqrt(v) / scale for v in self.values(params, "covariance")])
        self.assertEqual(*states)
        np.testing.assert_allclose(spreads[0], spreads[1], rtol=1e-6)
        # hmmlearn's fixed prior on its own puts the calm state's spread near 0.006.
        self.assertAlmostEqual(min(spreads[0]), x[path == 0].std(), delta=2e-4)

    def test_counts_of_very_different_sizes_are_fitted_together(self):
        rng = np.random.default_rng(2)
        path = next(sticky(rng, [300]))
        x = np.where(path[:, None] == 0, rng.poisson([5, 60_000], (300, 2)),
                     rng.poisson([12, 50_000], (300, 2)))
        out, params, _ = self.ok(
            pa.table({"t": range(300), "orders": x[:, 0], "views": x[:, 1]}), "--order-by", "t",
            "--value", "orders", "--value", "views", "--states", "2", "--emissions", "poisson")
        np.testing.assert_array_equal(out.column("state").to_numpy(), path)
        np.testing.assert_allclose(self.values(params, "rate"),
                                   [*x[path == 0].mean(axis=0), *x[path == 1].mean(axis=0)],
                                   rtol=1e-6)

    def test_a_count_that_is_nearly_always_zero_is_fitted_beside_an_ordinary_one(self):
        rng = np.random.default_rng(4)
        path = next(sticky(rng, [4000]))
        orders = rng.poisson(np.where(path == 0, 5, 40))
        errors = np.zeros(4000, dtype="int64")
        for state in (0, 1):
            errors[np.flatnonzero(path == state)[[100, 900]]] = 1
        table = pa.table({"t": range(4000), "orders": orders, "errors": errors})
        # One start at a time: the best of ten can hide the ones that go nowhere.
        for seed in range(5):
            out, params, _ = self.ok(
                table, "--order-by", "t", "--value", "orders", "--value", "errors", "--states",
                "2", "--emissions", "poisson", "--restarts", "1", "--seed", str(seed))
            np.testing.assert_array_equal(out.column("state").to_numpy(), path)
            np.testing.assert_allclose(
                self.values(params, "rate"),
                [v for s in (0, 1) for v in (orders[path == s].mean(), errors[path == s].mean())],
                rtol=1e-2)

    def test_categorical_symbols_and_a_state_only_seen_last(self):
        # Two sentences, so no model can beat the odds of drawing each: a state to a word.
        said = [["a", "b", "end"], ["b", "end"], ["a", "b", "end"]]
        words = [w for one in said for w in one]
        runs = [n for n, one in enumerate(said) for _ in one]
        steps = [n for one in said for n in range(len(one))]
        table = pa.table({"run": runs, "step": steps,
                          "word": pa.array(words).dictionary_encode()})
        out, params, scores = self.ok(table, "--sequence", "run", "--order-by", "step", "--value",
                                      "word", "--states", "3", "--emissions", "categorical")
        emission = {(p["state"], p["symbol"]): p["value"] for p in params
                    if p["parameter"] == "emission"}
        self.assertEqual({s for _, s in emission}, {"a", "b", "end"})
        # State 0 is the likeliest to say the first symbol, and "end" has a state to itself.
        self.assertEqual({key for key, p in emission.items() if p > 0.999},
                         {(0, "a"), (1, "b"), (2, "end")})
        self.assertEqual(out.column("state").to_pylist(),
                         [["a", "b", "end"].index(w) for w in words])
        # Nothing ever follows "end", so its state's row says nothing is known.
        self.assertEqual([p["value"] for p in params if p["parameter"] == "transition"
                          and p["state"] == 2], [1 / 3] * 3)
        np.testing.assert_allclose(scores.column("log_likelihood").to_numpy(),
                                   np.log([2 / 3, 1 / 3, 2 / 3]), atol=1e-3)
        for one, found in zip(said, scores.column("log_likelihood").to_pylist(), strict=True):
            with np.errstate(divide="ignore"):
                self.assertAlmostEqual(found, forward(
                    params, 3, lambda s: np.log([emission[s, w] for w in one])), 6)

    def test_two_runs_are_byte_identical_whatever_order_the_rows_are_in(self):
        rng = np.random.default_rng(5)
        lengths = [60, 25, 80]
        path = np.concatenate(list(sticky(rng, lengths)))
        table = pa.table({"run": np.repeat([2, 0, 1], lengths),
                          "at": [dt.datetime(2024, 1, 1) + dt.timedelta(minutes=int(m))
                                 for n in lengths for m in range(n)],
                          "x": rng.normal(path * 1.5, 1), "y": rng.normal(path, 1)})
        args = ("--sequence", "run", "--order-by", "at", "--value", "x", "--value", "y",
                "--states", "3", "--covariance", "full", "--seed", "7")
        # Each run is a process of its own, as a step's is.
        written = []
        for order in (np.arange(len(table)), rng.permutation(len(table))):
            pq.write_table(table.take(pa.array(order)), self.input)
            done = subprocess.run(
                [sys.executable, str(HERE / "hmmlearn_states.py"), "--input", str(self.input), "--out",
                 str(self.out), "--parameters", str(self.params), "--log-likelihoods",
                 str(self.scores), *args], capture_output=True, text=True)
            self.assertEqual((done.returncode, done.stderr), (0, ""))
            written.append([p.read_bytes() for p in (self.out, self.params, self.scores)])
        self.assertEqual(*written)
        self.assertEqual(len(list(self.dir.iterdir())), 4)

    def test_sequence_and_order_types_come_back_as_they_were(self):
        n = 12
        x = [0.0, 0.1, 5.0, 5.1] * 3
        day = dt.date(2024, 1, 1)
        for sequence, order in (
            (pa.array([day] * n), pa.array(range(n), pa.timestamp("ns"))),
            (pa.array(["r"] * n), pa.array([day + dt.timedelta(k) for k in range(n)])),
            (pa.array([True] * n), pa.array([k / 4 for k in range(n)])),
            (pa.array([1] * n, pa.int8()), pa.array(range(n), pa.time64("us"))),
        ):
            table = pa.table({"run": sequence, "at": order, "x": x})
            out, _, scores = self.ok(table.take(pa.array(range(n))[::-1]), "--sequence", "run",
                                     "--order-by", "at", "--value", "x", "--states", "1")
            self.assertEqual(out.select(["run", "at", "x"]), table)
            self.assertEqual(scores.schema.field("run").type, sequence.type)

    def test_a_fit_cut_short_says_so_and_is_still_written(self):
        pq.write_table(pa.table({"t": range(107), "n": EARTHQUAKES}), self.input)
        code, said = self.fit("--order-by", "t", "--value", "n", "--states", "3", "--emissions",
                              "poisson", "--iterations", "3")
        self.assertEqual(code, 0)
        self.assertIn("had not settled after 3 iterations", said)
        self.assertEqual(pq.read_table(self.out).num_rows, 107)

    def test_only_what_is_asked_for_is_written(self):
        pq.write_table(pa.table({"t": range(107), "n": EARTHQUAKES}), self.input)
        self.assertEqual(script.main(["--input", str(self.input), "--out", str(self.out),
                                      "--order-by", "t", "--value", "n", "--states", "2"]), 0)
        self.assertEqual(sorted(p.name for p in self.dir.iterdir()), ["in.parquet", "out.parquet"])

    def test_refusals_after_reading_the_table(self):
        good = {"r": [1, 1, 1, 2], "t": [1, 2, 3, 1], "v": [1.0, 2.0, 4.0, 1.0]}
        args = ("--sequence", "r", "--order-by", "t", "--value", "v", "--states", "2")
        for over, extra, says in (
            ({"v": [1.0, None, 3.0, 1.0]}, (), "1 rows have a NULL 'v'"),
            ({"r": [1, 1, None, 2]}, (), "1 rows have a NULL 'r'"),
            ({"v": [1.0, float("nan"), 3.0, 1.0]}, (), "NaN or infinity"),
            ({"t": [1.0, 2.0, float("nan"), 1.0]}, (), "order_by 't' holds NaN"),
            ({"v": [5.0] * 4}, (), "one value throughout"),
            ({"v": ["a"] * 4}, ("--emissions", "categorical"), "one value throughout"),
            ({"v": [1e300, -1e300, 0.0, 1.0]}, (), "too large or too small"),
            ({"v": [1.5, 2.0, 3.0, 1.0]}, ("--emissions", "poisson"), "not a count"),
            ({"v": [-1, 2, 3, 1]}, ("--emissions", "poisson"), "not a count"),
            ({"t": [1, 2, 2, 1]}, (), "two rows of sequence 1 have the same 't'"),
            ({"r": [1, 2, 3, 4]}, (), "no sequence has two rows"),
            ({}, ("--states", "5"), "4 rows cannot tell 5 states apart"),
            ({"State": [0] * 4}, (), "already has a column 'State'"),
        ):
            said = self.refused(pa.table({**good, **over}), *args, *extra)
            self.assertIn(says, said, over)
            self.assertEqual(said.count("\n"), 1, said)
        # A date or time is named as one, though the rows are sorted by its stored number.
        for kind, stored in ((pa.date32(), 19723), (pa.timestamp("ns"), 19723 * 86400 * 10**9 + 1)):
            again = {"r": pa.array([stored] * 4, kind), "t": [1, 2, 2, 3]}
            self.assertIn("of sequence 2024-01-01", self.refused(pa.table({**good, **again}), *args))
        self.assertIn("no rows", self.refused(pa.table(good).slice(4), *args))
        self.input.write_bytes(b"not parquet")
        code, said = self.fit(*args)
        self.assertEqual(code, 2, said)
        self.assertIn("cannot be read as Parquet", said)


if __name__ == "__main__":
    # hmmlearn sets an array's shape in a way numpy 2.5 deprecates, once an iteration.
    unittest.main(warnings="ignore")
