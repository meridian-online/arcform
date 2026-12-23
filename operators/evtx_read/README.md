# evtx_read

Loads a Windows event log into a DuckDB table, a row for each event. Its code lives in arc itself (`src/operator/evtx_read.rs`).

## What is loaded

- `event` holds the whole event as JSON, each value as text. An element's attributes sit beside it under its name with `_attributes`, such as `Provider_attributes`, so a field keeps one type in every event. Read a field with DuckDB's JSON functions, such as `event->>'$.Event.EventData.TargetUserName'`.
- An element repeated beside itself is numbered, so every one is kept: `Header`, `Header_1`, `Header_2`.
- `logged_at` is in UTC.
- A log cut off part-way or damaged fails the step. Under `on_error: skip` the parts that can be read are loaded, and the step's output counts those left out.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Reads a Windows event log into a table, a row for each event.

### What it wraps

- [evtx](https://github.com/omerbenamram/evtx): Parses the log's binary records.
- [DuckDB](https://duckdb.org): Holds the table written, replaced in one transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `path` | file | yes | The Windows event log. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: `record_id`, `logged_at` (UTC), `event_id`, `level`, `provider`, `channel`, `computer` and `event`, the whole event as JSON. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `on_error` | one of `fail`, `skip` | no | `fail` | What to do with an event that cannot be read: `fail` the step, or `skip` it, counting those left out in the step's output. |

### Example step

```yaml
- name: security_events
  op: evtx_read@1
  with:
    path: raw/Security.evtx
    output: security_events
```

<!-- arc:reference:end -->
