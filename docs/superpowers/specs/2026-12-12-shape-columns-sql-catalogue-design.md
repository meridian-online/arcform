# Shape-columns SQL catalogue operations design

## Goal

Add eight DuckDB SQL operations for column shaping to arc's operation catalogue (`CATALOGUE` in `src/record.rs`) and its embedded words extract (`src/operations.json`), so every one is reachable through `arc operation list|describe|search|record|read`, `arcform::spec::operation_model` and `arc mcp` with the same refusal discipline, deterministic model output and lineage guarantees as the existing thirteen operations.

## Non-goals

- Adding SQL recognisers (`arc sql recognise`) for the new operations. Only `filter-rows` carries a recogniser today.
- Building Brightfield window forms or derive-by-example UI (tracked separately in Brightfield).
- Changing any existing operation's SQL, arguments or public Rust API in `arcform::spec` or `arcform::words`.

## The eight operations

All eight operations belong to `Stage::Shape`, read `table` (required) and `column` (optional, of `table`), write `out` (`STEP_TABLE`), and carry closed (`additionalProperties: false`) JSON Schemas.

| Operation | Long name | Title | Summary |
|---|---|---|---|
| Select / reorder | `reorder-columns` | Reorder columns | Places named columns first in the order given, keeping or dropping the rest. |
| Split | `split-column` | Split a column | Splits one column into new columns by delimiter or character position, or into a list column. |
| Headers | `promote-headers` | Promote a row to headers | Promotes a row to column headers, demotes headers into a first row, or cleans column names. |
| Cast metadata/role | `set-column-metadata` | Set column metadata or role | Attaches structured metadata or an analytical role to a column as a DuckDB column comment, leaving its values unchanged. |
| Encode | `encode-column` | Encode categories as numbers | Encodes a categorical column as one-hot indicators, integer labels or target means, or collapses indicator columns into one. |
| Scale | `scale-column` | Rescale a number column | Rescales a numeric column by z-score, min-max, robust IQR or logarithm, across the table or within partitions. |
| Schema map | `map-schema` | Fit columns to a layout | Maps, renames, casts and fills columns to fit a declared target schema. |
| Cluster values | `cluster-values` | Merge near-duplicate values | Clusters near-duplicate text values by fingerprint, Soundex or edit distance and merges each cluster to its most common spelling or adds a matching key column. |

### 1. `reorder-columns`

- **Arguments**: `columns` (required array of `string`, `x-kind: column`, `x-of: ["table"]`, `minItems: 1`); `keep_others` (optional `boolean`, default `true`).
- **Checks**: refuses duplicate column names compared case-insensitively (as DuckDB folds identifiers).
- **SQL**:
  - `keep_others: true`: `CREATE OR REPLACE TABLE "<name>" AS\nSELECT <c1>, <c2>, * EXCLUDE (<c1>, <c2>)\nFROM <from>;\n` (DuckDB 2.0 admits `* EXCLUDE` even when every column is listed).
  - `keep_others: false`: `CREATE OR REPLACE TABLE "<name>" AS\nSELECT <c1>, <c2>\nFROM <from>;\n`

### 2. `split-column`

- **Arguments**: `column` (required `string`, `x-kind: column`, `x-of: ["table"]`); `into` (required array of `string`, `x-kind: column`, `x-new: true`, `minItems: 1`); `mode` (optional enum `["delimiter", "position", "list"]`, default `"delimiter"`); `delimiter` (optional `string`); `widths` (optional array of `integer`, `minimum: 1`, `minItems: 1`); `starts` (optional array of `integer`, `minimum: 1`, `minItems: 1`); `keep_source` (optional `boolean`, default `true`).
- **Checks**:
  - Refuses duplicate names in `into` (case-insensitive).
  - `delimiter` mode: requires non-empty `delimiter`; refuses `widths` and `starts`.
  - `list` mode: requires non-empty `delimiter` and `into.len() == 1`; refuses `widths` and `starts`.
  - `position` mode: requires `widths` with `widths.len() == into.len()`; refuses `delimiter`; when `starts` is present, requires `starts.len() == into.len()`.
- **SQL**: transaction with `CREATE OR REPLACE TABLE "<name>" AS SELECT <* or * EXCLUDE (col)>, <expr_1> AS __arc_split_1, ... FROM <from>;` followed by `ALTER TABLE "<name>" RENAME COLUMN __arc_split_<i> TO <into_i>;` so column name clashes fail the run cleanly instead of silently suffixing `_1`.
  - `delimiter`: `string_split(CAST(<col> AS VARCHAR), '<delim>')[<i>]` (returns `NULL` for missing trailing parts and preserves empty tokens between consecutive delimiters).
  - `position`: `substr(CAST(<col> AS VARCHAR), <start_i>, <width_i>)`, where omitted `starts` accumulate from 1 (`1`, `1 + w1`, ...).
  - `list`: `string_split(CAST(<col> AS VARCHAR), '<delim>')`.

