"""recommend.py's refusals, with the standard library alone: `python3 operators/recommend/test_recommend.py`."""
from __future__ import annotations

import contextlib
import io
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import recommend as r


class Options(unittest.TestCase):
    def problems(self, **over) -> str:
        given = dict(user="person", item="film", rating="stars", algorithm="svd", factors=None,
                     epochs=None, neighbours=None, seed=1, top_n=10, pairs=None, predictions=None)
        return "\n".join(r.option_problems(**{**given, **over}))

    def test_a_sound_step_has_no_problems(self):
        self.assertEqual(self.problems(), "")
        self.assertEqual(self.problems(factors=5, epochs=5, pairs="p", predictions="q"), "")
        self.assertEqual(self.problems(algorithm="knn", neighbours=5, predictions="q"), "")

    def test_each_refusal(self):
        for over, says in (
            ({"user": ""}, "user is empty"),
            ({"item": "person"}, "more than one of"),
            ({"item": "rank"}, "'rank' has the name"),
            ({"item": "Rank"}, "'Rank' has the name"),
            ({"user": "predicted_rating"}, "'predicted_rating' has the name"),
            ({"algorithm": "knn", "factors": 5}, "factors is set"),
            ({"algorithm": "knn", "epochs": 5}, "epochs is set"),
            ({"neighbours": 5}, "svd uses no neighbours"),
            ({"top_n": 0}, "top_n 0"),
            ({"factors": 0}, "factors 0"),
            ({"seed": 2**32}, "seed 4294967296"),
            ({"seed": -1}, "seed -1"),
            ({"pairs": "p"}, "pairs is set without predictions"),
        ):
            self.assertIn(says, self.problems(**over), over)

    def test_main_exits_2_before_any_package_loads(self):
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = r.main(["--ratings", "absent", "--user", "u", "--item", "i", "--rating", "r",
                           "--top-n", "0", "--out", "o"])
        self.assertEqual(code, 2)
        self.assertEqual(said.getvalue(), "recommend: top_n 0 must be at least 1\n")


class Tables(unittest.TestCase):
    GOOD = {"u": "string", "i": "int64", "r": "decimal128(3, 1)"}

    def problems(self, ratings=None, pairs=None) -> str:
        return "\n".join(r.table_problems(ratings or self.GOOD, pairs, "u", "i", "r"))

    def test_sound_tables_have_no_problems(self):
        self.assertEqual(self.problems(), "")
        self.assertEqual(self.problems(pairs={"i": "int64", "u": "string", "why": "string"}), "")

    def test_each_refusal(self):
        self.assertIn("no user column 'u'", self.problems({"i": "int64", "r": "int64"}))
        self.assertIn("no rating column 'r'", self.problems({"u": "string", "i": "int64"}))
        self.assertIn("'i' is double", self.problems({**self.GOOD, "i": "double"}))
        self.assertIn("must be a number", self.problems({**self.GOOD, "r": "string"}))
        self.assertIn("pairs table has no item column", self.problems(pairs={"u": "string"}))
        self.assertIn("'i' is int64 in the ratings table and int32",
                      self.problems(pairs={"u": "string", "i": "int32"}))
        self.assertIn("already has a column", self.problems(
            pairs={"u": "string", "i": "int64", "predicted_rating": "double"}))
        self.assertIn("already has a column 'Predicted_Rating'", self.problems(
            pairs={"u": "string", "i": "int64", "Predicted_Rating": "double"}))


if __name__ == "__main__":
    unittest.main()
