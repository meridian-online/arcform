# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "scikit-learn==1.10.0",
#   "skops==0.16.0",
#   "numpy==2.5.5",
#   "pandas==3.1.2",
#   "pyarrow==26.0.1",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "narwhals==2.31.0",
#   "packaging==26.4",
#   "prettytable==3.19.0",
#   "python-dateutil==4.0.0",
#   "threadpoolctl==3.8.0",
#   "tzdata==2026.6",
#   "wcwidth==0.9.6",
# ]
# ///
"""sklearn_mlp -- arcform operator `sklearn_mlp@1`: train a small neural network and save it.

Everything dataset-specific arrives from the Protocol's `with:`: the training table, the
label, the features, the network's shape, the table to score and where to write. The
script holds no source's columns.

    sklearn_mlp.py --train PATH --label COL --model DIR [--task T] [--feature COL ...]
                 [--hidden-layer N ...] [--activation A] [--solver S] [--max-iter N]
                 [--validation-fraction F] [--seed N]
                 [--out PATH [--score PATH] [--prediction-column COL]]

It trains scikit-learn's MLPClassifier or MLPRegressor and saves it to the directory
`--model` as two files: `model.skops`, the fitted pipeline, and `model.json`, which names
the library and version that trained it, the SHA-256 of `model.skops` and how the training
went. With `--out` it also writes every row of `--score` (the training table when
`--score` is not given), in the order the file holds them, plus a prediction column, and
for classification `<prediction column>_probability`, the probability of that class.

A network learns badly from columns of unlike sizes, so the pipeline it saves scales each
number to mean 0 and variance 1 and gives each text value a column of its own. A
regression label is scaled the same way for training and scaled back in a prediction.

Exit 0 on success; exit 2 with one stderr line per refusal, before anything is written.
What can be refused from the settings and the column types is importable with the standard
library alone, so it is tested without scikit-learn: the packages load inside `run()`.

Why this runs in Python under uv: no vetted DuckDB extension trains a multilayer
perceptron for both classification and regression, and the Rust crates that could are
frameworks to write a training method in, not one that is ready to use.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import shutil
import sys
import tempfile
import warnings
from collections import Counter

TASKS = ("classification", "regression")
ACTIVATIONS = ("identity", "logistic", "relu", "tanh")
SOLVERS = ("adam", "lbfgs", "sgd")
DEFAULT_TASK = "classification"
DEFAULT_ACTIVATION = "relu"
DEFAULT_SOLVER = "adam"
DEFAULT_HIDDEN_LAYERS = (100,)
DEFAULT_MAX_ITER = 200
DEFAULT_SEED = 123456
DEFAULT_PREDICTION_COLUMN = "prediction"
# numpy's legacy generator, which scikit-learn draws from, takes a 32-bit seed.
MAX_SEED = 2**32 - 1
# A text feature gets an input for each of its values, so one with more than this is
# taken for an id, which would fill memory and teach the network nothing.
MAX_TEXT_VALUES = 1000

MODEL_FILE = "model.skops"
RECORD_FILE = "model.json"
LIBRARY = "scikit-learn"
# The layout of a saved model this version writes.
FORMAT = 1


class Refusal(Exception):
    """The network cannot be trained as asked; each argument is one reason."""


def option_problems(*, label: str, features: list[str], hidden_layers: list[int], solver: str, max_iter: int,
                    validation_fraction: float | None, seed: int, score: str | None, out: str | None,
                    prediction_column: str) -> list[str]:
    """One message per setting that can be refused without reading a table."""
    problems = []
    if not label:
        problems.append("label is empty")
    for f, n in Counter(features).items():
        if n > 1:
            problems.append(f"feature {f!r} is named more than once")
        if f == label:
            problems.append(f"feature {f!r} is the label; a network cannot learn from its own answer")
    for n in hidden_layers:
        if n < 1:
            problems.append(f"hidden_layers holds {n}; a layer needs at least 1 unit")
    if max_iter < 1:
        problems.append(f"max_iter {max_iter} must be at least 1")
    if validation_fraction is not None:
        if not 0 < validation_fraction < 1:
            problems.append(f"validation_fraction {validation_fraction} must be between 0 and 1")
        if solver == "lbfgs":
            problems.append("validation_fraction is set, but lbfgs trains on every row at once "
                            "and holds none back")
    if not 0 <= seed <= MAX_SEED:
        problems.append(f"seed {seed} must be between 0 and {MAX_SEED}")
    if score is not None and out is None:
        problems.append("score is set without out, so its predictions would be written nowhere")
    if not prediction_column:
        problems.append("prediction_column is empty")
    return problems


def kind(type_name: str) -> str | None:
    """How a column of this Arrow type is learnt from: `number`, `text` or not at all."""
    t = type_name.lower()
    if t.startswith(("int", "uint", "float", "double", "halffloat", "decimal", "bool")):
        return "number"
    if t.startswith(("string", "large_string", "string_view")):
        return "text"
    return None


def _is_class(type_name: str) -> bool:
    return kind(type_name) == "text" or type_name.lower().startswith(("int", "uint", "bool"))


def table_problems(train: dict[str, str], score: dict[str, str] | None, label: str, features: list[str],
                   task: str, prediction_column: str) -> list[str]:
    """One message per reason the tables cannot be used. Each maps a column's name to its
    Arrow type, as text; `score` is None when nothing is scored. `features` is the list as
    given, empty for every column of `train` but the label."""
    problems = []
    if label not in train:
        problems.append(f"the training table has no label column {label!r}")
    elif task == "regression" and (kind(train[label]) != "number" or train[label] == "bool"):
        problems.append(f"label {label!r} is {train[label]}; regression needs a numeric label")
    elif task == "classification" and not _is_class(train[label]):
        problems.append(f"label {label!r} is {train[label]}; a classification label is a class, "
                        "so cast it to text or an integer in a SQL step first")
    used = features or [c for c in train if c != label]
    if not used:
        problems.append("the training table has no column but the label to learn from")
    for f in used:
        if f not in train:
            problems.append(f"the training table has no feature column {f!r}")
            continue
        if kind(train[f]) is None:
            problems.append(f"feature {f!r} is {train[f]}; a network learns from numbers, booleans "
                            "and text, so cast it in a SQL step first or leave it out of features")
        if score is None:
            continue
        if f not in score:
            problems.append(f"the table to score has no feature column {f!r}")
        elif score[f] != train[f]:
            problems.append(f"feature {f!r} is {train[f]} in the training table and {score[f]} in "
                            "the table to score")
    added = [prediction_column]
    if task == "classification":
        added.append(prediction_column + "_probability")
    # DuckDB reads `Prediction` and `prediction` as one name.
    held = {c.lower() for c in score or {}}
    for col in added:
        if col.lower() in held:
            problems.append(f"the table to score already has a column {col!r}; "
                            "set prediction_column to another name")
    return problems


def plain(path: str) -> str:
    """`path` without trailing separators, which would make a check follow a symbolic link
    at the path itself and a rename to it fail."""
    return path.rstrip("/" + os.sep) or path


def model_dir_problem(path: str) -> str | None:
    """Why `path` may not be replaced by a saved model, or None when it may."""
    path = plain(path)
    if not os.path.lexists(path):
        return None
    if os.path.islink(path) or not os.path.isdir(path):
        return f"model {path} exists and is not a directory; it is left as it is"
    entries = sorted(os.listdir(path))
    if not entries:
        return None
    try:
        with open(os.path.join(path, RECORD_FILE), encoding="utf-8") as f:
            ours = json.load(f)["library"] == LIBRARY
    except (OSError, ValueError, KeyError, TypeError):
        ours = False
    if ours and entries == sorted((MODEL_FILE, RECORD_FILE)):
        return None
    return (f"model {path} is a directory that holds something other than a model this step saved; "
            "it is left as it is, so point model at a directory of its own")


def _replace_dir(staged: str, final: str) -> None:
    """Move the directory `staged` to `final`. A model already there is moved aside first
    and removed once the new one is in place; if that move fails, it is put back."""
    final = plain(final)
    old = None
    if os.path.lexists(final):
        # A fresh name beside it, so nothing of the Protocol's is in the way.
        old = tempfile.mkdtemp(prefix=".mlp-replaced-", dir=os.path.dirname(staged))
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


def _refuse(lines) -> int:
    for line in lines:
        print(f"sklearn_mlp: {line}", file=sys.stderr)
    return 2


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="sklearn_mlp.py")
    p.add_argument("--train", required=True)
    p.add_argument("--label", required=True)
    p.add_argument("--model", required=True)
    p.add_argument("--task", choices=TASKS, default=DEFAULT_TASK)
    p.add_argument("--feature", action="append", dest="features")
    p.add_argument("--hidden-layer", type=int, action="append", dest="hidden_layers")
    p.add_argument("--activation", choices=ACTIVATIONS, default=DEFAULT_ACTIVATION)
    p.add_argument("--solver", choices=SOLVERS, default=DEFAULT_SOLVER)
    p.add_argument("--max-iter", type=int, default=DEFAULT_MAX_ITER)
    p.add_argument("--validation-fraction", type=float)
    p.add_argument("--seed", type=int, default=DEFAULT_SEED)
    p.add_argument("--score")
    p.add_argument("--out")
    p.add_argument("--prediction-column", default=DEFAULT_PREDICTION_COLUMN)
    args = p.parse_args(argv)
    try:
        run(
            train_path=args.train,
            label=args.label,
            model_path=args.model,
            task=args.task,
            features=args.features,
            hidden_layers=args.hidden_layers,
            activation=args.activation,
            solver=args.solver,
            max_iter=args.max_iter,
            validation_fraction=args.validation_fraction,
            seed=args.seed,
            score_path=args.score,
            out=args.out,
            prediction_column=args.prediction_column,
        )
    except Refusal as refusal:
        return _refuse(refusal.args)
    return 0


def build(task, numbers, texts, hidden_layers, activation, solver, max_iter, validation_fraction, seed):
    """The unfitted scikit-learn estimator: the feature scaling, then the network."""
    from sklearn.compose import ColumnTransformer, TransformedTargetRegressor
    from sklearn.neural_network import MLPClassifier, MLPRegressor
    from sklearn.pipeline import Pipeline
    from sklearn.preprocessing import OneHotEncoder, StandardScaler

    steps = []
    if numbers:
        steps.append(("numbers", StandardScaler(), numbers))
    if texts:
        steps.append(("text", OneHotEncoder(handle_unknown="ignore", sparse_output=False), texts))
    options = {
        "hidden_layer_sizes": tuple(hidden_layers),
        "activation": activation,
        "solver": solver,
        "max_iter": max_iter,
        "random_state": seed,
    }
    if validation_fraction is not None:
        options |= {"early_stopping": True, "validation_fraction": validation_fraction}
    network = MLPClassifier(**options) if task == "classification" else MLPRegressor(**options)
    pipeline = Pipeline([("features", ColumnTransformer(steps)), ("network", network)])
    if task == "classification":
        return pipeline
    return TransformedTargetRegressor(regressor=pipeline, transformer=StandardScaler())


def network_of(model):
    """The fitted network inside what `build` made."""
    return getattr(model, "regressor_", model).named_steps["network"]


def run(*, train_path, label, model_path, task, features, hidden_layers, activation, solver, max_iter,
        validation_fraction, seed, score_path, out, prediction_column) -> None:
    """Train, save and score as the options say; `features` is None for every column and
    `hidden_layers` None for the default shape."""
    features = features or []
    hidden_layers = list(DEFAULT_HIDDEN_LAYERS) if hidden_layers is None else hidden_layers
    problems = option_problems(
        label=label, features=features, hidden_layers=hidden_layers, solver=solver, max_iter=max_iter,
        validation_fraction=validation_fraction, seed=seed, score=score_path, out=out,
        prediction_column=prediction_column,
    )
    in_the_way = model_dir_problem(model_path)
    if in_the_way:
        problems.append(in_the_way)
    if problems:
        raise Refusal(*problems)

    import numpy as np
    import pandas as pd
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    def read(path: str, what: str):
        try:
            return pq.read_table(path)
        except (OSError, pa.ArrowException) as e:
            raise Refusal(f"{what} {path} cannot be read as Parquet: {e}") from e

    def value_type(field) -> pa.DataType:
        # A category written by another tool comes back dictionary-encoded.
        return field.type.value_type if pa.types.is_dictionary(field.type) else field.type

    def types(table) -> dict[str, str]:
        return {f.name: str(value_type(f)) for f in table.schema}

    train = read(train_path, "train")
    score = None if out is None else train if score_path is None else read(score_path, "score")
    problems = table_problems(types(train), None if score is None else types(score), label, features,
                              task, prediction_column)
    if problems:
        raise Refusal(*problems)
    if train.num_rows == 0:
        raise Refusal("the training table has no rows")
    features = features or [c for c in train.column_names if c != label]
    kinds = {f: kind(types(train)[f]) for f in features}

    def inputs(table, called: str) -> pd.DataFrame:
        """The features as numbers and text, refusing a value a network cannot take."""
        columns, refusals = {}, []
        for f in features:
            column = table.column(f)
            if column.null_count:
                refusals.append(f"{column.null_count} rows of the {called} have a NULL {f!r}; fill them "
                                "or filter them out in a SQL step first")
                continue
            if kinds[f] == "text":
                columns[f] = np.array(column.to_pylist(), dtype=object)
                continue
            columns[f] = column.cast(pa.float64(), safe=False).to_numpy()
            if not np.isfinite(columns[f]).all():
                refusals.append(f"the {called} has a NaN or infinite {f!r}; replace it or filter it out "
                                "in a SQL step first")
        if refusals:
            raise Refusal(*refusals)
        return pd.DataFrame(columns)

    x = inputs(train, "training table")
    for f in features:
        distinct = x[f].nunique() if kinds[f] == "text" else 0
        if distinct > MAX_TEXT_VALUES:
            problems.append(f"text feature {f!r} has {distinct} different values, and each becomes an input "
                            f"to the network; name the features without it, or group it into {MAX_TEXT_VALUES} or fewer")
    labels = train.column(label)
    if labels.null_count:
        problems.append(f"{labels.null_count} training rows have a NULL label {label!r}; "
                        "filter them out in a SQL step first")
    elif task == "classification" and len(labels.unique()) < 2:
        problems.append(f"label {label!r} holds one class; classification needs at least two")
    elif task == "regression" and not pc.all(pc.is_finite(labels.cast(pa.float64(), safe=False))).as_py():
        problems.append(f"label {label!r} holds a NaN or infinite value; filter it out in a SQL step first")
    if problems:
        raise Refusal(*problems)
    scored = None if score is None else x if score is train else inputs(score, "table to score")
    y = (np.array(labels.to_pylist()) if task == "classification"
         else labels.cast(pa.float64(), safe=False).to_numpy())

    import sklearn
    import skops.io
    from sklearn.exceptions import ConvergenceWarning
    from threadpoolctl import threadpool_limits

    model = build(task, [f for f in features if kinds[f] == "number"],
                  [f for f in features if kinds[f] == "text"],
                  hidden_layers, activation, solver, max_iter, validation_fraction, seed)
    # One thread: a sum split over threads can differ in its last digit with their number.
    with threadpool_limits(1), warnings.catch_warnings():
        warnings.simplefilter("ignore", ConvergenceWarning)
        try:
            model.fit(x, y)
        except ValueError as e:
            # Training that diverges, or a class with too few rows to hold one back.
            raise Refusal(f"scikit-learn could not train the network: {' '.join(str(e).split())}") from e
        network = network_of(model)
        if not all(np.isfinite(w).all() for w in (*network.coefs_, *network.intercepts_)):
            raise Refusal(f"training with {solver} diverged, so the network's weights are not numbers; try adam")
        predictions = None
        if scored is not None:
            if len(scored) == 0:
                values, best = np.array([], dtype=y.dtype), np.array([], dtype=float)
            elif task == "classification":
                shares = model.predict_proba(scored)
                values = model.classes_[shares.argmax(axis=1)]
                best = shares.max(axis=1)
            else:
                values = np.ravel(model.predict(scored))
            if task == "classification":
                label_type = value_type(train.schema.field(label))
                predictions = score.append_column(
                    prediction_column, pa.array(values.tolist(), label_type)
                ).append_column(prediction_column + "_probability", pa.array(best, pa.float64()))
            else:
                predictions = score.append_column(prediction_column, pa.array(values, pa.float64()))

    if network.n_iter_ >= max_iter:
        print(f"sklearn_mlp: training used all {max_iter} of max_iter and may not have settled; "
              "raise max_iter if the predictions are poor", file=sys.stderr)
    held_back = getattr(network, "best_validation_score_", None)
    # Only training reads the optimiser, and a file without it loads with no type to trust.
    network.__dict__.pop("_optimizer", None)
    model_parent = os.path.dirname(os.path.abspath(plain(model_path)))
    os.makedirs(model_parent, exist_ok=True)
    staged_model = tempfile.mkdtemp(prefix=".mlp-model-", dir=model_parent)
    staged_out = None
    try:
        saved = os.path.join(staged_model, MODEL_FILE)
        skops.io.dump(model, saved)
        with open(saved, "rb") as f:
            digest = hashlib.file_digest(f, "sha256").hexdigest()
        record = {
            "format": FORMAT,
            "library": LIBRARY,
            "library_version": sklearn.__version__,
            "hash": f"sha256:{digest}",
            "task": task,
            "label": label,
            "features": features,
            "training": {
                "rows": train.num_rows,
                "iterations": int(network.n_iter_),
                "loss": float(network.loss_),
                "validation_score": None if held_back is None or not math.isfinite(held_back) else float(held_back),
            },
        }
        with open(os.path.join(staged_model, RECORD_FILE), "w", encoding="utf-8") as f:
            json.dump(record, f, indent=2, ensure_ascii=False)
            f.write("\n")
        # mkdtemp's directory is private to its owner; the model is a file like any other.
        os.chmod(staged_model, 0o755)
        if predictions is not None:
            out_dir = os.path.dirname(os.path.abspath(out))
            os.makedirs(out_dir, exist_ok=True)
            fd, staged_out = tempfile.mkstemp(prefix=".mlp-", suffix=".parquet", dir=out_dir)
            os.close(fd)
            pq.write_table(predictions, staged_out, compression="zstd")
        # Both are whole on disk before either is moved into place.
        _replace_dir(staged_model, model_path)
        if staged_out is not None:
            os.replace(staged_out, out)
    except BaseException:
        shutil.rmtree(staged_model, ignore_errors=True)
        if staged_out is not None and os.path.exists(staged_out):
            os.remove(staged_out)
        raise


if __name__ == "__main__":
    sys.exit(main())
