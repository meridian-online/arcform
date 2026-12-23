# ydf_apply

Scores a table with a decision forest that an earlier step saved. `op: ydf_apply@1` loads the model directory a [`ydf@1`](../ydf/README.md) step wrote to its `model`, applies it to a Parquet file, and writes the rows back in order with a prediction column added, and for classification the probability of the predicted class. It needs no training data and trains nothing, so a model can be trained in one Protocol and used in another.

On the rows a model was trained with, the predictions are those the training step gave. A class comes back as text even when the label was a number or a boolean, because a YDF model keeps the names of its classes and not their type; cast the column in a SQL step after this one if you need the original type.

This operator runs Python under `uv` because YDF's own interface is its Python package: no DuckDB extension and no Rust crate reads a YDF model.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Scores a Parquet file with a decision forest that `ydf` saved, without its training data.

### What it wraps

- [YDF (Yggdrasil Decision Forests)](https://ydf.readthedocs.io): Loads the saved model and applies it.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet input and writes the predictions.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `model` | directory | yes | The directory holding the saved model. |
| `score` | file | yes | The Parquet file the model is applied to. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of predictions: the scored rows plus the prediction column. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `prediction_column` | string | no | `prediction` | The name of the prediction column in `out`. A class comes back as text, because a YDF model does not keep its label's type; a regression model's prediction is DOUBLE. Refused when the scored table already has the column. |

### Example step

```yaml
- name: score_new_customers
  op: ydf_apply@1
  with:
    model: build/churn_model
    score: build/customers_new.parquet
    out: build/churn_new.parquet
```

<!-- arc:reference:end -->
