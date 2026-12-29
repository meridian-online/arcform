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
"""find_topics -- arcform operator `find_topics@1`: discover topics across texts with LDA.

Everything dataset-specific arrives from the Protocol's `with:`: the Parquet of texts,
the text column, optional document id column, number of topics and vocabulary settings.
The script holds no source's columns.

    find_topics.py --input PATH --column COL [--id COL] --topics N
                   [--top-words N] [--max-features N] [--min-df N] [--max-df F]
                   [--stop-words english|none] [--max-iter N] [--seed N]
                   --out PATH --weights PATH

It writes two Parquet files:

  * `--out`: one row per (topic, rank), with `topic` (1..N, ordered most prevalent
    first), `rank` (1..top_words), `term` and `weight` (the term's normalised weight
    within the topic).
  * `--weights`: one row per (document, topic), with the document's `id` column (or
    0-based `row_index` when `--id` is unset), `topic` (1..N) and `weight` (the
    document's mixture weight in [0, 1], summing to 1 per document).

Exit 0 on success; exit 2 with one stderr line per refusal. Option validation and
topic ranking helpers are importable with the standard library alone so CI's `operators`
job tests them without `uv`; scikit-learn, numpy and pyarrow load inside `run()`.

Why this runs in Python under uv: arc's vetted DuckDB extensions hold no topic
modelling, and crates.io has no maintained latent Dirichlet allocation crate.
"""
from __future__ import annotations

import os

for _var in (
    "OMP_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "MKL_NUM_THREADS",
    "NUMEXPR_NUM_THREADS",
    "VECLIB_MAXIMUM_THREADS",
):
    os.environ[_var] = "1"

import argparse
import math
import sys
import tempfile

STOP_WORDS = ("english", "none")
DEFAULT_STOP_WORDS = "english"
DEFAULT_TOP_WORDS = 10
DEFAULT_MAX_FEATURES = 5000
DEFAULT_MIN_DF = 2
DEFAULT_MAX_DF = 0.95
DEFAULT_MAX_ITER = 20
DEFAULT_SEED = 123456
MAX_SEED = 2**32 - 1

WEIGHTS_FIXED_COLUMNS = ("topic", "weight")


class Refusal(Exception):
    """The data cannot be modelled as asked; the message says why."""


def option_problems(
    column: str,
    id_col: str | None,
    topics: int,
    top_words: int,
    max_features: int | None,
    min_df: int,
    max_df: float,
    stop_words: str,
    max_iter: int,
    seed: int,
) -> list[str]:
    """One message per setting that can be refused without reading the table."""
    problems: list[str] = []
    if not column:
        problems.append("column is empty")
    if id_col is not None:
        if not id_col:
            problems.append("id is empty")
        elif column and id_col == column:
            problems.append(f"id and column both name {column!r}")
        elif id_col.lower() in WEIGHTS_FIXED_COLUMNS:
            problems.append(
                f"id {id_col!r} has the name of a column written to weights; "
                "rename it in a SQL step first"
            )
    if topics < 2:
        problems.append(f"topics {topics} must be at least 2")
    if top_words < 1:
        problems.append(f"top_words {top_words} must be at least 1")
    if max_features is not None and max_features < 1:
        problems.append(f"max_features {max_features} must be at least 1")
    if min_df < 1:
        problems.append(f"min_df {min_df} must be at least 1")
    if not math.isfinite(max_df) or not (0.0 < max_df <= 1.0):
        problems.append(f"max_df {max_df} must be in (0, 1]")
    if stop_words not in STOP_WORDS:
        problems.append(f"stop_words {stop_words!r} must be one of {', '.join(STOP_WORDS)}")
    if max_iter < 1:
        problems.append(f"max_iter {max_iter} must be at least 1")
    if not (0 <= seed <= MAX_SEED):
        problems.append(f"seed {seed} must be between 0 and {MAX_SEED}")
    return problems


def rank_topics(
    doc_totals: list[float],
    term_weights: list[list[tuple[str, float]]],
) -> list[int]:
    """Order raw topic indices most prevalent first, breaking ties by top term then index.

    `doc_totals[k]` is the sum of document weights for raw topic `k`.
    `term_weights[k]` is the sorted list of `(term, weight)` pairs for raw topic `k`,
    highest weight first.
    """
    return sorted(
        range(len(doc_totals)),
        key=lambda k: (
            -round(doc_totals[k], 12),
            term_weights[k][0][0] if term_weights[k] else "",
            k,
        ),
    )


def top_terms_for_topic(
    terms: list[str],
    weights: list[float],
    limit: int,
) -> list[tuple[str, float]]:
    """Normalised `(term, weight)` pairs for one topic, highest weight first.

    Ties in weight break alphabetically by term so output order never depends on
    floating-point quirks or hash iteration.
    """
    total = sum(weights)
    if total <= 0.0 or not math.isfinite(total):
        raise Refusal("topic component weights are empty or non-finite")
    normed = [(term, float(w) / total) for term, w in zip(terms, weights, strict=True)]
    normed.sort(key=lambda pair: (-pair[1], pair[0]))
    return normed[:limit]


