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
"""ydf_forest -- arcform operator `ydf@1`: train a decision forest and apply it.

Everything dataset-specific arrives from the Protocol's `with:`: the training table, the
label, the features, the learner and its knobs, the table to score and where to write.
The script holds no source's columns.

    ydf_forest.py --train PATH --label COL [--task T] [--learner L]
                  [--feature COL ...] [--num-trees N] [--seed N]
                  [--score PATH] --out PATH [--prediction-column COL] [--model DIR]

It trains one model on `--train` and writes to `--out` every row of `--score` (the
training table when `--score` is not given), in the order the file holds them, plus a
prediction column, and for classification `<prediction column>_probability`, the
probability the model gives the predicted class. With `--model` it also saves the
trained model as a YDF model directory.

Exit 0 on success; exit 2 with one stderr line per refusal. Refusals are decided before
training starts. `plan_problems` and `predicted` are importable with the standard library
alone, so they are tested without ydf: ydf and pyarrow load inside `main()`.

Why this runs in Python under uv: no DuckDB extension trains gradient boosted trees and
keeps the model as a file a later step can read, and no Rust crate offers YDF's learners;
YDF's own interface is its Python package.
"""
from __future__ import annotations

import argparse
import os
import shutil
import sys
import tempfile

TASKS = ("classification", "regression")
LEARNERS = ("cart", "gradient_boosted_trees", "random_forest")
DEFAULT_TASK = "classification"
DEFAULT_LEARNER = "gradient_boosted_trees"
DEFAULT_SEED = 123456
DEFAULT_PREDICTION_COLUMN = "prediction"

# Files a directory YDF saved a model into always holds. A directory at `--model` is
# replaced only when it holds both, or nothing at all.
MODEL_MARKERS = ("data_spec.pb", "header.pb")


def _is_numeric(type_name: str) -> bool:
    t = type_name.lower()
    return t.startswith(("int", "uint", "float", "double", "halffloat", "decimal"))


def _is_float(type_name: str) -> bool:
    t = type_name.lower()
    return t.startswith(("float", "double", "halffloat"))


def plan_problems(
    train: dict[str, str],
    score: dict[str, str],
    label: str,
    features: list[str],
    task: str,
    prediction_column: str,
) -> list[str]:
    """One message per reason the step cannot train on `train` and score `score`.

    `train` and `score` map each column name to its Arrow type, as text. `features` is the list as given, empty for every
    column of `train` but the label.
    """
    problems: list[str] = []
    if label not in train:
        problems.append(f"the training table has no label column {label!r}")
    elif task == "regression" and not _is_numeric(train[label]):
        problems.append(
            f"label {label!r} is {train[label]}; regression needs a numeric label"
        )
    elif task == "classification" and _is_float(train[label]):
        problems.append(
            f"label {label!r} is {train[label]}; a classification label is a class, "
            "so cast it to text or an integer in a SQL step first"
        )
    seen: set[str] = set()
    for f in features:
        if f in seen:
            problems.append(f"feature {f!r} is named more than once")
        seen.add(f)
        if f == label:
            problems.append(f"feature {f!r} is the label; a model cannot learn from its own answer")
        elif f not in train:
            problems.append(f"the training table has no feature column {f!r}")
    used = features or [c for c in train if c != label]
    if not used:
        problems.append("the training table has no column but the label to learn from")
    for f in used:
        if f in train and f not in score:
            problems.append(f"the table to score has no feature column {f!r}")
        elif f in train and f in score and score[f] != train[f]:
            problems.append(
                f"feature {f!r} is {train[f]} in the training table and "
                f"{score[f]} in the table to score"
            )
    added = [prediction_column]
    if task == "classification":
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
    listed first.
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
            if p > 0.5:
                labels.append(classes[1])
                probabilities.append(p)
            else:
                labels.append(classes[0])
                probabilities.append(1.0 - p)
    return labels, probabilities


def plain(path: str) -> str:
    """`path` without trailing separators, which would make a check follow a symbolic
    link at the path itself and a rename to it fail."""
    stripped = path.rstrip("/" + os.sep)
    return stripped or path


def model_dir_problem(path: str) -> str | None:
    """Why `path` may not be replaced by a saved model, or None when it may."""
    path = plain(path)
    if not os.path.lexists(path):
        return None
    if os.path.islink(path) or not os.path.isdir(path):
        return f"model {path} exists and is not a directory; it is left as it is"
    entries = os.listdir(path)
    if entries and not all(os.path.isfile(os.path.join(path, m)) for m in MODEL_MARKERS):
        return (
            f"model {path} is a directory that holds no YDF model; it is left as it is, "
            "so point model at a directory of its own"
        )
    return None


def _parse_args(argv):
    p = argparse.ArgumentParser(prog="ydf_forest.py")
    p.add_argument("--train", required=True)
    p.add_argument("--label", required=True)
    p.add_argument("--task", choices=TASKS, default=DEFAULT_TASK)
    p.add_argument("--learner", choices=LEARNERS, default=DEFAULT_LEARNER)
    p.add_argument("--feature", action="append", dest="features")
    p.add_argument("--num-trees", type=int)
    p.add_argument("--seed", type=int, default=DEFAULT_SEED)
    p.add_argument("--score")
    p.add_argument("--out", required=True)
    p.add_argument("--prediction-column", default=DEFAULT_PREDICTION_COLUMN)
    p.add_argument("--model")
    return p.parse_args(argv)


