# umap_project

Reduces existing numeric columns of a Parquet file to two map coordinates with UMAP under `uv`. `op: umap_project@1` writes every input column plus `projection_x` and `projection_y` (`DOUBLE`) and `projection_fit_id` (`VARCHAR`). To map text or images, run `embed-text` or `image_embed` and `parquet_export` first, then pass the exported vector column to `columns:`.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Places each row of a Parquet file on a two-dimensional map with UMAP, from the numeric columns it names.

### What it wraps

- [umap-learn](https://umap-learn.readthedocs.io): Fits the UMAP projection and places each row on the map, keeping the fit so appended rows land in the same layout.
- [DuckDB](https://duckdb.org): Reads the input Parquet and writes the output.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | file | yes | The Parquet file holding the columns to project. |
| `columns` | list of column of `input` | yes | The numeric columns of `input` to reduce, in order. |
| `fit` | file | no | The fit an earlier run kept, read back so the rows it holds keep their places. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file written, every input column plus each row's place on the map. |
| `fit` | file | no | The fit this run keeps, so a later run places appended rows into the same layout. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `metric` | one of `euclidean`, `cosine` | no | `euclidean` | How the distance between two rows is measured. The default is the reading an arbitrary feature matrix wants; cosine is the reading an L2-normalised vector column wants. Nothing here scales your columns: under euclidean a wider-spread column dominates the layout, which is a decision for the SQL step that selects them. |
| `min_dist` | number | no | `0.1` | UMAP min_dist: how tightly points may pack. |
| `neighbors` | integer | no | `15` | UMAP n_neighbors: low reads local structure, high reads global. At most one below the input's row count: arc run counts the rows of the Parquet `input` names when the step runs, and refuses a value above that bound before the script starts, naming the value and the row count. An unset value takes 15 or that bound, whichever is smaller. x-at-most states the bound for a program: rows_of names the with: key whose Parquet is counted, minus what is taken off its row count, and bounds_default that the bound applies to the default as well. The bound is arcform's, not umap-learn's, so umap-learn's documentation for n_neighbors does not describe it. |

### Example step

```yaml
- name: project
  op: umap_project@1
  with:
    input: build/corpus_embedded.parquet
    columns: [embedding]
    out: build/corpus_mapped.parquet
    fit: build/corpus.umap
    metric: cosine
```

<!-- arc:reference:end -->

## Columns, scaling, and bounds

`columns:` accepts numeric scalars (`BIGINT`, `DOUBLE`, `DECIMAL(9,2)`, one feature each) and numeric lists or fixed-size arrays (`FLOAT[]`, `DOUBLE[128]`, one feature per element), mixed in any order. Non-numeric columns, `NULL`, `NaN`, and infinity are refused naming the column.

- **Scaling:** under `euclidean`, wider-spread columns dominate. Scale columns in an earlier SQL step (for example `(col - avg(col) OVER ()) / stddev_pop(col) OVER ()`) if they should weigh alike, or use `metric: cosine` for L2-normalised vectors.
- **Bounds:** empty or duplicate `columns:`, `neighbors < 2`, `min_dist` outside `[0, 1)`, and unknown `metric` fail at load. At run time, `arc run` refuses `neighbors:` above `row_count - 1` before starting the script (exit 1, not retried); an unset `neighbors:` uses `min(15, row_count - 1)`.

## Persisting a fit across appends

With `fit:` set, the first run writes the fitted model atomically (`<fit>.part` renamed into place) and append runs read it without rewriting its bytes. Existing rows (matched by feature values, not row position) keep their exact coordinates; unseen rows are placed with `UMAP.transform`. Omit `fit:` to refit every row on each run.

Refused fits write no output:

| Condition | Result |
| --- | --- |
| Columns, vector widths, knobs, seed, `umap-learn` version, or format differs | Refused, naming what differs |
| Any base row from the fit was removed or edited | Refused with a count; delete the fit file to refit |
| Corrupt/non-pickle file, missing fields, mismatched counts, unusable reducer, or directory path | Refused naming the file or flag (no traceback) |

Delete the fit file to refit under new knobs or after removing rows.

### Telling a refit from an append

Every output row carries `projection_fit_id`: appended runs from one `fit:` share the same id so coordinates stay position-comparable, while a refit emits a new id when data or knobs change. See [eval/map-refit-stability/README.md](../../eval/map-refit-stability/README.md) for the stability and `UMAP.transform` pricing measurements, and [docs/ARCHITECTURE.md](../../docs/ARCHITECTURE.md#umap_project1) for internal architecture and test invariants.

## Limits and reproducibility

- **Layout, not nearest neighbours:** a 2D map shows regional shape rather than exact neighbours (34.9% mean 10-NN overlap on a 4,000-token 256-d corpus). Query the vectors with `find-similar` for nearest-neighbour lookup.
- **Reproducibility:** the script pins seed `42`, single-threaded execution, and row order, so the same environment reproduces identical bytes; PEP-723 bounds (`umap-learn>=0.5,<0.6`, `numpy>=1.26,<3`, `duckdb>=2,<3`) are not lockfile-pinned, so dependency upgrades can move coordinates.

## Standalone

```sh
uv run operators/umap_project/umap_project.py \
    --input homes.parquet --column longitude --column latitude \
    --metric euclidean --out homes_mapped.parquet
```

Pass `--fit build/homes.umap` to persist and reuse a fit. See `tests/fixtures/umap_project/` for a complete numeric fixture Protocol.
