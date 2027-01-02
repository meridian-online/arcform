# Map refit stability and persisted fits (`umap_project@1`)

This folder holds the reproducible evaluation that measured how much a `umap_project@1` map moves when rows are appended and refit, and priced out-of-sample placement (`UMAP.transform`) before `fit:` was built.

`check_findings.py` runs in CI and verifies that every number stated below and in [CHANGELOG.md](../../CHANGELOG.md) agrees with the committed `results.json` and `transform_pricing.json`.

## Appending rows moves the whole map

Without `--fit`, `umap_project@1` has no memory between invocations. Each step starts a fresh `uv run`, reads one Parquet, and runs a full `fit_transform` over everything, old rows and new, so every point can move. An explorer who appends rows and reruns cannot tell, from the map alone, whether the picture changed because the data did or because the layout was refit around it.

With `--fit` (`fit:` in `arcform.yaml`), it keeps the fitted projection on disk and places new rows into that layout with `UMAP.transform`. The measurement below came first: this section records what refitting costs, the next section records what `UMAP.transform` costs, and `operators/umap_project/README.md` documents the shipped `fit:` behaviour.

**How much, re-measured 2026-08-25 (`uv run eval/map-refit-stability/measure.py`, committed output in `results.json`).** 3,000 rows of Homebrew package descriptions, embedded with `minishlab/potion-base-8M` through the DuckDB embedding extension the `embed-text` operation calls, then projected through `umap_project@1` itself with no reimplementation of either. The corpus is `eval/map-refit-stability/corpus.parquet`, committed (not `examples/brewtrend`'s own output, which is gitignored and rebuilt from live rolling analytics on every `arc run`): a frozen, deterministic 4,500-row slice, ordered by `name` so nothing is cherry-picked, of which the first 3,000 are the existing map and the next rows are the appended ones. See `measure.py`'s docstring for the exact query that produced it, and re-run the harness rather than taking this table on trust.

**Why these numbers moved on 2026-08-25.** The harness stopped computing its own vectors and started taking them from the DuckDB embedding extension, so the input to every fit below changed slightly (ordinary text agreed to float32 noise; package descriptions carrying tokens outside the vocabulary moved further), and a refit is chaotic in the way this eval measures. The 5% append's mean displacement went from 38× to 61× the median gap and its neighbourhood overlap from 0.46 to 0.42; the 50% append landed at the same 268× and moved from 0.35 to 0.36. The finding is unchanged and the control still holds: refitting identical rows still reproduces identical coordinates. Nothing in `umap_project` changed.

Two measures are reported because either alone misleads: raw and normalised displacement of a row's `(x, y)` between fits (UMAP's frame is arbitrary up to rotation and scale between independent fits, which is part of what an explorer sees as the map turning, so it is not aligned away), and the fraction of a row's 20 nearest *other* existing rows shared between the two fits, which isolates whether the refit rearranged existing neighbours rather than merely adding new ones nearby. This quantity is **churn**: both sides compare the same 3,000 base rows, so its ceiling is `1.00` and the no-new-rows control below proves that ceiling is reached. It is a different quantity from the placement **fidelity** figures further down, whose query is a new row and whose ceiling is not `1.00`; the two are never read against each other.

The **no-new-rows control** sets the floor: refitting the identical 3,000 rows from scratch in a separate process reproduces the prior run's coordinates exactly (`0×` displacement, 100% neighbourhood overlap), confirming the operator's pinned seed, thread count and row order.

| append | shared rows scored | mean displacement (× median gap) | 20-NN overlap, mean |
| --- | --- | --- | --- |
| 0% (control) | 3,000 | 0× | 1.00 |
| 5% (150 rows) | 3,000 | 61× | 0.42 |
| 20% (600 rows) | 3,000 | 168× | 0.39 |
| 50% (1,500 rows) | 3,000 | 268× | 0.36 |

A modest append destroys more than half of a point's visual neighbourhood: a 5% append shares only **42%** of a point's 20 nearest map-neighbours with the pre-append layout, and displacement grows from 61 to 268 times the map's typical point spacing as the append grows.

