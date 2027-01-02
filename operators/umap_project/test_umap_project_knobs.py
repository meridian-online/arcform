# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "umap-learn>=0.5,<0.6",
#   "numpy>=1.26,<3",
#   "duckdb>=2,<3",
# ]
# ///
"""End to end for the knobs: each one moves the map the way its name says.

WHY BYTES ARE NOT ENOUGH. `the_knobs_a_manifest_sets_change_the_map_not_just_the_argv`
in `tests/umap_project.rs` asserts that a knobbed projection's bytes differ from the
default's. Any UMAP keyword moves the bytes, so a script that handed the manifest's
`min_dist` to `set_op_mix_ratio` (a real keyword that also takes a float in `[0, 1)`)
passes it. These tests assert the DIRECTION the layout moves as a knob moves, which a
value routed to the wrong keyword does not reproduce.

WHAT EACH TEST MEASURES, and what it was measured against. Both properties were checked
against the unmutated script and against a copy with the knob misrouted, on 2026-12-19:

- `min_dist`: the mean distance from each point to its nearest neighbour on the map,
  divided by the mean distance between all pairs, so the layout's overall scale cancels.
  It rose 0.0063, 0.0085, 0.0179, 0.0289 as `min_dist` went 0.0, 0.1, 0.5, 0.9. With the
  value sent to `set_op_mix_ratio` and `min_dist` left at the default it read 0.0081,
  0.0087, 0.0073, 0.0088: no direction at all.
- `metric`: rows at four magnitudes along four directions. Under euclidean a row's
  nearest neighbour on the map shares its magnitude (1.0 of rows); under cosine,
  which reads only direction, almost none do (0.004). With `metric` ignored, cosine also
  read 1.0.

`neighbors` has no test here, on purpose: no property tried separated a correct route
from a wrong one. See docs/ARCHITECTURE.md ("umap_project@1", knob verification).

ONE PROCESS. `main()` is called with a patched `sys.argv`, as in
`test_umap_project_fit.py`, so numba compiles UMAP once for all six fits.

Run: `uv run operators/umap_project/test_umap_project_knobs.py`. Needs `uv`; CI runs it
in the `test-uv-operators` job.
"""
from __future__ import annotations

import importlib.util
import math
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def _load():
    spec = importlib.util.spec_from_file_location(
        "umap_project_under_test", HERE / "umap_project.py"
    )
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


# Loaded before numpy and duckdb are imported: the operator pins every thread count to
# one at import, and numpy, numba and DuckDB each read theirs once, at their own import.
# Loaded after them, the fits here would run under multi-threaded BLAS, unlike the
# operator under `uv run`.
up = _load()

import duckdb  # noqa: E402
import numpy as np  # noqa: E402


def _write(path: Path, columns: list[str], rows) -> None:
    con = duckdb.connect()
    con.execute("SET threads TO 1")
    con.execute("SET preserve_insertion_order TO true")
    typed = ", ".join(f"{c} DOUBLE" for c in columns)
    con.execute(f"CREATE TABLE t (name VARCHAR, grp INTEGER, {typed})")
    marks = ", ".join("?" for _ in range(len(columns) + 2))
    con.executemany(f"INSERT INTO t VALUES ({marks})", rows)
    con.execute(f"COPY (SELECT * FROM t ORDER BY name) TO '{path.as_posix()}' (FORMAT parquet)")


def _project(source: Path, out: Path, columns: list[str], **knobs) -> tuple[np.ndarray, np.ndarray]:
    """One invocation of the operator, in this process. Returns each row's place on the
    map and its group, in name order."""
    argv = ["umap_project.py", "--input", str(source), "--out", str(out)]
    for column in columns:
        argv += ["--column", column]
    for flag, value in knobs.items():
        argv += [f"--{flag.replace('_', '-')}", str(value)]
    saved, sys.argv = sys.argv, argv
    try:
        up.main()
    finally:
        sys.argv = saved
    rows = duckdb.connect().execute(
        f"SELECT projection_x, projection_y, grp FROM read_parquet('{out.as_posix()}') ORDER BY name"
    ).fetchall()
    return np.array([(x, y) for x, y, _ in rows]), np.array([g for _, _, g in rows])


