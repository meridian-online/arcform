# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "statsforecast==2.1.1",
#   "coreforecast==0.0.20",
#   "numpy==2.5.5",
#   "pandas==2.3.3",
#   "pyarrow==26.0.1",
#   "scipy==1.18.1",
#   "statsmodels==0.15.0",
#   "utilsforecast==0.2.17",
#   "adagio==0.2.6",
#   "cloudpickle==3.1.3",
#   "colorama==0.4.6 ; sys_platform == 'win32'",
#   "formulaic==1.2.2",
#   "fsspec==2026.9.0",
#   "fugue==0.9.9",
#   "interface-meta==2.0.1",
#   "narwhals==2.31.0",
#   "packaging==26.4",
#   "patsy==1.0.3",
#   "python-dateutil==4.0.0",
#   "pytz==2026.6",
#   "six==1.17.0",
#   "threadpoolctl==3.8.0",
#   "tqdm==4.70.2",
#   "triad==1.0.4",
#   "typing-extensions==4.16.0",
#   "tzdata==2026.6",
#   "wrapt==2.5.2",
# ]
# ///
"""Run statsforecast_series.py end to end over small Parquet tables: `uv run operators/statsforecast/test_statsforecast_e2e.py`."""
from __future__ import annotations

import contextlib
import datetime as dt
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq
from statsforecast.utils import AirPassengers

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import statsforecast_series as script