Read against a sibling measurement of how much neighbourhood structure survives *swapping the embedding model entirely* on a comparable text corpus (0.13 long-form, 0.28 short, 0.40 very-short, higher is more retained; this figure comes from a measurement in a different repository, has no source committed here, and is not checked by `check_findings.py` for that reason, so read it as context rather than a pinned claim here) on the same kNN-overlap scale, the two disturbances are the same order of magnitude. Ranked highest to lowest: 5% append (0.42) > swapping the embedder on very-short text (0.40) > 20% append (0.39) ≈ 50% append (0.36) > swapping the embedder on short text (0.28) > swapping the embedder on long-form text (0.13).

## Pricing the alternative: `UMAP.transform`

`umap-learn`'s `UMAP.transform(X)` is public in the pinned bound (`umap-learn>=0.5,<0.6`, resolved `0.5.12` on 2026-08-24) and places new rows into an existing fitted embedding without moving the rows already in it. Verified by running `uv run eval/map-refit-stability/price_transform.py` (committed output in `transform_pricing.json`) against the same 3,000-row base and the same 5%, 20% and 50% append pools.

Four costs, measured rather than assumed:

1. **Model persistence.** `.transform()` needs the fitted reducer object (the k-NN graph and the optimised embedding), not just the output coordinates. Pickled, the fitted reducer for the 3,000-row base is **3.6 MB**. In `arcform`, `fit:` declares it as an asset the step both reads and produces.
2. **Compatibility checks.** A persisted model is valid only for the same base rows under the same knobs (`neighbors`, `min_dist`, `metric`) and column shapes. Before `fit:` shipped, that check was an unbuilt requirement; `umap_project.py` now enforces it via `describe_mismatch`, `match_base_rows`, `describe_unusable_fit` and `place_into_persisted_fit`.
3. **Base row stability.** `reducer.embedding_` was captured right after `fit()` and compared by max absolute difference against `reducer.embedding_` after every `.transform()` call in the pricing script: **0.0**.
4. **Placement fidelity against this corpus's own ceiling.** A 2D map cannot recover every neighbour a 256-d embedding space has. For this corpus at `k=20`, a base row's own base fit recovers **30.3%** of its 256-d neighbourhood, which is the ceiling every number below is read against. Scored against the 256-d embeddings as ground truth (cosine, `k=20`, base rows as the candidate pool on both sides): a **full refit** places a new row at `29.6% / 28.1% / 27.0%` (5% / 20% / 50% appends), 89-97% of the ceiling, least close at the 50% append. **`.transform()`** places the same new rows at `27.0% / 26.4% / 27.2%`, 3 to 4 points below the ceiling; the gap against the full refit itself is `2.6 / 1.7 / -0.2` points, and at 50% appended `.transform()` is marginally ahead of the full refit.

The pricing script self-checks this via `placement_bounds.py`: a full refit's fidelity against the 256-d truth must stay near the ceiling, and `.transform()` cannot read identical to the full refit across fractions, catching a mis-scored candidate pool before numbers reach prose.

## The other alternative and the choice

Holding a step un-run until an explicit user refit action is not implementable in arcform's current step model, where `compute_staleness` (`src/runner/staleness.rs`) always marks a step stale when its declared inputs change (see [docs/ARCHITECTURE.md](../../docs/ARCHITECTURE.md#umap_project1)).

**Choice: persist the fitted model and place appended rows with `.transform()`.** Out-of-sample placement sits 3 to 4 points below this corpus's own ceiling for new rows, measured against the 256-d truth. The argument is the asymmetry between what it protects and what it risks: the base rows, which an explorer has already built a reading around, are held with zero drift, while the slight fidelity gap applies only to newly appended rows. A full refit scrambles every existing coordinate to place new rows barely better than `.transform()` does.

**Where the asymmetry narrows.** The argument assumes appended rows stay a minority of the map and that the explorer cares about reading continuity on the base rows. At 20% appended, new rows are 600 of 3,600 (17% of the map); at 50%, they are 1,500 of 4,500 (a third of the map). When appended rows grow to a large share of the corpus, delete the fit file to refit from scratch.
