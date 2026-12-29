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
label, the features, the learner and its knobs, optional hyperparameter tuning, backward
feature selection and out-of-fold predictions, the table to score and where to write.
The script holds no source's columns.

    ydf_forest.py --train PATH --label COL [--task T] [--learner L]
                  [--feature COL ...] [--num-trees N] [--seed N]
                  [--score PATH] --out PATH [--prediction-column COL] [--model DIR]
                  [--tune-json JSON] [--tune-trials N] [--tune-folds N]
                  [--tune-metric M] [--tune-log PATH]
                  [--select-features METHOD] [--select-metric M]
                  [--select-removal-ratio R | --select-removal-count N]
                  [--feature-selection-log PATH]
                  [--out-of-fold PATH] [--folds N]

It trains one model on `--train` and writes to `--out` every row of `--score` (the
training table when `--score` is not given), in the order the file holds them, plus a
prediction column, and for classification `<prediction column>_probability`, the
probability the model gives the predicted class. With `--model` it also saves the
trained model as a YDF model directory.

With `--tune-json`, YDF's random-search tuner searches the named hyperparameter values
and `--tune-log` writes every trial's score and parameters as a Parquet table. With
`--select-features`, YDF's backward feature selector prunes weak features and
`--feature-selection-log` writes each selection round as a Parquet table. With
`--out-of-fold`, deterministic k-fold cross-validation (stratified for classification)
writes held-out predictions for every row of `--train` so models can be stacked.

Exit 0 on success; exit 2 with one stderr line per refusal. Schema, argument and
input-table refusals are decided before training starts; training, post-selection
scoring and runtime scoring failures also exit 2. `plan_problems`, `predicted`,
`parse_tune_space` and `assign_folds` are importable with the standard library alone,
so they are tested without ydf: ydf and pyarrow load inside `run()`.

