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
"""statsforecast -- arcform operator `statsforecast@1`: forecast the next periods of time series.

Everything dataset-specific arrives from the Protocol's `with:`: the table, the columns
that hold the series, the time and the value, how far to forecast and the model. The
script holds no source's columns.

    statsforecast_series.py --input PATH [--series COL] --time COL --value COL --horizon N
                [--model M] [--season-length N] [--level N ...] --out PATH

It writes to `--out` one row for each series and future period: the series, the time,
the model that made the forecast, `forecast`, and `lower_<level>` and `upper_<level>`
for each prediction interval. With `--model auto` it chooses a model for each series by
the error it makes on that series' own last periods.

Exit 0 on success; exit 2 with one stderr line per refusal. The time arithmetic and the
refusals decided before a model is fitted are importable with the standard library
alone, so they are tested without statsforecast: the packages load inside `run()`.

Why this runs in Python under uv: arc's vetted DuckDB extensions hold no ARIMA, ETS and
Theta forecasting, and no one Rust crate offers the three with automatic selection.
"""
from __future__ import annotations

import argparse
import calendar
import datetime as dt
import math
import os
import sys
import tempfile
from collections import Counter

MODELS = ("auto", "arima", "drift", "ets", "mean", "naive", "seasonal_naive", "theta")
DEFAULT_MODEL = "auto"
DEFAULT_LEVELS = (80, 95)

# What `auto` compares, in the order a tie is settled.
CANDIDATES = ("arima", "ets", "theta", "seasonal_naive", "naive")

# The longest season `auto` tries `arima` on: its search takes around a minute for one
# hourly series with a season of 24, and seconds at 12.
LONGEST_ARIMA_SEASON = 12

# `auto` tests each candidate on up to this many of a series' last horizons.
MAX_WINDOWS = 3

# The fewest rows a series needs for each model. Below these statsforecast raises an
# error or returns NaN; `seasonal_naive` needs a season as well.
MIN_ROWS = {"arima": 8, "ets": 8, "theta": 8, "drift": 3, "mean": 2, "naive": 2,
            "seasonal_naive": 2}


class Refusal(Exception):
    """The data cannot be forecast as asked; the message says why."""


# ── time ─────────────────────────────────────────────────────────────────────

def _month_index(t) -> int:
    return t.year * 12 + t.month - 1


def _in_month(index: int, day: int, like):
    """The date or timestamp in month `index` on `day`, or on its last day if shorter."""
    year, month = divmod(index, 12)
    last = calendar.monthrange(year, month + 1)[1]
    return like.replace(year=year, month=month + 1, day=min(day, last))


def _month_anchor(times: list) -> int | None:
    """The day of the month every one of `times` falls on, 31 for the last day, or None
    when they do not share one."""
    if all(t.day == calendar.monthrange(t.year, t.month)[1] for t in times):
        day = 31
    else:
        day = max(t.day for t in times)
    if any(_in_month(_month_index(t), day, t) != t for t in times):
        return None
    if isinstance(times[0], dt.datetime) and len({t.timetz() for t in times}) > 1:
        return None
    return day


def _gaps(series: dict, position) -> list[tuple]:
    """`(gap, series id, earlier, later)` for each neighbouring pair of times."""
    return [
        (position(b) - position(a), key, a, b)
        for key, times in series.items()
        for a, b in zip(times, times[1:])
    ]


def find_step(series: dict) -> tuple[str, object]:
    """The one step every series moves by: `("months", n)`, or `("fixed", gap)`.

    `series` maps each series id to its times, sorted and without repeats. A table whose
    times are not evenly spaced is refused, because a forecast would count a missing
    period as if it were not there.
    """
    first = next(iter(series.values()))[0]
    dated = isinstance(first, dt.date)
    if dated and all(_month_anchor(times) is not None for times in series.values()):
        gaps = _gaps(series, _month_index)
        unit = "months"
    else:
        gaps = _gaps(series, lambda t: t)
        unit = "fixed"
    if not gaps:
        raise Refusal("no series has two rows, so the time between periods is unknown")
    step = min(g[0] for g in gaps)
    for gap, key, a, b in gaps:
        if gap != step:
            says = f"{step} month(s)" if unit == "months" else str(step)
            where = f"series {key!r}: " if key is not None else ""
            raise Refusal(
                f"{where}the times are not evenly spaced: the shortest step in the table is "
                f"{says}, and {a} is followed by {b}; fill the missing periods, or bring "
                "every series to one step, in a SQL step first"
            )
    return unit, step


