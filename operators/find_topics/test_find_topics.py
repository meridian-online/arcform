# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Cover find_topics.py's decision half with the standard library alone.

Run without `uv` or scikit-learn:
    python3 operators/find_topics/test_find_topics.py
"""
from __future__ import annotations

import contextlib
import io
import math
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import find_topics as ft


class OptionProblems(unittest.TestCase):
    def problems(self, **over) -> list[str]:
        base = dict(
            column="body",
            id_col="doc_id",
            topics=3,
            top_words=10,
            max_features=5000,
            min_df=2,
            max_df=0.95,
            stop_words="english",
            max_iter=20,
            seed=123456,
        )
        base.update(over)
        return ft.option_problems(**base)

    def test_valid_options_pass(self):
        self.assertEqual(self.problems(), [])
        self.assertEqual(self.problems(id_col=None, max_features=None, max_df=1.0, stop_words="none"), [])

    def test_refuses_bad_columns_and_bounds(self):
        cases = [
            (dict(column=""), "column is empty"),
            (dict(id_col=""), "id is empty"),
            (dict(id_col="body"), "both name 'body'"),
            (dict(id_col="topic"), "column written to weights"),
            (dict(id_col="Weight"), "column written to weights"),
            (dict(topics=1), "at least 2"),
            (dict(top_words=0), "at least 1"),
            (dict(max_features=0), "at least 1"),
            (dict(min_df=0), "at least 1"),
            (dict(max_df=0.0), "in (0, 1]"),
            (dict(max_df=1.1), "in (0, 1]"),
            (dict(max_df=math.nan), "in (0, 1]"),
            (dict(stop_words="french"), "must be one of"),
            (dict(max_iter=0), "at least 1"),
            (dict(seed=-1), "between 0"),
            (dict(seed=2**32), "between 0"),
        ]
        for over, expected in cases:
            got = self.problems(**over)
            self.assertTrue(any(expected in msg for msg in got), (over, got))

    def test_main_refuses_invalid_options_before_importing_sklearn(self):
        buf = io.StringIO()
        with contextlib.redirect_stderr(buf):
            code = ft.main([
                "--input", "missing.parquet",
                "--column", "body",
                "--topics", "1",
                "--out", "t.parquet",
                "--weights", "w.parquet",
            ])
        self.assertEqual(code, 2)
        self.assertIn("topics 1 must be at least 2", buf.getvalue())


class RankingHelpers(unittest.TestCase):
    def test_top_terms_normalises_and_breaks_ties_alphabetically(self):
        got = ft.top_terms_for_topic(["zeta", "alpha", "beta"], [2.0, 2.0, 6.0], limit=2)
        self.assertEqual([t for t, _ in got], ["beta", "alpha"])
        self.assertAlmostEqual(got[0][1], 0.6)
        self.assertAlmostEqual(got[1][1], 0.2)

    def test_top_terms_refuses_zero_sum(self):
        with self.assertRaises(ft.Refusal):
            ft.top_terms_for_topic(["a", "b"], [0.0, 0.0], limit=2)

    def test_rank_topics_orders_by_prevalence_then_top_term(self):
        order = ft.rank_topics(
            [1.0, 3.0, 3.0],
            [[("zebra", 0.5)], [("mango", 0.5)], [("apple", 0.5)]],
        )
        self.assertEqual(order, [2, 1, 0])


if __name__ == "__main__":
    unittest.main()
