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
"""Run ydf_analyze.py end to end over models saved by ydf@1: `uv run operators/ydf_analyze/test_ydf_analyze_e2e.py`."""
from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
import ydf

SCRIPT = Path(__file__).resolve().parent / "ydf_analyze.py"
YDF_SCRIPT = Path(__file__).resolve().parent.parent / "ydf" / "ydf_forest.py"


def dataset(n: int = 120) -> pa.Table:
    rng = np.random.default_rng(42)
    x1 = rng.normal(size=n)
    x2 = rng.normal(size=n)
    cat = rng.choice(["red", "green", "blue"], size=n)
    kind = np.where(x1 + 0.6 * x2 + (cat == "red") * 0.8 > 0.2, "yes", "no")
    grade = np.where(x1 > 0.5, "high", np.where(x1 < -0.5, "low", "mid"))
    price = 3.0 * x1 - 1.5 * x2 + np.where(cat == "red", 2.0, 0.0)
    return pa.table({"x1": x1, "x2": x2, "cat": cat, "kind": kind, "grade": grade, "price": price})


def run(script: Path, *argv: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, str(script), *argv], capture_output=True, text=True
    )


class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.data_path = self.dir / "data.parquet"
        self.nolabel_path = self.dir / "nolabel.parquet"
        tbl = dataset()
        pq.write_table(tbl, self.data_path)
        pq.write_table(tbl.select(["x1", "x2", "cat"]), self.nolabel_path)

        self.bin_model = self.dir / "bin_model"
        self.mc_model = self.dir / "mc_model"
        self.reg_model = self.dir / "reg_model"
        for label, task, learner, model_dir in [
            ("kind", "classification", "gradient_boosted_trees", self.bin_model),
            ("grade", "classification", "random_forest", self.mc_model),
            ("price", "regression", "gradient_boosted_trees", self.reg_model),
        ]:
            done = run(
                YDF_SCRIPT,
                "--train", str(self.data_path), "--label", label, "--task", task,
                "--learner", learner, "--feature", "x1", "--feature", "x2", "--feature", "cat",
                "--num-trees", "12", "--seed", "11",
                "--out", str(self.dir / f"pred_{label}.parquet"),
                "--model", str(model_dir),
            )
            self.assertEqual(done.returncode, 0, done.stderr)

    def tearDown(self):
        self.tmp.cleanup()

    def ok(self, *argv: str) -> None:
        done = run(SCRIPT, *argv)
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_importance_matches_ydf_and_repeats_with_and_without_data(self):
        ydf.verbose(0)
        ref = ydf.load_model(str(self.bin_model))

        # Without data: model structural importances match model.variable_importances().
        out_m = self.dir / "imp_model.parquet"
        self.ok("--model", str(self.bin_model), "--mode", "importance", "--out", str(out_m))
        tbl_m = pq.read_table(out_m)
        self.assertEqual(tbl_m.column_names, ["source", "metric", "feature", "importance", "rank"])
        self.assertEqual(set(tbl_m.column("source").to_pylist()), {"model"})
        ref_vis = ref.variable_importances()
        for metric, pairs in ref_vis.items():
            sub = [
                (r["feature"], r["importance"])
                for r in tbl_m.to_pylist()
                if r["metric"] == metric
            ]
            expected = sorted([(f, float(v)) for v, f in pairs], key=lambda x: (-x[1], x[0]))
            self.assertEqual(sub, expected)

        # With data: includes permutation importances matching model.analyze(), and repeats identically.
        outs = []
        for n in range(2):
            out = self.dir / f"imp_perm_{n}.parquet"
            self.ok(
                "--model", str(self.bin_model), "--mode", "importance",
                "--data", str(self.data_path), "--permutation-rounds", "2", "--out", str(out),
            )
            outs.append(out)
        self.assertEqual(outs[0].read_bytes(), outs[1].read_bytes())
        tbl_p = pq.read_table(outs[0])
        self.assertEqual(set(tbl_p.column("source").to_pylist()), {"model", "permutation"})

        ref_an = ref.analyze(
            pq.read_table(self.data_path).select(["x1", "x2", "cat", "kind"]),
            partial_dependence_plot=False,
            conditional_expectation_plot=False,
            permutation_variable_importance=True,
            shap_values=False,
            permutation_variable_importance_rounds=2,
            num_threads=1,
            maximum_duration=None,
        ).variable_importances()
        for raw_metric, pairs in ref_an.items():
            if raw_metric.startswith("[In model] "):
                src, metric = "model", raw_metric[len("[In model] "):]
            else:
                src, metric = "permutation", raw_metric
            sub = [
                (r["feature"], r["importance"])
                for r in tbl_p.to_pylist()
                if r["source"] == src and r["metric"] == metric
            ]
            expected = sorted([(f, float(v)) for v, f in pairs], key=lambda x: (-x[1], x[0]))
            self.assertEqual(sub, expected)

    def test_partial_dependence_matches_direct_scoring_without_label_and_repeats(self):
        ydf.verbose(0)
        # Regression on nolabel data
        outs = []
        for n in range(2):
            out = self.dir / f"pdp_reg_{n}.parquet"
            self.ok(
                "--model", str(self.reg_model), "--mode", "partial_dependence",
                "--data", str(self.nolabel_path), "--feature", "x1", "--feature", "cat",
                "--num-bins", "6", "--out", str(out),
            )
            outs.append(out)
        self.assertEqual(outs[0].read_bytes(), outs[1].read_bytes())
        tbl = pq.read_table(outs[0])
        self.assertEqual(
            tbl.column_names,
            ["feature", "grid_index", "value", "numeric_value", "class", "prediction"],
        )
        rows = tbl.to_pylist()
        x1_rows = [r for r in rows if r["feature"] == "x1"]
        cat_rows = [r for r in rows if r["feature"] == "cat"]
        self.assertEqual(len(x1_rows), 6)
        self.assertEqual([r["value"] for r in cat_rows], ["blue", "green", "red"])
        # Prediction increases monotonically with x1 (true slope +3.0).
        self.assertGreater(x1_rows[-1]["prediction"], x1_rows[0]["prediction"])
        # Matches direct model.predict on the same grid points.
        ref = ydf.load_model(str(self.reg_model))
        base = pq.read_table(self.nolabel_path)
        for r in x1_rows:
            mod = base.set_column(0, "x1", pa.array([r["numeric_value"]] * base.num_rows, pa.float64()))
            self.assertAlmostEqual(r["prediction"], float(np.mean(ref.predict(mod))), places=6)

        # Multiclass classification probabilities sum to 1 at every grid point.
        out_mc = self.dir / "pdp_mc.parquet"
        self.ok(
            "--model", str(self.mc_model), "--mode", "partial_dependence",
            "--data", str(self.nolabel_path), "--feature", "x1", "--num-bins", "5",
            "--out", str(out_mc),
        )
        mc_rows = pq.read_table(out_mc).to_pylist()
        for idx in range(5):
            probs = [r["prediction"] for r in mc_rows if r["grid_index"] == idx]
            self.assertEqual(len(probs), 3)
            self.assertAlmostEqual(sum(probs), 1.0, places=5)

        # High-cardinality categorical column with many one-off values (and empty strings,
        # which YDF treats as missing rather than OOD) collapses all out-of-vocabulary
        # values into a single `<OOD>` grid entry scored with a real non-empty OOV token.
        cats = ["common_a"] * 40 + ["common_b"] * 40 + [""] * 5 + [f"rare_{i}" for i in range(35)]
        hc_tbl = pa.table({
            "x1": [float(i) for i in range(120)],
            "tag": cats,
            "kind": ["yes" if c == "common_a" else "no" for c in cats],
        })
        hc_data = self.dir / "hc_data.parquet"
        hc_model = self.dir / "hc_model"
        pq.write_table(hc_tbl, hc_data)
        done = run(
            YDF_SCRIPT,
            "--train", str(hc_data), "--label", "kind",
            "--feature", "x1", "--feature", "tag", "--num-trees", "5", "--seed", "7",
            "--out", str(self.dir / "hc_pred.parquet"), "--model", str(hc_model),
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        out_hc = self.dir / "pdp_hc.parquet"
        self.ok(
            "--model", str(hc_model), "--mode", "partial_dependence",
            "--data", str(hc_data), "--feature", "tag", "--out", str(out_hc),
        )
        hc_rows = pq.read_table(out_hc).to_pylist()
        tag_vals = sorted({r["value"] for r in hc_rows})
        self.assertEqual(tag_vals, ["<OOD>", "common_a", "common_b"])
        hc_ref = ydf.load_model(str(hc_model))
        oov_mod = hc_tbl.select(["x1", "tag"]).set_column(1, "tag", pa.array(["rare_0"] * 120, pa.string()))
        oov_p1 = float(np.mean(hc_ref.predict(oov_mod, num_threads=1)))
        ood_yes = [r["prediction"] for r in hc_rows if r["value"] == "<OOD>" and r["class"] == "yes"][0]
        self.assertAlmostEqual(ood_yes, oov_p1, places=6)

        # Nullable boolean column (which YDF types as categorical 'true'/'false') yields
        # 'false' and 'true' rows with no spurious '<OOD>', matching direct model.predict.
        flags = [None if i % 10 == 0 else (i % 2 == 0) for i in range(120)]
        nb_tbl = pa.table({
            "x1": [float(i) / 10.0 for i in range(120)],
            "flag": pa.array(flags, pa.bool_()),
            "kind": ["yes" if (f is True) else "no" for f in flags],
        })
        nb_data = self.dir / "nb_data.parquet"
        nb_model = self.dir / "nb_model"
        pq.write_table(nb_tbl, nb_data)
        done = run(
            YDF_SCRIPT,
            "--train", str(nb_data), "--label", "kind",
            "--feature", "x1", "--feature", "flag", "--num-trees", "8", "--seed", "7",
            "--out", str(self.dir / "nb_pred.parquet"), "--model", str(nb_model),
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        out_nb = self.dir / "pdp_nb.parquet"
        self.ok(
            "--model", str(nb_model), "--mode", "partial_dependence",
            "--data", str(nb_data), "--feature", "flag", "--out", str(out_nb),
        )
        nb_rows = pq.read_table(out_nb).to_pylist()
        self.assertEqual(sorted({r["value"] for r in nb_rows}), ["false", "true"])
        nb_ref = ydf.load_model(str(nb_model))
        for bval, label in ((False, "false"), (True, "true")):
            mod = nb_tbl.select(["x1", "flag"]).set_column(1, "flag", pa.array([bval] * 120, pa.bool_()))
            expected_yes = float(np.mean(nb_ref.predict(mod, num_threads=1)))
            got_yes = [r["prediction"] for r in nb_rows if r["value"] == label and r["class"] == "yes"][0]
            self.assertAlmostEqual(got_yes, expected_yes, places=6)

    def test_shap_matches_ydf_predict_shap_across_tasks_and_repeats(self):
        ydf.verbose(0)
        base = pq.read_table(self.nolabel_path)
        for name, model_dir in [("bin", self.bin_model), ("mc", self.mc_model), ("reg", self.reg_model)]:
            outs = []
            for n in range(2):
                out = self.dir / f"shap_{name}_{n}.parquet"
                self.ok(
                    "--model", str(model_dir), "--mode", "shap",
                    "--data", str(self.nolabel_path), "--out", str(out),
                )
                outs.append(out)
            self.assertEqual(outs[0].read_bytes(), outs[1].read_bytes())

            ref = ydf.load_model(str(model_dir))
            ref_shaps, ref_init = ref.predict_shap(base, num_threads=1)
            tbl = pq.read_table(outs[0])
            self.assertEqual(
                tbl.column_names,
                ["row_index", "class", "base_value", "shap_x1", "shap_x2", "shap_cat"],
            )
            if ref_init.ndim == 0:
                self.assertEqual(tbl.num_rows, base.num_rows)
                self.assertAlmostEqual(tbl.column("base_value")[0].as_py(), float(ref_init), places=6)
                for feat in ("x1", "x2", "cat"):
                    got = np.array(tbl.column(f"shap_{feat}").to_pylist())
                    self.assertTrue(np.allclose(got, ref_shaps[feat], atol=1e-6))
            else:
                n_cls = ref_init.shape[0]
                self.assertEqual(tbl.num_rows, base.num_rows * n_cls)
                for c in range(n_cls):
                    self.assertAlmostEqual(tbl.column("base_value")[c].as_py(), float(ref_init[c]), places=6)
                    for feat in ("x1", "x2", "cat"):
                        self.assertAlmostEqual(
                            tbl.column(f"shap_{feat}")[c].as_py(), float(ref_shaps[feat][0, c]), places=6
                        )

    def test_structure_extracts_trees_and_readable_text(self):
        outs = []
        for n in range(2):
            out = self.dir / f"struct_{n}.parquet"
            self.ok(
                "--model", str(self.bin_model), "--mode", "structure",
                "--max-trees", "3", "--max-depth", "2", "--out", str(out),
            )
            outs.append(out)
        self.assertEqual(outs[0].read_bytes(), outs[1].read_bytes())
        tbl = pq.read_table(outs[0])
        rows = tbl.to_pylist()
        self.assertEqual(sorted({r["tree"] for r in rows}), [0, 1, 2])
        self.assertTrue(all(r["depth"] <= 2 for r in rows))
        roots = [r for r in rows if r["depth"] == 0]
        self.assertEqual(len(roots), 3)
        self.assertTrue(all(r["tree_text"] and len(r["tree_text"]) > 10 for r in roots))
        non_roots = [r for r in rows if r["depth"] > 0]
        self.assertTrue(all(r["tree_text"] is None for r in non_roots))
        ref = ydf.load_model(str(self.bin_model))
        self.assertEqual(roots[0]["tree_text"], ref.get_tree(0).pretty(ref.data_spec(), max_depth=2))

    def test_fixed_length_list_features_work_for_shap_importance_and_scalar_pdp(self):
        n = 60
        vecs = [[float(i % 10), float((i * 3) % 10)] for i in range(n)]
        x1 = [float(i) / 10.0 for i in range(n)]
        kinds = ["big" if v[0] >= 5 else "small" for v in vecs]
        emb_tbl = pa.table({
            "emb": pa.array(vecs, pa.list_(pa.float32(), 2)),
            "x1": x1,
            "kind": kinds,
        })
        emb_data = self.dir / "emb_data.parquet"
        emb_model = self.dir / "emb_model"
        pq.write_table(emb_tbl, emb_data)
        done = run(
            YDF_SCRIPT,
            "--train", str(emb_data), "--label", "kind",
            "--feature", "emb", "--feature", "x1", "--num-trees", "8", "--seed", "7",
            "--out", str(self.dir / "emb_pred.parquet"), "--model", str(emb_model),
        )
        self.assertEqual(done.returncode, 0, done.stderr)

        shap_out = self.dir / "emb_shap.parquet"
        self.ok("--model", str(emb_model), "--mode", "shap", "--data", str(emb_data), "--out", str(shap_out))
        shap_tbl = pq.read_table(shap_out)
        self.assertEqual(shap_tbl.num_rows, n)
        self.assertIn("shap_emb.0_of_2", shap_tbl.column_names)

        imp_out = self.dir / "emb_imp.parquet"
        self.ok("--model", str(emb_model), "--mode", "importance", "--data", str(emb_data), "--out", str(imp_out))
        self.assertEqual(set(pq.read_table(imp_out).column("source").to_pylist()), {"model", "permutation"})

        # Scalar feature PDP works even when the model also has a list feature; list feature PDP is refused.
        pdp_ok = self.dir / "emb_pdp_x1.parquet"
        self.ok(
            "--model", str(emb_model), "--mode", "partial_dependence",
            "--data", str(emb_data), "--feature", "x1", "--num-bins", "4", "--out", str(pdp_ok),
        )
        self.assertGreater(pq.read_table(pdp_ok).num_rows, 0)

        done_bad = run(
            SCRIPT,
            "--model", str(emb_model), "--mode", "partial_dependence",
            "--data", str(emb_data), "--feature", "emb", "--out", str(self.dir / "emb_pdp_bad.parquet"),
        )
        self.assertEqual(done_bad.returncode, 2)
        self.assertIn("does not support list feature 'emb'", done_bad.stderr)

        # List feature trained with backward feature selection (where data_spec.unstackeds is empty).
        emb_fs_model = self.dir / "emb_fs_model"
        done_fs = run(
            YDF_SCRIPT,
            "--train", str(emb_data), "--label", "kind",
            "--learner", "random_forest", "--feature", "emb", "--feature", "x1",
            "--num-trees", "10", "--seed", "7",
            "--select-features", "backward", "--select-removal-count", "1",
            "--out", str(self.dir / "emb_fs_pred.parquet"), "--model", str(emb_fs_model),
        )
        self.assertEqual(done_fs.returncode, 0, done_fs.stderr)
        fs_shap_out = self.dir / "emb_fs_shap.parquet"
        self.ok("--model", str(emb_fs_model), "--mode", "shap", "--data", str(emb_data), "--out", str(fs_shap_out))
        self.assertEqual(pq.read_table(fs_shap_out).num_rows, 2 * n)
        fs_imp_out = self.dir / "emb_fs_imp.parquet"
        self.ok("--model", str(emb_fs_model), "--mode", "importance", "--data", str(emb_data), "--out", str(fs_imp_out))
        self.assertEqual(set(pq.read_table(fs_imp_out).column("source").to_pylist()), {"model", "permutation"})

    def test_importance_with_data_handles_all_null_training_column(self):
        tbl = dataset().append_column("empty_col", pa.nulls(120, type=pa.float64()))
        null_data = self.dir / "null_col_data.parquet"
        null_model = self.dir / "null_col_model"
        pq.write_table(tbl, null_data)
        done = run(
            YDF_SCRIPT,
            "--train", str(null_data), "--label", "kind",
            "--feature", "x1", "--feature", "x2", "--feature", "empty_col",
            "--num-trees", "8", "--seed", "7",
            "--out", str(self.dir / "null_pred.parquet"), "--model", str(null_model),
        )
        self.assertEqual(done.returncode, 0, done.stderr)

        # Both with `empty_col` present and with `empty_col` omitted from `data`.
        for suffix, data_file in [("with_empty", null_data), ("without_empty", self.data_path)]:
            out = self.dir / f"null_imp_{suffix}.parquet"
            self.ok("--model", str(null_model), "--mode", "importance", "--data", str(data_file), "--out", str(out))
            self.assertEqual(set(pq.read_table(out).column("source").to_pylist()), {"model", "permutation"})


if __name__ == "__main__":
    unittest.main()
