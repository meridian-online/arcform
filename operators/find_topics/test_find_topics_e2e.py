# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "scikit-learn==1.10.0",
#   "numpy==2.5.5",
#   "scipy==1.18.1",
#   "pyarrow==27.0.0",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "narwhals==2.31.0",
#   "threadpoolctl==3.8.0",
# ]
# ///
"""Run find_topics.py end to end over a small corpus with known topics.

Run under uv:
    uv run operators/find_topics/test_find_topics_e2e.py
"""
from __future__ import annotations

import contextlib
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
import find_topics as script

# Two clearly separated themes (astronomy vs baking), 8 documents each.
CORPUS = [
    ("astro_1", "telescope galaxy orbit nebula crater planet starlight cosmos"),
    ("astro_2", "planet telescope crater orbit moon gravity cosmos observatory"),
    ("astro_3", "galaxy nebula starlight telescope pulsar orbit astronomy cosmos"),
    ("astro_4", "observatory planet moon crater orbit telescope gravity eclipse"),
    ("astro_5", "nebula galaxy pulsar starlight astronomy telescope cosmos orbit"),
    ("astro_6", "eclipse moon planet crater observatory gravity telescope orbit"),
    ("astro_7", "astronomy pulsar galaxy nebula starlight telescope orbit cosmos"),
    ("astro_8", "cosmos planet gravity moon eclipse observatory crater telescope"),
    ("bake_1", "flour sourdough yeast oven crust dough bakery loaf"),
    ("bake_2", "oven dough flour butter pastry whisk bakery tart"),
    ("bake_3", "sourdough yeast loaf crust flour dough oven starter"),
    ("bake_4", "pastry butter flour whisk oven dough glaze tart"),
    ("bake_5", "bakery loaf sourdough crust yeast flour dough oven"),
    ("bake_6", "tart glaze pastry butter whisk flour oven dough"),
    ("bake_7", "starter yeast sourdough loaf crust oven flour dough"),
    ("bake_8", "dough bakery butter pastry oven flour loaf whisk"),
]


