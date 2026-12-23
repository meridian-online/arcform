# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "scikit-surprise==1.1.5",
#   "numpy==2.5.5",
#   "pyarrow==26.0.1",
#   "scipy==1.18.1",
# ]
# ///
"""recommend -- arcform operator `recommend@1`: predict ratings and recommend items.

Everything dataset-specific arrives from the Protocol's `with:`: the ratings table, the
columns that hold the user, the item and the rating, and the algorithm. The script holds
no source's columns.

    recommend.py --ratings PATH --user COL --item COL --rating COL
                 [--algorithm A] [--factors N] [--epochs N] [--neighbours N]
                 [--seed N] [--top-n N] --out PATH
                 [--pairs PATH] [--predictions PATH]

It learns from the ratings and writes to `--out` the items each user has not rated that
the model rates highest: the user, the item, `rank` and `predicted_rating`. With
`--predictions` it also writes a predicted rating for every row of `--pairs`, or, without
`--pairs`, for every pair of a known user and a known item that has no rating.

Exit 0 on success; exit 2 with one stderr line per refusal. The refusals decided from the
settings and the column types are importable with the standard library alone, so they are
tested without Surprise: the packages load inside `run()`.

Why this runs in Python under uv: none of arc's vetted DuckDB extensions does
collaborative filtering, and no Rust crate in wide use does.
"""
from __future__ import annotations

import argparse
import math
import os
import sys
import tempfile
from collections import Counter

ALGORITHMS = ("knn", "nmf", "svd")
DEFAULT_ALGORITHM = "svd"
DEFAULT_SEED = 123456
DEFAULT_TOP_N = 10
# numpy's legacy generator, which Surprise draws from, takes a 32-bit seed.
MAX_SEED = 2**32 - 1
RANK = "rank"
PREDICTED = "predicted_rating"


class Refusal(Exception):
    """The ratings cannot be learnt from as asked; the message says why."""


def option_problems(user: str, item: str, rating: str, algorithm: str, factors: int | None,
                    epochs: int | None, neighbours: int | None, seed: int, top_n: int,
                    pairs: str | None, predictions: str | None) -> list[str]:
    """One message per setting that can be refused without reading a table."""
    problems = []
    for key, col in (("user", user), ("item", item), ("rating", rating)):
        if col == "":
            problems.append(f"{key} is empty")
    for col, n in Counter((user, item, rating)).items():
        if n > 1 and col:
            problems.append(f"column {col!r} is named for more than one of user, item and rating")
    for col in (user, item):
        # DuckDB reads `Rank` and `rank` as one name, so case does not tell them apart.
        if col.lower() in (RANK, PREDICTED):
            problems.append(f"column {col!r} has the name of a column the step writes; "
                            "rename it in a SQL step first")
    if algorithm == "knn":
        for key, n in (("factors", factors), ("epochs", epochs)):
            if n is not None:
                problems.append(f"{key} is set, but knn learns no factors")
    elif neighbours is not None:
        problems.append(f"neighbours is set, but {algorithm} uses no neighbours")
    for key, n in (("factors", factors), ("epochs", epochs), ("neighbours", neighbours),
                   ("top_n", top_n)):
        if n is not None and n < 1:
            problems.append(f"{key} {n} must be at least 1")
    if not 0 <= seed <= MAX_SEED:
        problems.append(f"seed {seed} must be between 0 and {MAX_SEED}")
    if pairs is not None and predictions is None:
        problems.append("pairs is set without predictions, so its ratings would be written nowhere")
    return problems


def _is_id(type_name: str) -> bool:
    """Whether a column of this Arrow type can name a user or an item."""
    return not type_name.startswith(
        ("float", "double", "halffloat", "list", "large_list", "fixed_size_list", "struct", "map",
         "null"))


def _is_number(type_name: str) -> bool:
    return type_name.startswith(("int", "uint", "float", "double", "halffloat", "decimal"))


def table_problems(ratings: dict[str, str], pairs: dict[str, str] | None, user: str,
                   item: str, rating: str) -> list[str]:
    """One message per column that is missing or of the wrong type. Each table maps a
    column's name to its Arrow type, as text."""
    problems = []
    for key, col in (("user", user), ("item", item)):
        if col not in ratings:
            problems.append(f"the ratings table has no {key} column {col!r}")
            continue
        if not _is_id(ratings[col]):
            problems.append(f"{key} {col!r} is {ratings[col]}; cast it to text or an integer "
                            "in a SQL step first")
        if pairs is not None and col not in pairs:
            problems.append(f"the pairs table has no {key} column {col!r}")
        elif pairs is not None and pairs[col] != ratings[col]:
            problems.append(f"{key} {col!r} is {ratings[col]} in the ratings table and "
                            f"{pairs[col]} in the pairs table")
    if rating not in ratings:
        problems.append(f"the ratings table has no rating column {rating!r}")
    elif not _is_number(ratings[rating]):
        problems.append(f"rating {rating!r} is {ratings[rating]}; it must be a number")
    for col in pairs or {}:
        if col.lower() == PREDICTED:
            problems.append(f"the pairs table already has a column {col!r}; "
                            "rename it in a SQL step first")
    return problems


