# Shape-rows catalogue operations design

## Goal

Add the six row-shaping DuckDB SQL catalogue operations in `arc` so analysts, agents (`arc operation` / `arc mcp`), and desktop forms can describe, preview (`operation_model`), record, read back, and run them:

1. `limit-rows` (extend existing operation with `offset` and skip-only support)
2. `sample-rows` (repeatable random sampling with `USING SAMPLE ... REPEATABLE`, stratified sampling, and train/test or train/validation/test split labelling)
3. `number-rows` (row numbering, ranking, dense ranking, ntile buckets, percentile rank, cumulative distribution)
4. `fill-rows` (forward fill down, backward fill up, and blank-down across rows)
5. `expand-rows` (unnest list columns, split delimited text into rows, and expand per-row ranges with `generate_series`, optionally keeping empty rows)
6. `patch-rows` (apply a patch table joined on key columns to update cells, replace rows, delete rows, or insert rows)

All six belong to `Stage::Shape`. Each operation has its catalogue entry in `src/record.rs`, closed JSON Schema with `x-kind` / `x-of` / `x-new` annotations, DuckDB parser probes and argument validation, SQL generator, operation words entry (`title`, `sentence`, `aliases`) in `src/operations.json`, unit tests, and end-to-end DuckDB execution tests.

## Non-goals

- Adding SQL statement recognisers (`arc sql recognise`) for these operations; only `filter-rows` carries a recogniser today.
- Adding multi-table-output steps; every catalogue operation writes one table named for the step (`STEP_TABLE`).
- Opening the Protocol's DuckDB database at record time; column existence and clash checks remain run-time errors as for the existing operations.
- Building desktop UI forms or key bindings (handled in the desktop app once this catalogue lands).

## Shared infrastructure changes

### CLI argument typing (`typed_arguments`)

`typed_arguments` currently coerces CLI `--arg key=value` strings for JSON Schema `integer` and `array` of `string`. This batch adds:

- `number`: finite decimal or whole number text (no leading/trailing whitespace, no NaN/infinity) parsed into a JSON number so `sample-rows`' `percent` and `validation_percent` work identically from CLI and `arc mcp`.
- `boolean`: exact `"true"` / `"false"` coerced to JSON booleans so `expand-rows`' `keep_empty` works identically from CLI and `arc mcp`. Any other text remains a string for `Operation::admit` to refuse as the wrong type.

`Operation::admit` also enforces `exclusiveMinimum` and `exclusiveMaximum` alongside `minimum` and `maximum` (if used), and validates `number` bounds accurately through `compare_numbers`.

### Window and partition probing

A shared helper probes window expressions in DuckDB's parser (`json_serialize_sql`) before anything is written:

- Refuses `;` terminators (`ends_no_statement`) and the probe sentinel (`__arc_probe`).
- Parses the exact window expression the step writes (with a newline before closing `)` or before `ORDER BY` / `ROWS BETWEEN` so a trailing `--` comment cannot swallow the rest of the window).
- Verifies a bare select of one `WINDOW` node with the expected function name, frame (`start`, `end`, `exclude_clause`), and rejects literal constants (`is_constant`) in `PARTITION BY` and `ORDER BY` clauses inside `OVER (...)` (where a constant ties every row rather than naming a column position).

## Operation designs

### 1. `limit-rows` (extended)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Writes:** `out`.
- **Parameters:**
  - `count`: optional integer (`minimum: 0`, `maximum: i64::MAX`) — maximum rows to keep.
  - `offset`: optional integer (`minimum: 0`, `maximum: i64::MAX`) — leading rows to skip.
  - `order_by`: optional string (`x-kind: "order"`, `x-directions: directions()`).
- **Checks:**
  - At least one of `count` or `offset` must be given; neither is refused naming both.
  - When `order_by` is given, `SELECT 1 ORDER BY <order_by>\nLIMIT 1` must parse as one select with `[ORDER_MODIFIER, LIMIT_MODIFIER(offset=null)]`, refusing any injected `LIMIT`, `OFFSET`, or `;`.
