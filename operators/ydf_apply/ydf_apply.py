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
"""ydf_apply -- arcform operator `ydf_apply@1`: score a table with a saved decision forest.

    ydf_apply.py --model DIR --score PATH --out PATH [--prediction-column COL]

It loads the YDF model directory `--model` (what `ydf@1` saves) and writes to `--out`
every row of `--score`, in the order the file holds them, plus a prediction column, and
for a classification model `<prediction column>_probability`, the probability the model
gives the predicted class. It never sees the training data.

A class comes back as text, whatever the type of the label the model learned: YDF keeps
the names of the classes and not the label's type.

Exit 0 on success; exit 2 with one stderr line per refusal, before anything is written.
`plan_problems` and `predicted` are importable with the standard library alone, so they
are tested without ydf: ydf and pyarrow load inside `main()`.
"""
from __future__ import annotations

import argparse
import os
import sys
import tempfile

DEFAULT_PREDICTION_COLUMN = "prediction"

# Files a directory YDF saved a model into always holds.
MODEL_MARKERS = ("data_spec.pb", "header.pb")


def _fits(kind: str, type_name: str) -> bool:
    """Whether a column of the Arrow type `type_name` can feed a feature YDF holds as
    `kind`. A kind not listed is left to YDF."""
    t = type_name.lower()
    if kind == "NUMERICAL":
        return t.startswith(("int", "uint", "float", "double", "halffloat", "decimal"))
    if kind == "BOOLEAN":
        return t == "bool"
    if kind == "CATEGORICAL":
        return not t.startswith(("float", "double", "halffloat", "decimal", "list", "struct"))
    if kind == "LIST":
        return t.startswith(("fixed_size_list", "list", "large_list"))
    return True


def _source_features(model, score_schema: dict[str, str]) -> dict[str, str]:
    """Map each Parquet source column the model reads to its expected kind, collapsing
    unstacked fixed-length list features back to their source list column."""
    from ydf.dataset.io import dataset_io

    ds = model.data_spec()
    unstacked_cols: dict[int, str] = {}
    for u in ds.unstackeds:
        for idx in range(u.begin_column_idx, u.begin_column_idx + u.size):
            unstacked_cols[idx] = u.original_name
    col_idx_by_name = {col.name: i for i, col in enumerate(ds.columns)}

    source_map: dict[str, str] = {}
    for feat in model.input_features():
        idx = col_idx_by_name.get(feat.name)
        if idx is not None and idx in unstacked_cols:
            source_map[unstacked_cols[idx]] = "LIST"
            continue
        if feat.name not in score_schema:
            parsed = dataset_io.parse_unrolled_feature_name(feat.name)
            if (
                parsed is not None
                and parsed[0] in score_schema
                and _fits("LIST", score_schema[parsed[0]])
            ):
                source_map[parsed[0]] = "LIST"
                continue
        source_map[feat.name] = feat.semantic.name
    return source_map


def plan_problems(
    features: dict[str, str],
    score: dict[str, str],
    classification: bool,
    prediction_column: str,
) -> list[str]:
    """One message per reason a model learned from `features` cannot score `score`.

    `features` maps each feature to the kind YDF holds it as, `score` each column to its
    Arrow type, as text.
    """
    problems: list[str] = []
    for name, kind in features.items():
        if name not in score:
            problems.append(f"the table to score has no feature column {name!r}")
        elif not _fits(kind, score[name]):
            problems.append(
                f"feature {name!r} is {score[name]} in the table to score and the model "
                f"learned it as {kind.lower()}"
            )
    added = [prediction_column]
    if classification:
        added.append(prediction_column + "_probability")
    for col in added:
        if col in score:
            problems.append(
                f"the table to score already has a column {col!r}; "
                "set prediction_column to another name"
            )
    return problems


