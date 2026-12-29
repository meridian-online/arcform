# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "lifelines==0.30.3",
#   "numpy==2.2.4",
#   "pandas==2.2.3",
#   "scikit-learn==1.6.1",
#   "scipy==1.15.2",
#   "statsmodels==0.14.4",
# ]
# ///
"""Writes the reference answers that tests/stats_operations.rs compares arc's
`fit-survival`, `evaluate-distribution` and `estimate-density` against.

Run with `uv run tests/fixtures/stats/reference.py` from the repository root.
"""

from __future__ import annotations

import json
import math
from pathlib import Path

import numpy as np
import pandas as pd
from lifelines import CoxPHFitter, KaplanMeierFitter
from lifelines.datasets import load_rossi
from scipy import stats
from sklearn.neighbors import KernelDensity
from statsmodels.duration.hazard_regression import PHReg

HERE = Path(__file__).resolve().parent

# Freireich et al. (1963) / Gehan (1965) acute leukaemia remission times (weeks):
# 21 patients on 6-MP (with right-censoring) and 21 controls (all uncensored).
GEHAN_ROWS = [
    {"time": t, "event": e, "group": "6-MP"}
    for t, e in [
        (6, 1), (6, 1), (6, 1), (6, 0), (7, 1), (9, 0), (10, 1), (10, 0),
        (11, 0), (13, 1), (16, 1), (17, 0), (19, 0), (20, 0), (22, 1),
        (23, 1), (25, 0), (32, 0), (32, 0), (34, 0), (35, 0),
    ]
] + [
    {"time": t, "event": e, "group": "Control"}
    for t, e in [
        (1, 1), (1, 1), (2, 1), (2, 1), (3, 1), (4, 1), (4, 1), (5, 1),
        (5, 1), (8, 1), (8, 1), (8, 1), (8, 1), (11, 1), (11, 1), (12, 1),
        (12, 1), (15, 1), (17, 1), (22, 1), (23, 1),
    ]
]


def kaplan_meier_ref(df: pd.DataFrame, time_col: str, event_col: str, alpha: float = 0.05) -> list[dict]:
    kmf = KaplanMeierFitter(alpha=alpha)
    kmf.fit(df[time_col], df[event_col])
    ev_times = sorted(float(t) for t in df.loc[df[event_col] == 1, time_col].unique())
    rows = []
    gsum = 0.0
    for t in ev_times:
        at_risk = int(kmf.event_table.loc[t, "at_risk"])
        events = int(kmf.event_table.loc[t, "observed"])
        surv = float(kmf.survival_function_.loc[t].iloc[0])
        ci_lo = float(kmf.confidence_interval_.loc[t].iloc[0])
        ci_hi = float(kmf.confidence_interval_.loc[t].iloc[1])
        if events < at_risk:
            gsum += events / (at_risk * (at_risk - events))
        se = 0.0 if surv <= 0.0 else surv * math.sqrt(gsum)
        rows.append({
            "time": t,
            "at_risk": at_risk,
            "events": events,
            "survival": surv,
            "std_error": se,
            "ci_lower": ci_lo,
            "ci_upper": ci_hi,
        })
    return rows


def cox_efron_ref(df: pd.DataFrame, time_col: str, event_col: str, features: list[str], alpha: float = 0.05) -> list[dict]:
    cph = CoxPHFitter(alpha=alpha)
    cph.fit(df[[time_col, event_col, *features]], duration_col=time_col, event_col=event_col)
    s = cph.summary
    z_crit = float(stats.norm.ppf(1.0 - alpha / 2.0))
    rows = []
    for f in features:
        coef = float(s.loc[f, "coef"])
        se = float(s.loc[f, "se(coef)"])
        rows.append({
            "feature": f,
            "coefficient": coef,
            "hazard_ratio": float(s.loc[f, "exp(coef)"]),
            "std_error": se,
            "z_score": float(s.loc[f, "z"]),
            "p_value": float(s.loc[f, "p"]),
            "ci_lower": coef - z_crit * se,
            "ci_upper": coef + z_crit * se,
            "hazard_ratio_lower": math.exp(coef - z_crit * se),
            "hazard_ratio_upper": math.exp(coef + z_crit * se),
        })
    return rows