- **SQL:**
  - `count` only: `SELECT *\nFROM <from>\n[ORDER BY <order_by>\n]LIMIT <count>;` (byte-for-byte unchanged for existing steps).
  - `count` and `offset`: `...LIMIT <count> OFFSET <offset>;`
  - `offset` only: `...OFFSET <offset>;`

### 2. `sample-rows`

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Writes:** `out`.
- **Parameters:**
  - `count`: optional integer (`minimum: 0`, `maximum: i64::MAX`) — exact row count to draw (total, or per stratum with `stratify_by`).
  - `percent`: optional number (`minimum: 0`, `maximum: 100`) — percentage of rows to draw (or training share when `split_column` is given).
  - `method`: optional string (`enum: ["reservoir", "bernoulli", "system"]`) — `USING SAMPLE` method (defaults to `reservoir` for `count` and `bernoulli` for `percent`).
  - `seed`: optional integer (`minimum: 0`, `maximum: i64::MAX`) — seed for repeatable sampling (`REPEATABLE (<seed>)` or `hash(__arc_src, <seed>)`).
  - `stratify_by`: optional string (`x-kind: "partition"`) — SQL expression list to sample or split within each group.
  - `split_column`: optional string (`x-kind: "column"`, `x-new: true`) — when given, keeps every row and adds this new column with `'train'` / `'test'` (and `'validation'` when `validation_percent` is set).
  - `validation_percent`: optional number (`minimum: 0`, `maximum: 100`) — validation share alongside `percent` (requires `split_column`).
- **Checks:**
  - Plain/stratified sample (no `split_column`): exactly one of `count` or `percent` required; `validation_percent` refused.
  - Split mode (`split_column` given): `percent` required, `count` refused, `method` refused; if `validation_percent` given, must be `> 0` and `percent + validation_percent <= 100`.
  - `method` refused with `stratify_by`; `bernoulli` refused with `count` (DuckDB forbids discrete row counts with Bernoulli sampling).
  - `stratify_by` probed inside `PARTITION BY` with constants refused.
- **SQL:**
  - Plain sample:
    `CREATE OR REPLACE TABLE "<name>" AS\nSELECT *\nFROM <from>\nUSING SAMPLE <method>(<n> ROWS|<pct> PERCENT)[ REPEATABLE (<seed>)];\n`
  - Stratified sample:
    - Seeded: `SELECT __arc_src.* FROM <from> AS __arc_src QUALIFY row_number() OVER (PARTITION BY <stratify_by>\nORDER BY hash(__arc_src, <seed>)) <= <bound>` (where `<bound>` is `<count>` or `round(count(*) OVER (PARTITION BY <stratify_by>\n) * <pct> / 100.0)`).
    - Unseeded: wraps `SELECT __arc_src.*, random() AS __arc_rand FROM <from> AS __arc_src` and excludes `__arc_rand` (DuckDB forbids volatile `random()` directly in a window `ORDER BY`).
  - Split labelling:
    Runs in a `BEGIN TRANSACTION; ... ALTER TABLE "<name>" RENAME COLUMN __arc_split TO <split_column>; COMMIT;` block (matching `derive-column` so column clashes fail cleanly). Computes `__arc_rn` and `__arc_n` once in a subquery (using `hash(__arc_src, <seed>)` when seeded, or `__arc_rand` from `random()` when unseeded) and assigns `'train'`, optional `'validation'`, and `'test'`.

### 3. `number-rows`

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Writes:** `out`.
- **Parameters:**
  - `column`: required string (`x-kind: "column"`, `x-new: true`) — name of the new column.
  - `kind`: optional string (`enum: ["row_number", "rank", "dense_rank", "ntile", "percent_rank", "cume_dist"]`, `default: "row_number"`).
  - `order_by`: optional string (`x-kind: "order"`, `x-directions: directions()`).
  - `partition_by`: optional string (`x-kind: "partition"`).
  - `buckets`: optional integer (`minimum: 1`, `maximum: i64::MAX`) — bucket count for `ntile`.
  - `start`: optional integer (`minimum: i64::MIN`, `maximum: i64::MAX`) — starting number for `row_number` (default 1).