### 3. `promote-headers`

- **Arguments**: `mode` (optional enum `["promote", "demote", "clean"]`, default `"promote"`); `row` (optional `integer`, `minimum: 1`, default `1`); `style` (optional enum `["snake", "lower", "upper", "trim"]`, default `"snake"`).
- **Checks**: `row` is refused outside `promote`; `style` is refused outside `clean`.
- **SQL**: uses `SET VARIABLE __arc_headers_sql = (...)` referencing `<from>` (so DuckDB lineage records the input table edge) followed by `CREATE OR REPLACE TABLE "<name>" AS\nSELECT * FROM query(getvariable('__arc_headers_sql'));\n`. Works purely in memory on any table without knowing its schema at record time, preserving column order and column types (on `promote` and `clean`).
  - `promote`: extracts row `row` (1-based via `row_number() OVER ()`) with `UNPIVOT INCLUDE NULLS`, falls back to existing column names when a cell is null or blank, deduplicates case-folded collisions with `_2`, `_3`, and selects rows `WHERE __arc_rn > <row>`.
  - `demote`: emits a `UNION ALL` of the existing column names as a first `VARCHAR` row followed by all data rows cast to `VARCHAR`, named `column0`, `column1`, ... (`column_index - 1`).
  - `clean`: renames every column by `style` (`snake`: strip accents, lowercase, replace non-`[a-z0-9]` runs with `_`, trim `_`, fallback `column_<index>`; `lower`: trim and lowercase; `upper`: trim and uppercase; `trim`: trim whitespace), deduplicating case-folded collisions with `_2`, `_3`.

### 4. `set-column-metadata`

- **Arguments**: `column` (required `string`, `x-kind: column`, `x-of: ["table"]`); `role` (optional enum `["key", "dimension", "measure", "label", "identifier", "timestamp", "feature", "target", "ignore"]`); `description` (optional `string`); `format` (optional `string`); `unit` (optional `string`).
- **Checks**: requires at least one of `role`, `description`, `format`, `unit`; refuses empty/blank strings or control characters in `description`, `format` and `unit`.
- **SQL**: transaction with `CREATE OR REPLACE TABLE "<name>" AS\nSELECT *\nFROM <from>;\nCOMMENT ON COLUMN "<name>".<col> IS '<sorted-json>';\nCOMMIT;\n`. DuckDB persists the JSON metadata in `duckdb_columns().comment` (readable via `comment->>'$.role'` etc.) and rolls back the table if `<col>` does not exist.

### 5. `encode-column`

- **Arguments**: `method` (optional enum `["one_hot", "label", "target", "collapse"]`, default `"one_hot"`); `column` (optional `string`, `x-kind: column`, `x-of: ["table"]`); `columns` (optional array of `string`, `x-kind: column`, `x-of: ["table"]`, `minItems: 1`); `into` (optional `string`, `x-kind: column`, `x-new: true`); `target` (optional `string`, `x-kind: column`, `x-of: ["table"]`); `categories` (optional array of `string`, `minItems: 1`); `prefix` (optional `string`); `include_null` (optional `boolean`, default `false`); `keep_source` (optional `boolean`, default `true`).
- **Checks**:
  - `one_hot`: requires `column`; refuses `columns`, `into`, `target`; refuses control characters in `prefix`; when `categories` is given, refuses case-insensitive duplicates and refuses an empty category when `prefix` is empty.
  - `label`: requires `column`; refuses `columns`, `target`, `prefix`, `include_null`, `keep_source`; when `categories` is given, refuses duplicate entries.
  - `target`: requires `column` and `target`; refuses `columns`, `categories`, `prefix`, `include_null`, `keep_source`.
  - `collapse`: requires `columns` and `into`; refuses `column`, `target`, `categories`, `prefix`, `include_null`; refuses case-insensitive duplicates in `columns`.