# Box and Jenkins' monthly airline passengers, 1949 to 1960, which statsforecast ships.
PASSENGERS = [float(v) for v in AirPassengers]
MONTHS = [dt.date(1949 + n // 12, n % 12 + 1, 1) for n in range(len(PASSENGERS))]


def mae(guess, truth) -> float:
    return sum(abs(a - b) for a, b in zip(guess, truth, strict=True)) / len(truth)


class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.input = self.dir / "in.parquet"
        self.out = self.dir / "out.parquet"

    def tearDown(self):
        self.tmp.cleanup()

    def forecast(self, *argv: str) -> tuple[int, str]:
        """The script's exit code and stderr, run in this process, which has already
        paid for loading statsforecast."""
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = script.main(["--input", str(self.input), "--out", str(self.out), *argv])
        return code, said.getvalue()

    def ok(self, table: pa.Table, *argv: str) -> pa.Table:
        pq.write_table(table, self.input)
        code, said = self.forecast(*argv)
        self.assertEqual(code, 0, said)
        return pq.read_table(self.out)

    def refused(self, table: pa.Table, *argv: str) -> str:
        pq.write_table(table, self.input)
        code, said = self.forecast(*argv)
        self.assertEqual(code, 2, said)
        self.assertFalse(self.out.exists())
        return said

    def test_auto_beats_the_naive_baselines_on_the_last_year_of_air_passengers(self):
        known = pa.table({"month": MONTHS[:-12], "passengers": PASSENGERS[:-12]})
        truth = PASSENGERS[-12:]
        args = ("--time", "month", "--value", "passengers", "--horizon", "12")
        errors = {}
        for model in ("auto", "arima", "ets", "theta", "seasonal_naive", "naive"):
            got = self.ok(known, *args, "--model", model)
            self.assertEqual(got.column("month").to_pylist(), MONTHS[-12:])
            errors[model] = mae(got.column("forecast").to_pylist(), truth)
            if model == "auto":
                self.assertEqual(
                    got.column_names,
                    ["month", "model", "forecast", "lower_80", "upper_80", "lower_95", "upper_95"],
                )
                for r in got.to_pylist():
                    self.assertTrue(r["lower_95"] < r["lower_80"] < r["forecast"]
                                    < r["upper_80"] < r["upper_95"], r)
        # The baselines are the ones a reader would work out by hand.
        self.assertAlmostEqual(errors["naive"], mae([PASSENGERS[-13]] * 12, truth))
        self.assertAlmostEqual(errors["seasonal_naive"], mae(PASSENGERS[-24:-12], truth))
        for model in ("auto", "arima", "ets", "theta"):
            self.assertLess(errors[model], errors["seasonal_naive"], errors)
            self.assertLess(errors[model], errors["naive"], errors)

    def test_two_runs_are_byte_identical_whatever_order_the_rows_are_in(self):
        rows = [("b", m, v) for m, v in zip(MONTHS[-48:], PASSENGERS[-48:])]
        rows += [("a", m, 500 - v / 2) for m, v in zip(MONTHS[-48:], PASSENGERS[-48:])]
        rows += [("short", m, v) for m, v in zip(MONTHS[-5:], PASSENGERS[-5:])]

        def table(rs):
            return pa.table({"s": [r[0] for r in rs], "t": [r[1] for r in rs], "v": [r[2] for r in rs]})

        args = ("--series", "s", "--time", "t", "--value", "v", "--horizon", "3", "--level", "90")
        # Each run is a process of its own, as a step's is.
        written = []
        for order in (rows, rows[::-1]):
            pq.write_table(table(order), self.input)
            done = subprocess.run(
                [sys.executable, str(HERE / "statsforecast_series.py"), "--input", str(self.input),
                 "--out", str(self.out), *args], capture_output=True, text=True)
            self.assertEqual((done.returncode, done.stderr), (0, ""))
            written.append(self.out.read_bytes())
        self.assertEqual(written[0], written[1])
        first = pq.read_table(self.out)
        self.assertEqual(first.column_names, ["s", "t", "model", "forecast", "lower_90", "upper_90"])
        self.assertEqual(first.column("s").to_pylist(), ["a"] * 3 + ["b"] * 3 + ["short"] * 3)
        self.assertEqual(first.column("t").to_pylist(),
                         [dt.date(1961, m, 1) for m in (1, 2, 3)] * 3)
        self.assertEqual(first.column("model").to_pylist()[-1], "naive")
        self.assertEqual(sorted(p.name for p in self.dir.iterdir()),
                         ["in.parquet", "out.parquet"])

    def test_auto_takes_the_candidate_with_the_smallest_error(self):
        import numpy as np

        # A pattern of seven that repeats exactly: only a seasonal model has no error.
        week = [3.0, 9.0, 1.0, 7.0, 7.5, 0.0, 4.0]
        y = np.array(week * 8)
        chosen = script.ranked(y, 7, 7)[0]
        got = script._fit(chosen, y, 7, 7, None)["mean"]
        self.assertLess(mae(got, week), 0.01, chosen)

        errors = {}
        y = np.array(PASSENGERS)
        for name in script.candidates_for(12):
            cuts = [len(y) - 12 * w for w in (3, 2, 1)]
            errors[name] = sum(mae(script._fit(name, y[:c], 12, 12, None)["mean"], y[c:c + 12])
                               for c in cuts)
        self.assertEqual(script.ranked(y, 12, 12)[0], min(errors, key=errors.get))

    def test_auto_moves_on_from_a_model_whose_intervals_overflow(self):
        import numpy as np

        # One huge last value: `ets` still gives a finite forecast 200 periods out, but
        # its 95% interval is not a number.
        y = np.array([3.0] * 33 + [1e9])
        script._fit("ets", y, 200, 12, None)
        with self.assertRaises(script.Refusal):
            script._fit("ets", y, 200, 12, [80, 95])
        name, got = script.fit_first(["ets", "naive"], y, 200, 12, [80, 95])
        self.assertEqual((name, got["mean"][0]), ("naive", 1e9))
        with self.assertRaisesRegex(script.Refusal, "^ets gave"):
            script.fit_first(["ets"], y, 200, 12, [80, 95])

        # The fallback closes the list, so `auto` always has a model to end on.
        self.assertEqual(script.ranked(y, 200, 12), ["seasonal_naive"])
        self.assertIn("naive", script.ranked(np.array(PASSENGERS), 12, 1))

    def test_time_and_series_come_back_in_their_own_types(self):
        n = 24
        ts = [dt.datetime(2024, 3, 30) + dt.timedelta(hours=h) for h in range(n)]
        utc = [t.replace(tzinfo=dt.timezone.utc) for t in ts]
        for held, kind, after in (
            (ts, pa.timestamp("ns"), ts[-1] + dt.timedelta(hours=1)),
            (utc, pa.timestamp("us", tz="UTC"), utc[-1] + dt.timedelta(hours=1)),
            # Through the hour the clocks change in Berlin, which UTC steps over evenly.
            (utc, pa.timestamp("ms", tz="Europe/Berlin"), utc[-1] + dt.timedelta(hours=1)),
            (list(range(n)), pa.int32(), n),
        ):
            table = pa.table({"id": pa.array([7] * n, pa.int16()), "t": pa.array(held, kind),
                              "v": pa.array(range(n), pa.int64())})
            got = self.ok(table, "--series", "id", "--time", "t", "--value", "v",
                          "--horizon", "1", "--model", "drift")
            self.assertEqual(got.schema.field("t").type, kind)
            self.assertEqual(got.schema.field("id").type, pa.int16())
            at = got.column("t").cast(pa.timestamp("us", tz=kind.tz)) if pa.types.is_timestamp(kind) else got.column("t")
            self.assertEqual(at.to_pylist(), [after])
            self.assertAlmostEqual(got.column("forecast")[0].as_py(), n)

    def test_every_model_runs_on_its_fewest_rows(self):
        for model, need in script.MIN_ROWS.items():
            season = 4 if model == "seasonal_naive" else 1
            need = script.rows_needed(model, season)
            values = [5.0, 3.0, 8.0, 6.0, 7.0, 2.0, 9.0, 4.0, 1.0][:need]
            table = pa.table({"t": list(range(need)), "v": values})
            args = ("--time", "t", "--value", "v", "--horizon", "2", "--model", model,
                    "--season-length", str(season))
            self.assertEqual(self.ok(table, *args).num_rows, 2, model)
            os.remove(self.out)
            says = f"needs at least {need}" if need > 2 else "no series has two rows"
            self.assertIn(says, self.refused(table.slice(1), *args))

    def test_refusals_after_reading_the_table(self):
        args = ("--time", "t", "--value", "v", "--horizon", "2", "--model", "naive")
        good = {"t": [1, 2, 3], "v": [1.0, 2.0, 3.0]}
        for over, says in (
            ({"v": [1.0, None, 3.0]}, "1 rows have a NULL 'v'"),
            ({"v": [1.0, float("nan"), 3.0]}, "NaN or infinity"),
            ({"v": ["1", "2", "3"]}, "needs a number"),
            ({"t": [1, 2, 2]}, "more than one row at 2"),
            ({"t": [1, 2, 4]}, "not evenly spaced"),
            ({"t": ["a", "b", "c"]}, "must be a date"),
        ):
            self.assertIn(says, self.refused(pa.table({**good, **over}), *args), over)
        self.assertIn("no column 'w'", self.refused(pa.table(good), "--time", "t", "--value", "w", "--horizon", "1"))
        self.assertIn("no rows", self.refused(pa.table(good).slice(3), *args))
        self.assertIn("suggests none", self.refused(
            pa.table(good), "--time", "t", "--value", "v", "--horizon", "1", "--model", "seasonal_naive"))
        self.assertIn("(int8) can hold", self.refused(
            pa.table({"t": pa.array([125, 126, 127], pa.int8()), "v": good["v"]}), *args))
        self.input.write_bytes(b"not parquet")
        code, said = self.forecast(*args)
        self.assertEqual(code, 2, said)
        self.assertIn("cannot be read as Parquet", said)


if __name__ == "__main__":
    unittest.main()
