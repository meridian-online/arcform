# Reference index

`arc lake reference-index` builds, verifies and publishes a lake's compact `ReferenceIndex` v1 discovery index (`reference-index.json.gz`, gzipped JSON Bloom filters beside the DuckLake catalogue). `ducklake_write@1` can also refresh and upload the index automatically on every live publish via its optional `reference_index:` block.

```sh
arc lake reference-index build \
  --catalog https://lake.example/catalog/open.ducklake \
  --config datasets/reference-index.yaml \
  --out build/reference-index.json.gz

arc lake reference-index publish \
  --catalog https://lake.example/catalog/open.ducklake \
  --bucket my-lake \
  --credential-env r2:account_id=R2_ACCOUNT_ID,key_id=R2_ACCESS_KEY_ID,secret=R2_SECRET_ACCESS_KEY \
  --config datasets/reference-index.yaml

arc lake reference-index verify \
  --catalog https://lake.example/catalog/open.ducklake \
  --url https://lake.example/catalog/reference-index.json.gz \
  --config datasets/reference-index.yaml \
  --bypass-edge
```

## What it builds

Each eligible table's metadata comes from the DuckLake catalogue (`meta.descriptors`, `meta.fields`, and snapshot publication records, read as `arc lake descriptor` reads them), and its row count and distinct canonical keys come from its readable Parquet copy:

- **Exact Bloom filters (`exact_bloom`):** 10 bits/key, `k = 7`, minimum 256 bits, LSB-first bit layout, deterministic SHA-256 double hashing (`h1 = u64_le(sha256[0..8])`, `h2 = u64_le(sha256[8..16]) | 1`, `bit_i = (u128(h1) + i * u128(h2)) % num_bits`), capped at `exact_bloom_max_keys` (default 150,000).
- **Prefix Bloom filters (`prefix_bloom`):** compact prefix filters for multi-million-row key domains (`gb_sector`, `lei_lou_mod97`, `ndc_labeler`).
- **Determinism:** datasets sorted ascending by `id`, filters sorted ascending by `filter_id`, `generated_at` taken from the newest catalogue snapshot unless overridden with `--generated-at`, and deterministic gzip framing (`mtime = 0`, OS = unknown, compression level 9) capped at `max_index_gz_bytes` (default 1,500,000 bytes; decompressed cap 32 MiB).

## Policy configuration (`--config`)

With no `--config`, every table in `meta.descriptors` that marks at least one key in `meta.fields` is indexed with `upper_trim` normalisation and an exact Bloom filter (tables with no `is_key` column and no matching `extra_keys` entry are skipped). An optional YAML or JSON policy file configures lake-specific rules without hardcoding table names in `arc`:

- `homepage_base`: default URL prefix when a descriptor omits `homepage` (`<homepage_base>/<id>`).
- `exact_bloom_max_keys` / `max_index_gz_bytes`: budget caps.
- `excluded_tables`: `schema.table` entries omitted from the index (crosswalks, land masks, title indices).
- `bundled_tables`: `schema.table` entries flagged `bundled: true`.
- `shared_filters`: `<filter_id>: { canonical: { table, column }, members: [{ table, column }, ...] }` so tables sharing a key domain share one filter built from the canonical superset table.
- `tables.<schema.table>.keys.<column>`: overrides for `normalisation` (`gb_postcode`, `us_zip5`, `au_postcode4`, `fips_code`, `fixed_width_4`, `upper_trim`, `country_name_fold`, `plain_trim`), `prefix_rule` (`gb_sector`, `lei_lou_mod97`, `ndc_labeler`), `name_hints`, `finetype_labels`, and `filter_id`.
- `tables.<schema.table>.extra_keys`: additional joinable columns exposed alongside `is_key` columns when present in `meta.fields`, with an optional `value_pattern` regex filtering indexed values.

## Publishing and `ducklake_write@1`

`publish` uploads to an S3-compatible store with `Content-Type: application/gzip`, `Cache-Control: public, max-age=60`, and signed `x-amz-meta-sha256`. Live publishing requires an `http(s)` `--catalog` URL so local filesystem paths are never written into `catalog_url`; local files remain accepted for `build`, `verify`, and `publish --dry-run`. Before uploading, `publish` sends `HEAD` and skips the `PUT` when the remote object already carries the same SHA-256 and a `Cache-Control` header allowing handover within 60 seconds (unless `--force` is given). `--dry-run` builds and validates with no credentials.

In a Protocol manifest, adding `reference_index:` to a `ducklake_write@1` step updates the index on every live publish using the step's store and credentials (defaulting `key` to `reference-index.json.gz` beside `catalog`, and reading the just-committed catalogue directly from the store):

```yaml
- name: publish
  op: ducklake_write@1
  with:
    public_base: https://lake.example/
    catalog: catalog/open.ducklake
    data_path: lake/
    local_catalog: build/lake/open.ducklake
    reference_index:
      config: ../../datasets/reference-index.yaml
    tables:
      - table: census.fips
        from: build/fips.parquet
        descriptor: build/datapackage.json
        readable_copy: census/fips.parquet
    credential:
      type: r2
      bucket: my-lake
      env:
        key_id: R2_ACCESS_KEY_ID
        secret: R2_SECRET_ACCESS_KEY
        account_id: R2_ACCOUNT_ID
```

On a local fallback run (credentials unset), `reference_index.config` is still validated offline and no network call is made.

## Exit codes

- `0`: build, publish, or verify succeeded.
- `1`: validation failure, size/key budget exceeded, or `verify` found disagreements with the catalogue.
- `2`: operational fault (missing credential, unreachable catalogue/URL/store, missing file, or invalid policy config).
