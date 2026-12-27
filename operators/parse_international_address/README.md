# parse_international_address

Splits addresses from any country into house number, road, city, postcode and other parts with libpostal, keeping every other column. Its code lives in arc itself (`src/operator/parse_international_address.rs`).

## What it needs

- **A model, downloaded once for the machine.** The `libpostal` asset pack is a 763 MB download and takes 1.9 GB on disk. `arc run --preflight-assets` says whether a run would fetch it, `arc run` asks first (or takes `--download-assets`), and `arc assets pull libpostal` fetches it ahead of time. The step loads the model into memory, so allow about 2 GB. The library and model are MIT-licensed; the model was trained on OpenStreetMap (ODbL) and OpenAddresses data.
- **An arc built with the `libpostal` feature**, which release binaries are.

## What it writes

One column for each part libpostal can name, NULL where the address has none. libpostal lower-cases what it returns and guesses from context, so a short or unusual address can be split wrongly. For United States addresses alone, the `parse-address` operation needs no download.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Splits addresses from any country into house number, road, city, postcode and other parts with libpostal.

### What it wraps

- [libpostal](https://github.com/openvenues/libpostal): Labels each part of an address with a model trained on OpenStreetMap and OpenAddresses data, downloaded once for the machine.
- [DuckDB](https://duckdb.org): Reads the source table and writes it with the new columns inside a single transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database holding the addresses. |
| `column` | column of `input` | yes | The column of `input` holding addresses, each written on one line. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: every column of `input`, then one column for each part of an address. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `prefix` | string | no | `address_` | Text put before each new column's name: `house`, `category`, `near`, `house_number`, `road`, `unit`, `level`, `staircase`, `entrance`, `po_box`, `postcode`, `suburb`, `city_district`, `city`, `island`, `state_district`, `state`, `country_region`, `country` and `world_region`. A name already in `input` is refused. |

### Example step

```yaml
- name: split_addresses
  op: parse_international_address@1
  with:
    input: suppliers
    output: suppliers_addressed
    column: address
```

<!-- arc:reference:end -->