class Model:
    """A fitted Surprise algorithm, asked for a whole user's scores at once.

    Users and items are the numbers Surprise gave them, which are their places in
    `users` and `items`.
    """

    def __init__(self, algorithm: str, rows: list[tuple], factors, epochs, neighbours, seed):
        import numpy as np
        import surprise

        self.np = np
        self.low = min(r for _, _, r in rows)
        self.high = max(r for _, _, r in rows)
        # Surprise builds its training set from (user, item, rating, timestamp) tuples.
        # Its documented loader wants a pandas frame, only to turn it into these.
        held = surprise.dataset.Dataset(surprise.Reader(rating_scale=(self.low, self.high)))
        self.train = held.construct_trainset([(u, i, r, None) for u, i, r in rows])
        self.users = [self.train.to_raw_uid(u) for u in range(self.train.n_users)]
        self.items = [self.train.to_raw_iid(i) for i in range(self.train.n_items)]
        if algorithm == "knn":
            self.algo = surprise.KNNBaseline(
                k=neighbours or 40,
                sim_options={"name": "pearson_baseline", "user_based": False},
                verbose=False,
            )
        else:
            options = {"random_state": seed}
            if factors is not None:
                options["n_factors"] = factors
            if epochs is not None:
                options["n_epochs"] = epochs
            self.algo = (surprise.SVD if algorithm == "svd" else surprise.NMF)(**options)
        self.algorithm = algorithm
        self.algo.fit(self.train)

    def scores(self, user: int):
        """The model's rating of every item for `user`, before it is held to the scale."""
        a = self.algo
        if self.algorithm == "svd":
            return self.train.global_mean + a.bu[user] + a.bi + a.qi @ a.pu[user]
        if self.algorithm == "nmf":
            return a.qi @ a.pu[user]
        raw = self.users[user]
        return self.np.array([a.predict(raw, i, clip=False).est for i in self.items])

    def unrated(self, user: int):
        """The items `user` has not rated, as numbers, in order."""
        rated = self.np.zeros(len(self.items), dtype=bool)
        rated[[i for i, _ in self.train.ur[user]]] = True
        return self.np.flatnonzero(~rated)

    def predict(self, user, item) -> float:
        """One pair's rating, by raw id. Surprise falls back to what it knows of the user
        or the item, and to the mean rating when it knows neither."""
        return float(self.algo.predict(user, item, clip=False).est)


