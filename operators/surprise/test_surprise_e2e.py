# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "scikit-surprise==1.1.5",
#   "numpy==2.5.5",
#   "pyarrow==26.0.1",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
# ]
# ///
"""Run surprise_ratings.py end to end over a public ratings table: `uv run operators/surprise/test_surprise_e2e.py`."""
from __future__ import annotations

import contextlib
import csv
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import surprise_ratings as script

with open(HERE / "testdata" / "restaurant_ratings.csv", newline="") as f:
    RATINGS = [(r["userID"], int(r["placeID"]), int(r["rating"])) for r in csv.DictReader(f)]


def table(rows) -> pa.Table:
    return pa.table({"person": pa.array([r[0] for r in rows], pa.string()),
                     "place": pa.array([r[1] for r in rows], pa.int32()),
                     "score": pa.array([r[2] for r in rows], pa.int64())})


def rmse(guess, truth) -> float:
    return (sum((a - b) ** 2 for a, b in zip(guess, truth, strict=True)) / len(truth)) ** 0.5


class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.out = self.dir / "top.parquet"
        self.predictions = self.dir / "predictions.parquet"

    def tearDown(self):
        self.tmp.cleanup()

    def recommend(self, ratings: pa.Table, *argv: str, pairs: pa.Table | None = None,
                  apart: bool = False) -> tuple[int, str]:
        """The script's exit code and stderr, run in this process, which has already
        paid for loading Surprise, or in one of its own when `apart`."""
        pq.write_table(ratings, self.dir / "ratings.parquet")
        if pairs is not None:
            pq.write_table(pairs, self.dir / "pairs.parquet")
            argv += ("--pairs", str(self.dir / "pairs.parquet"))
        argv = ("--ratings", str(self.dir / "ratings.parquet"),
                "--user", "person", "--item", "place", "--rating", "score",
                "--out", str(self.out), "--predictions", str(self.predictions), *argv)
        if apart:
            done = subprocess.run([sys.executable, str(HERE / "surprise_ratings.py"), *argv],
                                  capture_output=True, text=True)
            return done.returncode, done.stderr
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.main(argv)
        return code, said.getvalue()

    def ok(self, ratings, *argv, pairs=None, apart=False) -> tuple[pa.Table, pa.Table]:
        code, said = self.recommend(ratings, *argv, pairs=pairs, apart=apart)
        self.assertEqual((code, said), (0, ""))
        return pq.read_table(self.out), pq.read_table(self.predictions)

    def refused(self, ratings, *argv, pairs=None) -> str:
        code, said = self.recommend(ratings, *argv, pairs=pairs)
        self.assertEqual(code, 2, said)
        self.assertFalse(self.out.exists() or self.predictions.exists())
        return said

    def test_every_algorithm_beats_the_mean_rating_on_ratings_held_back(self):
        held = RATINGS[::5]
        known = [r for n, r in enumerate(RATINGS) if n % 5]
        truth = [r[2] for r in held]
        naive = rmse([sum(r[2] for r in known) / len(known)] * len(held), truth)
        for algorithm in script.ALGORITHMS:
            _, got = self.ok(table(known), "--algorithm", algorithm, pairs=table(held))
            self.assertEqual(got.column_names, ["person", "place", "score", "predicted_rating"])
            self.assertEqual(got.drop_columns(["predicted_rating"]), table(held))
            self.assertLess(rmse(got.column("predicted_rating").to_pylist(), truth), naive, algorithm)

    def test_two_runs_are_byte_identical_whatever_order_the_rows_are_in(self):
        for algorithm in script.ALGORITHMS:
            self.ok(table(RATINGS), "--algorithm", algorithm, apart=True)
            first = self.out.read_bytes(), self.predictions.read_bytes()
            self.ok(table(RATINGS[::-1]), "--algorithm", algorithm, apart=True)
            self.assertEqual(first, (self.out.read_bytes(), self.predictions.read_bytes()), algorithm)
        svd = self.ok(table(RATINGS))[0]
        self.assertNotEqual(svd, self.ok(table(RATINGS), "--seed", "7")[0], "the seed is used")
        self.assertEqual(sorted(p.name for p in self.dir.iterdir()),
                         ["predictions.parquet", "ratings.parquet", "top.parquet"])

    def test_the_top_items_are_the_unrated_ones_the_model_rates_highest(self):
        rated = {(u, i) for u, i, _ in RATINGS}
        people = sorted({r[0] for r in RATINGS})
        places = {r[1] for r in RATINGS}
        for algorithm in script.ALGORITHMS:
            top, every = self.ok(table(RATINGS), "--algorithm", algorithm, "--top-n", "3")
            self.assertEqual(top.column_names, ["person", "place", "rank", "predicted_rating"])
            self.assertEqual(top.schema.field("place").type, pa.int32())
            self.assertEqual(top.column("person").to_pylist(), [p for p in people for _ in range(3)])
            self.assertEqual(top.column("rank").to_pylist(), [1, 2, 3] * len(people))
            guesses = {(r["person"], r["place"]): r["predicted_rating"] for r in every.to_pylist()}
            self.assertEqual(guesses.keys(), {(u, i) for u in people for i in places} - rated)
            self.assertTrue(all(0 <= g <= 2 for g in guesses.values()))
            best: dict = {}
            for (u, _), g in guesses.items():
                best.setdefault(u, []).append(g)
            got: dict = {}
            for r in top.to_pylist():
                self.assertEqual(r["predicted_rating"], guesses[r["person"], r["place"]])
                got.setdefault(r["person"], []).append(r["predicted_rating"])
            self.assertEqual(got, {u: sorted(g, reverse=True)[:3] for u, g in best.items()})

    def test_a_users_scores_are_surprises_own_predictions(self):
        for algorithm in script.ALGORITHMS:
            model = script.Model(algorithm, RATINGS, None, None, 1)
            for user in (0, 50):
                for at, score in enumerate(model.scores(user)):
                    self.assertAlmostEqual(
                        score, model.predict(model.users[user], model.items[at]), places=9)

    def test_a_user_who_rated_everything_gets_no_rows_and_an_unknown_pair_a_guess(self):
        small = [("a", 1, 5), ("a", 2, 3), ("b", 1, 4)]
        top, got = self.ok(table(small), pairs=table([("zed", 9, 0)]))
        self.assertEqual([(r["person"], r["place"]) for r in top.to_pylist()], [("b", 2)])
        self.assertAlmostEqual(got.column("predicted_rating")[0].as_py(), 4.0)

    def test_refusals_after_reading_the_tables(self):
        self.assertIn("more than one rating of item 1",
                      self.refused(table([("a", 1, 5), ("a", 1, 4)])))
        self.assertIn("have a NULL 'score'", self.refused(table([("a", 1, 5), ("b", 1, None)])))
        self.assertIn("negative rating",
                      self.refused(table([("a", 1, -5), ("b", 2, 4)]), "--algorithm", "nmf"))
        self.assertIn("no rows", self.refused(table([])))
        self.assertIn("in the pairs table", self.refused(
            table([("a", 1, 5)]), pairs=pa.table({"person": ["a"], "place": ["1"]})))
        self.assertIn("pairs table have a NULL 'person'",
                      self.refused(table([("a", 1, 5)]), pairs=table([(None, 1, 0)])))
        # Ratings this large make training diverge. Everybody has rated everything, so
        # only the pairs' own predictions show it.
        huge = table([(u, i, 10**6 * (n + i)) for n, u in enumerate("abc") for i in (1, 2, 3)])
        self.assertIn("not numbers", self.refused(huge, pairs=huge))
        for algorithm in script.ALGORITHMS:  # one rating is the least there can be
            code, said = self.recommend(table([("a", 1, 0)]), "--algorithm", algorithm)
            self.assertIn(code, (0, 2), said)


if __name__ == "__main__":
    unittest.main()
