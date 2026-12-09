# lake_descriptor

Writes a table's finished Data Package descriptor, and optionally every table's, from a DuckLake catalogue, filling each descriptor's `created`, `bytes` and `hash` from the table's publication: `created` from the newest catalogue snapshot that published the readable copy, `hash` from that publish's run record (or, for a publish that failed after its snapshot landed, from the copies its snapshot says it meant to serve), and `bytes` from the served copy's length. It is the step form of `arc lake descriptor`, so a Protocol can read the published copy without a `command:` step. Its code lives in arc itself (`src/operator/lake_descriptor.rs`).

## Carrying `created` into a republish

`parquet_export` keeps the package's `created` when a republished file is unchanged, reading the copy published before from `carry_created_from`. For a lake table, that copy is what this step writes:

```yaml
- name: lake_descriptors
  op: lake_descriptor@1
  with:
    catalog: https://openlake.meridian.online/catalog/open.ducklake
    table: census.fips
    out: build/lake/fips.datapackage.json
    all: build/lake/descriptors.json

- name: export
  op: parquet_export@1
  with:
    input: fips
    dest: build/fips.parquet
    descriptor: build/stage/described.json
    descriptor_out: build/datapackage.json
    carry_created_from: build/lake/fips.datapackage.json
```

A table the lake does not hold yet is a first publish, not an error: the step writes nothing to `out`, and removes a copy an earlier run left there, so `parquet_export` finds no earlier copy and the descriptor's own `created` stands. A catalogue, run record or readable copy that cannot be reached or read, or a held table the lake cannot complete (no snapshot's run uploaded its copy, or the copy's length differs from what that run uploaded; only the length is compared) still fails the step. `all` is never partial: it refuses rather than skipping a table.

The step runs on every run, because the lake changes outside the Protocol, and `arc test` treats it as a fetch: give `out` and `all` fixtures.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Writes a table's finished Data Package descriptor, or every table's, from a DuckLake catalogue, treating a table the lake does not hold as a first publish.

### What it wraps

- [DuckLake](https://ducklake.select): Attaches the catalogue read-only, over https or from a file, to read each table's stored descriptor from its `meta.descriptors` and each publish from its snapshots.

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | no | The finished descriptor of `table`, with `created` from the snapshot that published its readable copy, `hash` from that publish's run record (or its snapshot's commit info, for a publish that failed after the snapshot landed) and `bytes` from the copy itself, left unwritten when the lake does not hold the table. |
| `all` | file | no | Every table's finished descriptor, as one object keyed by table name. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `catalog` | string | yes | none | The lake's DuckLake catalogue: an http(s) address, or a file relative to the protocol directory, with or without `ducklake:`. Attached read-only, so no credential is needed. |
| `table` | string | no | none | The table whose finished descriptor `out` takes, as `schema.table`. A table the lake does not hold is a first publish: the step writes nothing to `out`, removing a copy an earlier run left, so `parquet_export`'s `carry_created_from` carries nothing and the descriptor's own `created` stands. |

### Example step

```yaml
- name: lake_descriptors
  op: lake_descriptor@1
  with:
    catalog: https://openlake.meridian.online/catalog/open.ducklake
    table: census.fips
    out: build/lake/fips.datapackage.json
    all: build/lake/descriptors.json
```

<!-- arc:reference:end -->