def run(*, ratings_path, user, item, rating, algorithm, factors, epochs, neighbours, seed,
        top_n, out, pairs_path, predictions_path) -> int:
    problems = option_problems(user, item, rating, algorithm, factors, epochs, neighbours,
                               seed, top_n, pairs_path, predictions_path)
    if problems:
        return _refuse(problems)

    # One thread for the linear algebra under numpy, set before it loads: a sum split
    # between threads can round differently from run to run.
    for name in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS",
                 "VECLIB_MAXIMUM_THREADS"):
        os.environ[name] = "1"
    import numpy as np
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    def read(path: str, what: str):
        try:
            # partitioning=None: a folder named `year=2024` must not add a column.
            table = pq.read_table(path, partitioning=None)
        except (OSError, pa.ArrowException) as e:
            raise Refusal(f"{what} {path} cannot be read as Parquet: {e}")
        # Text a writer stored as a dictionary is still text.
        for at, field in enumerate(table.schema):
            if pa.types.is_dictionary(field.type) and field.name in (user, item):
                table = table.set_column(at, field.name,
                                         table.column(at).cast(field.type.value_type))
        return table

    def types(table) -> dict[str, str]:
        return {f.name: str(f.type) for f in table.schema}

    def no_nulls(table, what: str, columns) -> None:
        for col in columns:
            nulls = table.column(col).null_count
            if nulls:
                raise Refusal(f"{nulls} rows of the {what} table have a NULL {col!r}; "
                              "filter them out in a SQL step first")

    try:
        ratings = read(ratings_path, "ratings")
        pairs = read(pairs_path, "pairs") if pairs_path is not None else None
        problems = table_problems(types(ratings), types(pairs) if pairs is not None else None,
                                  user, item, rating)
        if problems:
            return _refuse(problems)
        if ratings.num_rows == 0:
            raise Refusal("the ratings table has no rows")
        no_nulls(ratings, "ratings", (user, item, rating))
        if pairs is not None:
            no_nulls(pairs, "pairs", (user, item))

        # Training visits the ratings in order, so they are sorted first: the same
        # ratings give the same model whatever order the file holds them in.
        rows = sorted(zip(
            ratings.column(user).to_pylist(),
            ratings.column(item).to_pylist(),
            pc.cast(ratings.column(rating), pa.float64(), safe=False).to_pylist(),
        ))
        if not all(math.isfinite(r) for _, _, r in rows):
            raise Refusal(f"rating {rating!r} holds NaN or infinity; filter it out in a SQL step first")
        for (u, i, _), (v, j, _) in zip(rows, rows[1:]):
            if (u, i) == (v, j):
                raise Refusal(f"user {u!r} has more than one rating of item {i!r}; "
                              "aggregate them in a SQL step first")
        if algorithm == "nmf" and min(r for _, _, r in rows) < 0:
            raise Refusal("nmf cannot learn from a negative rating; use svd or knn")

        try:
            with np.errstate(all="ignore"):
                model = Model(algorithm, rows, factors, epochs, neighbours, seed)
        except ZeroDivisionError as e:
            raise Refusal(f"{algorithm} could not be fitted to these ratings: {e}")

        # The items in the order of their own ids, which settles ties in the ranking.
        order = np.array(sorted(range(len(model.items)), key=model.items.__getitem__))
        place = np.empty_like(order)
        place[order] = np.arange(len(order))

        every = predictions_path is not None and pairs is None
        top = ([], [], [], [])
        rest = ([], [], [])
        for u in sorted(range(len(model.users)), key=model.users.__getitem__):
            unrated = model.unrated(u)
            if not len(unrated):
                continue
            unrated = unrated[np.argsort(place[unrated])]
            scores = model.scores(u)[unrated]
            if not np.isfinite(scores).all():
                raise Refusal(f"{algorithm} gave ratings that are not numbers; try fewer "
                              "factors or another algorithm")
            # Ranked by the score itself: held to the scale, the best items would tie.
            best = np.argsort(-scores, kind="stable")[:top_n]
            held = np.clip(scores, model.low, model.high)
            top[0].append(np.full(len(best), u))
            top[1].append(unrated[best])
            top[2].append(np.arange(1, len(best) + 1))
            top[3].append(held[best])
            if every:
                rest[0].append(np.full(len(unrated), u))
                rest[1].append(unrated)
                rest[2].append(held)

        user_ids = pa.array(model.users, ratings.schema.field(user).type)
        item_ids = pa.array(model.items, ratings.schema.field(item).type)

        def joined(parts, kind):
            return np.concatenate(parts).astype(kind) if parts else np.empty(0, dtype=kind)

        def ids(held, parts):
            return held.take(pa.array(joined(parts, "int64")))

        writes = [(out, pa.table({
            user: ids(user_ids, top[0]),
            item: ids(item_ids, top[1]),
            RANK: pa.array(joined(top[2], "int64")),
            PREDICTED: pa.array(joined(top[3], "float64")),
        }))]
        if every:
            writes.append((predictions_path, pa.table({
                user: ids(user_ids, rest[0]),
                item: ids(item_ids, rest[1]),
                PREDICTED: pa.array(joined(rest[2], "float64")),
            })))
        elif pairs is not None:
            guesses = [
                model.predict(u, i)
                for u, i in zip(pairs.column(user).to_pylist(), pairs.column(item).to_pylist())
            ]
            # Checked before they are held to the scale, which would hide a NaN.
            if not all(map(math.isfinite, guesses)):
                raise Refusal(f"{algorithm} gave ratings that are not numbers; try fewer "
                              "factors or another algorithm")
            guesses = [min(model.high, max(model.low, g)) for g in guesses]
            writes.append((predictions_path,
                           pairs.append_column(PREDICTED, pa.array(guesses, pa.float64()))))
    except Refusal as e:
        return _refuse([str(e)])

    _write(pq, writes)
    return 0


def _write(pq, writes: list[tuple]) -> None:
    """Write every table beside its path, then rename them all into place, so a failed
    write leaves the old files."""
    staged = []
    try:
        for path, table in writes:
            fd, temp = tempfile.mkstemp(prefix=".recommend-", suffix=".parquet",
                                        dir=os.path.dirname(os.path.abspath(path)))
            os.close(fd)
            staged.append((temp, path))
            pq.write_table(table, temp, compression="zstd")
        for temp, path in staged:
            os.replace(temp, path)
    finally:
        for temp, _ in staged:
            if os.path.exists(temp):
                os.remove(temp)


def _refuse(lines: list[str]) -> int:
    for line in lines:
        print(f"recommend: {line}", file=sys.stderr)
    return 2


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="recommend.py")
    p.add_argument("--ratings", required=True)
    p.add_argument("--user", required=True)
    p.add_argument("--item", required=True)
    p.add_argument("--rating", required=True)
    p.add_argument("--algorithm", choices=ALGORITHMS, default=DEFAULT_ALGORITHM)
    p.add_argument("--factors", type=int)
    p.add_argument("--epochs", type=int)
    p.add_argument("--neighbours", type=int)
    p.add_argument("--seed", type=int, default=DEFAULT_SEED)
    p.add_argument("--top-n", type=int, default=DEFAULT_TOP_N)
    p.add_argument("--out", required=True)
    p.add_argument("--pairs")
    p.add_argument("--predictions")
    a = p.parse_args(argv)
    return run(ratings_path=a.ratings, user=a.user, item=a.item, rating=a.rating,
               algorithm=a.algorithm, factors=a.factors, epochs=a.epochs,
               neighbours=a.neighbours, seed=a.seed, top_n=a.top_n, out=a.out,
               pairs_path=a.pairs, predictions_path=a.predictions)


if __name__ == "__main__":
    sys.exit(main())