Why this runs in Python under uv: no DuckDB extension trains gradient boosted trees and
keeps the model as a file a later step can read, and no Rust crate offers YDF's learners;
YDF's own interface is its Python package.
"""
from __future__ import annotations

import argparse
import inspect
import json
import math
import os
import random
import shutil
import sys
import tempfile
import types
import typing

TASKS = ("classification", "regression")
LEARNERS = ("cart", "gradient_boosted_trees", "random_forest")
SELECT_METHODS = ("backward",)
TUNE_METRICS_CLASSIFICATION = ("loss", "accuracy", "auc", "pr-auc")
TUNE_METRICS_REGRESSION = ("loss", "rmse", "mae", "mse")
TUNE_METRICS = ("loss", "accuracy", "auc", "pr-auc", "rmse", "mae", "mse")
SELECT_METRICS_CLASSIFICATION = ("loss", "accuracy")
SELECT_METRICS_REGRESSION = ("loss", "rmse")
SELECT_METRICS = ("loss", "accuracy", "rmse")
DEFAULT_TASK = "classification"
DEFAULT_LEARNER = "gradient_boosted_trees"
DEFAULT_SEED = 123456
DEFAULT_PREDICTION_COLUMN = "prediction"
DEFAULT_TUNE_TRIALS = 20
DEFAULT_FOLDS = 5

# Files a directory YDF saved a model into always holds. A directory at `--model` is
# replaced only when it holds both, or nothing at all.
MODEL_MARKERS = ("data_spec.pb", "header.pb")

# Keys disallowed in `tune`: either reserved columns of `tune_log` or learner arguments
# controlled directly by the step itself.
TUNE_RESERVED_KEYS = frozenset({
    "trial",
    "score",
    "is_best",
    "params_json",
    "label",
    "task",
    "features",
    "random_seed",
    "num_threads",
    "tuner",
    "feature_selector",
})


def _is_numeric(type_name: str) -> bool:
    t = type_name.lower()
    return t.startswith(("int", "uint", "float", "double", "halffloat", "decimal"))


def _is_float(type_name: str) -> bool:
    t = type_name.lower()
    return t.startswith(("float", "double", "halffloat"))


def parse_tune_space(raw: str) -> tuple[dict[str, list] | None, list[str]]:
    """Parse and validate a `--tune-json` string without importing ydf or pyarrow."""
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as e:
        return None, [f"tune is not valid JSON: {e}"]
    if not isinstance(parsed, dict) or not parsed:
        return None, ["tune must be a non-empty mapping of parameter names to value lists"]
    problems: list[str] = []
    space: dict[str, list] = {}
    for key in sorted(parsed):
        values = parsed[key]
        if not isinstance(key, str) or not key.strip():
            problems.append("tune holds an empty parameter name")
            continue
        if key in TUNE_RESERVED_KEYS:
            problems.append(
                f"tune parameter {key!r} is reserved; tune learner hyperparameters instead"
            )
            continue
        if not isinstance(values, list) or not values:
            problems.append(f"tune parameter {key!r} must be a non-empty list of candidate values")
            continue
        kinds: set[str] = set()
        bad = False
        for v in values:
            if isinstance(v, bool):
                kinds.add("bool")
            elif isinstance(v, int):
                kinds.add("number")
            elif isinstance(v, float):
                if not math.isfinite(v):
                    problems.append(f"tune parameter {key!r} holds a non-finite number")
                    bad = True
                    break
                kinds.add("number")
            elif isinstance(v, str):
                kinds.add("str")
            else:
                problems.append(
                    f"tune parameter {key!r} holds an unsupported value {v!r}; "
                    "use numbers, strings or booleans"
                )
                bad = True
                break
        if bad:
            continue
        if len(kinds) > 1:
            problems.append(
                f"tune parameter {key!r} mixes incompatible value types ({', '.join(sorted(kinds))})"
            )
            continue
        if kinds == {"number"} and any(isinstance(v, float) for v in values):
            values = [float(v) for v in values]
        space[key] = values
    return (None if problems else space), problems


def assign_folds(
    labels_or_count,
    folds: int,
    seed: int,
    stratified: bool,
) -> tuple[list[int] | None, str | None]:
    """Deterministically assign each row to a 1-based fold in `1..=folds`.

    For classification (`stratified=True`), `labels_or_count` is the sequence of row
    labels and each class is distributed evenly across folds; every class must hold at
    least `folds` rows. For regression (`stratified=False`), `labels_or_count` is the
    row count (or any sequence) and rows are shuffled with `seed`.
    """
    if folds < 2:
        return None, f"folds {folds} must be at least 2"
    if stratified:
        labels = list(labels_or_count)
        n = len(labels)
        if n < folds:
            return None, f"out_of_fold needs at least {folds} rows, and the training table has {n}"
        groups: dict[str, list[int]] = {}
        for idx, val in enumerate(labels):
            groups.setdefault(str(val), []).append(idx)
        for cls in sorted(groups):
            if len(groups[cls]) < folds:
                return None, (
                    f"out_of_fold stratified split needs at least {folds} rows in every class, "
                    f"and class {cls!r} has {len(groups[cls])}"
                )
        rng = random.Random(seed)
        assignment = [0] * n
        for cls in sorted(groups):
            idxs = list(groups[cls])
            rng.shuffle(idxs)
            for pos, row_idx in enumerate(idxs):
                assignment[row_idx] = (pos % folds) + 1
        return assignment, None
    n = labels_or_count if isinstance(labels_or_count, int) else len(labels_or_count)
    if n < folds:
        return None, f"out_of_fold needs at least {folds} rows, and the training table has {n}"
    idxs = list(range(n))
    random.Random(seed).shuffle(idxs)
    assignment = [0] * n
    for pos, row_idx in enumerate(idxs):
        assignment[row_idx] = (pos % folds) + 1
    return assignment, None


def plan_problems(
    train: dict[str, str],
    score: dict[str, str],
    label: str,
    features: list[str],
    task: str,
    prediction_column: str,
    *,
    select_features: bool = False,
    out_of_fold: bool = False,
) -> list[str]:
    """One message per reason the step cannot train on `train` and score `score`.

    `train` and `score` map each column name to its Arrow type, as text. `features` is the
    list as given, empty for every column of `train` but the label.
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
    elif select_features and len(used) < 2:
        problems.append(
            "select_features needs at least two feature columns to choose between"
        )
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
    if out_of_fold:
        if prediction_column.lower() == "fold":
            problems.append(
                "prediction_column 'fold' collides with the fold column written by "
                "out_of_fold; set prediction_column to another name"
            )
        oof_added = ["fold", *added]
        train_lower = {c.lower() for c in train}
        for col in oof_added:
            if col.lower() in train_lower:
                problems.append(
                    f"the training table already has a column {col!r}, which out_of_fold writes"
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
    p.add_argument("--tune-json")
    p.add_argument("--tune-trials", type=int)
    p.add_argument("--tune-folds", type=int)
    p.add_argument("--tune-metric", choices=TUNE_METRICS)
    p.add_argument("--tune-log")
    p.add_argument("--select-features", choices=SELECT_METHODS)
    p.add_argument("--select-metric", choices=SELECT_METRICS)
    p.add_argument("--select-removal-ratio", type=float)
    p.add_argument("--select-removal-count", type=int)
    p.add_argument("--feature-selection-log")
    p.add_argument("--out-of-fold")
    p.add_argument("--folds", type=int)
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


def _write_parquet(table, out_path: str) -> None:
    import pyarrow.parquet as pq

    out_dir = os.path.dirname(os.path.abspath(out_path))
    os.makedirs(out_dir, exist_ok=True)
    fd, staged = tempfile.mkstemp(prefix=".ydf-", suffix=".parquet", dir=out_dir)
    os.close(fd)
    try:
        pq.write_table(table, staged, compression="zstd")
        _replace(staged, out_path)
    except BaseException:
        if os.path.exists(staged):
            os.remove(staged)
        raise


def _expects_float(param) -> bool:
    """Whether a YDF learner `__init__` parameter expects a floating-point value."""
    if isinstance(param.default, float):
        return True
    ann = param.annotation
    if ann is float:
        return True
    if typing.get_origin(ann) in (typing.Union, types.UnionType):
        type_args = [a for a in typing.get_args(ann) if a is not type(None)]
        return type_args == [float]
    return False


def _nullable_bool_features(pa, table, features: list[str]) -> set[str]:
    """Boolean feature columns that hold at least one NULL in `table`.

    YDF infers CATEGORICAL ('true'/'false') for nullable boolean columns and
    BOOLEAN when no NULL is present. Casting these columns to text in the
    tables handed to YDF keeps every fold and feature-selection round on the
    same CATEGORICAL semantic without altering the original output tables.
    """
    return {
        name
        for name in features
        if pa.types.is_boolean(table.schema.field(name).type)
        and table.column(name).null_count > 0
    }


def _cast_nullable_bools(pa, table, cols: set[str]):
    if not cols:
        return table
    for name in cols:
        idx = table.schema.get_field_index(name)
        if idx >= 0:
            table = table.set_column(idx, name, table.column(idx).cast(pa.string()))
    return table


def _build_learner(
    ydf,
    *,
    learner: str,
    label: str,
    task: str,
    features: list[str],
    num_trees: int | None,
    seed: int,
    tune_space: dict[str, list] | None,
    tune_trials: int,
    tune_folds: int | None,
    tune_metric: str | None,
    select_features: bool,
    select_metric: str | None,
    select_removal_ratio: float | None,
    select_removal_count: int | None,
):
    learners = {
        "gradient_boosted_trees": ydf.GradientBoostedTreesLearner,
        "random_forest": ydf.RandomForestLearner,
        "cart": ydf.CartLearner,
    }
    options: dict = {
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
    if tune_space is not None:
        tuner_kwargs: dict = {
            "num_trials": tune_trials,
            "parallel_trials": 1,
        }
        if tune_folds is not None:
            tuner_kwargs["cross_validation"] = True
            tuner_kwargs["cross_validation_num_folds"] = tune_folds
        if tune_metric is not None:
            tuner_kwargs["optimize_metric"] = tune_metric
        tuner = ydf.RandomSearchTuner(**tuner_kwargs)
        sig_params = inspect.signature(learners[learner].__init__).parameters
        for key in sorted(tune_space):
            vals = tune_space[key]
            param = sig_params.get(key)
            if (
                param is not None
                and _expects_float(param)
                and all(isinstance(v, int) and not isinstance(v, bool) for v in vals)
            ):
                vals = [float(v) for v in vals]
            tuner.choice(key, vals)
        options["tuner"] = tuner
    if select_features:
        fs_kwargs: dict = {}
        if select_metric is not None:
            fs_kwargs["objective_metric"] = select_metric
            fs_kwargs["maximize_objective"] = select_metric == "accuracy"
        if select_removal_ratio is not None:
            fs_kwargs["removal_ratio"] = select_removal_ratio
        if select_removal_count is not None:
            fs_kwargs["removal_count"] = select_removal_count
        if learner == "random_forest":
            options["compute_oob_variable_importances"] = True
        elif learner == "gradient_boosted_trees":
            options["compute_permutation_variable_importance"] = True
        else:
            # CART has neither out-of-bag nor internal validation permutation importance.
            fs_kwargs["allow_structural_variable_importance"] = True
        options["feature_selector"] = ydf.BackwardSelectionFeatureSelector(**fs_kwargs)
    return learners[learner](**options)


def _decode_bool_param(value):
    """YDF stores boolean hyperparameter choices as 'true'/'false' strings in trial logs."""
    if value is None or isinstance(value, bool):
        return value
    if isinstance(value, str):
        low = value.lower()
        if low == "true":
            return True
        if low == "false":
            return False
    return bool(value)


def _tune_log_table(pa, logs, tune_space: dict[str, list]):
    trials = list(logs.trials) if logs is not None else []
    scores = [float(t.score) for t in trials]
    best_idx = max(range(len(scores)), key=lambda i: (scores[i], -i)) if scores else -1
    bool_keys = {
        key for key, sample in tune_space.items() if all(isinstance(v, bool) for v in sample)
    }
    normalised_params = []
    for t in trials:
        params = dict(t.params)
        for key in bool_keys:
            if key in params:
                params[key] = _decode_bool_param(params[key])
        normalised_params.append(params)
    columns: dict[str, pa.Array] = {
        "trial": pa.array(list(range(1, len(trials) + 1)), pa.int64()),
        "score": pa.array(scores, pa.float64()),
        "is_best": pa.array([i == best_idx for i in range(len(trials))], pa.bool_()),
        "params_json": pa.array(
            [json.dumps(p, sort_keys=True) for p in normalised_params], pa.string()
        ),
    }
    for key in sorted(tune_space):
        raw_vals = [p.get(key) for p in normalised_params]
        sample = tune_space[key]
        if key in bool_keys:
            arr = pa.array(raw_vals, pa.bool_())
        elif all(isinstance(v, str) for v in sample):
            arr = pa.array(raw_vals, pa.string())
        elif all(isinstance(v, int) and not isinstance(v, bool) for v in sample):
            arr = pa.array([None if v is None else int(v) for v in raw_vals], pa.int64())
        else:
            arr = pa.array([None if v is None else float(v) for v in raw_vals], pa.float64())
        columns[key] = arr
    return pa.table(columns)


def _feature_selection_log_table(pa, logs):
    iterations = list(logs.iterations) if logs is not None else []
    best_idx = logs.best_iteration_idx if logs is not None else -1
    return pa.table({
        "round": pa.array(list(range(1, len(iterations) + 1)), pa.int64()),
        "num_features": pa.array([len(it.features) for it in iterations], pa.int64()),
        "features": pa.array([list(it.features) for it in iterations], pa.list_(pa.string())),
        "score": pa.array([float(it.score) for it in iterations], pa.float64()),
        "is_best": pa.array([i == best_idx for i in range(len(iterations))], pa.bool_()),
        "metrics_json": pa.array(
            [json.dumps(it.metrics, sort_keys=True) for it in iterations], pa.string()
        ),
    })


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
        tune_json=args.tune_json,
        tune_trials=args.tune_trials,
        tune_folds=args.tune_folds,
        tune_metric=args.tune_metric,
        tune_log=args.tune_log,
        select_features=args.select_features,
        select_metric=args.select_metric,
        select_removal_ratio=args.select_removal_ratio,
        select_removal_count=args.select_removal_count,
        feature_selection_log=args.feature_selection_log,
        out_of_fold=args.out_of_fold,
        folds=args.folds,
    )


def run(
    *,
    train_path,
    label,
    task,
    learner,
    features,
    num_trees,
    seed,
    score_path,
    out,
    prediction_column,
    model_path,
    tune_json=None,
    tune_trials=None,
    tune_folds=None,
    tune_metric=None,
    tune_log=None,
    select_features=None,
    select_metric=None,
    select_removal_ratio=None,
    select_removal_count=None,
    feature_selection_log=None,
    out_of_fold=None,
    folds=None,
) -> int:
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

    tune_space: dict[str, list] | None = None
    if tune_json is not None:
        tune_space, tune_problems = parse_tune_space(tune_json)
        refusals.extend(tune_problems)
        if tune_space is not None:
            if "num_trees" in tune_space and num_trees is not None:
                refusals.append("num_trees is set both at top level and inside tune")
            if "num_trees" in tune_space and learner == "cart":
                refusals.append("tune sets num_trees, but a cart learner grows one tree")
    else:
        if tune_trials is not None:
            refusals.append("tune_trials is set without tune")
        if tune_folds is not None:
            refusals.append("tune_folds is set without tune")
        if tune_metric is not None:
            refusals.append("tune_metric is set without tune")
        if tune_log is not None:
            refusals.append("tune_log is set without tune")

    if tune_trials is not None and tune_trials < 1:
        refusals.append(f"tune_trials {tune_trials} must be at least 1")
    if tune_folds is not None and tune_folds < 2:
        refusals.append(f"tune_folds {tune_folds} must be at least 2")
    if tune_metric is not None:
        allowed = TUNE_METRICS_CLASSIFICATION if task == "classification" else TUNE_METRICS_REGRESSION
        if tune_metric not in allowed:
            refusals.append(
                f"tune_metric {tune_metric!r} is not valid for {task}; use one of {', '.join(allowed)}"
            )
        elif tune_metric == "loss" and learner != "gradient_boosted_trees":
            alternatives = "accuracy, auc or pr-auc" if task == "classification" else "rmse, mae or mse"
            refusals.append(
                f"tune_metric 'loss' is not produced by {learner} {task}; use {alternatives}"
            )

    selecting = select_features is not None
    if not selecting:
        if select_metric is not None:
            refusals.append("select_metric is set without select_features")
        if select_removal_ratio is not None:
            refusals.append("select_removal_ratio is set without select_features")
        if select_removal_count is not None:
            refusals.append("select_removal_count is set without select_features")
        if feature_selection_log is not None:
            refusals.append("feature_selection_log is set without select_features")
    else:
        if select_metric is not None:
            allowed = (
                SELECT_METRICS_CLASSIFICATION if task == "classification" else SELECT_METRICS_REGRESSION
            )
            if select_metric not in allowed:
                refusals.append(
                    f"select_metric {select_metric!r} is not valid for {task}; "
                    f"use one of {', '.join(allowed)}"
                )
            elif (
                task == "regression"
                and select_metric == "loss"
                and learner != "gradient_boosted_trees"
            ):
                refusals.append(
                    f"select_metric 'loss' is not produced by {learner} regression; use rmse"
                )
        if select_removal_ratio is not None and select_removal_count is not None:
            refusals.append("set at most one of select_removal_ratio and select_removal_count")
        if select_removal_ratio is not None and not (
            math.isfinite(select_removal_ratio) and 0.0 < select_removal_ratio < 1.0
        ):
            refusals.append(
                f"select_removal_ratio {select_removal_ratio} must be strictly between 0 and 1"
            )
        if select_removal_count is not None and select_removal_count < 1:
            refusals.append(f"select_removal_count {select_removal_count} must be at least 1")

    if out_of_fold is None and folds is not None:
        refusals.append("folds is set without out_of_fold")
    if folds is not None and folds < 2:
        refusals.append(f"folds {folds} must be at least 2")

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
        select_features=selecting,
        out_of_fold=out_of_fold is not None,
    )
    fold_ids: list[int] | None = None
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
        elif (
            task == "classification"
            and tune_metric in ("auc", "pr-auc")
            and len(labels.unique()) != 2
        ):
            problems.append(
                f"tune_metric {tune_metric!r} requires binary classification, "
                f"and label {label!r} holds {len(labels.unique())} classes"
            )
        elif out_of_fold is not None:
            k_folds = folds if folds is not None else DEFAULT_FOLDS
            fold_ids, fold_err = assign_folds(
                labels.to_pylist() if task == "classification" else train.num_rows,
                k_folds,
                seed,
                stratified=(task == "classification"),
            )
            if fold_err is not None:
                problems.append(fold_err)
    if problems:
        return _refuse(problems)

    import ydf

    ydf.verbose(0)
    features = features or [c for c in train.column_names if c != label]
    effective_trials = tune_trials if tune_trials is not None else DEFAULT_TUNE_TRIALS
    nullable_bools = _nullable_bool_features(pa, train, features)
    if not selecting:
        bool_nulls = [
            f"feature {name!r} has no NULLs in train (BOOLEAN), but the table to score "
            f"has {score.column(name).null_count} NULL(s); fill or filter them in a SQL step first"
            for name in features
            if name not in nullable_bools
            and pa.types.is_boolean(train.schema.field(name).type)
            and name in score.column_names
            and score.column(name).null_count > 0
        ]
        if bool_nulls:
            return _refuse(bool_nulls)
    train_subset = _cast_nullable_bools(pa, train.select(features + [label]), nullable_bools)
    score_features = _cast_nullable_bools(pa, score.select(features), nullable_bools)

    try:
        model = _build_learner(
            ydf,
            learner=learner,
            label=label,
            task=task,
            features=features,
            num_trees=num_trees,
            seed=seed,
            tune_space=tune_space,
            tune_trials=effective_trials,
            tune_folds=tune_folds,
            tune_metric=tune_metric,
            select_features=selecting,
            select_metric=select_metric,
            select_removal_ratio=select_removal_ratio,
            select_removal_count=select_removal_count,
        ).train(train_subset, verbose=0)
    except Exception as e:
        return _refuse([f"training failed: {e}"])

    if selecting:
        bool_nulls = [
            f"feature {feat.name!r} has no NULLs in train (BOOLEAN), but the table to score "
            f"has {score.column(feat.name).null_count} NULL(s); fill or filter them in a SQL step first"
            for feat in model.input_features()
            if feat.semantic.name == "BOOLEAN"
            and feat.name in score.column_names
            and score.column(feat.name).null_count > 0
        ]
        if bool_nulls:
            return _refuse(bool_nulls)

    # Pass the original feature columns (not `model.input_features()`, which expands
    # fixed-length list columns like embeddings into element names not in the Parquet
    # schema); YDF ignores any column dropped by feature selection.
    try:
        raw = model.predict(score_features).tolist()
    except Exception as e:
        return _refuse([f"scoring failed: {e}"])
    classes = model.label_classes() if task == "classification" else None
    values, probabilities = predicted(raw, classes)
    table = score
    label_type = train.schema.field(label).type
    if classes is None:
        table = table.append_column(prediction_column, pa.array(values, pa.float64()))
    else:
        # YDF holds classes as text; the prediction comes back as the label's type.
        table = table.append_column(
            prediction_column, pa.array(values, pa.string()).cast(label_type)
        )
        table = table.append_column(
            prediction_column + "_probability", pa.array(probabilities, pa.float64())
        )

    oof_table = None
    if out_of_fold is not None and fold_ids is not None:
        k_folds = folds if folds is not None else DEFAULT_FOLDS
        oof_values = [None] * train.num_rows
        oof_probs = [None] * train.num_rows if task == "classification" else None
        for k in range(1, k_folds + 1):
            tr_idx = [i for i, f in enumerate(fold_ids) if f != k]
            va_idx = [i for i, f in enumerate(fold_ids) if f == k]
            tr_split = train_subset.take(tr_idx)
            va_split = train_subset.take(va_idx).select(features)
            try:
                fold_model = _build_learner(
                    ydf,
                    learner=learner,
                    label=label,
                    task=task,
                    features=features,
                    num_trees=num_trees,
                    seed=seed + k,
                    tune_space=tune_space,
                    tune_trials=effective_trials,
                    tune_folds=tune_folds,
                    tune_metric=tune_metric,
                    select_features=selecting,
                    select_metric=select_metric,
                    select_removal_ratio=select_removal_ratio,
                    select_removal_count=select_removal_count,
                ).train(tr_split, verbose=0)
                fold_raw = fold_model.predict(va_split).tolist()
            except Exception as e:
                return _refuse([f"out_of_fold fold {k} failed: {e}"])
            fold_classes = fold_model.label_classes() if task == "classification" else None
            fold_vals, fold_probs = predicted(fold_raw, fold_classes)
            for pos, row_idx in enumerate(va_idx):
                oof_values[row_idx] = fold_vals[pos]
                if oof_probs is not None and fold_probs is not None:
                    oof_probs[row_idx] = fold_probs[pos]
        oof_table = train.append_column("fold", pa.array(fold_ids, pa.int64()))
        if task == "regression":
            oof_table = oof_table.append_column(
                prediction_column, pa.array(oof_values, pa.float64())
            )
        else:
            oof_table = oof_table.append_column(
                prediction_column, pa.array(oof_values, pa.string()).cast(label_type)
            )
            oof_table = oof_table.append_column(
                prediction_column + "_probability", pa.array(oof_probs, pa.float64())
            )

    tune_table = (
        _tune_log_table(pa, model.hyperparameter_optimizer_logs(), tune_space)
        if tune_log is not None and tune_space is not None
        else None
    )
    fs_table = (
        _feature_selection_log_table(pa, model.feature_selection_logs())
        if feature_selection_log is not None
        else None
    )

    _write_parquet(table, out)
    if tune_table is not None and tune_log is not None:
        _write_parquet(tune_table, tune_log)
    if fs_table is not None and feature_selection_log is not None:
        _write_parquet(fs_table, feature_selection_log)
    if oof_table is not None and out_of_fold is not None:
        _write_parquet(oof_table, out_of_fold)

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
