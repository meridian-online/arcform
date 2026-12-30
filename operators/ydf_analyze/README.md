# ydf_analyze

Explains a saved decision forest that `ydf@1` wrote. `op: ydf_analyze@1` loads a saved [YDF](https://ydf.readthedocs.io) model directory and writes a Parquet table in one of four modes: `importance` (structural variable importances from the model, plus permutation importances when `data` is given), `partial_dependence` (mean predictions over a grid of values for each feature), `shap` (TreeSHAP contributions per scored row), or `structure` (the nodes and readable text of the forest's trees).

Every mode runs on one thread with no wall-clock limit, so two runs on the same model and data write the same Parquet bytes.

This operator runs Python under `uv` because YDF's own interface is its Python package: no DuckDB extension and no Rust crate reads a YDF model.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Explains a saved decision forest with variable importance, partial dependence, per-row SHAP values, or a readable tree structure.

### What it wraps

- [YDF (Yggdrasil Decision Forests)](https://ydf.readthedocs.io): Loads the saved model and computes variable importances, partial dependence, TreeSHAP values and tree structure.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet data input and writes the explanation table.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `model` | directory | yes | The directory holding the saved YDF model. |
| `data` | file | no | The Parquet file of rows to explain (required for `partial_dependence` and `shap`, optional for `importance`). |
| `features` | list of column of `data` | no | Optional subset of model features for `partial_dependence`. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file holding the explanation table for the chosen mode. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `max_depth` | integer | no | none | At most this depth from each tree's root. Unset, full depth. Used in `structure`; ignored in other modes. |
| `max_trees` | integer | no | none | At most this many trees from the forest, starting from tree 0. Unset, every tree. Used in `structure`; ignored in other modes. |
| `mode` | one of `partial_dependence`, `shap`, `structure`, `importance` | yes | none | What to write: `importance` (variable importances from the model, plus permutation importances when `data` is given), `partial_dependence` (mean predictions across a grid of values for each feature), `shap` (TreeSHAP contributions per row of `data`), or `structure` (tree nodes and readable text diagrams). |
| `num_bins` | integer | no | none | How many quantile grid points to evaluate for each numerical feature in `partial_dependence`. Unset, 20. Used in `partial_dependence`; ignored in other modes. |
| `permutation_rounds` | integer | no | none | How many permutation rounds to average for permutation variable importance when `data` is supplied in `importance`. Unset, 1. Ignored in other modes. |

### Example step

```yaml
- name: explain_churn
  op: ydf_analyze@1
  with:
    model: build/churn_model
    mode: shap
    data: build/customers_current.parquet
    out: build/churn_shap.parquet
```

<!-- arc:reference:end -->
