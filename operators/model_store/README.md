# model_store

Keeps a trained model as files and loads it back. `op: model_store@1` saves a model table that `train-linear-model` or [`sklearn_linear@1`](../sklearn_linear/README.md) made to a folder, or loads one from a folder into a table for `apply-model` to read.

To save, set `table` and `store`. To load, set `from`, `into`, `library` and `library_version`:

```yaml
- name: save_churn_model
  op: model_store@1
  with:
    table: churn_model
    store: models/churn
```

The folder holds the model as `model.parquet` and a record of it as `model.json`: the library and version that trained it, and the SHA-256 of the model file. A load fails, and writes no table, when the model was trained by another library or version than the step asks for, or when the file is not the one the record names.

A decision forest needs no store: [`ydf@1`](../ydf/README.md) saves its model as a directory itself, and [`ydf_apply@1`](../ydf_apply/README.md) reads it.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Saves a trained model table to a folder, or loads one back, refusing a model of another library or version.

### What it wraps

- [DuckDB](https://duckdb.org): Writes the model table to a Parquet file and reads it back.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `table` | table | no | The model table to save. |
| `from` | directory | no | The folder of a saved model to load. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `store` | directory | no | The folder the model is saved to. |
| `into` | table | no | The table the saved model is loaded into. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `library` | string | no | none | The library the loaded model must have been trained with, as the model table's `library` column names it: `duckdb`, `scikit-learn` or `stats_duck`. The step refuses a model of another. |
| `library_version` | string | no | none | The version of `library` the loaded model must have been trained with, as the model table's `library_version` column holds it. The step refuses a model of another version. |

### Example step

```yaml
- name: load_churn_model
  op: model_store@1
  with:
    from: models/churn
    into: churn_model
    library: stats_duck
    library_version: v0.9.1
```

<!-- arc:reference:end -->