def cox_breslow_ref(df: pd.DataFrame, time_col: str, event_col: str, features: list[str], alpha: float = 0.05) -> list[dict]:
    mod = PHReg(
        df[time_col].to_numpy(float),
        df[features].to_numpy(float),
        status=df[event_col].to_numpy(int),
        ties="breslow",
    )
    res = mod.fit()
    z_crit = float(stats.norm.ppf(1.0 - alpha / 2.0))
    rows = []
    for idx, f in enumerate(features):
        coef = float(res.params[idx])
        se = float(res.bse[idx])
        z = coef / se
        p = float(2.0 * stats.norm.sf(abs(z)))
        rows.append({
            "feature": f,
            "coefficient": coef,
            "hazard_ratio": math.exp(coef),
            "std_error": se,
            "z_score": z,
            "p_value": p,
            "ci_lower": coef - z_crit * se,
            "ci_upper": coef + z_crit * se,
            "hazard_ratio_lower": math.exp(coef - z_crit * se),
            "hazard_ratio_upper": math.exp(coef + z_crit * se),
        })
    return rows


def det_fit_predict(X: np.ndarray, Q: np.ndarray, max_depth: int, min_leaf_size: int) -> list[float]:
    n, d = X.shape
    lo0, hi0 = X.min(axis=0), X.max(axis=0)
    nodes = [(1, 0, lo0.copy(), hi0.copy(), [True] * d, np.arange(n))]
    leaves = []
    while nodes:
        nid, depth, lo, hi, lo_closed, idxs = nodes.pop(0)
        nt = len(idxs)
        if depth >= max_depth or nt < 2 * min_leaf_size:
            leaves.append((lo, hi, lo_closed, nt))
            continue
        best = None
        base = float(nt * nt)
        for j in range(d):
            span = float(hi[j] - lo[j])
            if span <= 0.0:
                continue
            vals = X[idxs, j]
            uniq = np.unique(vals)
            for m in range(len(uniq) - 1):
                s = 0.5 * float(uniq[m] + uniq[m + 1])
                if s <= lo[j] or s >= hi[j]:
                    continue
                mask_l = vals <= s
                nl = int(mask_l.sum())
                nr = nt - nl
                if nl < min_leaf_size or nr < min_leaf_size:
                    continue
                gain = span * ((nl * nl) / (s - float(lo[j])) + (nr * nr) / (float(hi[j]) - s)) - base
                if gain > 1e-12:
                    key = (gain, -j, -s)
                    if best is None or key > best[0]:
                        best = (key, j, s, mask_l)
        if best is None:
            leaves.append((lo, hi, lo_closed, nt))
        else:
            _, j, s, mask_l = best
            lo_l, hi_l, lc_l = lo.copy(), hi.copy(), list(lo_closed)
            hi_l[j] = s
            lo_r, hi_r, lc_r = lo.copy(), hi.copy(), list(lo_closed)
            lo_r[j] = s
            lc_r[j] = False
            nodes.append((2 * nid, depth + 1, lo_l, hi_l, lc_l, idxs[mask_l]))
            nodes.append((2 * nid + 1, depth + 1, lo_r, hi_r, lc_r, idxs[~mask_l]))

    out = []
    for q in Q:
        val = 0.0
        for lo, hi, lc, nt in leaves:
            if all((lo[j] <= q[j] <= hi[j]) if lc[j] else (lo[j] < q[j] <= hi[j]) for j in range(d)):
                val = float(nt / (n * float(np.prod(hi - lo))))
                break
        out.append(val)
    return out


