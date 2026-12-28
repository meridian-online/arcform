# sklearn_mlp

Trains a small neural network and saves it. `op: sklearn_mlp@1` reads a Parquet file, learns to predict one column from the others with [scikit-learn](https://scikit-learn.org), and saves the network to a directory. With `out` it also writes the rows of the training table, or of another table, back with a prediction column added, and for classification the probability of the predicted class.

The network is a multilayer perceptron: one or more layers of units between the features and the answer. `hidden_layers` sets how many layers there are and how large each is. A decision forest ([`ydf@1`](../ydf/README.md)) often predicts a table of rows and columns as well with less tuning, so compare the two on rows held back before choosing the network.

Numbers are scaled and text is split into one input per value as part of the network, so a table needs no preparation beyond filling its NULLs.

Two runs on the same rows, in the same order, with the same `seed` give the same network and write the same prediction bytes.

## The saved network

`model` is a directory of two files. `model.json` records the library and version that trained the network, the SHA-256 of the other file, the features, and how training went. `model.skops` is the fitted scikit-learn pipeline, scaling included, which Python reads back without running code from the file:

```python
import skops.io

model = skops.io.load("build/demand_network/model.skops")
model.predict(orders)  # a pandas DataFrame with the feature columns
```

Load it with the version of scikit-learn that `model.json` names: scikit-learn does not promise that another version reads it or gives the same answers.

This operator runs Python under `uv` because none of arc's vetted DuckDB extensions trains a network of several layers for both classification and regression, and the Rust crates that could are frameworks to write a training method in, not one that is ready to use.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Trains a small neural network with scikit-learn on a Parquet file, saves it, and writes its predictions when asked.

### What it wraps

- [scikit-learn](https://scikit-learn.org): Scales the features, trains the multilayer perceptron and applies it.
- [skops](https://skops.readthedocs.io): Saves the trained network in a format that loads without running code from the file.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet inputs and writes the predictions.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `train` | file | yes | The Parquet file the network is trained on. |
| `label` | column of `train` | yes | The column the network learns to predict. |
| `features` | list of column of `train` | no | The columns the network learns from. |
| `score` | file | no | The Parquet file the network is applied to; the training table when unset. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `model` | directory | yes | The trained network, and a record of what trained it. |
| `out` | file | no | The Parquet file of predictions: the scored rows plus the prediction column. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `activation` | one of `identity`, `logistic`, `relu`, `tanh` | no | `relu` | How a hidden unit responds to its input. |
| `hidden_layers` | list of integer | no | none | How many units each hidden layer has, from the input side: `[64, 32]` is a layer of 64, then one of 32. Unset, one layer of 100. |
| `max_iter` | integer | no | `200` | The most passes training makes over the rows, or, for `lbfgs`, the most iterations. Training that uses them all prints a line saying so. |
| `prediction_column` | string | no | `prediction` | The name of the prediction column in `out`. The prediction has the label's type for classification and is DOUBLE for regression. Refused when the scored table already has the column. Needs `out`. |
| `seed` | integer | no | `123456` | The random seed for the starting weights, the order rows are visited in and the rows held back. The same seed and the same rows in the same order train the same network: training runs on one thread. |
| `solver` | one of `adam`, `lbfgs`, `sgd` | no | `adam` | How the weights are found. `adam`: gradient descent that sets its own step sizes. `sgd`: plain stochastic gradient descent. `lbfgs`: a method that uses every row at once, often the best on a small table and slow on a large one. |
| `task` | one of `classification`, `regression` | no | `classification` | What the label is. `classification`: a class, held as text, an integer or a boolean, and the prediction is the most probable class. `regression`: a number, and the prediction is a number. |
| `validation_fraction` | number | no | none | The share of the training rows held back to decide when to stop: training ends once the score on them stops improving, and the best network is kept. `model.json` records that score: the share classified correctly, or R squared for a regression. Unset, every row is trained on. Refused with `lbfgs`. |

### Example step

```yaml
- name: predict_demand
  op: sklearn_mlp@1
  with:
    train: build/orders_past.parquet
    label: units_sold
    task: regression
    features: [price, weekday, temperature]
    hidden_layers: [64, 32]
    validation_fraction: 0.1
    model: build/demand_network
    score: build/orders_next.parquet
    out: build/demand_predictions.parquet
```

<!-- arc:reference:end -->