- **SQL**:
  - `one_hot` without `categories`: `WITH __arc_src AS (SELECT <* or * EXCLUDE (col)>, row_number() OVER () AS __arc_row_id, <key_expr> AS __arc_key, 1 AS __arc_present FROM <from>) SELECT * EXCLUDE (__arc_row_id) FROM (PIVOT __arc_src ON __arc_key USING coalesce(max(__arc_present), 0)) ORDER BY __arc_row_id;`. Default `prefix` is `<column>_`; `include_null: false` leaves `__arc_key` NULL for null rows so DuckDB emits 0 across all indicators without creating a missing column; `include_null: true` maps NULL to `<prefix>missing`.
  - `one_hot` with `categories`: transaction adding `CASE WHEN CAST(<col> AS VARCHAR) = '<cat>' THEN 1 ELSE 0 END AS __arc_enc_<i>` (plus `__arc_enc_null` when `include_null: true`) and renaming via `ALTER TABLE`.
  - `label`: `CASE WHEN <col> IS NULL THEN NULL ELSE dense_rank() OVER (ORDER BY <col> NULLS LAST) - 1 END` (or explicit `CASE CAST(<col> AS VARCHAR) WHEN '<c>' THEN <i> ... END` when `categories` is given); in-place via `SELECT * REPLACE (...)` or appended via transaction + `__arc_encoded` rename when `into` is set.
  - `target`: `CASE WHEN <col> IS NULL THEN NULL ELSE avg(CAST(<target> AS DOUBLE)) OVER (PARTITION BY <col>) END`; in-place or into `into`.
  - `collapse`: transaction adding `CASE WHEN coalesce(CAST(<c1> AS BIGINT), 0) + ... > 1 THEN 'multiple' WHEN <c1> = 1 THEN '<c1>' ... END AS __arc_collapsed` and renaming to `<into>`, excluding source columns when `keep_source: false`.

### 6. `scale-column`

- **Arguments**: `column` (required `string`, `x-kind: column`, `x-of: ["table"]`); `method` (optional enum `["zscore", "minmax", "robust", "log", "log1p", "log10"]`, default `"zscore"`); `into` (optional `string`, `x-kind: column`, `x-new: true`); `partition_by` (optional `string`, `x-kind: partition`); `min` (optional `number`, default `0`); `max` (optional `number`, default `1`).
- **Checks**:
  - `min` and `max` allowed only with `minmax`; finite numbers required and `min < max`.
  - `partition_by` allowed only with `zscore`, `minmax` and `robust`; probed inside `SELECT avg(1) OVER (PARTITION BY <partition_by>\n) AS __arc_probe` to refuse `;` terminators, aliases, frame escapes, smuggled clauses and literal constants.
- **SQL**: in-place `SELECT * REPLACE (<expr> AS <col>)` when `into` is omitted, or transaction + `__arc_scaled` rename when `into` is given. All division denominators use `nullif(..., 0)` so constant columns yield `NULL` rather than dividing by zero.
  - `zscore`: `(CAST(<col> AS DOUBLE) - avg(CAST(<col> AS DOUBLE)) OVER (<win>)) / nullif(stddev_samp(CAST(<col> AS DOUBLE)) OVER (<win>), 0)`
  - `minmax`: `<min> + (<max> - <min>) * ((CAST(<col> AS DOUBLE) - min(CAST(<col> AS DOUBLE)) OVER (<win>)) / nullif(max(CAST(<col> AS DOUBLE)) OVER (<win>) - min(CAST(<col> AS DOUBLE)) OVER (<win>), 0))` (simplifying to `(x - min) / nullif(max - min, 0)` for default `[0, 1]`)
  - `robust`: `(CAST(<col> AS DOUBLE) - median(CAST(<col> AS DOUBLE)) OVER (<win>)) / nullif(quantile_cont(CAST(<col> AS DOUBLE), 0.75) OVER (<win>) - quantile_cont(CAST(<col> AS DOUBLE), 0.25) OVER (<win>), 0)`
  - `log`: `ln(CAST(<col> AS DOUBLE))`; `log1p`: `ln(CAST(<col> AS DOUBLE) + 1)`; `log10`: `log10(CAST(<col> AS DOUBLE))`

### 7. `map-schema`

- **Arguments**: `mapping` (required array, `minItems: 1`, of closed object `{ to (required string, x-kind: column, x-new: true), from? (string, x-kind: column, x-of: ["table"]), type? (string, x-kind: type), default? (string, x-kind: expression) }`); `try_cast` (optional `boolean`, default `false`); `keep_unmapped` (optional `boolean`, default `false`).
- **Checks**: refuses duplicate `to` names (case-insensitive). Each `from`, `to`, `type` and `default` inside `mapping` items is validated by `admit_items` using the same column, type and expression probes as top-level arguments.
- **SQL**: single `CREATE OR REPLACE TABLE "<name>" AS\nSELECT <items><unmapped>\nFROM <from>;\n`. When `from`, `type` and `default` are all present, casts before coalescing (`coalesce(CAST(<from> AS <type>), CAST(<default> AS <type>))`, or `TRY_CAST` when `try_cast: true`) so both nulls and unparseable source strings take the typed default. When `keep_unmapped: true`, appends `* EXCLUDE (<distinct_from_cols>)` (or `*` when no item has `from`).

