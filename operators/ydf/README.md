# ydf

Trains a decision forest and applies it, in one step. `op: ydf@1` trains a gradient boosted trees, random forest or CART model with [YDF](https://ydf.readthedocs.io) on one Parquet file, then writes a second Parquet file (or the training file again) back with a prediction column added, in the order its rows were in. For classification it also adds the probability of the predicted class. It can save the trained model too, as a directory in YDF's own format.

Training is reproducible: the step trains on one thread with a fixed seed, so two runs on the same inputs write the same predictions, byte for byte. The saved model directory is the exception: YDF writes its files in a different order of bytes each time, so a step that reads the directory re-runs after every training.

Choosing the features, filling or dropping NULL labels, and splitting rows into a training and a scoring table belong in the Protocol's SQL, before this step. Comparing predictions with the truth, or combining the predictions of several models, belongs in SQL after it.

This operator runs Python under `uv` because no DuckDB extension trains gradient boosted trees and keeps the model as a file a later step can read, and no Rust crate offers YDF's learners.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Trains a decision forest with YDF on a Parquet file and writes its predictions, and the model when asked.

### What it wraps

- [YDF (Yggdrasil Decision Forests)](https://ydf.readthedocs.io): Trains the gradient boosted trees, random forest or CART model, applies it, and saves it in its own format.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet inputs and writes the predictions.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `train` | file | yes | The Parquet file the model is trained on. |
| `label` | column of `train` | yes | The column the model learns to predict. |
| `features` | list of column of `train` | no | The columns the model learns from. |
| `score` | file | no | The Parquet file the model is applied to; the training table when unset. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of predictions: the scored rows plus the prediction column. |
| `model` | directory | no | The trained model, in YDF's own format. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `learner` | one of `cart`, `gradient_boosted_trees`, `random_forest` | no | `gradient_boosted_trees` | The decision-forest learner: a single CART tree, gradient boosted trees, or a random forest. |
| `num_trees` | integer | no | none | How many trees to grow. Unset, YDF's default for the learner (300). Refused with `learner: cart`, which grows one tree. |
| `prediction_column` | string | no | `prediction` | The name of the prediction column in `out`. The prediction has the label's type for classification and is DOUBLE for regression. Refused when the scored table already has the column. |
| `seed` | integer | no | `123456` | The random seed. The same seed and data train the same model: training runs on one thread, because YDF's training is the same for a seed only at the same thread count. |
| `task` | one of `classification`, `regression` | no | `classification` | What the label is. `classification`: a class, held as text, an integer or a boolean (a floating-point label is refused), and the prediction is the most probable class. `regression`: a number, and the prediction is a number. |

### Example step

```yaml
- name: predict_churn
  op: ydf@1
  with:
    train: build/customers_train.parquet
    label: churned
    features: [tenure_months, plan, monthly_spend]
    score: build/customers_current.parquet
    out: build/churn_predictions.parquet
    model: build/churn_model
```

<!-- arc:reference:end -->
