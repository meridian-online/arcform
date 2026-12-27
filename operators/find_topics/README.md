# find_topics

Discovers topics across a Parquet file's text column using scikit-learn's latent Dirichlet allocation (`LatentDirichletAllocation` over a `CountVectorizer` term-document matrix), writing both the top terms for each topic and each document's topic mixture weights.

## Outputs

- **`out`**: one row per `(topic, rank)`, with `topic` (`INTEGER`, numbered `1` to `topics`, ordered most prevalent across the corpus first), `rank` (`INTEGER`, `1` to `top_words`), `term` (`VARCHAR`) and `weight` (`DOUBLE`, the term's normalised weight within the topic, summing to 1 across the full vocabulary).
- **`weights`**: one row per `(document, topic)`, with the document's `id` column (in its original type, or a 0-based `row_index` `BIGINT` when `id` is omitted), `topic` (`INTEGER`, matching `out`) and `weight` (`DOUBLE`, summing to 1 per document).

## Reproducibility

The frozen script pins its Python packages, runs single-threaded (`n_jobs=1` and single-thread BLAS environment pins), uses batch variational inference (`learning_method="batch"`), and seeds scikit-learn with `seed` (default `123456`). When `id` is set, rows are sorted by `id` before fitting so two runs on the same documents write byte-identical Parquet files regardless of input row order.

## Why `uv`

arc builds capabilities as DuckDB extensions first, then in Rust, and reaches a managed Python environment (`uv`) only when the tiers above cannot carry the work. Neither the vetted DuckDB extensions nor crates.io holds a maintained latent Dirichlet allocation implementation, so `find_topics@1` runs scikit-learn under `uv`.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Discovers topics across a Parquet file's text column with latent Dirichlet allocation, writing the topics and each document's topic weights.

### What it wraps

- [scikit-learn](https://scikit-learn.org): Builds the term-document matrix and fits latent Dirichlet allocation.
- [PyArrow](https://arrow.apache.org/docs/python/): Reads the input Parquet file and writes both output Parquet files.
- [uv](https://docs.astral.sh/uv/): Runs the frozen script in an isolated Python environment with its pinned packages.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | file | yes | The Parquet file holding the documents. |
| `column` | column of `input` | yes | The text column of `input` to discover topics in. |
| `id` | column of `input` | no | Optional document identifier column carried into `weights`. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of topics and their top-weighted terms (`topic`, `rank`, `term`, `weight`). |
| `weights` | file | yes | The Parquet file of each document's topic mixture weights (`id` or `row_index`, `topic`, `weight`). |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `max_df` | number | no | `0.95` | Ignore terms that appear in more than this fraction of documents, in (0, 1]. |
| `max_features` | integer | no | `5000` | Maximum vocabulary size kept by term frequency. |
| `max_iter` | integer | no | `20` | Maximum number of passes latent Dirichlet allocation makes over the corpus. |
| `min_df` | integer | no | `2` | Minimum number of documents a term must appear in to enter the vocabulary. |
| `seed` | integer | no | `123456` | Random seed for latent Dirichlet allocation so repeated runs on the same input write the same bytes. |
| `stop_words` | one of `english`, `none` | no | `english` | Stop-word list removed before fitting: `english` uses scikit-learn's English list, `none` keeps all tokens (for non-English corpora). |
| `top_words` | integer | no | `10` | Number of top-weighted terms written for each topic in `out`. |
| `topics` | integer | yes | none | Number of topics to discover across the corpus. |

### Example step

```yaml
- name: document_topics
  op: find_topics@1
  with:
    input: build/articles.parquet
    column: body
    id: article_id
    topics: 5
    out: build/topics.parquet
    weights: build/article_topics.parquet
```

<!-- arc:reference:end -->