### 8. `cluster-values`

- **Arguments**: `column` (required `string`, `x-kind: column`, `x-of: ["table"]`); `method` (optional enum `["fingerprint", "soundex", "levenshtein"]`, default `"fingerprint"`); `output` (optional enum `["merge", "key"]`, default `"merge"`); `max_distance` (optional `integer`, `minimum: 1`, `maximum: 5`, default `1`); `into` (optional `string`, `x-kind: column`, `x-new: true`).
- **Checks**: refuses `output: "key"` with `method: "levenshtein"`; refuses `max_distance` outside `method: "levenshtein"`.
- **SQL**:
  - `fingerprint`: normalises via `strip_accents`, lowercase, strip `[^a-z0-9\s]`, split whitespace, distinct, sort, join with `' '`. `output: "merge"` picks `arg_min(__arc_val, (-__arc_n, __arc_val))` per cluster and joins back with `coalesce(__arc_m.__arc_canonical, __arc_t.<col>)`; `output: "key"` computes the key expression directly.
  - `soundex`: computes American Soundex per distinct non-null value (no primary key required). `output: "merge"` merges each Soundex cluster to its most frequent spelling, keeping non-alphabetic values unchanged via `coalesce`; `output: "key"` emits the Soundex code (`NULL` for null or non-alphabetic values).
  - `levenshtein`: `WITH RECURSIVE` connected components over distinct non-null values with `levenshtein(lower(CAST(a AS VARCHAR)), lower(CAST(b AS VARCHAR))) <= <max_distance>`, merging each component to its most frequent spelling (`arg_min` with lexicographical tie-break) and keeping `NULL` as `NULL`.
  - When `into` is omitted, replaces `<col>` in place via `SELECT __arc_t.* REPLACE (...)`; when `into` is given, wraps in a transaction adding `__arc_clustered` and renaming it via `ALTER TABLE`.

## Shared supporting changes in `src/record.rs`

1. **CLI argument coercion (`typed_arguments`)**:
   - Coerce `"true"`/`"false"` strings to JSON booleans when the schema property has `type: "boolean"`.
   - Coerce finite decimal strings to JSON numbers when the schema property has `type: "number"`.
   - Coerce comma-separated or JSON integer lists when `type: "array"` and `items.type: "integer"`.
   - Parse JSON arrays when `type: "array"` and `items.type: "object"`.
2. **Schema admission (`Operation::admit` and `Operation::admit_items`)**:
   - Enforce `items.minimum` and `items.maximum` on array items.
   - Validate nested object items (`additionalProperties`, `required`, per-property `type` and `x-kind` checks for `column`, `type`, `expression`) so `map-schema`'s `mapping` entries use the exact same DuckDB probes as top-level parameters.
3. **Shared window partition probe (`probe_partition_in_window`)**:
   - Probes `SELECT avg(1) OVER (PARTITION BY <partition_by>\n) AS __arc_probe` with `ends_no_statement`, single default-frame `WINDOW` node, no `orders`, and no literal constants (`is_constant`).

## Calls made on Hugh's behalf (reversible)

1. **Long names**: `reorder-columns`, `split-column`, `promote-headers`, `set-column-metadata`, `encode-column`, `scale-column`, `map-schema`, `cluster-values`. All follow the existing lowercase verb-first hyphenated convention and match the family vocabulary (`reorder-columns` was named directly).
2. **`promote-headers` dynamic SQL via `SET VARIABLE` + `query(getvariable(...))`**: chosen over `UNPIVOT`+`PIVOT` so `promote` and `clean` preserve exact column order and original column data types without writing temporary files.
3. **`set-column-metadata` JSON comment format**: stores sorted-key JSON in DuckDB's `COMMENT ON COLUMN` so downstream SQL (`comment->>'$.role'`) and Brightfield can read structured metadata cleanly while remaining human-readable.
4. **`split-column` delimiter indexing**: uses `string_split(...)[i]` rather than `split_part` so rows with fewer parts than requested produce `NULL` rather than empty strings while preserving genuine empty tokens (`a--c`).
5. **`encode-column` `one_hot` default prefix**: defaults to `<column>_` (matching `join-tables`' `<other>_` default) to prevent indicator column collisions, while permitting `prefix: ""` when unprefixed indicator names are desired.
6. **Alias provenance in `src/operations.json`**: aliases and open-source tool attributions are drawn directly from the catalogue's pre-filtered open-source rules, omitting all proprietary tool names.