def _check_id_type(pa, arrow_type, col_name: str) -> None:
    """Accept plain scalar identifier types (no floats, no nested containers)."""
    t = pa.types
    if t.is_dictionary(arrow_type):
        arrow_type = arrow_type.value_type
    allowed = (
        t.is_string(arrow_type)
        or t.is_large_string(arrow_type)
        or t.is_string_view(arrow_type)
        or t.is_integer(arrow_type)
        or t.is_boolean(arrow_type)
        or t.is_date(arrow_type)
        or t.is_timestamp(arrow_type)
    )
    if not allowed:
        raise Refusal(
            f"id column {col_name!r} has type {arrow_type}; use text, an integer, "
            "a date or a timestamp"
        )


def _check_text_type(pa, arrow_type, col_name: str) -> None:
    t = pa.types
    if t.is_dictionary(arrow_type):
        arrow_type = arrow_type.value_type
    if not (t.is_string(arrow_type) or t.is_large_string(arrow_type) or t.is_string_view(arrow_type)):
        raise Refusal(f"column {col_name!r} has type {arrow_type}; expected text (string)")


def _read(path: str, column: str, id_col: str | None):
    """Read `(ids_array, texts)` from `path`, sorted by `id` when `id_col` is given.

    Sorting and deduplication stay in Arrow (`pyarrow.compute`) rather than converting
    ids through Python objects, so nanosecond timestamps (`timestamp[ns]`) and other
    Arrow scalar types survive intact without pandas or precision loss.
    """
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    try:
        # partitioning=None: a folder named `year=2024` must not add a column.
        table = pq.read_table(path, partitioning=None)
    except (OSError, pa.ArrowException) as e:
        raise Refusal(f"input {path} cannot be read as Parquet: {e}")

    if table.column_names.count(column) != 1:
        raise Refusal(f"the table has no column {column!r}")
    text_field = table.schema.field(column)
    _check_text_type(pa, text_field.type, column)

    if table.num_rows == 0:
        raise Refusal("the input table has no rows")

    raw_texts = table.column(column).to_pylist()
    null_texts = sum(1 for v in raw_texts if v is None)
    if null_texts:
        raise Refusal(
            f"{null_texts} rows have a NULL {column!r}; filter or fill them in a SQL step first"
        )

    if id_col is not None:
        if table.column_names.count(id_col) != 1:
            raise Refusal(f"the table has no column {id_col!r}")
        id_field = table.schema.field(id_col)
        _check_id_type(pa, id_field.type, id_col)
        id_arr = table.column(id_col).combine_chunks()
        if id_arr.null_count:
            raise Refusal(
                f"{id_arr.null_count} rows have a NULL {id_col!r}; filter them in a SQL step first"
            )
        indices = pc.sort_indices(id_arr)
        ids_array = pc.take(id_arr, indices)
        n = len(ids_array)
        if n > 1:
            same_as_next = pc.equal(ids_array.slice(0, n - 1), ids_array.slice(1))
            if pc.any(same_as_next).as_py():
                dup_idx = same_as_next.to_pylist().index(True)
                dup_text = ids_array.slice(dup_idx, 1).cast(pa.string())[0].as_py()
                raise Refusal(
                    f"id column {id_col!r} repeats {dup_text!r}; each document needs one id"
                )
        order = indices.to_pylist()
        texts = [str(raw_texts[i]) for i in order]
    else:
        ids_array = pa.array(range(len(raw_texts)), pa.int64())
        texts = [str(v) for v in raw_texts]

    return ids_array, texts


