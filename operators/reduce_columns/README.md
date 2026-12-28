# reduce_columns

Reduces many numeric columns of a Parquet file to a few, with PCA, truncated SVD or t-SNE. Every input column is kept, and the new ones are added beside them. Its code lives in arc itself (`src/operator/reduce_columns.rs`), so it needs no Python.

## Which method

| Method | Use it to | Keeps a fit |
|---|---|---|
| `pca` | Summarise columns that move together, with the most variation in the first component | yes |
| `svd` | Do the same for columns where 0 means none, such as counts, without taking each column's mean off | yes |
| `tsne` | Draw a picture that puts similar rows together | no |

To place new rows on a map whose layout holds still, use [`umap_project`](../umap_project/README.md).

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Reduces the numeric columns of a Parquet file to a few with PCA, truncated SVD or t-SNE.

### What it wraps

- [linfa](https://github.com/rust-ml/linfa): Its linear algebra crate, `linfa-linalg`, works out the decompositions PCA and SVD are read from.
- [bhtsne](https://github.com/frjnn/bhtsne): Lays the rows out with Barnes-Hut t-SNE, from a start and neighbours arc works out.
- [DuckDB](https://duckdb.org): Reads the input Parquet and writes the output.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | file | yes | The Parquet file holding the columns to reduce. |
| `columns` | list of column of `input` | yes | The numeric columns of `input` to reduce, in order. |
| `fit` | file | no | The PCA or SVD fit an earlier run kept, read back so new rows are placed in the same space. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file written, every input column plus each row's components. |
| `fit` | file | no | The PCA or SVD fit this run keeps, so a later run places new rows in the same space. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `components` | integer | no | `2` | How many columns to reduce to. `pca` and `svd` take up to the number of features or of rows, whichever is smaller; `tsne` takes 2 or 3. |
| `method` | one of `pca`, `tsne`, `svd` | yes | none | How to reduce them. `pca` takes the mean off each column and finds the directions the rows vary most in. `svd` does the same without taking the mean off, which suits counts and other columns where 0 means none. `tsne` lays the rows out so that similar ones sit together: distances between far groups mean little, and a new row cannot be placed in an earlier layout. It compares every row with every other, so it is slow past some tens of thousands of rows. |
| `perplexity` | number | no | none | For `tsne`: roughly how many neighbours each row is kept near. Low draws small groups, high the overall shape. At most a third of the other rows. Unset, 30 or that bound, whichever is smaller. Refused with `pca` and `svd`. |
| `seed` | integer | no | `0` | Where `tsne` starts its layout. The same seed, data and settings give the same layout on the same machine. `pca` and `svd` are worked out exactly, with nothing random, so they give the same answer whatever the seed. |

### Example step

```yaml
- name: reduce
  op: reduce_columns@1
  with:
    input: build/measurements.parquet
    columns: [height, weight, age, income]
    method: pca
    components: 2
    fit: build/measurements.pca.json
    out: build/measurements_reduced.parquet
```

<!-- arc:reference:end -->

## Scale the columns first if they should count alike

PCA and t-SNE both follow the columns that spread the most. A column of incomes in dollars outweighs one of ages in years. The step does not scale for you, because that choice depends on the data. Scale in a SQL step before this one, for example with `(income - avg(income) OVER ()) / stddev(income) OVER ()`.

## Rows added later

With `fit:` set, the first run writes the fit and later runs read it. A row's components depend only on that row and the fit, so earlier rows keep exactly the components they had, and rows can be added, changed or removed.

- **The fit is not updated when the data changes.** Delete the file to fit again. Components from two fits cannot be compared, and `component_fit_id` tells them apart.
- **The step is refused, naming what differs,** if `method`, `columns`, `components` or the length of a vector column changes while the fit exists.
- **A fit edited by hand is refused**, because its contents no longer match its fingerprint.

The file is JSON. It holds each column's mean, each component's weights (`directions`), its singular value and its share of the variance (`share`).

## The same answer each time

- **PCA and SVD** are worked out exactly, so there is nothing for `seed` to change. A component and its mirror image describe the data equally well, so the step always gives the one whose largest weight is positive. The tests hold both methods to scikit-learn's answers, apart from that sign.
- **t-SNE** gives the same layout for the same seed, data and settings on the same machine. Another kind of processor can round differently, and the layout then moves.

## Limits

- **Memory:** the columns are held in memory as 64-bit numbers.
- **t-SNE on large tables:** it compares every row with every other, then lays them out on one processor core. For more rows, take a sample first, or use `umap_project`.
- **`timeout_sec:` does not stop it**: the step does not check its time limit while it works, so it runs to its end.

## Making the test's expected answers again

`make_expected.py` writes `tests/fixtures/reduce_columns/expected.json` from scikit-learn. From the repository root:

```sh
uv run operators/reduce_columns/make_expected.py
```