def _distances(points: np.ndarray) -> np.ndarray:
    return np.sqrt(((points[:, None, :] - points[None, :, :]) ** 2).sum(-1))


def _nearest(points: np.ndarray) -> np.ndarray:
    d = _distances(points)
    np.fill_diagonal(d, np.inf)
    return d.argmin(1)


def _packing(points: np.ndarray) -> float:
    """Mean nearest-neighbour distance over mean pairwise distance: how far apart points
    sit locally, with the map's overall scale divided out."""
    d = _distances(points)
    mean_pair = d[np.triu_indices(len(points), 1)].mean()
    np.fill_diagonal(d, np.inf)
    return float(d.min(1).mean() / mean_pair)


class EachKnobMovesTheMapTheWayItsNameSaysTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory()
        cls.dir = Path(cls._tmp.name)

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def test_a_larger_min_dist_spreads_neighbouring_points_further_apart(self) -> None:
        # Four clusters of 60 in three dimensions: a structure UMAP packs tightly at a
        # small min_dist and spreads at a large one.
        source = self.dir / "clusters.parquet"
        centres = [(0.0, 0.0), (10.0, 0.0), (0.0, 10.0), (10.0, 10.0)]
        rows = []
        for i in range(240):
            cx, cy = centres[i % 4]
            rows.append(
                (
                    f"r{i:04d}",
                    i % 4,
                    cx + math.sin(i * 1.7) * 1.5,
                    cy + math.cos(i * 2.3) * 1.5,
                    math.sin(i * 0.37) * 1.5,
                )
            )
        _write(source, ["a", "b", "c"], rows)

        settings = [0.0, 0.1, 0.5, 0.9]
        packing = []
        for min_dist in settings:
            points, _ = _project(
                source, self.dir / f"min_dist_{min_dist}.parquet", ["a", "b", "c"], min_dist=min_dist
            )
            packing.append(_packing(points))

        said = ", ".join(f"min_dist {m}: {p:.4f}" for m, p in zip(settings, packing))
        for lower, higher in zip(packing, packing[1:]):
            self.assertLess(
                lower,
                higher,
                f"nearest-neighbour spacing did not rise with min_dist ({said}); the "
                "manifest's min_dist is not reaching UMAP's min_dist",
            )
        self.assertGreater(
            packing[-1],
            2 * packing[0],
            f"min_dist 0.9 should spread points well over twice as far apart as 0.0 ({said})",
        )

    def test_cosine_places_rows_by_direction_and_euclidean_by_position(self) -> None:
        # Four directions, each at magnitudes 1, 10, 100 and 1000; `grp` is the
        # magnitude. Euclidean distance separates the magnitudes; cosine distance
        # ignores them and reads only the angle.
        source = self.dir / "directions.parquet"
        rows = []
        for i in range(240):
            direction, magnitude = i % 4, (i // 4) % 4
            angle = direction * math.pi / 8 + math.sin(i * 1.3) * 0.03
            scale = 10.0**magnitude
            rows.append((f"r{i:04d}", magnitude, scale * math.cos(angle), scale * math.sin(angle)))
        _write(source, ["x", "y"], rows)

        shared = {}
        for metric in ["euclidean", "cosine"]:
            points, magnitude = _project(
                source, self.dir / f"metric_{metric}.parquet", ["x", "y"], metric=metric
            )
            shared[metric] = float((magnitude == magnitude[_nearest(points)]).mean())

        said = f"rows whose nearest neighbour shares their magnitude: {shared}"
        self.assertGreater(shared["euclidean"], 0.9, said)
        self.assertLess(
            shared["cosine"],
            0.5,
            f"{said}; under cosine, magnitude should not decide a row's neighbours, so "
            "the manifest's metric is not reaching UMAP's metric",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