def main() -> None:
    rossi = load_rossi()
    rossi.to_csv(HERE / "rossi.csv", index=False)

    gehan = pd.DataFrame(GEHAN_ROWS)
    gehan["treated"] = (gehan["group"] == "6-MP").astype(int)

    rossi_features = ["fin", "age", "race", "wexp", "mar", "paro", "prio"]

    # Large survival table (3,000 rows, 2,100 events, |ll| > 15,000) generated by a
    # deterministic closed-form expression replicated identically in DuckDB SQL.
    idx = np.arange(1, 3001, dtype=np.int64)
    lx1 = np.sin(idx * 0.13)
    lx2 = np.cos(idx * 0.29)
    lx3 = np.sin(idx * 0.47 + 0.5)
    lu = ((idx * 7919) % 997 + 1) / 998.0
    lt = -np.log(lu) * np.exp(-(0.4 * lx1 - 0.3 * lx2 + 0.2 * lx3))
    lev = ((idx % 10) < 7).astype(int)
    large_df = pd.DataFrame({"t": lt, "ev": lev, "x1": lx1, "x2": lx2, "x3": lx3})

    survival = {
        "gehan_rows": GEHAN_ROWS,
        "gehan_km_all": kaplan_meier_ref(gehan, "time", "event"),
        "gehan_km_by_group": {
            grp: kaplan_meier_ref(sub, "time", "event")
            for grp, sub in gehan.groupby("group", sort=True)
        },
        "gehan_km_90": kaplan_meier_ref(gehan[gehan["group"] == "6-MP"], "time", "event", alpha=0.10),
        "gehan_cox_efron": cox_efron_ref(gehan, "time", "event", ["treated"]),
        "rossi_km": kaplan_meier_ref(rossi, "week", "arrest"),
        "rossi_cox_efron": cox_efron_ref(rossi, "week", "arrest", rossi_features),
        "rossi_cox_90": cox_efron_ref(rossi, "week", "arrest", rossi_features, alpha=0.10),
        "rossi_cox_breslow": cox_breslow_ref(rossi, "week", "arrest", rossi_features),
        "large_cox_efron": cox_efron_ref(large_df, "t", "ev", ["x1", "x2", "x3"]),
    }

    xs_cont = [-1.5, 0.0, 0.5, 1.96]
    ps = [0.05, 0.25, 0.5, 0.75, 0.975]
    ps3 = [0.2, 0.5, 0.8]
    xs_pos = [0.25, 1.0, 2.5, 5.0]
    xs_unit = [0.1, 0.3, 0.5, 0.8]
    xs_int = [0, 2, 2.7, 4, 7]

    distributions = {
        "normal": {
            "params": {"mean": 10.0, "stddev": 2.5},
            "x": [7.5, 10.0, 12.5, 14.9],
            "p": ps,
            "density": [float(stats.norm.pdf(v, loc=10.0, scale=2.5)) for v in [7.5, 10.0, 12.5, 14.9]],
            "cdf": [float(stats.norm.cdf(v, loc=10.0, scale=2.5)) for v in [7.5, 10.0, 12.5, 14.9]],
            "quantile": [float(stats.norm.ppf(q, loc=10.0, scale=2.5)) for q in ps],
        },
        "students_t": {
            "params": {"degrees_of_freedom": 10.0},
            "x": xs_cont,
            "p": ps,
            "density": [float(stats.t.pdf(v, df=10.0)) for v in xs_cont],
            "cdf": [float(stats.t.cdf(v, df=10.0)) for v in xs_cont],
            "quantile": [float(stats.t.ppf(q, df=10.0)) for q in ps],
        },
        "chi_squared": {
            "params": {"degrees_of_freedom": 5.0},
            "x": xs_pos,
            "p": ps,
            "density": [float(stats.chi2.pdf(v, df=5.0)) for v in xs_pos],
            "cdf": [float(stats.chi2.cdf(v, df=5.0)) for v in xs_pos],
            "quantile": [float(stats.chi2.ppf(q, df=5.0)) for q in ps],
        },
        "fisher_f": {
            "params": {"d1": 5.0, "d2": 10.0},
            "x": xs_pos,
            "p": ps,
            "density": [float(stats.f.pdf(v, 5.0, 10.0)) for v in xs_pos],
            "cdf": [float(stats.f.cdf(v, 5.0, 10.0)) for v in xs_pos],
            "quantile": [float(stats.f.ppf(q, 5.0, 10.0)) for q in ps],
        },
        "exponential": {
            "params": {"rate": 2.0},
            "x": [-1.0, *xs_pos],
            "p": ps,
            "density": [float(stats.expon.pdf(v, scale=0.5)) for v in [-1.0, *xs_pos]],
            "cdf": [float(stats.expon.cdf(v, scale=0.5)) for v in [-1.0, *xs_pos]],
            "quantile": [float(stats.expon.ppf(q, scale=0.5)) for q in ps],
        },
        "gamma": {
            "params": {"shape": 2.0, "scale": 3.0},
            "x": xs_pos,
            "p": ps,
            "density": [float(stats.gamma.pdf(v, a=2.0, scale=3.0)) for v in xs_pos],
            "cdf": [float(stats.gamma.cdf(v, a=2.0, scale=3.0)) for v in xs_pos],
            "quantile": [float(stats.gamma.ppf(q, a=2.0, scale=3.0)) for q in ps],
        },
        "beta": {
            "params": {"alpha": 2.0, "beta": 5.0},
            "x": [*xs_unit, 1.5],
            "p": ps,
            "density": [float(stats.beta.pdf(v, 2.0, 5.0)) for v in [*xs_unit, 1.5]],
            "cdf": [float(stats.beta.cdf(v, 2.0, 5.0)) for v in [*xs_unit, 1.5]],
            "quantile": [float(stats.beta.ppf(q, 2.0, 5.0)) for q in ps],
        },
        "weibull": {
            "params": {"shape": 2.0, "scale": 3.0},
            "x": xs_pos,
            "p": ps,
            "density": [float(stats.weibull_min.pdf(v, c=2.0, scale=3.0)) for v in xs_pos],
            "cdf": [float(stats.weibull_min.cdf(v, c=2.0, scale=3.0)) for v in xs_pos],
            "quantile": [float(stats.weibull_min.ppf(q, c=2.0, scale=3.0)) for q in ps],
        },
        "lognormal": {
            "params": {"log_mean": 0.5, "log_sd": 0.8},
            "x": xs_pos,
            "p": ps,
            "density": [float(stats.lognorm.pdf(v, s=0.8, scale=math.exp(0.5))) for v in xs_pos],
            "cdf": [float(stats.lognorm.cdf(v, s=0.8, scale=math.exp(0.5))) for v in xs_pos],
            "quantile": [float(stats.lognorm.ppf(q, s=0.8, scale=math.exp(0.5))) for q in ps],
        },
        "uniform_real": {
            "params": {"min": 1.0, "max": 5.0},
            "x": [1.5, 2.5, 4.0, 4.9],
            "p": ps,
            "density": [float(stats.uniform.pdf(v, loc=1.0, scale=4.0)) for v in [1.5, 2.5, 4.0, 4.9]],
            "cdf": [float(stats.uniform.cdf(v, loc=1.0, scale=4.0)) for v in [1.5, 2.5, 4.0, 4.9]],
            "quantile": [float(stats.uniform.ppf(q, loc=1.0, scale=4.0)) for q in ps],
        },
        "uniform_int": {
            "params": {"min": 1, "max": 6},
            "x": [0, 1, 2.7, 3, 5, 6, 7],
            "p": [0.1, 0.5, 0.9],
            "density": [float(stats.randint.pmf(v, 1, 7)) for v in [0, 1, 2.7, 3, 5, 6, 7]],
            "cdf": [float(stats.randint.cdf(v, 1, 7)) for v in [0, 1, 2.7, 3, 5, 6, 7]],
            "quantile": [int(stats.randint.ppf(q, 1, 7)) for q in [0.1, 0.5, 0.9]],
        },
        "binomial": {
            "params": {"trials": 10, "prob": 0.3},
            "x": [-1, *xs_int, 12],
            "p": [0.1, 0.5, 0.9],
            "density": [float(stats.binom.pmf(v, 10, 0.3)) for v in [-1, *xs_int, 12]],
            "cdf": [float(stats.binom.cdf(v, 10, 0.3)) for v in [-1, *xs_int, 12]],
            "quantile": [float(stats.binom.ppf(q, 10, 0.3)) for q in [0.1, 0.5, 0.9]],
        },
        "poisson": {
            "params": {"rate": 4.0},
            "x": xs_int,
            "p": [0.1, 0.5, 0.9],
            "density": [float(stats.poisson.pmf(v, 4.0)) for v in xs_int],
            "cdf": [float(stats.poisson.cdf(v, 4.0)) for v in xs_int],
            "quantile": [float(stats.poisson.ppf(q, 4.0)) for q in [0.1, 0.5, 0.9]],
        },
        "triangular": {
            "params": {"lower": 0.0, "mode": 2.0, "upper": 5.0},
            "x": [0.5, 1.5, 2.0, 4.0],
            "p": ps,
            "density": [float(stats.triang.pdf(v, c=2.0 / 5.0, loc=0.0, scale=5.0)) for v in [0.5, 1.5, 2.0, 4.0]],
            "cdf": [float(stats.triang.cdf(v, c=2.0 / 5.0, loc=0.0, scale=5.0)) for v in [0.5, 1.5, 2.0, 4.0]],
            "quantile": [float(stats.triang.ppf(q, c=2.0 / 5.0, loc=0.0, scale=5.0)) for q in ps],
        },
    }

    s_n20 = math.sqrt(20.0)
    distributions_extended = {
        "arcsine": {
            "params": {"min": 1.0, "max": 4.0},
            "x": [1.5, 2.5, 3.5],
            "p": ps3,
            "density": [float(stats.arcsine.pdf(v, loc=1.0, scale=3.0)) for v in [1.5, 2.5, 3.5]],
            "cdf": [float(stats.arcsine.cdf(v, loc=1.0, scale=3.0)) for v in [1.5, 2.5, 3.5]],
            "quantile": [float(stats.arcsine.ppf(q, loc=1.0, scale=3.0)) for q in ps3],
        },
        "bernoulli": {
            "params": {"prob": 0.35},
            "x": [0, 0.5, 1],
            "p": [0.2, 0.8],
            "density": [float(stats.bernoulli.pmf(v, 0.35)) for v in [0, 0.5, 1]],
            "cdf": [float(stats.bernoulli.cdf(v, 0.35)) for v in [0, 0.5, 1]],
            "quantile": [float(stats.bernoulli.ppf(q, 0.35)) for q in [0.2, 0.8]],
        },
        "cauchy": {
            "params": {"location": 1.5, "scale": 2.5},
            "x": [-1.0, 1.5, 4.0],
            "p": ps3,
            "density": [float(stats.cauchy.pdf(v, loc=1.5, scale=2.5)) for v in [-1.0, 1.5, 4.0]],
            "cdf": [float(stats.cauchy.cdf(v, loc=1.5, scale=2.5)) for v in [-1.0, 1.5, 4.0]],
            "quantile": [float(stats.cauchy.ppf(q, loc=1.5, scale=2.5)) for q in ps3],
        },
        "extreme_value": {
            "params": {"location": 1.2, "scale": 2.3},
            "x": [0.0, 1.2, 3.5],
            "p": ps3,
            "density": [float(stats.gumbel_r.pdf(v, loc=1.2, scale=2.3)) for v in [0.0, 1.2, 3.5]],
            "cdf": [float(stats.gumbel_r.cdf(v, loc=1.2, scale=2.3)) for v in [0.0, 1.2, 3.5]],
            "quantile": [float(stats.gumbel_r.ppf(q, loc=1.2, scale=2.3)) for q in ps3],
        },
        "geometric": {
            "params": {"prob": 0.35},
            "x": [0, 1, 2.7, 3],
            "p": ps3,
            "density": [float(stats.geom.pmf(v, 0.35, loc=-1)) for v in [0, 1, 2.7, 3]],
            "cdf": [float(stats.geom.cdf(v, 0.35, loc=-1)) for v in [0, 1, 2.7, 3]],
            "quantile": [float(stats.geom.ppf(q, 0.35, loc=-1)) for q in ps3],
        },
        "hypergeometric": {
            "params": {"successes": 7, "draws": 12, "population": 20},
            "x": [2, 2.7, 4, 6],
            "p": ps3,
            "density": [float(stats.hypergeom.pmf(v, 20, 7, 12)) for v in [2, 2.7, 4, 6]],
            "cdf": [float(stats.hypergeom.cdf(math.floor(v), 20, 7, 12)) for v in [2, 2.7, 4, 6]],
            "quantile": [float(stats.hypergeom.ppf(q, 20, 7, 12)) for q in ps3],
        },
        "inverse_chi_squared": {
            "params": {"degrees_of_freedom": 5.0, "scale": 2.0},
            "x": [0.5, 1.5, 4.0],
            "p": ps3,
            "density": [float(stats.invgamma.pdf(v, a=2.5, scale=5.0)) for v in [0.5, 1.5, 4.0]],
            "cdf": [float(stats.invgamma.cdf(v, a=2.5, scale=5.0)) for v in [0.5, 1.5, 4.0]],
            "quantile": [float(stats.invgamma.ppf(q, a=2.5, scale=5.0)) for q in ps3],
        },
        "inverse_gamma": {
            "params": {"shape": 3.0, "scale": 2.0},
            "x": [0.4, 1.0, 3.0],
            "p": ps3,
            "density": [float(stats.invgamma.pdf(v, a=3.0, scale=2.0)) for v in [0.4, 1.0, 3.0]],
            "cdf": [float(stats.invgamma.cdf(v, a=3.0, scale=2.0)) for v in [0.4, 1.0, 3.0]],
            "quantile": [float(stats.invgamma.ppf(q, a=3.0, scale=2.0)) for q in ps3],
        },
        "inverse_gaussian": {
            "params": {"mean": 2.0, "shape": 3.5},
            "x": [0.5, 1.5, 4.0],
            "p": ps3,
            "density": [float(stats.invgauss.pdf(v, mu=2.0 / 3.5, scale=3.5)) for v in [0.5, 1.5, 4.0]],
            "cdf": [float(stats.invgauss.cdf(v, mu=2.0 / 3.5, scale=3.5)) for v in [0.5, 1.5, 4.0]],
            "quantile": [float(stats.invgauss.ppf(q, mu=2.0 / 3.5, scale=3.5)) for q in ps3],
        },
        "kolmogorov_smirnov": {
            "params": {"sample_size": 20.0},
            "x": [0.1, 0.2, 0.35],
            "p": ps3,
            "density": [float(stats.kstwobign.pdf(s_n20 * v) * s_n20) for v in [0.1, 0.2, 0.35]],
            "cdf": [float(stats.kstwobign.cdf(s_n20 * v)) for v in [0.1, 0.2, 0.35]],
            "quantile": [float(stats.kstwobign.ppf(q) / s_n20) for q in ps3],
        },
        "laplace": {
            "params": {"location": 1.5, "scale": 2.5},
            "x": [-1.0, 1.5, 4.0],
            "p": ps3,
            "density": [float(stats.laplace.pdf(v, loc=1.5, scale=2.5)) for v in [-1.0, 1.5, 4.0]],
            "cdf": [float(stats.laplace.cdf(v, loc=1.5, scale=2.5)) for v in [-1.0, 1.5, 4.0]],
            "quantile": [float(stats.laplace.ppf(q, loc=1.5, scale=2.5)) for q in ps3],
        },
        "logistic": {
            "params": {"location": 1.5, "scale": 2.5},
            "x": [-1.0, 1.5, 4.0],
            "p": ps3,
            "density": [float(stats.logistic.pdf(v, loc=1.5, scale=2.5)) for v in [-1.0, 1.5, 4.0]],
            "cdf": [float(stats.logistic.cdf(v, loc=1.5, scale=2.5)) for v in [-1.0, 1.5, 4.0]],
            "quantile": [float(stats.logistic.ppf(q, loc=1.5, scale=2.5)) for q in ps3],
        },
        "negative_binomial": {
            "params": {"successes": 5, "prob": 0.4},
            "x": [2, 2.7, 5, 10],
            "p": ps3,
            "density": [float(stats.nbinom.pmf(v, 5, 0.4)) for v in [2, 2.7, 5, 10]],
            "cdf": [float(stats.nbinom.cdf(v, 5, 0.4)) for v in [2, 2.7, 5, 10]],
            "quantile": [float(stats.nbinom.ppf(q, 5, 0.4)) for q in ps3],
        },
        "non_central_chi_squared": {
            "params": {"degrees_of_freedom": 4.0, "noncentrality": 2.5},
            "x": [1.5, 5.0, 10.0],
            "p": ps3,
            "density": [float(stats.ncx2.pdf(v, df=4.0, nc=2.5)) for v in [1.5, 5.0, 10.0]],
            "cdf": [float(stats.ncx2.cdf(v, df=4.0, nc=2.5)) for v in [1.5, 5.0, 10.0]],
            "quantile": [float(stats.ncx2.ppf(q, df=4.0, nc=2.5)) for q in ps3],
        },
        "non_central_f": {
            "params": {"d1": 5.0, "d2": 10.0, "noncentrality": 2.5},
            "x": [0.5, 1.5, 3.0],
            "p": ps3,
            "density": [float(stats.ncf.pdf(v, 5.0, 10.0, 2.5)) for v in [0.5, 1.5, 3.0]],
            "cdf": [float(stats.ncf.cdf(v, 5.0, 10.0, 2.5)) for v in [0.5, 1.5, 3.0]],
            "quantile": [float(stats.ncf.ppf(q, 5.0, 10.0, 2.5)) for q in ps3],
        },
        "non_central_t": {
            "params": {"degrees_of_freedom": 10.0, "noncentrality": 1.5},
            "x": [0.0, 1.5, 3.0],
            "p": ps3,
            "density": [float(stats.nct.pdf(v, df=10.0, nc=1.5)) for v in [0.0, 1.5, 3.0]],
            "cdf": [float(stats.nct.cdf(v, df=10.0, nc=1.5)) for v in [0.0, 1.5, 3.0]],
            "quantile": [float(stats.nct.ppf(q, df=10.0, nc=1.5)) for q in ps3],
        },
        "pareto": {
            "params": {"scale": 2.0, "shape": 3.0},
            "x": [2.5, 4.0, 8.0],
            "p": ps3,
            "density": [float(stats.pareto.pdf(v, b=3.0, scale=2.0)) for v in [2.5, 4.0, 8.0]],
            "cdf": [float(stats.pareto.cdf(v, b=3.0, scale=2.0)) for v in [2.5, 4.0, 8.0]],
            "quantile": [float(stats.pareto.ppf(q, b=3.0, scale=2.0)) for q in ps3],
        },
        "rayleigh": {
            "params": {"scale": 2.5},
            "x": [1.0, 2.5, 5.0],
            "p": ps3,
            "density": [float(stats.rayleigh.pdf(v, scale=2.5)) for v in [1.0, 2.5, 5.0]],
            "cdf": [float(stats.rayleigh.cdf(v, scale=2.5)) for v in [1.0, 2.5, 5.0]],
            "quantile": [float(stats.rayleigh.ppf(q, scale=2.5)) for q in ps3],
        },
        "skew_normal": {
            "params": {"location": 1.0, "scale": 2.0, "shape": 3.0},
            "x": [0.5, 2.0, 4.0],
            "p": ps3,
            "density": [float(stats.skewnorm.pdf(v, a=3.0, loc=1.0, scale=2.0)) for v in [0.5, 2.0, 4.0]],
            "cdf": [float(stats.skewnorm.cdf(v, a=3.0, loc=1.0, scale=2.0)) for v in [0.5, 2.0, 4.0]],
            "quantile": [float(stats.skewnorm.ppf(q, a=3.0, loc=1.0, scale=2.0)) for q in ps3],
        },
    }

    rng = np.random.default_rng(2026)
    sample_1d = np.concatenate([
        rng.normal(-2.0, 0.6, size=45),
        rng.normal(2.5, 0.9, size=35),
    ])
    queries_1d = np.array([-3.0, -2.0, 0.0, 2.5, 4.5, 10.0])
    grid_1d = np.linspace(float(sample_1d.min()), float(sample_1d.max()), 9)

    kde_scott = stats.gaussian_kde(sample_1d, bw_method="scott")
    kde_silv = stats.gaussian_kde(sample_1d, bw_method="silverman")
    sk_1d = KernelDensity(kernel="gaussian", bandwidth=0.75).fit(sample_1d[:, None])

    sample_2d = np.vstack([
        rng.normal([0.0, 0.0], [0.5, 0.5], size=(50, 2)),
        rng.normal([3.0, 2.0], [0.7, 0.4], size=(40, 2)),
    ])
    queries_2d = np.array([
        [0.0, 0.0],
        [3.0, 2.0],
        [1.5, 1.0],
        [-5.0, 0.0],
        [float(sample_2d[:, 0].min()), float(sample_2d[:, 1].min())],
        [float(sample_2d[:, 0].max()), float(sample_2d[:, 1].max())],
    ])
    sk_2d = KernelDensity(kernel="gaussian", bandwidth=0.6).fit(sample_2d)

    density = {
        "sample_1d": [float(v) for v in sample_1d],
        "queries_1d": [float(v) for v in queries_1d],
        "grid_1d_9": [float(v) for v in grid_1d],
        "kde_1d_scott_queries": [float(v) for v in kde_scott.evaluate(queries_1d)],
        "kde_1d_silverman_queries": [float(v) for v in kde_silv.evaluate(queries_1d)],
        "kde_1d_bw075_queries": [float(math.exp(v)) for v in sk_1d.score_samples(queries_1d[:, None])],
        "kde_1d_scott_grid9": [float(v) for v in kde_scott.evaluate(grid_1d)],
        "det_1d_queries": det_fit_predict(sample_1d[:, None], queries_1d[:, None], max_depth=4, min_leaf_size=5),
        "sample_2d": [[float(r[0]), float(r[1])] for r in sample_2d],
        "queries_2d": [[float(r[0]), float(r[1])] for r in queries_2d],
        "kde_2d_bw06_queries": [float(math.exp(v)) for v in sk_2d.score_samples(queries_2d)],
        "det_2d_queries": det_fit_predict(sample_2d, queries_2d, max_depth=4, min_leaf_size=5),
    }

    payload = {
        "survival": survival,
        "distributions": distributions,
        "distributions_extended": distributions_extended,
        "density": density,
    }
    (HERE / "reference.json").write_text(json.dumps(payload, indent=2, allow_nan=False) + "\n")
    print(f"Wrote {HERE / 'rossi.csv'} and {HERE / 'reference.json'}")


if __name__ == "__main__":
    main()
