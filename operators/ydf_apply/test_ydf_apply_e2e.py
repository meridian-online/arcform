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

    def test_a_saved_model_with_fixed_length_list_features_scores_matching_ydf(self):
        n = 60
        vecs = [[float(i % 10), float((i * 3) % 10)] for i in range(n)]
        x1 = [float(i) / 10.0 for i in range(n)]
        kinds = ["big" if v[0] >= 5 else "small" for v in vecs]
        emb_tbl = pa.table({
            "emb": pa.array(vecs, pa.list_(pa.float32(), 2)),
            "x1": x1,
            "kind": kinds,
        })
        emb_path = self.dir / "emb.parquet"
        pq.write_table(emb_tbl, emb_path)
        for tag, extra in (
            ("plain", ["--learner", "gradient_boosted_trees"]),
            ("selected", ["--learner", "random_forest", "--select-features", "backward", "--select-removal-count", "1"]),
        ):
            with self.subTest(tag=tag):
                model = self.dir / f"emb_{tag}_model"
                trained = self.dir / f"emb_{tag}_train.parquet"
                scored = self.dir / f"emb_{tag}_apply.parquet"
                done = run(
                    TRAIN, "--train", emb_path, "--label", "kind",
                    "--feature", "emb", "--feature", "x1", "--num-trees", "10", "--seed", "7",
                    *extra, "--out", trained, "--model", model,
                )
                self.assertEqual(done.returncode, 0, done.stderr)
                done = run(APPLY, "--model", model, "--score", emb_path, "--out", scored)
                self.assertEqual(done.returncode, 0, done.stderr)
                a, b = pq.read_table(trained), pq.read_table(scored)
                self.assertEqual(a["prediction"], b["prediction"])
                self.assertEqual(a["prediction_probability"], b["prediction_probability"])

    def test_nullable_boolean_feature_matches_training_semantics(self):
        n = 60
        null_train = pa.table({
            "x": pa.array([float(i) for i in range(n)], pa.float64()),
            "flag": pa.array([None] + [i % 2 == 0 for i in range(n - 1)], pa.bool_()),
            "kind": pa.array(["a" if i % 2 == 0 else "b" for i in range(n)], pa.string()),
        })
        nonnull_train = pa.table({
            "x": pa.array([float(i) for i in range(n)], pa.float64()),
            "flag": pa.array([i % 2 == 0 for i in range(n)], pa.bool_()),
            "kind": pa.array(["a" if i % 2 == 0 else "b" for i in range(n)], pa.string()),
        })
        null_score = pa.table({
            "x": pa.array([1.0, 2.0, 3.0], pa.float64()),
            "flag": pa.array([True, None, False], pa.bool_()),
        })
        null_train_path = self.dir / "null_bool_train.parquet"
        nonnull_train_path = self.dir / "nonnull_bool_train.parquet"
        null_score_path = self.dir / "null_bool_score.parquet"
        pq.write_table(null_train, null_train_path)
        pq.write_table(nonnull_train, nonnull_train_path)
        pq.write_table(null_score, null_score_path)

        # Model trained with NULLs (CATEGORICAL) scores nullable boolean rows cleanly.
        cat_model = self.dir / "cat_bool_model"
        done = run(
            TRAIN, "--train", null_train_path, "--label", "kind",
            "--feature", "x", "--feature", "flag", "--num-trees", "10", "--seed", "7",
            "--out", self.dir / "cat_train_out.parquet", "--model", cat_model,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        cat_scored = self.dir / "cat_scored.parquet"
        done = run(APPLY, "--model", cat_model, "--score", null_score_path, "--out", cat_scored)
        self.assertEqual(done.returncode, 0, done.stderr)
        out_tbl = pq.read_table(cat_scored)
        self.assertEqual(out_tbl.num_rows, 3)
        self.assertTrue(pa.types.is_boolean(out_tbl.schema.field("flag").type))

        # Model trained without NULLs (BOOLEAN) refuses NULLs in --score cleanly (exit 2).
        bool_model = self.dir / "strict_bool_model"
        done = run(
            TRAIN, "--train", nonnull_train_path, "--label", "kind",
            "--feature", "x", "--feature", "flag", "--num-trees", "10", "--seed", "7",
            "--out", self.dir / "bool_train_out.parquet", "--model", bool_model,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        bool_scored = self.dir / "bool_scored.parquet"
        done = run(APPLY, "--model", bool_model, "--score", null_score_path, "--out", bool_scored)
        self.assertEqual(done.returncode, 2)
        self.assertIn("BOOLEAN", done.stderr)
        self.assertIn("NULL", done.stderr)
        self.assertFalse(bool_scored.exists())


if __name__ == "__main__":
    unittest.main()
