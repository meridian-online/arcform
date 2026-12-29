"""Writes the tables and reference answers tests/ml_operations.rs and tests/sklearn_linear.rs
compare arc with.

    uv run --no-project --with scikit-learn==1.7.2 --with scipy==1.16.3 python tests/fixtures/ml/reference.py

`iris.csv` is Fisher's iris data (UCI Machine Learning Repository, CC BY 4.0).
`moons.csv` is two interleaved half circles, which no method that returns the nearest
cluster centre can tell apart.
"""
import csv
import json
from pathlib import Path

import numpy as np
from scipy import stats
from scipy.cluster.hierarchy import fcluster, linkage
from sklearn.cluster import DBSCAN, KMeans
from sklearn.datasets import load_iris, make_moons
from sklearn.linear_model import LinearRegression, LogisticRegression
from sklearn.naive_bayes import GaussianNB
from sklearn.pipeline import make_pipeline
from sklearn.preprocessing import StandardScaler
from sklearn.svm import LinearSVC

HERE = Path(__file__).parent
SPECIES = ["setosa", "versicolor", "virginica"]
FEATURES = ["sepal_length", "sepal_width", "petal_length", "petal_width"]


def write_csv(name, header, rows):
    with open(HERE / name, "w", newline="") as f:
        out = csv.writer(f, lineterminator="\n")
        out.writerow(header)
        out.writerows(rows)


X, y = load_iris(return_X_y=True)
write_csv("iris.csv", ["id", *FEATURES, "species"], [[i, *r, SPECIES[c]] for i, (r, c) in enumerate(zip(X.tolist(), y))])
moons, _ = make_moons(120, noise=0.05, random_state=1)
moons = np.vstack([moons, [[3.5, 3.5]]]).round(6)
write_csv("moons.csv", ["id", "a", "b"], [[i, *r] for i, r in enumerate(moons.tolist())])

names = np.array(SPECIES)
two = y > 0
logit = LogisticRegression(C=np.inf, tol=1e-12, max_iter=100_000).fit(X[two], y[two])
bayes = GaussianNB().fit(X, y)
softmax = make_pipeline(StandardScaler(), LogisticRegression(tol=1e-10, max_iter=100_000)).fit(X, y)
svm = make_pipeline(StandardScaler(), LinearSVC(tol=1e-10, max_iter=100_000)).fit(X, y)
ols = LinearRegression().fit(X[:, 1:], X[:, 0])
kmeans = KMeans(3, n_init=20, random_state=0).fit(X)
a, b, c = (X[y == i, 0] for i in range(3))
table = [[int(((y == s) & ((X[:, 0] > 5.8) == big)).sum()) for big in (False, True)] for s in range(3)]


def test(result):
    return [float(result.statistic), float(result.df), float(result.pvalue)]


counts = [30, 14, 34, 45, 57, 20]

# Platt scaling reference: binary (SVM score on two classes) and multi-class
# (one-versus-rest logistic regression per class on SVM decision scores, normalised).
bin_svm = make_pipeline(StandardScaler(), LinearSVC(tol=1e-10, max_iter=100_000)).fit(X[two], y[two])
bin_scores = np.round(bin_svm.decision_function(X[two]), 6)
platt_bin = LogisticRegression(C=np.inf, tol=1e-12, max_iter=100_000).fit(
    bin_scores.reshape(-1, 1), (y[two] == 2).astype(int)
)
platt_bin_probs = platt_bin.predict_proba(bin_scores.reshape(-1, 1))[:, 1].tolist()

# Slightly noisy multi-class scores so none of the three OvR fits separates completely.
rng = np.random.default_rng(7)
mc_scores = svm.decision_function(X) + rng.normal(0.0, 0.9, size=(len(X), 3))
mc_scores = np.round(mc_scores, 6)
write_csv(
    "iris_scores.csv",
    ["id", "species", "score_setosa", "score_versicolor", "score_virginica"],
    [[i, SPECIES[c], *s] for i, (c, s) in enumerate(zip(y, mc_scores.tolist()))],
)
mc_raw = []
for cls_idx in range(3):
    cal = LogisticRegression(C=np.inf, tol=1e-12, max_iter=100_000).fit(
        mc_scores[:, cls_idx].reshape(-1, 1), (y == cls_idx).astype(int)
    )
    mc_raw.append(cal.predict_proba(mc_scores[:, cls_idx].reshape(-1, 1))[:, 1])
mc_raw = np.column_stack(mc_raw)
mc_norm = mc_raw / mc_raw.sum(axis=1, keepdims=True)
platt_mc_pred = [SPECIES[int(i)] for i in mc_norm.argmax(axis=1)]

reference = {
    "linear": [float(ols.intercept_), *ols.coef_.tolist()],
    "logistic": [float(logit.intercept_[0]), *logit.coef_[0].tolist()],
    "logistic_probability": logit.predict_proba(X[two]).max(1).tolist(),
    "platt_binary_scores": [float(s) for s in bin_scores],
    "platt_binary_probability": [float(p) for p in platt_bin_probs],
    "platt_multiclass_setosa": mc_norm[:, 0].tolist(),
    "platt_multiclass_versicolor": mc_norm[:, 1].tolist(),
    "platt_multiclass_virginica": mc_norm[:, 2].tolist(),
    "platt_multiclass_prediction": platt_mc_pred,
    "naive_bayes": names[bayes.predict(X)].tolist(),
    "naive_bayes_probability": bayes.predict_proba(X).max(1).tolist(),
    "softmax": names[softmax.predict(X)].tolist(),
    "softmax_probability": softmax.predict_proba(X).max(1).tolist(),
    "svm": names[svm.predict(X)].tolist(),
    "svm_score": svm.decision_function(X).max(1).tolist(),
    "kmeans": kmeans.labels_.tolist(),
    "dbscan": DBSCAN(eps=0.5, min_samples=5).fit(X).labels_.tolist(),
    "moons_dbscan": DBSCAN(eps=0.3, min_samples=5).fit(moons).labels_.tolist(),
    **{f"hierarchical_{k}": fcluster(linkage(X, k), 3, "maxclust").tolist() for k in ("single", "complete", "average")},
    **{f"moons_{k}": fcluster(linkage(moons, k), 3, "maxclust").tolist() for k in ("single", "complete", "average")},
    "welch": test(stats.ttest_ind(b, c, equal_var=False)),
    "student": test(stats.ttest_ind(b, c)),
    "paired": test(stats.ttest_rel(a, b)),
    "one_sample": test(stats.ttest_1samp(a, 5.1)),
    "one_sample_less": test(stats.ttest_1samp(a, 5.1, alternative="less")),
    "welch_interval": list(map(float, stats.ttest_ind(b, c, equal_var=False).confidence_interval(0.9))),
    "anova": [float(v) for v in stats.f_oneway(X[y == 0, 1], X[y == 1, 1], X[y == 2, 1])],
    "chi_square": [float(v) for v in stats.chi2_contingency(table, correction=False)[:3]],
    "chi_square_yates": [float(v) for v in stats.chi2_contingency(table[1:], correction=True)[:3]],
}
with open(HERE / "reference.json", "w") as f:
    json.dump(reference, f, indent=1)
    f.write("\n")