def predicted(raw, classes: list[str] | None) -> tuple[list, list[float] | None]:
    """The prediction for each row of `raw`, and for classification the probability of it.

    `raw` is what the model's predict returns, as nested lists: one value per row for
    regression and binary classification (the probability of `classes[1]`), one list of
    class probabilities per row for more than two classes. A tie goes to the class
    listed first, as in `ydf@1`.
    """
    if classes is None:
        return [float(v) for v in raw], None
    labels, probabilities = [], []
    for row in raw:
        if isinstance(row, (list, tuple)):
            best = max(range(len(row)), key=lambda i: (row[i], -i))
            labels.append(classes[best])
            probabilities.append(float(row[best]))
        else:
            p = float(row)
            labels.append(classes[1] if p > 0.5 else classes[0])
            probabilities.append(p if p > 0.5 else 1.0 - p)
    return labels, probabilities


def _refuse(lines: list[str]) -> int:
    for line in lines:
        print(f"ydf_apply: {line}", file=sys.stderr)
    return 2


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="ydf_apply.py")
    p.add_argument("--model", required=True)
    p.add_argument("--score", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--prediction-column", default=DEFAULT_PREDICTION_COLUMN)
    args = p.parse_args(argv)
    return run(
        model_path=args.model,
        score_path=args.score,
        out=args.out,
        prediction_column=args.prediction_column,
    )


def run(*, model_path, score_path, out, prediction_column) -> int:
    """Load the model at `model_path`, apply it to `score_path` and write `out`."""
    refusals = []
    if not prediction_column:
        refusals.append("prediction_column is empty")
    if not all(os.path.isfile(os.path.join(model_path, m)) for m in MODEL_MARKERS):
        refusals.append(f"model {model_path} is not a directory holding a YDF model")
    if refusals:
        return _refuse(refusals)

    import pyarrow as pa
    import pyarrow.parquet as pq
    import ydf

    ydf.verbose(0)
    try:
        table = pq.read_table(score_path)
    except (OSError, pa.ArrowException) as e:
        return _refuse([f"score {score_path} cannot be read as Parquet: {e}"])
    try:
        model = ydf.load_model(model_path)
    except Exception as e:  # YDF raises its own C++ errors as several types.
        return _refuse([f"model {model_path} cannot be loaded: {e}"])
    task = model.task()
    if task not in (ydf.Task.CLASSIFICATION, ydf.Task.REGRESSION):
        return _refuse([f"the model's task is {task.name}, and only classification and regression are scored"])
    classification = task == ydf.Task.CLASSIFICATION
    score_schema = {f.name: str(f.type) for f in table.schema}
    features = _source_features(model, score_schema)
    problems = plan_problems(
        features,
        score_schema,
        classification,
        prediction_column,
    )
    if problems:
        return _refuse(problems)

    bool_nulls = [
        f"feature {feat.name!r} was trained without NULLs (BOOLEAN), but the table to score "
        f"has {table.column(feat.name).null_count} NULL(s); fill or filter them in a SQL step first"
        for feat in model.input_features()
        if feat.semantic.name == "BOOLEAN"
        and feat.name in table.column_names
        and table.column(feat.name).null_count > 0
    ]
    if bool_nulls:
        return _refuse(bool_nulls)

    # YDF cannot make a dataset of no rows.
    try:
        raw = model.predict(table.select(list(features))).tolist() if table.num_rows else []
    except Exception as e:
        return _refuse([f"scoring failed: {e}"])
    values, probabilities = predicted(raw, model.label_classes() if classification else None)
    table = table.append_column(
        prediction_column, pa.array(values, pa.string() if classification else pa.float64())
    )
    if probabilities is not None:
        table = table.append_column(
            prediction_column + "_probability", pa.array(probabilities, pa.float64())
        )
    out_dir = os.path.dirname(os.path.abspath(out))
    fd, staged = tempfile.mkstemp(prefix=".ydf-apply-", suffix=".parquet", dir=out_dir)
    os.close(fd)
    try:
        pq.write_table(table, staged, compression="zstd")
        os.replace(staged, out)
    except BaseException:
        if os.path.exists(staged):
            os.remove(staged)
        raise
    return 0


if __name__ == "__main__":
    sys.exit(main())
