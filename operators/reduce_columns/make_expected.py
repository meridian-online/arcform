# /// script
# requires-python = ">=3.12"
# dependencies = ["numpy==2.5.5", "scikit-learn==1.9.1"]
# ///
"""Write tests/fixtures/reduce_columns/expected.json: what scikit-learn's PCA and
TruncatedSVD give on three small made-up tables, which arc's own answers are tested
against.

Not part of the operator, and not run by CI: the file it writes is checked in, so a
test needs neither Python nor scikit-learn. Run it from the repository root to make the
file again:

    uv run operators/reduce_columns/make_expected.py
"""

import json
from pathlib import Path

import numpy as np
from sklearn.decomposition import PCA, TruncatedSVD

OUT = Path("tests/fixtures/reduce_columns/expected.json")


def tables() -> dict[str, tuple[np.ndarray, int]]:
    rng = np.random.default_rng(20261223)
    # Columns on very different scales, two of them related, and more rows than one
    # block of the decomposition takes: the shape of an ordinary table.
    size = rng.normal(1_000_000, 100_000, 300)
    scales = np.c_[
        size,
        size * 0.002 + rng.normal(0, 40, 300),
        rng.normal(5, 3, 300),
        rng.normal(0, 0.01, 300),
    ]
    # Fewer rows than columns.
    wide = rng.normal(size=(8, 20))
    # Twelve columns that hold three directions and a little noise.
    hidden = rng.normal(size=(40, 3)) * [9, 4, 2]
    factors = hidden @ rng.normal(size=(3, 12)) + rng.normal(0, 0.05, (40, 12)) + 7
    return {
        "scales": (np.round(scales, 6), 4),
        "wide": (np.round(wide, 6), 3),
        "factors": (np.round(factors, 6), 3),
    }


def main() -> None:
    cases = []
    for name, (x, k) in tables().items():
        pca = PCA(k, svd_solver="full").fit(x)
        # `arpack` cannot give every component, so the case that asks for all of them
        # takes the exact decomposition TruncatedSVD approximates.
        if k < min(x.shape):
            svd = TruncatedSVD(k, algorithm="arpack", random_state=0).fit(x)
            svd_scores, svd_values = svd.transform(x), svd.singular_values_
        else:
            _, svd_values, vt = np.linalg.svd(x, full_matrices=False)
            svd_scores = x @ vt.T
        cases.append(
            {
                "name": name,
                "components": k,
                "rows": x.tolist(),
                "pca": {
                    "scores": pca.transform(x).tolist(),
                    "singular_values": pca.singular_values_.tolist(),
                    "variance_share": pca.explained_variance_ratio_.tolist(),
                },
                "svd": {
                    "scores": svd_scores.tolist(),
                    "singular_values": svd_values.tolist(),
                },
            }
        )
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(cases) + "\n")


if __name__ == "__main__":
    main()
