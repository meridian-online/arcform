"""statsforecast_series.py's decisions, with the standard library alone: `python3 operators/statsforecast/test_statsforecast.py`."""
from __future__ import annotations

import contextlib
import datetime as dt
import io
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import statsforecast_series as f

D = dt.date


class Steps(unittest.TestCase):
    def refusal(self, series) -> str:
        with self.assertRaises(f.Refusal) as caught:
            f.find_step(series)
        return str(caught.exception)

    def test_month_starts_step_by_calendar_months(self):
        times = [D(2024, 11, 1), D(2024, 12, 1), D(2025, 1, 1)]
        step = f.find_step({None: times})
        self.assertEqual(step, ("months", 1))
        self.assertEqual(f.future_times(times, step, 2), [D(2025, 2, 1), D(2025, 3, 1)])

    def test_month_ends_stay_month_ends(self):
        times = [D(2023, 11, 30), D(2023, 12, 31), D(2024, 1, 31)]
        step = f.find_step({None: times})
        self.assertEqual(f.future_times(times, step, 3), [D(2024, 2, 29), D(2024, 3, 31), D(2024, 4, 30)])

    def test_a_series_ending_in_february_keeps_its_own_day(self):
        times = [D(2022, 12, 30), D(2023, 1, 30), D(2023, 2, 28)]
        step = f.find_step({None: times})
        self.assertEqual(f.future_times(times, step, 1), [D(2023, 3, 30)])

    def test_quarters_and_years_are_months(self):
        self.assertEqual(f.find_step({None: [D(2024, 1, 1), D(2024, 4, 1), D(2024, 7, 1)]}), ("months", 3))
        self.assertEqual(f.find_step({None: [D(2023, 1, 1), D(2024, 1, 1), D(2025, 1, 1)]}), ("months", 12))

    def test_fixed_steps(self):
        days = [D(2024, 2, 27), D(2024, 2, 28), D(2024, 2, 29)]
        self.assertEqual(f.find_step({None: days}), ("fixed", dt.timedelta(days=1)))
        self.assertEqual(f.future_times(days, ("fixed", dt.timedelta(days=1)), 1), [D(2024, 3, 1)])
        hours = [dt.datetime(2024, 1, 1, h) for h in (21, 22, 23)]
        step = f.find_step({None: hours})
        self.assertEqual(f.future_times(hours, step, 1), [dt.datetime(2024, 1, 2, 0)])
        self.assertEqual(f.find_step({None: [2, 4, 6]}), ("fixed", 2))
        self.assertEqual(f.future_times([2, 4, 6], ("fixed", 2), 2), [8, 10])

    def test_a_gap_is_refused_and_named(self):
        says = self.refusal({"a": [D(2024, 1, 1), D(2024, 2, 1), D(2024, 4, 1)]})
        self.assertIn("series 'a'", says)
        self.assertIn("2024-02-01 is followed by 2024-04-01", says)
        self.assertIn("not evenly spaced", self.refusal({None: [1, 2, 4]}))

    def test_series_on_different_steps_are_refused(self):
        self.assertIn("series 'b'", self.refusal({"a": [1, 2, 3], "b": [1, 3, 5]}))

    def test_one_row_each_has_no_step(self):
        self.assertIn("no series has two rows", self.refusal({"a": [1], "b": [2]}))

    def test_a_horizon_past_the_calendar_is_refused(self):
        for times, step in (([D(9999, 11, 1), D(9999, 12, 1)], ("months", 1)),
                            ([D(9999, 12, 30), D(9999, 12, 31)], ("fixed", dt.timedelta(days=1)))):
            with self.assertRaises(f.Refusal):
                f.future_times(times, step, 1)

    def test_the_usual_season_of_each_step(self):
        self.assertEqual(f.usual_season(("months", 1)), 12)
        self.assertEqual(f.usual_season(("months", 3)), 4)
        self.assertEqual(f.usual_season(("fixed", dt.timedelta(days=1))), 7)
        self.assertEqual(f.usual_season(("fixed", dt.timedelta(hours=1))), 24)
        self.assertEqual(f.usual_season(("fixed", dt.timedelta(days=7))), 1)
        self.assertEqual(f.usual_season(("fixed", 1)), 1)


class Choosing(unittest.TestCase):
    def test_windows_leave_enough_to_learn_from(self):
        self.assertEqual(f.windows_for(144, 12, 12), 3)
        self.assertEqual(f.windows_for(36, 12, 12), 1)
        self.assertEqual(f.windows_for(35, 12, 12), 0)
        self.assertEqual(f.windows_for(3, 1, 1), 0)

    def test_seasonal_naive_is_tested_only_with_a_season(self):
        self.assertIn("seasonal_naive", f.candidates_for(12))
        self.assertNotIn("seasonal_naive", f.candidates_for(1))

    def test_arima_is_not_tested_on_a_long_season(self):
        self.assertIn("arima", f.candidates_for(12))
        self.assertNotIn("arima", f.candidates_for(24))

    def test_a_short_series_falls_back_to_a_baseline(self):
        self.assertEqual(f.fallback(20, 12), "seasonal_naive")
        self.assertEqual(f.fallback(10, 12), "naive")
        self.assertEqual(f.fallback(20, 1), "naive")


class Options(unittest.TestCase):
    def problems(self, **over) -> str:
        given = dict(series="shop", time="month", value="sales", horizon=3, model="auto",
                     season=None, levels=[80, 95])
        return "\n".join(f.option_problems(**{**given, **over}))

    def test_a_sound_step_has_no_problems(self):
        self.assertEqual(self.problems(), "")
        self.assertEqual(self.problems(series=None), "")

    def test_each_refusal(self):
        for over, says in (
            ({"time": ""}, "time is empty"),
            ({"value": "month"}, "more than one of"),
            ({"horizon": 0}, "horizon 0"),
            ({"season": 0}, "season_length 0"),
            ({"season": 1, "model": "seasonal_naive"}, "season_length of 2 or more"),
            ({"levels": [100]}, "level 100"),
            ({"levels": [80, 80]}, "more than once"),
            ({"series": "model"}, "'model' has the name"),
            ({"series": "Model"}, "'Model' has the name"),
            ({"time": "lower_80"}, "'lower_80' has the name"),
        ):
            self.assertIn(says, self.problems(**over), over)

    def test_main_exits_2_before_any_package_loads(self):
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = f.main(["--input", "absent", "--time", "t", "--value", "v", "--horizon", "0",
                           "--out", "o"])
        self.assertEqual(code, 2)
        self.assertEqual(said.getvalue(), "statsforecast: horizon 0 must be at least 1\n")


if __name__ == "__main__":
    unittest.main()
