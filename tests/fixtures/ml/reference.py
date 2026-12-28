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
reference = {
    "linear": [float(ols.intercept_), *ols.coef_.tolist()],
    "logistic": [float(logit.intercept_[0]), *logit.coef_[0].tolist()],
    "logistic_probability": logit.predict_proba(X[two]).max(1).tolist(),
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