- **Checks:**
  - `buckets` required iff `kind == "ntile"`.
  - `start` allowed only for `kind == "row_number"`.
  - `order_by` required for every kind except `row_number`.
  - Complete window expression probed in DuckDB; constants in `partition_by` and `order_by` refused.
- **SQL:**
  Transaction + `SELECT *, <window_expr> AS __arc_numbered FROM <from>; ALTER TABLE "<name>" RENAME COLUMN __arc_numbered TO <column>; COMMIT;`. When `start` is given and != 1, writes `row_number() OVER (...) + <offset>` (or `- <abs>` when negative, using `i128` arithmetic to avoid overflow).

### 4. `fill-rows`

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Writes:** `out`.
- **Parameters:**
  - `columns`: required non-empty array of strings (`x-kind: "column"`, `x-of: ["table"]`).
  - `direction`: optional string (`enum: ["down", "up", "blank_down"]`, `default: "down"`).
  - `order_by`: optional string (`x-kind: "order"`, `x-directions: directions()`).
  - `partition_by`: optional string (`x-kind: "partition"`).
- **Checks:**
  - No duplicate column names in `columns` (case-insensitive).
  - Window clause probed in DuckDB with expected frame (`UNBOUNDED_PRECEDING`..`CURRENT_ROW_ROWS` for `down`, `CURRENT_ROW_ROWS`..`UNBOUNDED_FOLLOWING` for `up`, default frame for `blank_down`) and constants in `partition_by` / `order_by` refused.
- **SQL:**
  `CREATE OR REPLACE TABLE "<name>" AS\nSELECT * REPLACE (<expr1> AS <c1>, ...)\nFROM <from>;\n`
  - `down`: `last_value(<c> IGNORE NULLS) OVER ([PARTITION BY <p>\n][ORDER BY <o>\n]ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)`
  - `up`: `first_value(<c> IGNORE NULLS) OVER ([PARTITION BY <p>\n][ORDER BY <o>\n]ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)`
  - `blank_down`: `CASE WHEN row_number() OVER (<spec>) > 1 AND <c> IS NOT DISTINCT FROM lag(<c>) OVER (<spec>) THEN NULL ELSE <c> END`

### 5. `expand-rows`

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Writes:** `out`.
- **Parameters:**
  - `column`: optional string (`x-kind: "column"`, `x-of: ["table"]`) — list/array column, or delimited text column when `separator` is given.
  - `separator`: optional string — delimiter literal for `string_split(<col>, '<sep>')` (requires `column`; refuses NUL byte; `'` doubled in SQL).
  - `range_start`: optional string (`x-kind: "expression"`) — start of `generate_series` range.
  - `range_stop`: optional string (`x-kind: "expression"`) — inclusive stop of `generate_series` range.
  - `range_step`: optional string (`x-kind: "expression"`) — optional step for `generate_series`.
  - `into`: optional string (`x-kind: "column"`, `x-new: true`) — new column for expanded values (optional in column mode, required in range mode).
  - `keep_empty`: optional boolean (`default: false`) — keep a row with `NULL` when the list/split/range is empty or `NULL`.
- **Checks:**
  - Exactly one mode: column mode (`column` set; `range_start`, `range_stop`, `range_step` unset) or range mode (`range_start`, `range_stop`, and `into` set; `column` and `separator` unset).
  - `separator` refused without `column`, and refused if it holds a NUL byte.
  - `range_step` refused without `range_start` and `range_stop`.
  - In range mode, probes `generate_series(<start>, <stop>[, <step>])` as one function expression in DuckDB.
- **SQL:**
  - Column mode without `into`: `CREATE OR REPLACE TABLE "<name>" AS\nSELECT * REPLACE (unnest(<list_expr>) AS <col>)\nFROM <from>;\n`
  - Column mode with `into`, or range mode:
    Transaction + `SELECT *, unnest(<list_expr>) AS __arc_expanded FROM <from>; ALTER TABLE "<name>" RENAME COLUMN __arc_expanded TO <into>; COMMIT;`
  - When `keep_empty` is `true`, `<list_expr>` is wrapped in `CASE WHEN len(<inner>) > 0 THEN <inner> ELSE [NULL] END`.

### 6. `patch-rows`