def run(
    *,
    input_path: str,
    column: str,
    id_col: str | None,
    topics: int,
    top_words: int = DEFAULT_TOP_WORDS,
    max_features: int | None = DEFAULT_MAX_FEATURES,
    min_df: int = DEFAULT_MIN_DF,
    max_df: float = DEFAULT_MAX_DF,
    stop_words: str = DEFAULT_STOP_WORDS,
    max_iter: int = DEFAULT_MAX_ITER,
    seed: int = DEFAULT_SEED,
    out: str,
    weights_out: str,
) -> int:
    problems = option_problems(
        column=column,
        id_col=id_col,
        topics=topics,
        top_words=top_words,
        max_features=max_features,
        min_df=min_df,
        max_df=max_df,
        stop_words=stop_words,
        max_iter=max_iter,
        seed=seed,
    )
    if problems:
        return _refuse(problems)

    import numpy as np
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq
    from sklearn.decomposition import LatentDirichletAllocation
    from sklearn.feature_extraction.text import CountVectorizer

    try:
        ids_array, texts = _read(input_path, column, id_col)
        n_docs = len(texts)
        if n_docs < topics:
            raise Refusal(
                f"found {n_docs} documents, fewer than the {topics} topics requested"
            )
        if min_df > n_docs:
            raise Refusal(
                f"min_df ({min_df}) exceeds the document count ({n_docs})"
            )

        vectorizer = CountVectorizer(
            max_features=max_features,
            min_df=min_df,
            max_df=max_df,
            stop_words=None if stop_words == "none" else "english",
        )
        try:
            dtm = vectorizer.fit_transform(texts)
        except ValueError as e:
            raise Refusal(f"could not build a vocabulary from {column!r}: {e}")

        terms = vectorizer.get_feature_names_out().tolist()
        if not terms or dtm.nnz == 0:
            raise Refusal(
                f"no terms remained in {column!r} after filtering; lower min_df or set stop_words to none"
            )

        lda = LatentDirichletAllocation(
            n_components=topics,
            max_iter=max_iter,
            learning_method="batch",
            random_state=seed,
            n_jobs=1,
        )
        doc_topic = np.asarray(lda.fit_transform(dtm), dtype="float64")
        components = np.asarray(lda.components_, dtype="float64")
        if not (np.all(np.isfinite(doc_topic)) and np.all(np.isfinite(components))):
            raise Refusal("topic model produced non-finite weights")

        per_topic_terms = [
            top_terms_for_topic(terms, components[k].tolist(), top_words)
            for k in range(topics)
        ]
        doc_totals = doc_topic.sum(axis=0).tolist()
        order = rank_topics(doc_totals, per_topic_terms)

        topic_ids: list[int] = []
        topic_ranks: list[int] = []
        topic_terms: list[str] = []
        topic_weights: list[float] = []
        for new_num, raw_idx in enumerate(order, start=1):
            for rank_num, (term, weight) in enumerate(per_topic_terms[raw_idx], start=1):
                topic_ids.append(new_num)
                topic_ranks.append(rank_num)
                topic_terms.append(term)
                topic_weights.append(weight)

        topics_table = pa.table(
            {
                "topic": pa.array(topic_ids, pa.int32()),
                "rank": pa.array(topic_ranks, pa.int32()),
                "term": pa.array(topic_terms, pa.string()),
                "weight": pa.array(topic_weights, pa.float64()),
            }
        )

        id_col_out = id_col if id_col is not None else "row_index"
        repeat_indices: list[int] = []
        w_topics: list[int] = []
        w_weights: list[float] = []
        for doc_idx in range(n_docs):
            for new_num, raw_idx in enumerate(order, start=1):
                repeat_indices.append(doc_idx)
                w_topics.append(new_num)
                w_weights.append(float(doc_topic[doc_idx, raw_idx]))

        weights_table = pa.table(
            {
                id_col_out: pc.take(ids_array, pa.array(repeat_indices, pa.int64())),
                "topic": pa.array(w_topics, pa.int32()),
                "weight": pa.array(w_weights, pa.float64()),
            }
        )
    except Refusal as e:
        return _refuse([str(e)])

    _write_pair(pq, (topics_table, out), (weights_table, weights_out))
    return 0


def _write_pair(pq, first: tuple, second: tuple) -> None:
    """Stage both Parquet files before renaming either into place."""
    staged: list[tuple[str, str]] = []
    try:
        for table, dest in (first, second):
            parent = os.path.dirname(os.path.abspath(dest))
            os.makedirs(parent, exist_ok=True)
            fd, tmp = tempfile.mkstemp(prefix=".find_topics-", suffix=".parquet", dir=parent)
            os.close(fd)
            staged.append((tmp, dest))
            pq.write_table(table, tmp, compression="zstd")
        for tmp, dest in staged:
            os.replace(tmp, dest)
    except BaseException:
        for tmp, _ in staged:
            if os.path.exists(tmp):
                os.remove(tmp)
        raise


def _refuse(lines: list[str]) -> int:
    for line in lines:
        print(f"find_topics: {line}", file=sys.stderr)
    return 2


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="find_topics.py")
    p.add_argument("--input", required=True)
    p.add_argument("--column", required=True)
    p.add_argument("--id", dest="id_col")
    p.add_argument("--topics", type=int, required=True)
    p.add_argument("--top-words", type=int, default=DEFAULT_TOP_WORDS)
    p.add_argument("--max-features", type=int, default=DEFAULT_MAX_FEATURES)
    p.add_argument("--min-df", type=int, default=DEFAULT_MIN_DF)
    p.add_argument("--max-df", type=float, default=DEFAULT_MAX_DF)
    p.add_argument("--stop-words", choices=STOP_WORDS, default=DEFAULT_STOP_WORDS)
    p.add_argument("--max-iter", type=int, default=DEFAULT_MAX_ITER)
    p.add_argument("--seed", type=int, default=DEFAULT_SEED)
    p.add_argument("--out", required=True)
    p.add_argument("--weights", required=True)
    args = p.parse_args(argv)
    return run(
        input_path=args.input,
        column=args.column,
        id_col=args.id_col,
        topics=args.topics,
        top_words=args.top_words,
        max_features=args.max_features,
        min_df=args.min_df,
        max_df=args.max_df,
        stop_words=args.stop_words,
        max_iter=args.max_iter,
        seed=args.seed,
        out=args.out,
        weights_out=args.weights,
    )


if __name__ == "__main__":
    sys.exit(main())
