# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "scikit-learn==1.10.0",
#   "numpy==2.5.5",
#   "pyarrow==26.0.1",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "narwhals==2.31.0",
#   "threadpoolctl==3.8.0",
# ]
# ///
"""sklearn_linear -- arcform operator `sklearn_linear@1`: train a linear classifier.

    sklearn_linear.py --rows PATH --algorithm {softmax_regression,linear_svm}
                      --regularisation R --out PATH

arc writes `--rows` and reads `--out`, both Parquet files of its own. `--rows` holds the
column `class` as text and the features as the doubles `x1`, `x2` and so on, with no value
missing. `--out` holds one row per parameter: `class`, `position` (0 for the intercept, or
the feature's number), `value`, and the version of scikit-learn that trained it.

Features are scaled to mean 0 and variance 1 for training, so the penalty holds each back
alike, and the coefficients are written for the features as they were given. Two classes
are written as the first held at zero and the second, which a reader that takes the class
with the highest score reads as it does three.

Exit 0 on success; exit 2 with one stderr line when the model cannot be trained.
"""
import argparse
import sys
import warnings

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
import sklearn
from sklearn.exceptions import ConvergenceWarning
from sklearn.linear_model import LogisticRegression
from sklearn.preprocessing import StandardScaler
from sklearn.svm import LinearSVC
from threadpoolctl import threadpool_limits

MAX_ITER = 10_000


def refuse(why: str) -> int:
    print(f"sklearn_linear: {why}", file=sys.stderr)
    return 2


def main() -> int:
    p = argparse.ArgumentParser(prog="sklearn_linear.py")
    p.add_argument("--rows", required=True)
    p.add_argument("--algorithm", required=True, choices=("softmax_regression", "linear_svm"))
    p.add_argument("--regularisation", required=True, type=float)
    p.add_argument("--out", required=True)
    args = p.parse_args()

    rows = pq.read_table(args.rows)
    y = np.array(rows.column("class").to_pylist(), dtype=object)
    x = np.column_stack([rows.column(f"x{i}").to_numpy() for i in range(1, rows.num_columns)])

    strength = 1 / args.regularisation
    if args.algorithm == "softmax_regression":
        model = LogisticRegression(C=strength, tol=1e-6, max_iter=MAX_ITER)
    else:
        # The seed is read only where there are more features than rows.
        model = LinearSVC(C=strength, tol=1e-6, max_iter=MAX_ITER, random_state=0)
    # One thread: a sum split over threads can differ in its last digit with their number.
    with threadpool_limits(1), warnings.catch_warnings(record=True) as raised:
        warnings.simplefilter("always")
        scaler = StandardScaler()
        scaled = scaler.fit_transform(x)
        # The variance too: where it overflows, scikit-learn can take a feature for a constant
        # one and leave it as it is.
        if not (np.isfinite(scaler.var_).all() and np.isfinite(scaled).all()):
            return refuse("a feature's values are too large to scale; divide them first")
        try:
            model.fit(scaled, y)
        except ValueError as e:
            return refuse(f"scikit-learn could not train the model: {' '.join(str(e).split())}")
    if any(issubclass(w.category, ConvergenceWarning) for w in raised):
        print("sklearn_linear: training stopped before it settled; raise regularisation if the "
              "predictions are poor", file=sys.stderr)

    coefficients = model.coef_ / scaler.scale_
    intercepts = model.intercept_ - coefficients @ scaler.mean_
    weights = np.column_stack([intercepts, coefficients])
    if len(weights) == 1:
        weights = np.vstack([np.zeros_like(weights), weights])
    if not np.isfinite(weights).all():
        return refuse("the model's coefficients are not finite; divide the features first")

    classes, terms = weights.shape
    pq.write_table(
        pa.table({
            "class": pa.array(np.repeat(model.classes_, terms).tolist(), pa.string()),
            "position": pa.array(np.tile(np.arange(terms), classes), pa.int64()),
            "value": pa.array(weights.ravel(), pa.float64()),
            "library_version": pa.array([sklearn.__version__] * weights.size, pa.string()),
        }),
        args.out,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
