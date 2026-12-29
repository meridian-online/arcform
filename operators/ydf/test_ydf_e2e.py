# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "ydf==0.17.0",
#   "pyarrow==26.0.1",
#   "absl-py==2.5.1",
#   "numpy==2.6.0",
#   "protobuf==7.37.1",
# ]
# ///
"""Run ydf_forest.py end to end over small Parquet tables: `uv run operators/ydf/test_ydf_e2e.py`."""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

SCRIPT = Path(__file__).resolve().parent / "ydf_forest.py"


def homes(n: int = 120) -> pa.Table:
    """Rows whose class and price follow `size` and `colour`, so any forest learns them."""
    ids, sizes, colours, kinds, prices = [], [], [], [], []
    for i in range(n):
        size = float((i * 37) % 100)
        colour = ["red", "green", "blue"][i % 3]
        ids.append(i)
        sizes.append(size)
        colours.append(colour)
        kinds.append("big" if size >= 50 else "small")
        prices.append(size * 10.0 + (5.0 if colour == "red" else 0.0))
    return pa.table(
        {"id": ids, "size": sizes, "colour": colours, "kind": kinds, "price": prices}
    )


def run(*argv: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *argv], capture_output=True, text=True
    )


class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.train = self.dir / "train.parquet"
        pq.write_table(homes(), self.train)

    def tearDown(self):
        self.tmp.cleanup()

    def ok(self, *argv: str) -> None:
        done = run(*argv)
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_classification_scores_every_row_in_order_and_is_byte_identical(self):
        outs = []
        for n in range(2):
            out = self.dir / f"out{n}.parquet"
            self.ok("--train", str(self.train), "--label", "kind",
                    "--feature", "size", "--feature", "colour", "--num-trees", "20",
                    "--out", str(out))
            outs.append(out)
        self.assertEqual(outs[0].read_bytes(), outs[1].read_bytes())
        table = pq.read_table(outs[0])
        self.assertEqual(
            table.column_names,
            ["id", "size", "colour", "kind", "price", "prediction", "prediction_probability"],
        )
        self.assertEqual(table.column("id").to_pylist(), list(range(120)))
        self.assertEqual(table.schema.field("prediction").type, pa.string())
        right = sum(a == b for a, b in zip(table.column("kind").to_pylist(),
                                           table.column("prediction").to_pylist()))
        self.assertGreaterEqual(right, 110)
        probs = table.column("prediction_probability").to_pylist()
        self.assertTrue(all(0.5 <= p <= 1.0 for p in probs), probs)

    def test_an_integer_label_comes_back_as_an_integer(self):
        t = homes().append_column("big", pa.array([1 if k == "big" else 0 for k in homes().column("kind").to_pylist()], pa.int64()))
        pq.write_table(t, self.train)
        out = self.dir / "out.parquet"
        self.ok("--train", str(self.train), "--label", "big", "--feature", "size",
                "--learner", "random_forest", "--num-trees", "10", "--out", str(out))
        self.assertEqual(pq.read_table(out).schema.field("prediction").type, pa.int64())

    def test_regression_scores_a_second_table_and_saves_the_model(self):
        score = self.dir / "score.parquet"
        pq.write_table(homes(9).drop_columns(["price", "kind"]), score)
        out = self.dir / "build" / "priced.parquet"
        model = self.dir / "build" / "price_model"
        os.makedirs(out.parent)
        self.ok("--train", str(self.train), "--label", "price", "--task", "regression",
                "--feature", "size", "--feature", "colour", "--score", str(score),
                "--prediction-column", "price_guess", "--out", str(out), "--model", str(model))
        table = pq.read_table(out)
        self.assertEqual(table.column_names, ["id", "size", "colour", "price_guess"])
        self.assertEqual(table.schema.field("price_guess").type, pa.float64())
        self.assertTrue((model / "header.pb").is_file())
        # A second run replaces the model it saved, and leaves nothing else beside it.
        self.ok("--train", str(self.train), "--label", "price", "--task", "regression",
                "--learner", "cart", "--out", str(out), "--model", str(model))
        self.assertTrue((model / "header.pb").is_file())
        self.assertEqual(sorted(p.name for p in out.parent.iterdir()), ["price_model", "priced.parquet"])

    def test_refusals_after_reading_the_tables(self):
        out = self.dir / "out.parquet"
        done = run("--train", str(self.train), "--label", "kind", "--feature", "weight",
                   "--out", str(out))
        self.assertEqual(done.returncode, 2)
        self.assertIn("no feature column 'weight'", done.stderr)
        self.assertFalse(out.exists())

        nulls = homes().set_column(3, "kind", pa.array([None] + ["big"] * 119, pa.string()))
        pq.write_table(nulls, self.train)
        done = run("--train", str(self.train), "--label", "kind", "--out", str(out))
        self.assertEqual(done.returncode, 2)
        self.assertIn("1 training rows have a NULL label", done.stderr)

        one = homes().set_column(3, "kind", pa.array(["big"] * 120, pa.string()))
        pq.write_table(one, self.train)
        done = run("--train", str(self.train), "--label", "kind", "--out", str(out))
        self.assertEqual(done.returncode, 2)
        self.assertIn("holds one class", done.stderr)

        done = run("--train", str(self.dir / "absent.parquet"), "--label", "kind", "--out", str(out))
        self.assertEqual(done.returncode, 2)
        self.assertIn("cannot be read as Parquet", done.stderr)


if __name__ == "__main__":
    unittest.main()
