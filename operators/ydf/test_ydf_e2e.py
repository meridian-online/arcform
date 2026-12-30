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

    def test_random_search_tuning_matches_ydf_and_repeats_with_one_seed(self):
        import json
        import ydf

        ydf.verbose(0)
        space = '{"max_depth": [3, 5], "shrinkage": [0.05, 0.1]}'
        outs, logs = [], []
        for n in range(2):
            out = self.dir / f"tuned_{n}.parquet"
            log = self.dir / f"tune_log_{n}.parquet"
            self.ok(
                "--train", str(self.train), "--label", "kind",
                "--feature", "size", "--feature", "colour",
                "--num-trees", "15", "--seed", "77",
                "--tune-json", space, "--tune-trials", "4",
                "--tune-log", str(log), "--out", str(out),
            )
            outs.append(out)
            logs.append(log)
        self.assertEqual(outs[0].read_bytes(), outs[1].read_bytes())
        self.assertEqual(logs[0].read_bytes(), logs[1].read_bytes())

        # Direct YDF reference run on the exact same data and seed.
        ref_tuner = ydf.RandomSearchTuner(num_trials=4, parallel_trials=1)
        ref_tuner.choice("max_depth", [3, 5])
        ref_tuner.choice("shrinkage", [0.05, 0.1])
        ref_model = ydf.GradientBoostedTreesLearner(
            label="kind", task=ydf.Task.CLASSIFICATION, features=["size", "colour"],
            num_trees=15, random_seed=77, num_threads=1, tuner=ref_tuner,
        ).train(homes().select(["size", "colour", "kind"]), verbose=0)
        ref_logs = ref_model.hyperparameter_optimizer_logs()

        log_tbl = pq.read_table(logs[0])
        self.assertEqual(
            log_tbl.column_names,
            ["trial", "score", "is_best", "params_json", "max_depth", "shrinkage"],
        )
        self.assertEqual(log_tbl.num_rows, len(ref_logs.trials))
        self.assertEqual(log_tbl.column("score").to_pylist(), [float(t.score) for t in ref_logs.trials])
        self.assertEqual(sum(log_tbl.column("is_best").to_pylist()), 1)
        for i, t in enumerate(ref_logs.trials):
            self.assertEqual(json.loads(log_tbl.column("params_json")[i].as_py()), t.params)

    def test_tuning_a_boolean_hyperparameter_writes_boolean_tune_log(self):
        import json

        out = self.dir / "bool_tuned.parquet"
        log = self.dir / "bool_tune_log.parquet"
        self.ok(
            "--train", str(self.train), "--label", "kind",
            "--feature", "size", "--feature", "colour",
            "--num-trees", "10", "--seed", "77",
            "--tune-json", '{"use_hessian_gain": [true, false]}',
            "--tune-trials", "2", "--tune-log", str(log), "--out", str(out),
        )
        log_tbl = pq.read_table(log)
        self.assertEqual(log_tbl.schema.field("use_hessian_gain").type, pa.bool_())
        vals = log_tbl.column("use_hessian_gain").to_pylist()
        self.assertEqual(set(vals), {True, False})
        for i, v in enumerate(vals):
            self.assertIs(json.loads(log_tbl.column("params_json")[i].as_py())["use_hessian_gain"], v)

    def test_mixed_int_float_tune_space_and_cv_tune_metric_match_ydf(self):
        import ydf

        ydf.verbose(0)
        # Mixed [0.5, 1] promotes to floats and matches a direct YDF run with [0.5, 1.0].
        out_mix = self.dir / "mix_tuned.parquet"
        log_mix = self.dir / "mix_tune_log.parquet"
        self.ok(
            "--train", str(self.train), "--label", "price", "--task", "regression",
            "--feature", "size", "--feature", "colour",
            "--num-trees", "10", "--seed", "77",
            "--tune-json", '{"subsample": [0.5, 1]}', "--tune-trials", "2",
            "--tune-log", str(log_mix), "--out", str(out_mix),
        )
        ref_tuner = ydf.RandomSearchTuner(num_trials=2, parallel_trials=1)
        ref_tuner.choice("subsample", [0.5, 1.0])
        ref_model = ydf.GradientBoostedTreesLearner(
            label="price", task=ydf.Task.REGRESSION, features=["size", "colour"],
            num_trees=10, random_seed=77, num_threads=1, tuner=ref_tuner,
        ).train(homes().select(["size", "colour", "price"]), verbose=0)
        self.assertEqual(
            pq.read_table(log_mix).column("score").to_pylist(),
            [float(t.score) for t in ref_model.hyperparameter_optimizer_logs().trials],
        )

        # Cross-validated tuning with explicit tune_metric matches YDF directly.
        out_cv = self.dir / "cv_tuned.parquet"
        log_cv = self.dir / "cv_tune_log.parquet"
        self.ok(
            "--train", str(self.train), "--label", "kind",
            "--feature", "size", "--feature", "colour",
            "--num-trees", "10", "--seed", "13",
            "--tune-json", '{"max_depth": [3, 5]}', "--tune-trials", "2",
            "--tune-folds", "3", "--tune-metric", "accuracy",
            "--tune-log", str(log_cv), "--out", str(out_cv),
        )
        ref_cv_tuner = ydf.RandomSearchTuner(
            num_trials=2, parallel_trials=1,
            cross_validation=True, cross_validation_num_folds=3, optimize_metric="accuracy",
        )
        ref_cv_tuner.choice("max_depth", [3, 5])
        ref_cv = ydf.GradientBoostedTreesLearner(
            label="kind", task=ydf.Task.CLASSIFICATION, features=["size", "colour"],
            num_trees=10, random_seed=13, num_threads=1, tuner=ref_cv_tuner,
        ).train(homes().select(["size", "colour", "kind"]), verbose=0)
        self.assertEqual(
            pq.read_table(log_cv).column("score").to_pylist(),
            [float(t.score) for t in ref_cv.hyperparameter_optimizer_logs().trials],
        )

        # Binary-only tune_metric (auc) is refused before training on a 3-class label.
        mc_path = self.dir / "mc.parquet"
        pq.write_table(
            homes().append_column(
                "tier",
                pa.array(["low" if s < 33 else ("mid" if s < 66 else "high") for s in homes().column("size").to_pylist()], pa.string()),
            ),
            mc_path,
        )
        done = run(
            "--train", str(mc_path), "--label", "tier",
            "--feature", "size", "--feature", "colour",
            "--tune-json", '{"max_depth": [3, 5]}', "--tune-metric", "auc",
            "--out", str(self.dir / "mc_out.parquet"),
        )
        self.assertEqual(done.returncode, 2)
        self.assertIn("requires binary classification", done.stderr)

    def test_backward_selection_metrics_ratio_and_cart_match_ydf(self):
        import ydf

        ydf.verbose(0)
        base = homes(150)
        enriched = base.append_column(
            "noise1", pa.array([(i * 17) % 11 for i in range(150)], pa.float64())
        ).append_column(
            "noise2", pa.array([(i * 29) % 13 for i in range(150)], pa.float64())
        )
        train_path = self.dir / "fs_opts_train.parquet"
        pq.write_table(enriched, train_path)
        feats = ["size", "colour", "noise1", "noise2"]

        for metric, maximize in (("accuracy", True), ("loss", False)):
            out = self.dir / f"fs_{metric}.parquet"
            flog = self.dir / f"fs_log_{metric}.parquet"
            self.ok(
                "--train", str(train_path), "--label", "kind",
                "--learner", "random_forest", "--num-trees", "15", "--seed", "23",
                "--feature", "size", "--feature", "colour",
                "--feature", "noise1", "--feature", "noise2",
                "--select-features", "backward",
                "--select-metric", metric, "--select-removal-ratio", "0.25",
                "--feature-selection-log", str(flog), "--out", str(out),
            )
            ref = ydf.RandomForestLearner(
                label="kind", task=ydf.Task.CLASSIFICATION, features=feats,
                num_trees=15, random_seed=23, num_threads=1,
                compute_oob_variable_importances=True,
                feature_selector=ydf.BackwardSelectionFeatureSelector(
                    objective_metric=metric, maximize_objective=maximize, removal_ratio=0.25
                ),
            ).train(enriched.select(feats + ["kind"]), verbose=0)
            self.assertEqual(
                pq.read_table(flog).column("score").to_pylist(),
                [float(it.score) for it in ref.feature_selection_logs().iterations],
            )

        # CART backward selection uses structural variable importance and matches YDF.
        cart_out = self.dir / "fs_cart.parquet"
        cart_log = self.dir / "fs_cart_log.parquet"
        self.ok(
            "--train", str(train_path), "--label", "kind",
            "--learner", "cart", "--seed", "23",
            "--feature", "size", "--feature", "colour",
            "--feature", "noise1", "--feature", "noise2",
            "--select-features", "backward", "--select-removal-count", "1",
            "--feature-selection-log", str(cart_log), "--out", str(cart_out),
        )
        ref_cart = ydf.CartLearner(
            label="kind", task=ydf.Task.CLASSIFICATION, features=feats,
            random_seed=23, num_threads=1,
            feature_selector=ydf.BackwardSelectionFeatureSelector(
                removal_count=1, allow_structural_variable_importance=True
            ),
        ).train(enriched.select(feats + ["kind"]), verbose=0)
        self.assertEqual(
            pq.read_table(cart_log).column("score").to_pylist(),
            [float(it.score) for it in ref_cart.feature_selection_logs().iterations],
        )

    def test_optional_float_int_tune_list_and_fixed_list_features_work(self):
        import ydf

        ydf.verbose(0)
        # Whole-number candidate list for an Optional[float] parameter (`min_sum_hessian_in_leaf`)
        # coerces to float and matches a direct YDF run with `[1.0, 10.0]`.
        out_h = self.dir / "hess_tuned.parquet"
        log_h = self.dir / "hess_tune_log.parquet"
        self.ok(
            "--train", str(self.train), "--label", "price", "--task", "regression",
            "--feature", "size", "--feature", "colour",
            "--num-trees", "10", "--seed", "77",
            "--tune-json", '{"min_sum_hessian_in_leaf": [1, 10], "use_hessian_gain": [true]}',
            "--tune-trials", "2",
            "--tune-log", str(log_h), "--out", str(out_h),
        )
        ref_tuner = ydf.RandomSearchTuner(num_trials=2, parallel_trials=1)
        ref_tuner.choice("min_sum_hessian_in_leaf", [1.0, 10.0])
        ref_tuner.choice("use_hessian_gain", [True])
        ref_model = ydf.GradientBoostedTreesLearner(
            label="price", task=ydf.Task.REGRESSION, features=["size", "colour"],
            num_trees=10, random_seed=77, num_threads=1, tuner=ref_tuner,
        ).train(homes().select(["size", "colour", "price"]), verbose=0)
        self.assertEqual(
            pq.read_table(log_h).column("score").to_pylist(),
            [float(t.score) for t in ref_model.hyperparameter_optimizer_logs().trials],
        )

        # Fixed-length list column (as embeddings write) trains, scores, and writes OOF cleanly.
        n = 60
        vecs = [[float(i % 10), float((i * 3) % 10)] for i in range(n)]
        kinds = ["big" if v[0] >= 5 else "small" for v in vecs]
        emb_tbl = pa.table({"emb": pa.array(vecs, pa.list_(pa.float32(), 2)), "kind": kinds})
        emb_path = self.dir / "emb.parquet"
        pq.write_table(emb_tbl, emb_path)
        emb_out = self.dir / "emb_out.parquet"
        emb_oof = self.dir / "emb_oof.parquet"
        self.ok(
            "--train", str(emb_path), "--label", "kind", "--feature", "emb",
            "--num-trees", "10", "--seed", "5",
            "--out", str(emb_out), "--out-of-fold", str(emb_oof), "--folds", "3",
        )
        self.assertEqual(pq.read_table(emb_out).num_rows, n)
        self.assertEqual(pq.read_table(emb_oof).num_rows, n)

    def test_backward_feature_selection_matches_ydf_and_repeats(self):
        import ydf

        ydf.verbose(0)
        # Add two noise columns alongside the true signal `size`.
        base = homes(150)
        noise1 = [(i * 17) % 11 for i in range(150)]
        noise2 = [(i * 29) % 13 for i in range(150)]
        enriched = base.append_column("noise1", pa.array(noise1, pa.float64())).append_column(
            "noise2", pa.array(noise2, pa.float64())
        )
        train_path = self.dir / "fs_train.parquet"
        pq.write_table(enriched, train_path)

        outs, fs_logs = [], []
        for n in range(2):
            out = self.dir / f"fs_out_{n}.parquet"
            flog = self.dir / f"fs_log_{n}.parquet"
            self.ok(
                "--train", str(train_path), "--label", "kind",
                "--learner", "random_forest", "--num-trees", "20", "--seed", "19",
                "--feature", "size", "--feature", "colour",
                "--feature", "noise1", "--feature", "noise2",
                "--select-features", "backward", "--select-removal-count", "1",
                "--feature-selection-log", str(flog), "--out", str(out),
            )
            outs.append(out)
            fs_logs.append(flog)
        self.assertEqual(outs[0].read_bytes(), outs[1].read_bytes())
        self.assertEqual(fs_logs[0].read_bytes(), fs_logs[1].read_bytes())

        ref_model = ydf.RandomForestLearner(
            label="kind", task=ydf.Task.CLASSIFICATION,
            features=["size", "colour", "noise1", "noise2"],
            num_trees=20, random_seed=19, num_threads=1,
            compute_oob_variable_importances=True,
            feature_selector=ydf.BackwardSelectionFeatureSelector(removal_count=1),
        ).train(enriched.select(["size", "colour", "noise1", "noise2", "kind"]), verbose=0)
        ref_fsl = ref_model.feature_selection_logs()

        flog_tbl = pq.read_table(fs_logs[0])
        self.assertEqual(
            flog_tbl.column_names,
            ["round", "num_features", "features", "score", "is_best", "metrics_json"],
        )
        self.assertEqual(flog_tbl.num_rows, len(ref_fsl.iterations))
        self.assertEqual(
            flog_tbl.column("features").to_pylist(),
            [list(it.features) for it in ref_fsl.iterations],
        )
        self.assertEqual(
            flog_tbl.column("score").to_pylist(),
            [float(it.score) for it in ref_fsl.iterations],
        )
        best_rows = [i for i, b in enumerate(flog_tbl.column("is_best").to_pylist()) if b]
        self.assertEqual(best_rows, [ref_fsl.best_iteration_idx])

    def test_out_of_fold_predictions_are_held_out_deterministic_and_stackable(self):
        oofs = []
        for n in range(2):
            out = self.dir / f"oof_main_{n}.parquet"
            oof = self.dir / f"oof_{n}.parquet"
            self.ok(
                "--train", str(self.train), "--label", "kind",
                "--feature", "size", "--feature", "colour",
                "--num-trees", "15", "--seed", "31",
                "--out", str(out), "--out-of-fold", str(oof), "--folds", "4",
            )
            oofs.append(oof)
        self.assertEqual(oofs[0].read_bytes(), oofs[1].read_bytes())
        oof_tbl = pq.read_table(oofs[0])
        self.assertEqual(
            oof_tbl.column_names,
            ["id", "size", "colour", "kind", "price", "fold", "prediction", "prediction_probability"],
        )
        self.assertEqual(oof_tbl.column("id").to_pylist(), list(range(120)))
        self.assertEqual(sorted(set(oof_tbl.column("fold").to_pylist())), [1, 2, 3, 4])
        # Stack a second ydf model directly on the out-of-fold predictions.
        stacked = self.dir / "stacked.parquet"
        self.ok(
            "--train", str(oofs[0]), "--label", "kind",
            "--feature", "prediction", "--feature", "prediction_probability",
            "--prediction-column", "meta_prediction",
            "--num-trees", "10", "--out", str(stacked),
        )
        self.assertEqual(pq.read_table(stacked).num_rows, 120)

        # Regression OOF also repeats byte-for-byte.
        reg_oofs = []
        for n in range(2):
            out = self.dir / f"reg_main_{n}.parquet"
            oof = self.dir / f"reg_oof_{n}.parquet"
            self.ok(
                "--train", str(self.train), "--label", "price", "--task", "regression",
                "--feature", "size", "--feature", "colour",
                "--num-trees", "15", "--seed", "31",
                "--out", str(out), "--out-of-fold", str(oof), "--folds", "3",
            )
            reg_oofs.append(oof)
        self.assertEqual(reg_oofs[0].read_bytes(), reg_oofs[1].read_bytes())
        reg_tbl = pq.read_table(reg_oofs[0])
        self.assertEqual(reg_tbl.column_names, ["id", "size", "colour", "kind", "price", "fold", "prediction"])

        # A boolean feature with a single NULL puts every NULL in one fold; every fold
        # must still keep the full table's CATEGORICAL semantic and score cleanly.
        n = 60
        flags = [None] + [i % 2 == 0 for i in range(n - 1)]
        bool_tbl = pa.table({
            "x": pa.array([float(i) for i in range(n)], pa.float64()),
            "flag": pa.array(flags, pa.bool_()),
            "kind": pa.array(["a" if i % 2 == 0 else "b" for i in range(n)], pa.string()),
        })
        bool_path = self.dir / "bool_null.parquet"
        pq.write_table(bool_tbl, bool_path)
        bool_out = self.dir / "bool_out.parquet"
        bool_oof = self.dir / "bool_oof.parquet"
        self.ok(
            "--train", str(bool_path), "--label", "kind",
            "--feature", "x", "--feature", "flag",
            "--num-trees", "10", "--seed", "17",
            "--out", str(bool_out), "--out-of-fold", str(bool_oof), "--folds", "3",
        )
        bool_oof_tbl = pq.read_table(bool_oof)
        self.assertEqual(bool_oof_tbl.num_rows, n)
        self.assertEqual(bool_oof_tbl.column("prediction").null_count, 0)
        self.assertTrue(pa.types.is_boolean(bool_oof_tbl.schema.field("flag").type))
        self.assertTrue(pa.types.is_boolean(pq.read_table(bool_out).schema.field("flag").type))

        # Same single-NULL boolean table with backward feature selection and out-of-fold,
        # plus saved model scored directly on raw boolean rows.
        bool_fs_out = self.dir / "bool_fs_out.parquet"
        bool_fs_oof = self.dir / "bool_fs_oof.parquet"
        bool_model = self.dir / "bool_model"
        self.ok(
            "--train", str(bool_path), "--label", "kind",
            "--learner", "random_forest",
            "--feature", "x", "--feature", "flag",
            "--select-features", "backward", "--select-removal-count", "1",
            "--num-trees", "10", "--seed", "17",
            "--out", str(bool_fs_out), "--out-of-fold", str(bool_fs_oof), "--folds", "3",
            "--model", str(bool_model),
        )
        bool_fs_oof_tbl = pq.read_table(bool_fs_oof)
        self.assertEqual(bool_fs_oof_tbl.num_rows, n)
        self.assertEqual(bool_fs_oof_tbl.column("prediction").null_count, 0)
        self.assertTrue(pa.types.is_boolean(bool_fs_oof_tbl.schema.field("flag").type))
        import ydf
        loaded = ydf.load_model(str(bool_model))
        self.assertEqual(len(loaded.predict(bool_tbl.select(["x", "flag"])).tolist()), n)

        # Training on non-null booleans keeps BOOLEAN semantics independent of --score,
        # and refuses cleanly (exit 2) when --score introduces NULLs into that column.
        nonnull_train = pa.table({
            "x": pa.array([float(i) for i in range(n)], pa.float64()),
            "flag": pa.array([i % 2 == 0 for i in range(n)], pa.bool_()),
            "kind": pa.array(["a" if i % 2 == 0 else "b" for i in range(n)], pa.string()),
        })
        null_score = pa.table({
            "x": pa.array([1.0, 2.0, 3.0], pa.float64()),
            "flag": pa.array([True, None, False], pa.bool_()),
        })
        nonnull_score = pa.table({
            "x": pa.array([1.0, 2.0, 3.0], pa.float64()),
            "flag": pa.array([True, False, True], pa.bool_()),
        })
        nn_train_path = self.dir / "bool_nonnull_train.parquet"
        null_score_path = self.dir / "bool_null_score.parquet"
        nn_score_path = self.dir / "bool_nonnull_score.parquet"
        nn_out_path = self.dir / "bool_nonnull_out.parquet"
        pq.write_table(nonnull_train, nn_train_path)
        pq.write_table(null_score, null_score_path)
        pq.write_table(nonnull_score, nn_score_path)

        bad_tune_log = self.dir / "bool_null_tune_log.parquet"
        bad = run(
            "--train", str(nn_train_path), "--score", str(null_score_path),
            "--label", "kind", "--feature", "x", "--feature", "flag",
            "--tune-json", '{"not_a_real_param": [1, 2]}', "--tune-trials", "2",
            "--tune-log", str(bad_tune_log),
            "--num-trees", "10", "--seed", "17", "--out", str(nn_out_path),
        )
        self.assertEqual(bad.returncode, 2)
        self.assertIn("BOOLEAN", bad.stderr)
        self.assertIn("NULL", bad.stderr)
        self.assertFalse(nn_out_path.exists())
        self.assertFalse(bad_tune_log.exists())

        # OOF bytes and BOOLEAN semantic stay identical whether --score is set or not.
        oof_a, oof_b = self.dir / "nn_oof_a.parquet", self.dir / "nn_oof_b.parquet"
        nn_model = self.dir / "nn_model"
        self.ok(
            "--train", str(nn_train_path), "--label", "kind",
            "--feature", "x", "--feature", "flag",
            "--num-trees", "10", "--seed", "17",
            "--out", str(self.dir / "nn_out_a.parquet"), "--out-of-fold", str(oof_a),
            "--folds", "3", "--model", str(nn_model),
        )
        self.ok(
            "--train", str(nn_train_path), "--score", str(nn_score_path), "--label", "kind",
            "--feature", "x", "--feature", "flag",
            "--num-trees", "10", "--seed", "17",
            "--out", str(self.dir / "nn_out_b.parquet"), "--out-of-fold", str(oof_b),
            "--folds", "3",
        )
        self.assertEqual(oof_a.read_bytes(), oof_b.read_bytes())
        nn_loaded = ydf.load_model(str(nn_model))
        flag_feat = next(f for f in nn_loaded.input_features() if f.name == "flag")
        self.assertEqual(flag_feat.semantic.name, "BOOLEAN")

    def test_tune_metrics_without_tune_folds_match_ydf(self):
        import ydf

        ydf.verbose(0)
        n = 80
        bin_tbl = pa.table({
            "x": pa.array([float(i) for i in range(n)], pa.float64()),
            "kind": pa.array(["a" if i % 2 == 0 else "b" for i in range(n)], pa.string()),
        })
        bin_path = self.dir / "bin_metrics.parquet"
        pq.write_table(bin_tbl, bin_path)

        for metric in ("auc", "pr-auc"):
            with self.subTest(task="classification", metric=metric):
                out = self.dir / f"tune_{metric}.parquet"
                tlog = self.dir / f"tune_{metric}_log.parquet"
                self.ok(
                    "--train", str(bin_path), "--label", "kind", "--task", "classification",
                    "--feature", "x", "--num-trees", "8", "--seed", "9",
                    "--tune-json", '{"max_depth": [3, 5]}', "--tune-trials", "2",
                    "--tune-metric", metric, "--tune-log", str(tlog), "--out", str(out),
                )
                ref_tuner = ydf.RandomSearchTuner(
                    num_trials=2, parallel_trials=1, optimize_metric=metric
                )
                ref_tuner.choice("max_depth", [3, 5])
                ref_model = ydf.GradientBoostedTreesLearner(
                    label="kind", task=ydf.Task.CLASSIFICATION, features=["x"],
                    num_trees=8, random_seed=9, num_threads=1, tuner=ref_tuner,
                ).train(bin_tbl, verbose=0)
                self.assertEqual(
                    pq.read_table(tlog).column("score").to_pylist(),
                    [float(t.score) for t in ref_model.hyperparameter_optimizer_logs().trials],
                )

        reg_tbl = homes(80).select(["size", "colour", "price"])
        reg_path = self.dir / "reg_metrics.parquet"
        pq.write_table(reg_tbl, reg_path)
        for metric in ("rmse", "mae", "mse"):
            with self.subTest(task="regression", metric=metric):
                out = self.dir / f"tune_{metric}.parquet"
                tlog = self.dir / f"tune_{metric}_log.parquet"
                self.ok(
                    "--train", str(reg_path), "--label", "price", "--task", "regression",
                    "--feature", "size", "--feature", "colour", "--num-trees", "8", "--seed", "9",
                    "--tune-json", '{"max_depth": [3, 5]}', "--tune-trials", "2",
                    "--tune-metric", metric, "--tune-log", str(tlog), "--out", str(out),
                )
                ref_tuner = ydf.RandomSearchTuner(
                    num_trials=2, parallel_trials=1, optimize_metric=metric
                )
                ref_tuner.choice("max_depth", [3, 5])
                ref_model = ydf.GradientBoostedTreesLearner(
                    label="price", task=ydf.Task.REGRESSION, features=["size", "colour"],
                    num_trees=8, random_seed=9, num_threads=1, tuner=ref_tuner,
                ).train(reg_tbl, verbose=0)
                self.assertEqual(
                    pq.read_table(tlog).column("score").to_pylist(),
                    [float(t.score) for t in ref_model.hyperparameter_optimizer_logs().trials],
                )


if __name__ == "__main__":
    unittest.main()