- **Reads:**
  - `table` (required, table): "The table whose rows are patched."
  - `column` (optional, column of `table`): "A column of the table, which `keys` or `columns` may name."
  - `patch` (required, table): "The patch table holding edits keyed by `keys`."
- **Writes:** `out`.
- **Reads checks:** `table` and `patch` cannot name the same table (case-insensitive).
- **Parameters:**
  - `keys`: required non-empty array of strings (`x-kind: "column"`, `x-of: ["table", "patch"]`).
  - `columns`: optional non-empty array of strings (`x-kind: "column"`, `x-of: ["table", "patch"]`).
  - `action_column`: optional string (`x-kind: "column"`, `x-of: ["patch"]`).
- **Checks:**
  - At least one of `columns` or `action_column` is required.
  - No duplicates in `keys` or `columns` (case-insensitive).
  - `keys` and `columns` are disjoint (case-insensitive).
  - `action_column` is disjoint from `keys` and `columns` (case-insensitive).
- **SQL:**
  - Without `action_column`:
    `SELECT __arc_base.* REPLACE (coalesce(__arc_patch.<c>, __arc_base.<c>) AS <c>, ...) FROM <table> AS __arc_base LEFT JOIN <patch> AS __arc_patch USING (<keys>);`
  - With `action_column`:
    - Joins base table against `(SELECT * FROM <patch> WHERE <act> IS DISTINCT FROM 'insert') AS __arc_patch USING (<keys>)`, filters `WHERE __arc_patch.<act> IS DISTINCT FROM 'delete'`, applies `CASE WHEN __arc_patch.<act> = 'replace' THEN __arc_patch.<c> ELSE coalesce(__arc_patch.<c>, __arc_base.<c>) END AS <c>` for each column in `columns` (if any), then `UNION ALL BY NAME SELECT * EXCLUDE (<act>) FROM <patch> WHERE <act> = 'insert';`.

## Calls made on Hugh's behalf

Each call is reversible and leaves the public surface consistent with the existing catalogue:

1. **Long names:** `sample-rows`, `number-rows`, `fill-rows`, `expand-rows`, and `patch-rows` (extending `limit-rows`). Follows `<verb>-rows`; `patch-rows` distinguishes applying a patch table cleanly from in-place mutation while keeping "Edit cells by hand" as its title and all edit/patch aliases in `src/operations.json`.
2. **`limit-rows` backwards compatibility:** `count` is no longer schema-`required` so skip-only (`offset` without `count`) is valid; `limit_rows_checks` requires at least one of `count` or `offset`. Existing `count`-only calls emit identical SQL byte for byte.
3. **Train/test split as a label column on `sample-rows`:** Every catalogue step produces one table, so `split_column` labels rows `'train'` / `'test'` (and optional `'validation'`) in one deterministic table rather than writing multiple tables; downstream `filter-rows` steps select each split.
4. **Reserved temporary column names (`__arc_split`, `__arc_numbered`, `__arc_expanded`) and table aliases (`__arc_src`, `__arc_base`, `__arc_patch`):** Follows `derive-column`'s `__arc_derived` transaction+rename convention so new-column name clashes fail at run time rather than silently suffixing `_1`.
5. **`fill-rows` takes a `columns` list and optional `order_by`:** Fills one or several columns in one pass (`--arg columns=a` or `--arg columns=a,b`) and works on ordered tables or raw scan order (documented as non-deterministic without `order_by`, matching `limit-rows`).
6. **`expand-rows` unifies list unnest, delimited split, and `generate_series` ranges:** Covers list columns, string splitting via literal `separator`, and numeric/date/repeat ranges in one operation with optional `keep_empty`.
7. **`patch-rows` supports cell updates, row replacement (including setting cells to NULL), deletes, and inserts via an optional `action_column`:** Keeps simple cell patches a one-join query while giving desktop grid editing full cell/row edit support without a second operation.
8. **`src/operations.json` updated directly from the catalogue's pre-filtered variant aliases:** Keeps `words.rs`' one-to-one invariant passing without naming any withheld tool; the catalogue repo's `vocabulary.yaml` and `alias_rules.yaml` can sync afterwards.