def future_times(times: list, step: tuple[str, object], horizon: int) -> list:
    """The `horizon` times after the last of `times`."""
    unit, size = step
    last = times[-1]
    try:
        if unit == "months":
            day = _month_anchor(times)
            at = _month_index(last)
            return [_in_month(at + size * n, day, last) for n in range(1, horizon + 1)]
        return [last + size * n for n in range(1, horizon + 1)]
    except (OverflowError, ValueError) as e:
        raise Refusal(f"horizon {horizon} runs past the last date that can be held: {e}")


def usual_season(step: tuple[str, object]) -> int:
    """The season length taken when the step names none: 12 for months, 4 for quarters,
    7 for days, 24 for hours, and 1 (no season) for anything else."""
    return {
        ("months", 1): 12,
        ("months", 3): 4,
        ("fixed", dt.timedelta(days=1)): 7,
        ("fixed", dt.timedelta(hours=1)): 24,
    }.get(step, 1)


# ── choosing a model ─────────────────────────────────────────────────────────

def rows_needed(model: str, season: int) -> int:
    need = MIN_ROWS[model]
    return max(need, season + 2) if model == "seasonal_naive" else need


def windows_for(rows: int, horizon: int, season: int) -> int:
    """How many of its last horizons `auto` tests a series on: up to MAX_WINDOWS, each
    leaving at least two seasons, and every candidate's fewest rows, to learn from."""
    keep = max(2 * season, *(rows_needed(m, season) for m in CANDIDATES))
    return max(0, min(MAX_WINDOWS, (rows - keep) // horizon))


def candidates_for(season: int) -> list[str]:
    """What `auto` tests at this season. `seasonal_naive` is `naive` when there is no
    season, so it is tested only with one."""
    left_out = set()
    if season == 1:
        left_out.add("seasonal_naive")
    if season > LONGEST_ARIMA_SEASON:
        left_out.add("arima")
    return [m for m in CANDIDATES if m not in left_out]


def fallback(rows: int, season: int) -> str:
    """What `auto` uses for a series too short to test models on."""
    if season > 1 and rows >= rows_needed("seasonal_naive", season):
        return "seasonal_naive"
    return "naive"


def output_columns(levels: list[int]) -> list[str]:
    names = ["model", "forecast"]
    for level in levels:
        names += [f"lower_{level}", f"upper_{level}"]
    return names


def option_problems(series: str | None, time: str, value: str, horizon: int, model: str,
                    season: int | None, levels: list[int]) -> list[str]:
    """One message per setting that can be refused without reading the table."""
    problems = []
    named = [c for c in (series, time, value) if c is not None]
    for key, col in (("series", series), ("time", time), ("value", value)):
        if col == "":
            problems.append(f"{key} is empty")
    for col, n in Counter(named).items():
        if n > 1 and col:
            problems.append(f"column {col!r} is named for more than one of series, time and value")
    if horizon < 1:
        problems.append(f"horizon {horizon} must be at least 1")
    if season is not None and season < 1:
        problems.append(f"season_length {season} must be at least 1")
    if season == 1 and model == "seasonal_naive":
        problems.append("seasonal_naive needs a season_length of 2 or more")
    for level, n in Counter(levels).items():
        if not 1 <= level <= 99:
            problems.append(f"level {level} must be between 1 and 99")
        if n > 1:
            problems.append(f"level {level} is given more than once")
    for col in (series, time):
        # DuckDB reads `Model` and `model` as one name, so case does not tell them apart.
        if col is not None and col.lower() in output_columns(levels):
            problems.append(f"column {col!r} has the name of a column the step writes; "
                            "rename it in a SQL step first")
    return problems


# ── running ──────────────────────────────────────────────────────────────────

def _series_label(key) -> str:
    return "the series" if key is None else f"series {key!r}"


def _read(path: str, series: str | None, time: str, value: str):
    """`(series id -> [(time, value)] sorted by time, series type, time type)`."""
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq
    import pyarrow.types as t

    try:
        # partitioning=None: a folder named `year=2024` must not add a column.
        table = pq.read_table(path, partitioning=None)
    except (OSError, pa.ArrowException) as e:
        raise Refusal(f"input {path} cannot be read as Parquet: {e}")
    for col in (series, time, value):
        if col is not None and table.column_names.count(col) != 1:
            raise Refusal(f"the table has no column {col!r}")
    if table.num_rows == 0:
        raise Refusal("the table has no rows")
    for col in (series, time, value):
        nulls = table.column(col).null_count if col is not None else 0
        if nulls:
            raise Refusal(f"{nulls} rows have a NULL {col!r}; filter or fill them in a SQL step first")

    value_type = table.schema.field(value).type
    if not (t.is_integer(value_type) or t.is_floating(value_type) or t.is_decimal(value_type)):
        raise Refusal(f"value {value!r} is {value_type}; a forecast needs a number")
    values = pc.cast(table.column(value), pa.float64(), safe=False).to_pylist()
    if not all(map(math.isfinite, values)):
        raise Refusal(f"value {value!r} holds NaN or infinity; filter or fill it in a SQL step first")

    time_type = table.schema.field(time).type
    times = table.column(time)
    if t.is_timestamp(time_type):
        # Whole microseconds, in UTC: what Python's own datetime holds, and a clock
        # with no daylight-saving jumps.
        try:
            times = times.cast(pa.timestamp("us", tz="UTC" if time_type.tz else None))
        except pa.ArrowInvalid as e:
            raise Refusal(f"time {time!r} is finer than a microsecond: {e}")
    elif not (t.is_date(time_type) or t.is_integer(time_type)):
        raise Refusal(f"time {time!r} is {time_type}; it must be a date, a timestamp or an integer")

    series_type = None
    keys = [None] * table.num_rows
    if series is not None:
        series_type = table.schema.field(series).type
        if t.is_dictionary(series_type):
            series_type = series_type.value_type
        if t.is_floating(series_type) or t.is_nested(series_type):
            raise Refusal(f"series {series!r} is {series_type}; cast it to text or an integer "
                          "in a SQL step first")
        keys = table.column(series).to_pylist()

    rows: dict = {}
    for key, at, v in zip(keys, times.to_pylist(), values):
        rows.setdefault(key, []).append((at, v))
    if series is not None:
        rows = dict(sorted(rows.items()))
    for key, points in rows.items():
        points.sort()
        for (a, _), (b, _) in zip(points, points[1:]):
            if a == b:
                raise Refusal(f"{_series_label(key)} has more than one row at {a}; "
                              "aggregate them in a SQL step first")
    return rows, series_type, time_type


def _model(name: str, season: int):
    from statsforecast import models as m

    return {
        "arima": lambda: m.AutoARIMA(season_length=season),
        "drift": m.RandomWalkWithDrift,
        "ets": lambda: m.AutoETS(season_length=season),
        "mean": m.HistoricAverage,
        "naive": m.Naive,
        "seasonal_naive": lambda: m.SeasonalNaive(season_length=season),
        "theta": lambda: m.AutoTheta(season_length=season),
    }[name]()


def _fit(name: str, y, horizon: int, season: int, levels: list[int] | None) -> dict:
    """The model's forecast as float lists, or a Refusal when it gives none."""
    import numpy as np

    try:
        got = _model(name, season).forecast(y=y, h=horizon, level=levels)
    except Exception as e:  # statsforecast raises bare Exception, among others
        raise Refusal(f"{name} could not be fitted: {type(e).__name__}: {e}")
    wanted = ["mean"] + [f"{side}-{level}" for level in levels or [] for side in ("lo", "hi")]
    out = {k: np.asarray(got[k], dtype="float64") for k in wanted}
    if not all(np.isfinite(v).all() for v in out.values()):
        raise Refusal(f"{name} gave a forecast that is not a number")
    return out


def ranked(y, horizon: int, season: int) -> list[str]:
    """The candidates by their mean absolute error over the series' last horizons, each
    forecast from the rows before it, smallest first. A candidate that cannot be fitted
    is left out, a tie goes to the earlier of CANDIDATES, and the fallback comes last if
    it was not ranked."""
    import numpy as np

    windows = windows_for(len(y), horizon, season)
    errors_of = {}
    for name in candidates_for(season) if windows else []:
        errors = []
        try:
            for w in range(windows, 0, -1):
                cut = len(y) - w * horizon
                got = _fit(name, y[:cut], horizon, season, None)["mean"]
                errors.append(float(np.abs(got - y[cut:cut + horizon]).mean()))
        except Refusal:
            continue
        errors_of[name] = sum(errors) / len(errors)
    names = sorted(errors_of, key=errors_of.get)
    last = fallback(len(y), season)
    return names if last in names else [*names, last]


def fit_first(names: list[str], y, horizon: int, season: int, levels: list[int]) -> tuple[str, dict]:
    """The first of `names` that gives a finite forecast and intervals over the whole
    series, and what it gave. A model can forecast the held-back periods and still give
    intervals that overflow here. When none does, the first one's Refusal."""
    refusals = []
    for name in names:
        try:
            return name, _fit(name, y, horizon, season, levels)
        except Refusal as e:
            refusals.append(e)
    raise refusals[0]


def run(*, input_path, series, time, value, horizon, model, season_length, levels, out) -> int:
    levels = sorted(levels or DEFAULT_LEVELS)
    problems = option_problems(series, time, value, horizon, model, season_length, levels)
    if problems:
        return _refuse(problems)

    # One thread for the linear algebra under numpy and scipy, set before they load: a
    # sum split between threads can round differently from run to run.
    for name in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS",
                 "VECLIB_MAXIMUM_THREADS"):
        os.environ[name] = "1"
    import warnings

    import numpy as np
    import pyarrow as pa
    import pyarrow.parquet as pq

    # Fitting tries many models and warns about the ones it drops.
    warnings.filterwarnings("ignore")

    try:
        rows, series_type, time_type = _read(input_path, series, time, value)
        times = {key: [at for at, _ in points] for key, points in rows.items()}
        step = find_step(times)
        season = season_length or usual_season(step)
        if model == "seasonal_naive" and season == 1:
            raise Refusal("seasonal_naive needs a season, and the time step suggests none; "
                          "set season_length")
        need = rows_needed("naive" if model == "auto" else model, season)
        for key, points in rows.items():
            if len(points) < need:
                raise Refusal(f"{_series_label(key)} has {len(points)} row(s); "
                              f"model {model} needs at least {need}")

        out_keys, out_times, out_models = [], [], []
        numbers: dict[str, list] = {c: [] for c in output_columns(levels)[1:]}
        for key, points in rows.items():
            y = np.array([v for _, v in points], dtype="float64")
            names = ranked(y, horizon, season) if model == "auto" else [model]
            try:
                name, got = fit_first(names, y, horizon, season, levels)
            except Refusal as e:
                raise Refusal(f"{_series_label(key)}: {e}")
            out_keys += [key] * horizon
            out_times += future_times(times[key], step, horizon)
            out_models += [name] * horizon
            numbers["forecast"] += got["mean"].tolist()
            for level in levels:
                numbers[f"lower_{level}"] += got[f"lo-{level}"].tolist()
                numbers[f"upper_{level}"] += got[f"hi-{level}"].tolist()
        columns = {}
        if series is not None:
            columns[series] = pa.array(out_keys, series_type)
        try:
            columns[time] = pa.array(out_times, time_type)
        except (pa.ArrowException, OverflowError) as e:
            raise Refusal(f"horizon {horizon} runs past what {time!r} ({time_type}) can hold: {e}")
        columns["model"] = pa.array(out_models, pa.string())
        for name, held in numbers.items():
            columns[name] = pa.array(held, pa.float64())
    except Refusal as e:
        return _refuse([str(e)])

    _write(pq, pa.table(columns), out)
    return 0


def _write(pq, table, out: str) -> None:
    """Write beside `out` and rename into place, so a failure leaves the old file."""
    fd, staged = tempfile.mkstemp(prefix=".statsforecast-", suffix=".parquet",
                                  dir=os.path.dirname(os.path.abspath(out)))
    os.close(fd)
    try:
        pq.write_table(table, staged, compression="zstd")
        os.replace(staged, out)
    except BaseException:
        if os.path.exists(staged):
            os.remove(staged)
        raise


def _refuse(lines: list[str]) -> int:
    for line in lines:
        print(f"statsforecast: {line}", file=sys.stderr)
    return 2


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="statsforecast_series.py")
    p.add_argument("--input", required=True)
    p.add_argument("--series")
    p.add_argument("--time", required=True)
    p.add_argument("--value", required=True)
    p.add_argument("--horizon", type=int, required=True)
    p.add_argument("--model", choices=MODELS, default=DEFAULT_MODEL)
    p.add_argument("--season-length", type=int)
    p.add_argument("--level", type=int, action="append", dest="levels")
    p.add_argument("--out", required=True)
    args = p.parse_args(argv)
    return run(input_path=args.input, series=args.series, time=args.time, value=args.value,
               horizon=args.horizon, model=args.model, season_length=args.season_length,
               levels=args.levels, out=args.out)


if __name__ == "__main__":
    sys.exit(main())
