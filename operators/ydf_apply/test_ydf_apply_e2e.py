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
"""Score with models ydf_forest.py saved: `uv run operators/ydf_apply/test_ydf_apply_e2e.py`.

A saved model must give the answers the step that trained it gave on the same rows.
"""
from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

HERE = Path(__file__).resolve().parent
TRAIN = HERE.parent / "ydf" / "ydf_forest.py"
APPLY = HERE / "ydf_apply.py"


def run(script: Path, *argv) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(script), *map(str, argv)], capture_output=True, text=True)


class EndToEnd(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.train = self.dir / "train.parquet"
        size = [float((i * 37) % 100) for i in range(120)]
        pq.write_table(
            pa.table({
                "size": size,
                "colour": [["red", "green", "blue"][i % 3] for i in range(120)],
                "kind": ["big" if s >= 66 else "mid" if s >= 33 else "small" for s in size],
                "sold": [int(s >= 50) for s in size],
                "price": [s * 10 for s in size],
            }),
            self.train,
        )

    def test_a_saved_model_scores_as_the_step_that_trained_it_did(self):
        for label, task, learner in (
            ("kind", "classification", "random_forest"),
            ("sold", "classification", "gradient_boosted_trees"),
            ("price", "regression", "cart"),
        ):
            with self.subTest(label=label):
                model, trained, scored = (self.dir / f"{label}{s}" for s in ("_model", "_a.parquet", "_b.parquet"))
                done = run(TRAIN, "--train", self.train, "--label", label, "--task", task, "--learner", learner,
                           "--feature", "size", "--feature", "colour", "--out", trained, "--model", model)
                self.assertEqual(done.returncode, 0, done.stderr)
                new = self.dir / "new.parquet"
                pq.write_table(pq.read_table(self.train).select(["colour", "size"]), new)
                done = run(APPLY, "--model", model, "--score", new, "--out", scored)
                self.assertEqual(done.returncode, 0, done.stderr)
                a, b = pq.read_table(trained), pq.read_table(scored)
                self.assertEqual(b.column_names[:3], ["colour", "size", "prediction"])
                if task == "classification":
                    self.assertEqual([str(v) for v in a["prediction"].to_pylist()], b["prediction"].to_pylist())
                    self.assertEqual(a["prediction_probability"], b["prediction_probability"])
                else:
                    self.assertEqual(a["prediction"], b["prediction"])

                pq.write_table(pq.read_table(new).slice(0, 0), new)
                done = run(APPLY, "--model", model, "--score", new, "--out", scored)
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertEqual(pq.read_table(scored).num_rows, 0)

                pq.write_table(pa.table({"size": ["1"], "id": [1]}), new)
                before = scored.read_bytes()
                done = run(APPLY, "--model", model, "--score", new, "--out", scored)
                self.assertEqual(done.returncode, 2)
                self.assertIn("no feature column 'colour'", done.stderr)
                self.assertIn("'size' is string", done.stderr)
                self.assertEqual(scored.read_bytes(), before)


if __name__ == "__main__":
    unittest.main()
