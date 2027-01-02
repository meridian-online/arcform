# parquet_export

Writes a table or view from a Protocol's DuckDB database to a Parquet file, the usual last step before a dataset is published. Its code lives in arc itself (`src/operator/parquet_export.rs`).

## A file that describes itself

`datapackage_describe` reads a built Parquet, so the descriptor it writes exists only after an export. To publish a Parquet that carries its own descriptor, export twice: once to a staging path for `describe` to read, then again with `descriptor:` set, to the path you publish.

```yaml
- name: export_stage
  op: parquet_export@1
  with:
    input: codes
    dest: build/stage/codes.parquet
    order_by: code

- name: describe
  op: datapackage_describe@1
  with:
    parquet: build/stage/codes.parquet
    overrides: descriptor.overrides.json
    out: build/stage/described.json

- name: export
  op: parquet_export@1
  with:
    input: codes
    dest: build/codes.parquet
    order_by: code
    descriptor: build/stage/described.json
    descriptor_out: build/datapackage.json
    carry_created_from: build/published/datapackage.json
```

The footer holds the descriptor under the key `datapackage.json`. A reader needs only the file's address:

```sql
SELECT decode(value) FROM parquet_kv_metadata('https://example.org/codes.parquet')
WHERE decode(key) = 'datapackage.json';
```

### Footer copy and finished descriptor

- **Reproducible footer copy:** the footer leaves out three fields a file cannot declare about itself without changing its own hash: each resource's `bytes` and `hash`, and the package's `created` (which `describe` takes from the clock). Identical rows and descriptors therefore produce byte-identical Parquet files on every run.
- **Finished descriptor at `descriptor_out`:** keeps all three fields (`bytes` and `hash` measured off the written file, and `created` carried forward when the prior copy's `hash` matches the new file).
- **Carrying `created` across fresh checkouts (`carry_created_from`):** point `carry_created_from` at the finished descriptor published with the previous file (fetched before this step, since a fresh checkout has no earlier `descriptor_out`). It must declare both the resource's `hash` and the package's `created`. For a table published with `ducklake_write`, a [`lake_descriptor@1`](../lake_descriptor/README.md) step writes one from the lake's catalogue and publishing run (and writes nothing for a first publish so the fresh `created` stands; `arc lake descriptor` performs the same read from the command line, since the catalogue's `meta` schema copy omits `bytes`, `hash` and `created`). When `carry_created_from` is omitted, the step reads `descriptor_out` as the last run left it; a changed file, or a copy missing either field, takes the fresh `created`.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Writes a table of the pipeline's database to a Parquet file.

### What it wraps

- [DuckDB](https://duckdb.org): Its `COPY … TO … (FORMAT parquet)` statement writes the file, with the codec, row-group size, order and footer metadata the step sets.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database to export. |
| `descriptor` | file | no | The Data Package descriptor written into the file's footer. |
| `carry_created_from` | file | no | A descriptor of the copy published before, whose `created` is kept when the file is unchanged. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `dest` | file | yes | The Parquet file written, relative to the protocol directory. |
| `descriptor_out` | file | no | The finished descriptor, with the file's measured `bytes` and `hash`. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `compression` | string | no | `zstd` | Parquet codec. |
| `metadata` | mapping | no | none | Key-value metadata stamped into the Parquet footer. Keys and values are strings, written as UTF-8 bytes; read them back with decode(key)/decode(value) over parquet_kv_metadata(), since Parquet stores them untyped and DuckDB returns BLOB. Entries are emitted in sorted key order. Declaring any metadata changes the file's bytes and so its hash; declaring none leaves the output unchanged. |
| `order_by` | string | no | none | Optional ORDER BY clause applied to the export. |
| `resource` | string | no | none | The resource `descriptor_out` measures, by name. Needed only when the descriptor declares more than one. |
| `row_group_size` | integer | no | none | Optional Parquet row-group size. |

### Example step

```yaml
- name: export
  op: parquet_export@1
  with:
    input: brewery_trend
    dest: build/brewery_trend.parquet
    order_by: year, state
```

<!-- arc:reference:end -->
