# mongodb_read

Reads documents from a MongoDB collection into a table in the Protocol's DuckDB database. Because MongoDB has no SQL interface, SQL steps cannot read a MongoDB connection directly; bring its documents in with `mongodb_read@1`, then query the resulting table with SQL.

## How it works

`mongodb_read@1` runs arc's embedded `operators/mongodb/mongodb.py` script (`pymongo==4.20.3`) under `uv run --script`. Credentials travel over stdin and never appear in command-line arguments. Documents are streamed to a `.part` JSON Lines file, renamed when complete, and loaded into DuckDB in one transaction:

- Embedded documents arrive as DuckDB `STRUCT` columns, falling back to `JSON` when every document's value is empty (`{}`), when the field accumulates more than 100 distinct keys across the collection, when keys within the object differ only by letter case, or past the nesting depth limit of 8 levels.
- Arrays arrive as DuckDB `LIST` columns.
- Fields whose BSON type varies across documents (for example an integer in one document and text in another) arrive as DuckDB `JSON` columns.
- Top-level fields that differ only by letter case are kept in separate columns with a numeric suffix (for example `Email` and `email_1`) so no values are dropped.
- A top-level field holding only BSON dates within years 1 to 9999 arrives as `TIMESTAMP WITH TIME ZONE`; in-range dates inside embedded documents and arrays arrive as ISO 8601 UTC text. Dates outside years 1 to 9999 arrive as `DatetimeMS(<milliseconds since the epoch>)` text at any depth (a top-level column holding only out-of-range dates arrives as `VARCHAR`, and one mixing in-range and out-of-range dates arrives as `JSON`).
- BSON strings (including date-like, time-like, or UUID-like text) stay `VARCHAR` verbatim, `ObjectId`, `Decimal128`, `Binary` (base64), and `UUID` values arrive as text, and `NaN` and infinite floating-point numbers load as `NULL`.

## Reading options

- **Whole collection:** omit both `fields` and `pipeline`.
- **Selected fields:** set `fields: [customer, total]` to project only those fields (leaving `_id` out unless listed).
- **Aggregation pipeline:** set `pipeline:` as a JSON array string of stage objects. `$out` and `$merge` are refused anywhere inside the pipeline, including nested inside `$facet`, `$unionWith`, or `$lookup`. MongoDB Extended JSON wrappers (`{"$date": "2026-01-01T00:00:00Z"}`, `{"$oid": "..."}`, `{"$numberDecimal": "..."}`) are decoded with `bson.json_util` after the write-stage check so BSON dates and ObjectIds match natively in `$match`.

`mongodb_read@1` always runs, because a remote collection's documents can change outside the Protocol.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Reads a MongoDB collection or read-only aggregation pipeline into a table, keeping embedded documents as structs, arrays as lists and mixed-type fields as JSON.

### What it wraps

- [PyMongo](https://pymongo.readthedocs.io/): Connects to MongoDB under uv (pinned to pymongo==4.20.3) and streams documents as JSON Lines for DuckDB to load.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `collection` | remote | yes | The MongoDB collection or view read through the declared connection. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table created or replaced in the pipeline's DuckDB database. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `connection` | string | yes | none | The `type: mongodb` connection declared under `connections:` to read from. |
| `fields` | list of string | no | none | Optional list of field names to read (leaving `_id` out unless listed). Mutually exclusive with `pipeline`. |
| `pipeline` | string | no | none | Optional read-only MongoDB aggregation pipeline as a JSON array of stage objects. `$out` and `$merge` are refused anywhere inside it. Mutually exclusive with `fields`. |

### Example step

```yaml
- name: raw_orders
  op: mongodb_read@1
  with:
    connection: docs
    collection: orders
    output: raw_orders
```

<!-- arc:reference:end -->