def _refuse(lines: list[str]) -> int:
    for line in lines:
        print(f"ydf: {line}", file=sys.stderr)
    return 2


def _replace(staged: str, final: str) -> None:
    """Move `staged` to `final`, a file or a model directory, replacing what is there.

    A model directory already at `final` is moved aside first and removed once the new
    one is in place; if the move into place fails, the old one is put back.
    """
    final = plain(final)
    if os.path.isdir(staged):
        old = None
        if os.path.lexists(final):
            # A fresh name beside it, so nothing of the Protocol's is in the way.
            old = tempfile.mkdtemp(prefix=".ydf-replaced-", dir=os.path.dirname(staged))
            os.rmdir(old)
            os.rename(final, old)
        try:
            os.rename(staged, final)
        except BaseException:
            if old is not None:
                os.rename(old, final)
            raise
        if old is not None:
            shutil.rmtree(old)
    else:
        os.replace(staged, final)


def main(argv=None) -> int:
    args = _parse_args(argv)
    return run(
        train_path=args.train,
        label=args.label,
        task=args.task,
        learner=args.learner,
        features=args.features,
        num_trees=args.num_trees,
        seed=args.seed,
        score_path=args.score,
        out=args.out,
        prediction_column=args.prediction_column,
        model_path=args.model,
    )


def run(*, train_path, label, task, learner, features, num_trees, seed, score_path, out,
        prediction_column, model_path) -> int:
    """Train, apply and save as the options say; `features` is None for every column."""
    features = features or []
    refusals: list[str] = []
    if learner == "cart" and num_trees is not None:
        refusals.append("num_trees is set, but a cart learner grows one tree")
    if num_trees is not None and num_trees < 1:
        refusals.append(f"num_trees {num_trees} must be at least 1")
    if not prediction_column:
        refusals.append("prediction_column is empty")
    if model_path is not None:
        problem = model_dir_problem(model_path)
        if problem:
            refusals.append(problem)
    if refusals:
        return _refuse(refusals)

    import pyarrow as pa
    import pyarrow.parquet as pq

    def read(path: str, what: str):
        try:
            return pq.read_table(path)
        except (OSError, pa.ArrowException) as e:
            refusals.append(f"{what} {path} cannot be read as Parquet: {e}")
            return None

    train = read(train_path, "train")
    score = train if score_path is None else read(score_path, "score")
    if refusals:
        return _refuse(refusals)

    def types(table) -> dict[str, str]:
        return {f.name: str(f.type) for f in table.schema}

    problems = plan_problems(
        types(train),
        types(score),
        label,
        features,
        task,
        prediction_column,
    )
    if not problems:
        labels = train.column(label)
        if train.num_rows == 0:
            problems.append("the training table has no rows")
        elif labels.null_count:
            problems.append(
                f"{labels.null_count} training rows have a NULL label {label!r}; "
                "filter them out in a SQL step first"
            )
        elif task == "classification" and len(labels.unique()) < 2:
            problems.append(
                f"label {label!r} holds one class; classification needs at least two"
            )
    if problems:
        return _refuse(problems)

    import ydf

    ydf.verbose(0)
    features = features or [c for c in train.column_names if c != label]
    learners = {
        "gradient_boosted_trees": ydf.GradientBoostedTreesLearner,
        "random_forest": ydf.RandomForestLearner,
        "cart": ydf.CartLearner,
    }
    options = {
        "label": label,
        "task": ydf.Task.CLASSIFICATION if task == "classification" else ydf.Task.REGRESSION,
        "features": features,
        "random_seed": seed,
        # One thread: YDF's training is the same for a seed only when the thread count
        # is the same, and one is the count every machine has.
        "num_threads": 1,
    }
    if num_trees is not None:
        options["num_trees"] = num_trees
    model = learners[learner](**options).train(
        train.select(features + [label]), verbose=0
    )

    raw = model.predict(score.select(features)).tolist()
    classes = model.label_classes() if task == "classification" else None
    values, probabilities = predicted(raw, classes)
    table = score
    if classes is None:
        table = table.append_column(prediction_column, pa.array(values, pa.float64()))
    else:
        # YDF holds classes as text; the prediction comes back as the label's type.
        label_type = train.schema.field(label).type
        table = table.append_column(
            prediction_column, pa.array(values, pa.string()).cast(label_type)
        )
        table = table.append_column(
            prediction_column + "_probability", pa.array(probabilities, pa.float64())
        )
    out_dir = os.path.dirname(os.path.abspath(out))
    fd, staged = tempfile.mkstemp(prefix=".ydf-", suffix=".parquet", dir=out_dir)
    os.close(fd)
    try:
        pq.write_table(table, staged, compression="zstd")
        _replace(staged, out)
    except BaseException:
        if os.path.exists(staged):
            os.remove(staged)
        raise

    if model_path is not None:
        model_parent = os.path.dirname(os.path.abspath(model_path))
        os.makedirs(model_parent, exist_ok=True)
        staged = tempfile.mkdtemp(prefix=".ydf-model-", dir=model_parent)
        try:
            model.save(staged)
            _replace(staged, model_path)
        except BaseException:
            shutil.rmtree(staged, ignore_errors=True)
            raise
    return 0


if __name__ == "__main__":
    sys.exit(main())
