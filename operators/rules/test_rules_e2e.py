# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "wittgenstein==0.3.5",
#   "pysubgroup==2.0.0",
#   "numpy==2.5.5",
#   "pandas==3.1.2",
#   "pyarrow==26.0.1",
#   "scikit-learn==1.7.2",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "python-dateutil==4.0.0",
#   "threadpoolctl==3.8.0",
#   "tzdata==2026.6",
#   "duckdb==2.0.1",
# ]
# ///
"""Run rules.py end to end on the breast cancer table scikit-learn ships, and hold its
rules to what each library finds by itself: `uv run operators/rules/test_rules_e2e.py`."""
from __future__ import annotations

import contextlib
import io
import os
import re
import subprocess
import sys
import tempfile
import unittest
import warnings
from pathlib import Path

import duckdb
import numpy as np
import pandas as pd
import pyarrow as pa
import pyarrow.parquet as pq
import pysubgroup
import wittgenstein
from sklearn.datasets import load_breast_cancer, load_wine

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import rules as script


def tumours() -> pd.DataFrame:
    """569 tumours: thirty measurements, and columns of the other kinds a rule can test."""
    frame = load_breast_cancer(as_frame=True).frame
    frame["kind"] = np.where(frame.pop("target") == 0, "malignant", "benign")
    frame["band"] = np.where(frame["mean radius"] > 15, "it's wide", "thin")
    frame["rough"] = frame["mean texture"] > 20
    frame["hundreds"] = (frame["mean area"] // 100).astype("int64")
    return frame


class EndToEnd(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.input = Path(tmp.name) / "in.parquet"
        self.out = Path(tmp.name) / "out" / "rules.parquet"

    def call(self, table, *argv: str, label="kind", positive="malignant") -> tuple[int, str]:
        if isinstance(table, pd.DataFrame):
            table = pa.Table.from_pandas(table, preserve_index=False)
        pq.write_table(table, self.input)
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.main(["--input", str(self.input), "--label", label, "--positive", positive,
                                "--out", str(self.out), *argv])
        return code, said.getvalue()

    def found(self, table, *argv, **group) -> list[dict]:
        code, said = self.call(table, *argv, **group)
        self.assertEqual((code, said), (0, ""))
        return pq.read_table(self.out).to_pylist()

    def refused(self, table, *argv, **group) -> str:
        code, said = self.call(table, *argv, **group)
        self.assertEqual(code, 2, said)
        self.assertFalse(self.out.exists())
        return said

    def assert_duckdb_agrees(self, rules: list[dict], label="kind", positive="'malignant'"):
        """Each condition, run as SQL, covers the rows its own measures count."""
        source = f"read_parquet('{self.input}')"
        for rule in rules:
            got = duckdb.sql(f"SELECT count(*), count(*) FILTER (WHERE {label} = {positive}) FROM {source} "
                             f"WHERE {rule['condition']}").fetchall()[0]
            self.assertEqual(got, (rule["rows"], rule["positives"]), rule["condition"])

    def test_ripper_finds_wittgensteins_own_rules(self):
        frame = tumours()
        rules = self.found(frame, "--seed", "7")
        model = wittgenstein.RIPPER(random_state=7)
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            model.fit(frame, class_feat="kind", pos_class="malignant")
        binned = model.bin_transformer_.transform(frame)
        covers = [rule.covers(binned) for rule in model.ruleset_.rules]
        self.assertEqual([(r["rows"], r["positives"]) for r in rules],
                         [(len(c), int((c["kind"] == "malignant").sum())) for c in covers])
        self.assertEqual([r["rule"] for r in rules], list(range(1, len(covers) + 1)))
        self.assert_duckdb_agrees(rules)
        self.assertTrue(any("'it''s wide'" in r["condition"] for r in rules), rules)
        # Together they pick out the group: most of it, and little else.
        caught = duckdb.sql(f"SELECT avg((kind = 'malignant')::INT) FROM read_parquet('{self.input}') WHERE "
                            + " OR ".join(f"({r['condition']})" for r in rules)).fetchall()[0][0]
        self.assertGreater(caught, 0.9)

    def test_subgroups_are_pysubgroups_own(self):
        frame = tumours()
        rules = self.found(frame, "--method", "subgroups", "--max-rules", "20", "--max-conditions", "2")
        features = frame.drop(columns="kind").astype({"hundreds": float})
        target = pysubgroup.BinaryTarget().fit(frame, "kind", "malignant")
        task = pysubgroup.SubgroupDiscoveryTask(frame, target, pysubgroup.generate_conditions(features),
                                                pysubgroup.WRAccQF(), result_set_size=20, depth=2)
        want = pysubgroup.to_dataframe(pysubgroup.DFS().execute(task), frame, target)
        self.assertEqual([r["rows"] for r in rules], want["size"].tolist())
        for ours, theirs in [("quality", "quality"), ("precision", "target_share"), ("lift", "lift"),
                             ("support", "relative_size")]:
            np.testing.assert_allclose([r[ours] for r in rules], want[theirs], err_msg=ours)
        self.assert_duckdb_agrees(rules)

    def test_two_runs_are_byte_identical_whatever_order_names_hash_in(self):
        pq.write_table(pa.Table.from_pandas(tumours(), preserve_index=False), self.input)
        started = {}
        for method in script.METHODS:
            for hash_seed in ("1", "2"):
                out = self.out.with_name(f"{method}{hash_seed}.parquet")
                started[out] = subprocess.Popen(
                    [sys.executable, str(HERE / "rules.py"), "--input", str(self.input), "--label", "kind",
                     "--positive", "malignant", "--method", method, "--out", str(out)],
                    env=os.environ | {"PYTHONHASHSEED": hash_seed}, stderr=subprocess.PIPE, text=True)
        for process in started.values():
            self.assertEqual((process.communicate()[1], process.returncode), ("", 0))
        for method in script.METHODS:
            first, second = (self.out.with_name(f"{method}{n}.parquet").read_bytes() for n in "12")
            self.assertEqual(first, second, method)
        self.assertEqual(len(list(self.out.parent.iterdir())), 4, "nothing staged is left behind")

    def test_the_limits_hold_and_the_seed_is_used(self):
        few = self.found(tumours(), "--max-rules", "2", "--max-conditions", "1")
        self.assertLessEqual(len(few), 2)
        for rule in few:
            self.assertEqual(len(set(re.findall('"([^"]+)"', rule["condition"]))), 1, rule)
        self.assertNotEqual(self.found(tumours(), "--seed", "1"), self.found(tumours(), "--seed", "2"))
        # Seed 1 is one where wittgenstein by itself regrows a rule past the limit.
        wine = load_wine(as_frame=True).frame
        for rule in self.found(wine, "--max-conditions", "1", "--seed", "1", label="target", positive="1"):
            self.assertEqual(len(set(re.findall('"([^"]+)"', rule["condition"]))), 1, rule)
        default = self.found(tumours(), "--method", "subgroups")
        self.assertEqual(len(default), script.SUBGROUPS_MAX_RULES)

    def test_conditions_hold_on_nulls_and_every_number_type(self):
        rng = np.random.default_rng(1)
        n = 400
        size = rng.normal(size=n)
        group = (size > 0.3) | (rng.random(n) < 0.1)
        table = pa.table({
            "a \"b\"": pa.array(np.where(group, None, rng.choice(["x", "y"], n)).tolist(), pa.string()),
            "single": pa.array(size, pa.float32()),
            "few": pa.array(np.clip(np.round(size), -1, 1) / 10, pa.float32()),
            "price": pa.array([round(float(v), 2) for v in size * 50]).cast(pa.decimal128(9, 2)),
            "flag": pa.array([None if g and i % 2 else bool(i % 3) for i, g in enumerate(group)], pa.bool_()),
            "count": pa.array([None if i % 50 == 0 else int(v * 20) for i, v in enumerate(size)], pa.int16()),
            "category": pa.array(np.where(size > 0, "up", "down").tolist()).dictionary_encode(),
            "member": pa.array(group.tolist()),
        })
        rules = self.found(table, "--method", "subgroups", "--max-rules", "200", "--max-conditions", "2",
                           "--bins", "5", label="member", positive="true")
        self.assert_duckdb_agrees(rules, "member", "true")
        said = " ".join(r["condition"] for r in rules)
        for part in ('"a ""b""" IS NULL', '"single" > CAST(', '"few" = CAST(', '"price" > ', '"flag" IS NULL',
                     '"count" > ', "\"category\" = 'up'"):
            self.assertIn(part, said)
        whole = table.select(["single", "few", "price", "category", "member"])
        self.assert_duckdb_agrees(self.found(whole, label="member", positive="true"), "member", "true")

    def test_an_integer_is_cut_into_ranges_of_as_many_rows_and_a_double_matches_exactly(self):
        calls = [i % 5 if i % 10 else i // 10 for i in range(1000)]
        table = pa.table({"calls": calls, "rate": [(12 / 13, 1 / 3, 0.7)[i % 3] for i in range(1000)],
                          "y": [c < 1 or i % 3 == 0 for i, c in enumerate(calls)]})
        for method in script.METHODS:
            rules = self.found(table, "--method", method, "--max-conditions", "1", "--bins", "4",
                               label="y", positive="true")
            self.assert_duckdb_agrees(rules, "y", "true")
            self.assertTrue(any('"rate" = 0.923' in r["condition"] for r in rules), rules)
        ranges = [r for r in rules if '"calls"' in r["condition"]]
        self.assertTrue(ranges and all(r["rows"] < 500 for r in ranges), ranges)

    def test_an_integer_label_and_a_group_nothing_describes(self):
        table = pa.table({"flat": ["same"] * 40, "y": [i % 2 for i in range(40)]})
        self.assertEqual(self.found(table, "--method", "subgroups", label="y", positive="1"), [])
        self.assertEqual(pq.read_schema(self.out).names,
                         ["rule", "condition", "rows", "positives", "support", "precision", "recall", "lift",
                          "quality"])

    def test_refusals_after_reading_the_table(self):
        frame = tumours()
        self.assertIn("no row's 'kind' is 'odd'; it holds benign, malignant", self.refused(frame, positive="odd"))
        self.assertIn("nothing to tell the group from", self.refused(frame[frame.kind == "malignant"]))
        self.assertIn("no rows", self.refused(frame[:0]))
        ids = frame.assign(id=[f"t{i}" for i in range(len(frame))])
        self.assertIn("'id' has 569 different values", self.refused(ids))
        gaps = frame.assign(band=frame["band"].where(frame.index % 9 != 0, None))
        self.assertIn("64 rows have a NULL 'band', which ripper cannot use", self.refused(gaps))
        self.assertIn("64 rows have a NULL label 'band'", self.refused(gaps, label="band", positive="thin"))
        table = pa.table({"x": [1.0, float("nan"), 2.0], "y": ["a", "b", "a"]})
        for method in script.METHODS:
            self.assertIn("'x' has a NaN", self.refused(table, "--method", method, label="y", positive="a"))
        self.input.unlink()
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.main(["--input", str(self.input), "--label", "y", "--positive", "a", "--out", str(self.out)])
        self.assertEqual(code, 2)
        self.assertIn("cannot be read as Parquet", said.getvalue())


if __name__ == "__main__":
    unittest.main()
