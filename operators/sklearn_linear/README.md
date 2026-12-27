# sklearn_linear

Trains a softmax regression or a linear SVM to predict a class. `op: sklearn_linear@1` learns from the rows of a table and writes the model as another table, one row per parameter, in the layout the `train-linear-model` operation writes. Score rows with the `apply-model` operation, and keep the model as files with [`model_store@1`](../model_store/README.md).

A softmax regression gives each class a probability, which `apply-model` adds when its `probability_column` is set. A linear SVM gives none, and `apply-model` refuses `probability_column` for one.

The step leaves out rows missing the target or a feature. It scales the features for training and writes the coefficients for the features as they are in the table, so score with unscaled features too. It holds the training rows in memory.

This operator runs scikit-learn in Python under `uv` because no DuckDB extension that trains these models runs on every machine arc does.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Trains a softmax regression or a linear SVM on a table with scikit-learn, and keeps the model as a table.

### What it wraps

- [scikit-learn](https://scikit-learn.org): Scales the features and trains the model.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Hands the rows to scikit-learn and the model's parameters back.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `table` | table | yes | The table of rows to learn from. |
| `target_column` | column of `table` | yes | The column holding the class to predict. |
| `features` | list of column of `table` | yes | The columns the model learns from. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `model` | table | yes | The model, one row per parameter. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `algorithm` | one of `softmax_regression`, `linear_svm` | yes | none | `softmax_regression` gives each class a probability. `linear_svm` separates each class from the rest by the widest margin and gives no probability, so `apply-model` refuses `probability_column` for it. |
| `regularisation` | number | no | `1.0` | How strongly large coefficients are held back: the inverse of scikit-learn's `C`. Raise it when the model does well on its own rows and badly on new ones. |

### Example step

```yaml
- name: train_species_model
  op: sklearn_linear@1
  with:
    table: iris
    target_column: species
    features: [petal_length, petal_width]
    algorithm: softmax_regression
    model: species_model
```

<!-- arc:reference:end -->