class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.input = self.dir / "docs.parquet"
        self.out = self.dir / "topics.parquet"
        self.weights = self.dir / "weights.parquet"

    def tearDown(self):
        self.tmp.cleanup()

    def invoke(self, *argv: str) -> tuple[int, str]:
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.main([
                "--input", str(self.input),
                "--out", str(self.out),
                "--weights", str(self.weights),
                *argv,
            ])
        return code, said.getvalue()

    def ok(self, table: pa.Table, *argv: str) -> tuple[pa.Table, pa.Table]:
        pq.write_table(table, self.input)
        code, said = self.invoke(*argv)
        self.assertEqual(code, 0, said)
        return pq.read_table(self.out), pq.read_table(self.weights)

    def refused(self, table: pa.Table, *argv: str) -> str:
        pq.write_table(table, self.input)
        code, said = self.invoke(*argv)
        self.assertEqual(code, 2, said)
        self.assertFalse(self.out.exists())
        self.assertFalse(self.weights.exists())
        return said

    def test_separates_two_known_themes_and_weights_sum_to_one(self):
        table = pa.table({
            "doc_id": [doc_id for doc_id, _ in CORPUS],
            "body": [text for _, text in CORPUS],
        })
        topics, weights = self.ok(
            table,
            "--column", "body",
            "--id", "doc_id",
            "--topics", "2",
            "--top-words", "5",
            "--min-df", "2",
            "--seed", "42",
        )
        self.assertEqual(topics.column_names, ["topic", "rank", "term", "weight"])
        self.assertEqual(topics.num_rows, 10)
        self.assertEqual(weights.column_names, ["doc_id", "topic", "weight"])
        self.assertEqual(weights.num_rows, len(CORPUS) * 2)

        by_topic: dict[int, set[str]] = {1: set(), 2: set()}
        for row in topics.to_pylist():
            by_topic[row["topic"]].add(row["term"])
            self.assertGreater(row["weight"], 0.0)
            self.assertLessEqual(row["weight"], 1.0)

        astro_vocab = {"telescope", "orbit", "planet", "cosmos", "galaxy", "crater", "nebula", "moon", "gravity", "observatory", "starlight", "pulsar", "astronomy", "eclipse"}
        bake_vocab = {"flour", "oven", "dough", "sourdough", "yeast", "crust", "bakery", "loaf", "butter", "pastry", "whisk", "tart", "glaze", "starter"}
        # One topic's top 5 terms are astronomy, the other's are baking.
        t1_astro = len(by_topic[1] & astro_vocab)
        t2_astro = len(by_topic[2] & astro_vocab)
        astro_topic = 1 if t1_astro > t2_astro else 2
        bake_topic = 2 if astro_topic == 1 else 1
        self.assertEqual(len(by_topic[astro_topic] & astro_vocab), 5, by_topic)
        self.assertEqual(len(by_topic[bake_topic] & bake_vocab), 5, by_topic)

        # Every document's weights sum to 1 and assign >0.8 to its true theme.
        by_doc: dict[str, dict[int, float]] = {}
        for row in weights.to_pylist():
            by_doc.setdefault(row["doc_id"], {})[row["topic"]] = row["weight"]
        for doc_id, dist in by_doc.items():
            self.assertAlmostEqual(sum(dist.values()), 1.0, places=6)
            expected = astro_topic if doc_id.startswith("astro_") else bake_topic
            self.assertGreater(dist[expected], 0.8, (doc_id, dist))

    def test_two_runs_are_byte_identical_even_when_rows_are_shuffled(self):
        args = (
            "--column", "body",
            "--id", "doc_id",
            "--topics", "2",
            "--top-words", "5",
            "--min-df", "2",
            "--seed", "123456",
        )
        outputs = []
        for rows in (CORPUS, list(reversed(CORPUS))):
            pq.write_table(
                pa.table({"doc_id": [d for d, _ in rows], "body": [t for _, t in rows]}),
                self.input,
            )
            done = subprocess.run(
                [
                    sys.executable,
                    str(HERE / "find_topics.py"),
                    "--input", str(self.input),
                    "--out", str(self.out),
                    "--weights", str(self.weights),
                    *args,
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual((done.returncode, done.stderr), (0, ""))
            outputs.append((self.out.read_bytes(), self.weights.read_bytes()))
        self.assertEqual(outputs[0], outputs[1])
        self.assertEqual(
            sorted(p.name for p in self.dir.iterdir()),
            ["docs.parquet", "topics.parquet", "weights.parquet"],
        )

    def test_without_id_writes_row_index_in_input_order(self):
        table = pa.table({"body": [t for _, t in CORPUS]})
        _, weights = self.ok(table, "--column", "body", "--topics", "2", "--top-words", "3")
        self.assertEqual(weights.column_names, ["row_index", "topic", "weight"])
        self.assertEqual(weights.schema.field("row_index").type, pa.int64())
        indices = [r["row_index"] for r in weights.to_pylist()]
        self.assertEqual(indices, [i for i in range(len(CORPUS)) for _ in range(2)])

    def test_nanosecond_timestamp_id_preserves_type_order_and_refuses_duplicates(self):
        # Non-zero nanoseconds would raise ValueError if converted through Python datetime.
        base_ns = 1_700_000_000_000_000_123
        ns_values = [base_ns + i * 1_000_000_007 for i in range(len(CORPUS))]
        reversed_ns = list(reversed(ns_values))
        table = pa.table({
            "ts": pa.array(reversed_ns, type=pa.timestamp("ns", tz="UTC")),
            "body": [t for _, t in reversed(CORPUS)],
        })
        _, weights = self.ok(
            table, "--column", "body", "--id", "ts", "--topics", "2", "--top-words", "3"
        )
        self.assertEqual(weights.schema.field("ts").type, pa.timestamp("ns", tz="UTC"))
        # Read raw int64 ticks to verify exact nanosecond values and sorted ascending order.
        raw_ticks = weights.column("ts").cast(pa.int64()).to_pylist()
        self.assertEqual(raw_ticks, [t for t in ns_values for _ in range(2)])

        # Duplicate nanosecond timestamps are refused cleanly with exit 2.
        self.out.unlink()
        self.weights.unlink()
        dup_ns = [base_ns, base_ns, base_ns + 1, base_ns + 2]
        dup_table = pa.table({
            "ts": pa.array(dup_ns, type=pa.timestamp("ns")),
            "body": ["alpha beta", "alpha gamma", "delta epsilon", "delta zeta"],
        })
        self.assertIn(
            "repeats",
            self.refused(dup_table, "--column", "body", "--id", "ts", "--topics", "2", "--min-df", "1"),
        )

    def test_refusals_after_reading_the_table(self):
        good = {"doc_id": ["a", "b", "c", "d"], "body": ["alpha beta", "alpha gamma", "delta epsilon", "delta zeta"]}
        args = ("--column", "body", "--id", "doc_id", "--topics", "2", "--min-df", "1")
        for over, says in (
            ({"body": ["alpha", None, "beta", "gamma"]}, "1 rows have a NULL 'body'"),
            ({"body": [1, 2, 3, 4]}, "expected text"),
            ({"doc_id": ["a", None, "c", "d"]}, "1 rows have a NULL 'doc_id'"),
            ({"doc_id": ["a", "a", "c", "d"]}, "repeats 'a'"),
            ({"doc_id": [1.0, 2.0, 3.0, 4.0]}, "use text, an integer"),
        ):
            self.assertIn(says, self.refused(pa.table({**good, **over}), *args), over)
        self.assertIn("no column 'missing'", self.refused(pa.table(good), "--column", "missing", "--topics", "2"))
        self.assertIn("no rows", self.refused(pa.table(good).slice(4), *args))
        self.assertIn(
            "fewer than the 5 topics",
            self.refused(pa.table(good), "--column", "body", "--topics", "5", "--min-df", "1"),
        )
        self.assertIn(
            "min_df (10) exceeds",
            self.refused(pa.table(good), "--column", "body", "--topics", "2", "--min-df", "10"),
        )
        self.assertIn(
            "could not build a vocabulary",
            self.refused(
                pa.table({"body": ["the and or", "the and of", "the or in", "of in and"]}),
                "--column", "body", "--topics", "2", "--min-df", "1",
            ),
        )
        self.input.write_bytes(b"not parquet")
        code, said = self.invoke(*args)
        self.assertEqual(code, 2, said)
        self.assertIn("cannot be read as Parquet", said)


if __name__ == "__main__":
    unittest.main()
