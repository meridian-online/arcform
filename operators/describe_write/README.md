# describe_write

Writes a data dictionary and a JSON Schema of one table, and the lineage of the whole Protocol. Each file is written only when the step names it. Its code lives in arc itself (`src/operator/describe_write.rs`).

For a Frictionless Data Package descriptor, use [`datapackage_describe`](../datapackage_describe/README.md).

## What each file holds

- **`dictionary`**: each column's name, storage type, FineType label and description. The description is the step's own from `descriptions`, else the comment set on the column in the database (using its `description` field when the comment is a JSON object, as `set-column-metadata` writes), else FineType's description of the type.
- **`schema`**: a JSON Schema from FineType's profile, checked against every row before it is written. Where a column's values break the rules of the type FineType gave it, the step leaves those rules out, prints a warning with the count, and records the count on the column as `x-arc-rules-dropped`. The table therefore passes `arc table validate` on its own schema.
- **`lineage`**: the tables and files each step reads, creates and changes, and the web addresses it fetches from, as `arc protocol read --json` reports them. `warnings` lists anything arc could not read.

`dictionary` and `schema` need the `finetype` command, and `schema` also needs FineType's DuckDB extension, which arc installs on first use. `lineage` needs neither.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Writes a table's data dictionary and JSON Schema, its columns typed by FineType, and the Protocol's lineage.

### What it wraps

- [FineType](https://github.com/meridian-online/finetype): Its `finetype profile` command types each column and writes the schema, its taxonomy describes each type, and its DuckDB extension checks the schema against the table.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | no | The table or view the dictionary and the schema describe. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `dictionary` | file | no | The data dictionary, as CSV, JSON or Markdown by the file's ending. |
| `schema` | file | no | The JSON Schema every row of the table passes. |
| `lineage` | file | no | The tables and files each step of the Protocol reads and makes, in JSON. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `descriptions` | mapping | no | none | The dictionary's description of each column named. A column left out takes the comment set on it in the database, else FineType's description of its type. |

### Example step

```yaml
- name: describe
  op: describe_write@1
  with:
    input: breweries
    dictionary: docs/breweries.md
    schema: schemas/breweries.json
    lineage: docs/lineage.json
```

<!-- arc:reference:end -->
