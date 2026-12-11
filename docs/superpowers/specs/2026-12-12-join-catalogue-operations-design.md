# Join Catalogue Operations (8 Classes) - Design

## Goals

Add eight DuckDB core-SQL catalogue operations covering the remaining SQL-core `join` operation classes in one batch, ready for `arc operation list|describe|record|read|search`, `arc mcp`, `arcform::spec::operation_model`, and Brightfield's operation forms:

1. `join-positional` (`join.positional`) - put two tables side by side, row by row (`POSITIONAL JOIN`).
2. `set-operation` (`join.setops`) - keep rows common to both tables (`INTERSECT [ALL]`) or rows in the first table absent from the second (`EXCEPT [ALL]`).
3. `compare-tables` (`join.diff`) - compare two tables by key or as multisets, reporting row-level status (`added`, `removed`, `changed`, `same`), cell-by-cell differences, or summary reconciliation counts.
4. `join-range` (`join.range`) - as-of (`ASOF JOIN` / `ASOF LEFT JOIN`), nearest-in-time/nearest-value (with optional tolerance), value-in-range (`between`), and interval-overlap (`overlap`) joins beside `join-tables`' general `condition`.
5. `join-fuzzy` (`join.fuzzy`) - approximate string match join (`jaro_winkler_similarity`, `jaro_similarity`, `jaccard`, `levenshtein`, `damerau_levenshtein`) with optional normalisation, exact blocking keys, top-1 selection, and score column.
6. `group-matches` (`join.match_group`) - compute connected-component cluster ids over a table of matched record pairs via `WITH RECURSIVE`, optionally including an unmatched nodes table.
7. `merge-tables` (`join.merge_upsert`) - produce a new merged table from a baseline target and an incoming source table using `upsert`, `update_only`, `insert_new`, `sync_flag`, `replace_slice`, or slowly changing dimension `history` (SCD Type 2).
8. `pick-survivor` (`join.survivorship`) - collapse each group of matched records into one surviving record using per-field survivorship rules (`GROUP BY` with `arg_max`/`arg_min`/`first`/`last`/`max`/`min`/`longest`/`shortest`/`mode`/`concat`/`sum`/`avg` and optional `FILTER (WHERE ... IS NOT NULL)`).

## Non-Goals

- No DuckDB community or core extensions (no `rapidfuzz`, `duck_diff`, `ducklake`, `postgres_scanner`, `spatial`, or `splink`). Every operation compiles to DuckDB core SQL.
- No in-place mutation of upstream tables: every catalogue operation follows the existing `writes: &[STEP_TABLE]` contract and creates the step's own table, leaving input tables intact so previews and downstream steps stay reproducible.
- No new public crate modules or widened `arcform::spec` / `arcform::words` public surface (`tests/public_surface.rs` stays unchanged).
- No Brightfield UI implementation (that is tracked separately once these catalogue entries ship).

## Shared Catalogue Mechanics

All eight operations live in `CATALOGUE` in `src/record.rs` with `stage: Stage::Model`, matching `join-tables` and `append-rows`.

Four small internal extensions in `src/record.rs` support the batch cleanly:

1. **Array-of-object CLI coercion and schema admission.** `typed_arguments` parses an `array` whose `items.type == "object"` as a JSON array via `list_of_objects` (refusing malformed JSON with a clear error). `Operation::admit_items` validates object items against `items.properties`, `items.required`, `items.additionalProperties: false`, nested property types, `enum`, `x-kind` column/expression/condition/order/type probes, so `pick-survivor`'s `rules` carries the exact same refusal discipline as top-level parameters. `every_column_argument_says_whether_it_names_a_column_of_a_read_or_a_new_one` also inspects nested object properties inside array items so every `x-kind: "column"` carries `x-of` or `x-new: true`.
2. **Optional single-table read and request-level read checks.** `Reads::maybe_one(&self, role: &str) -> Option<&str>` reads an optional table role cleanly, and `reads_checks` receives `(&Reads, &serde_json::Map<String, serde_json::Value>)` so `group-matches` can require `node_column` exactly when the optional `nodes` table role is supplied.
3. **Shared prefix and order-clause helpers.** Extract `validate_prefix(operation, prefix)` from `join_tables_checks` so `join-tables`, `join-positional`, `join-range`, and `join-fuzzy` enforce identical rename-pattern rules (non-empty, no `\`, no control characters). Extract `probe_order_alone(operation, key, order)` from `limit_rows_checks` so `join-positional`'s `order_by` and `other_order_by` refuse trailing `LIMIT`, `OFFSET`, `UNION`, or statement terminators.
4. **Brightfield role alignment.** Every required two-table operation names its second table role `other` (`kind: "table", list: false, required: true`), matching `join-tables` and Brightfield's `Condition::AnotherTable` availability contract.

## Operation Designs

### 1. `join-positional` (`join.positional`)

- **Reads:** `table` (required table), `column` (optional column of `table`), `other` (required table).
- **Parameters:**
  - `order_by` (optional string, `x-kind: "order"`): SQL `ORDER BY` ordering `table` before positional alignment.
  - `other_order_by` (optional string, `x-kind: "order"`): SQL `ORDER BY` ordering `other` before positional alignment.
  - `prefix` (optional string): Prefix for `other`'s columns (`<other>_` by default).
- **Checks:** `probe_order_alone` on `order_by` and `other_order_by`; `validate_prefix` on `prefix`. Self-alignment is allowed because both sides use distinct aliases (`__arc_left`, `__arc_right`).
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE {step} AS
  SELECT __arc_left.*, COLUMNS(__arc_right.*) AS '{prefix}\0'
  FROM {left_src}
  POSITIONAL JOIN {right_src};
  ```
  where `{left_src}` is `({t} with ORDER BY)` as `(SELECT * FROM {t} ORDER BY {order_by}) AS __arc_left` when `order_by` is set, else `{t} AS __arc_left` (and analogously for `{right_src}`).

### 2. `set-operation` (`join.setops`)

- **Reads:** `table` (required table), `column` (optional column of `table`), `other` (required table).
- **Parameters:**
  - `kind` (required string, enum `["intersect", "except"]`): `intersect` keeps rows in both tables; `except` keeps rows in `table` absent from `other`.
  - `all` (optional boolean, default `false`): When `true`, preserves duplicate multiplicities (`INTERSECT ALL` / `EXCEPT ALL`).
  - `columns` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Optional column list projected from both tables before applying the set operation (otherwise `SELECT *`).
- **Checks:** No duplicate column names in `columns` (case-insensitive). DuckDB 2.0.1 does not support `BY NAME` on `INTERSECT`/`EXCEPT`, so explicit `columns` provides name-based alignment where needed.
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE {step} AS
  SELECT {proj}
  FROM {t}
  {INTERSECT|EXCEPT}[ ALL]
  SELECT {proj}
  FROM {o};
  ```

### 3. `compare-tables` (`join.diff`)

- **Reads:** `table` (required table, baseline/old), `column` (optional column of `table`), `other` (required table, updated/new).
- **Reads checks:** Refuse `table` and `other` naming the same table in any case.
- **Parameters:**
  - `mode` (optional string, enum `["rows", "cells", "summary"]`, default `"rows"`).
  - `keys` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Required in `rows` and `cells` modes; optional in `summary` mode (omitted performs keyless multiset comparison via `EXCEPT ALL`).
  - `columns` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Non-key columns to compare. Required in `cells` mode; optional in `rows` and `summary` (when `keys` is set). Disjoint from `keys`; refused in keyless `summary` mode.
  - `include_same` (optional boolean, default `false`): In `rows` mode, keeps `'same'` rows when `true`; refused in `cells` and `summary` modes.
  - `status_column` (optional string, `x-kind: "column"`, `x-new: true`, default `"status"`): Output status column name in `rows` mode; refused in `cells` and `summary` modes; cannot collide with `keys` or `old_`/`new_` value columns.
- **Checks:** Duplicate column names refused in `keys` and `columns` (case-insensitive); `keys` and `columns` disjoint; mode-specific requirements enforced.
- **SQL:**
  - **Keyed modes (`rows`, `cells`, keyed `summary`)** run in a `BEGIN TRANSACTION; ... COMMIT;` starting with a duplicate non-null key guard on both `table` and `other`.
  - **`rows` mode:** Wraps each side as `(SELECT 1 AS __arc_present, __arc_src AS __arc_row, * FROM {tbl} AS __arc_src)` so `FULL JOIN` distinguishes NULL-key rows from missing sides via `__arc_present IS NULL` (in DuckDB, a row struct of NULLs is not itself NULL). Compares `__arc_old.__arc_row IS DISTINCT FROM __arc_new.__arc_row` when `columns` is omitted, or the listed `columns` tuple when given (emitting `old_<c>` and `new_<c>` value columns alongside `<keys>` and `<status_column>`). Filters `WHERE {status} <> 'same'` unless `include_same` is `true`.
  - **`cells` mode:** Casts each listed column to `VARCHAR`, applies `UNPIVOT INCLUDE NULLS (val FOR column_name IN (...))` to matched keys from both sides, and keeps rows where `old_value IS DISTINCT FROM new_value`.
  - **`summary` mode (keyed):** Produces one row with `rows_left`, `rows_right`, `matched`, `changed`, `same`, `removed`, `added`, `identical`.
  - **`summary` mode (keyless):** Uses `EXCEPT ALL` in both directions to produce one row with `rows_left`, `rows_right`, `only_in_left`, `only_in_right`, `identical`.

### 4. `join-range` (`join.range`)

- **Reads:** `table` (required table), `column` (optional column of `table`), `other` (required table).
- **Reads checks:** Refuse `table` and `other` naming the same table in any case.
- **Parameters:**
  - `mode` (optional string, enum `["asof", "between", "overlap"]`, default `"asof"`).
  - `kind` (optional string, enum `["left", "inner"]`, default `"left"`).
  - `on` (required string, `x-kind: "column"`, `x-of: ["table"]`): Ordered key column of `table` (or interval start for `overlap`).
  - `other_on` (optional string, `x-kind: "column"`, `x-of: ["other"]`): Ordered key column of `other` in `asof` mode (defaults to `on`; refused in `between`/`overlap`).
  - `direction` (optional string, enum `["backward", "strictly_backward", "forward", "strictly_forward", "nearest"]`, default `"backward"`): Inequality direction in `asof` mode (`>=`, `>`, `<=`, `<`, or closest on either side); refused in `between`/`overlap`.
  - `by` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Exact-match grouping key columns required to be equal on both sides.
  - `tolerance` (optional string, `x-kind: "expression"`): Maximum allowed non-negative gap between `table.<on>` and `other.<other_on>` in `asof` mode; refused in `between`/`overlap`.
  - `end_column` (optional string, `x-kind: "column"`, `x-of: ["table"]`): Interval end column of `table`, required for `overlap` and refused for `asof`/`between`.
  - `range_start` (optional string, `x-kind: "column"`, `x-of: ["other"]`): Range start column of `other`, required for `between`/`overlap` and refused for `asof`.
  - `range_end` (optional string, `x-kind: "column"`, `x-of: ["other"]`): Range end column of `other`, required for `between`/`overlap` and refused for `asof`.
  - `bounds` (optional string, enum `["inclusive", "half_open"]`, default `"inclusive"`): Boundary inclusivity for `between` (`>=` and `<=` vs `>=` and `<`) and `overlap` (`<=` vs `<`); refused for `asof`.
  - `prefix` (optional string): Prefix for `other`'s columns (`<other>_` by default).
- **SQL:**
  - Plain `asof` (`backward`/`strictly_backward`/`forward`/`strictly_forward` without `tolerance`):
    ```sql
    CREATE OR REPLACE TABLE {step} AS
    SELECT __arc_left.*, COLUMNS(__arc_right.*) AS '{prefix}\0'
    FROM {t} AS __arc_left
    ASOF {LEFT|INNER} JOIN {o} AS __arc_right
      ON {by_eq_and_ineq};
    ```
  - `asof` with `tolerance` or `direction: "nearest"`: Numbers `other` in CTE `__arc_r` with `row_number() OVER () AS __arc_rid`, performs one or two `ASOF LEFT JOIN`s, computes the winning `__arc_win_rid` using directed non-negative differences (`left - prev` and `next - left`, which work uniformly for integers, decimals, floats, `DATE`, `TIMESTAMP`, `TIMESTAMPTZ`, and `TIME`), applies any `<= ({tolerance})` guard, and `LEFT JOIN` / `INNER JOIN`s `__arc_r` on `__arc_rid` so `left` join preserves unmatched or out-of-tolerance left rows with NULL right columns.
  - `between` / `overlap`: Standard `{LEFT|INNER} JOIN {o} AS __arc_right ON {by_eq_and_range}`.

### 5. `join-fuzzy` (`join.fuzzy`)

- **Reads:** `table` (required table), `column` (optional column of `table`), `other` (required table).
- **Reads checks:** Refuse `table` and `other` naming the same table in any case.
- **Parameters:**
  - `left_column` (required string, `x-kind: "column"`, `x-of: ["table"]`): Text column of `table`.
  - `right_column` (optional string, `x-kind: "column"`, `x-of: ["other"]`): Text column of `other` (defaults to `left_column`).
  - `metric` (optional string, enum `["jaro_winkler", "jaro", "jaccard", "levenshtein", "damerau_levenshtein"]`, default `"jaro_winkler"`).
  - `threshold` (required number): Minimum similarity in `[0, 1]` for `jaro_winkler`, `jaro`, `jaccard`; or non-negative integer maximum edit distance for `levenshtein`, `damerau_levenshtein`.
  - `kind` (optional string, enum `["inner", "left"]`, default `"inner"`).
  - `normalise` (optional boolean, default `true`): Applies `lower(strip_accents(trim(CAST(col AS VARCHAR))))` before scoring when `true`, else `CAST(col AS VARCHAR)`.
  - `block_by` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Exact-match blocking key columns that must be equal before computing similarity.
  - `best_only` (optional boolean, default `false`): Keeps only the single best-scoring match per row of `table` via `QUALIFY row_number() OVER (PARTITION BY __arc_lid ORDER BY ...)` while keeping unmatched rows under `left` join.
  - `score_column` (optional string, `x-kind: "column"`, `x-new: true`): Adds a column carrying the similarity score or edit distance, renamed via `ALTER TABLE ... RENAME COLUMN __arc_score TO <score_column>` inside a transaction so column-name collisions fail the run rather than silently suffixing `_1`.
  - `prefix` (optional string): Prefix for `other`'s columns (`<other>_` by default).
- **SQL:** Uses `__arc_left` and `__arc_right` (with `row_number() OVER () AS __arc_lid` when `best_only` is `true`), guards against NULLs (`left IS NOT NULL AND right IS NOT NULL` in the join condition), computes the metric expression, and projects `__arc_left.*`, `COLUMNS(__arc_right.*) AS '{prefix}\0'`, and optional `__arc_score`.

### 6. `group-matches` (`join.match_group`)

- **Reads:** `table` (required table of matched pairs), `column` (optional column of `table`), `nodes` (optional table, `required: false`, full set of record ids so isolated records receive singleton groups).
- **Reads checks:** `node_column` is required when `nodes` is read and refused when `nodes` is omitted.
- **Parameters:**
  - `left_column` (required string, `x-kind: "column"`, `x-of: ["table"]`): First record-id column of each pair.
  - `right_column` (required string, `x-kind: "column"`, `x-of: ["table"]`): Second record-id column of each pair.
  - `id_column` (optional string, `x-kind: "column"`, `x-new: true`, default `"id"`): Output record-id column name.
  - `group_column` (optional string, `x-kind: "column"`, `x-new: true`, default `"group_id"`): Output cluster-id column name.
  - `node_column` (optional string, `x-kind: "column"`, `x-of: ["nodes"]`): Record-id column in the optional `nodes` table.
- **Checks:** `left_column` and `right_column` must differ (case-insensitive); `id_column` and `group_column` must differ (case-insensitive).
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE {step} AS
  WITH RECURSIVE
    __arc_edges AS (
      SELECT {left} AS __arc_a, {right} AS __arc_b FROM {t} WHERE {left} IS NOT NULL AND {right} IS NOT NULL
      UNION
      SELECT {right} AS __arc_a, {left} AS __arc_b FROM {t} WHERE {left} IS NOT NULL AND {right} IS NOT NULL
    ),
    __arc_nodes AS (
      SELECT __arc_a AS __arc_id FROM __arc_edges
      [UNION SELECT {node_col} AS __arc_id FROM {nodes} WHERE {node_col} IS NOT NULL]
    ),
    __arc_reach(__arc_id, __arc_member) AS (
      SELECT __arc_id, __arc_id FROM __arc_nodes
      UNION
      SELECT r.__arc_id, e.__arc_b FROM __arc_reach r JOIN __arc_edges e ON e.__arc_a = r.__arc_member
    )
  SELECT __arc_id AS {id_col}, min(__arc_member) AS {group_col}
  FROM __arc_reach
  GROUP BY __arc_id
  ORDER BY __arc_id;
  ```

### 7. `merge-tables` (`join.merge_upsert`)

- **Reads:** `table` (required table, baseline target), `column` (optional column of `table`), `other` (required table, incoming source).
- **Reads checks:** Refuse `table` and `other` naming the same table in any case.
- **Parameters:**
  - `mode` (optional string, enum `["upsert", "update_only", "insert_new", "sync_flag", "replace_slice", "history"]`, default `"upsert"`).
  - `keys` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Match key columns. Required for every mode except `replace_slice` (refused for `replace_slice`).
  - `columns` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Columns to update (in `upsert`, `update_only`, `sync_flag`) or track for changes (required in `history`). Refused for `insert_new` and `replace_slice`. Disjoint from `keys`.
  - `flag_column` (optional string, `x-kind: "column"`, `x-of: ["other"]`): Action flag column in `other`, required for `sync_flag` and refused otherwise.
  - `insert_flag` / `update_flag` / `delete_flag` (optional non-empty strings, defaults `"I"`, `"U"`, `"D"`): Flag values for `sync_flag`, refused for other modes, must be distinct.
  - `slice_by` (optional array of `column`, `minItems: 1`, `x-of: ["table", "other"]`): Partition key columns for `replace_slice`; mutually exclusive with `range_column` (exactly one required for `replace_slice`, both refused otherwise).
  - `range_column` (optional string, `x-kind: "column"`, `x-of: ["table", "other"]`): Ordered column whose `[min, max]` span in `other` is replaced in `replace_slice`.
  - `effective_at` (optional string, `x-kind: "expression"`): SQL expression for the change timestamp/date in `history` mode (required for `history`, refused otherwise).
  - `valid_from_column` / `valid_to_column` (optional strings, `x-kind: "column"`, `x-of: ["table"]`, defaults `"valid_from"`, `"valid_to"`): Validity window columns in `table` for `history` mode (refused otherwise; must differ from each other and from `keys` and `columns`).
- **SQL:** Runs inside `BEGIN TRANSACTION; ... COMMIT;`, starts by copying `table` into `{step}` (`CREATE OR REPLACE TABLE {step} AS SELECT * FROM {t};`), guards against duplicate non-null keys in `other` for all keyed modes (plus unknown flag values in `sync_flag`), and applies `MERGE INTO {step} ...` (for `upsert`, `update_only`, `insert_new`, `sync_flag`), `DELETE` + `INSERT INTO {step} BY NAME` (for `replace_slice`), or `UPDATE` + `INSERT INTO {step}` (for `history`).

### 8. `pick-survivor` (`join.survivorship`)

- **Reads:** `table` (required table), `column` (optional column of `table`).
- **Parameters:**
  - `group_by` (required array of `column`, `minItems: 1`, `x-of: ["table"]`): Group key column(s) defining each cluster of matched records.
  - `rules` (required array of objects, `minItems: 1`): Per-field survivorship rules. Each rule has:
    - `column` (required string, `x-kind: "column"`, `x-of: ["table"]`)
    - `strategy` (required string, enum `["latest", "earliest", "max", "min", "first", "last", "longest", "shortest", "mode", "concat", "sum", "avg"]`)
    - `as` (optional string, `x-kind: "column"`, `x-new: true`, defaults to `column`)
    - `order_by` (optional string, `x-kind: "expression"`): Ordering expression for `latest`, `earliest`, `first`, or `last`; refused for other strategies.
    - `ignore_nulls` (optional boolean, default `true`): Adds `FILTER (WHERE {col} IS NOT NULL)` when `true`.
    - `separator` (optional string, default `", "`): Delimiter for `concat`; refused for other strategies.
  - `default_order_by` (optional string, `x-kind: "expression"`): Fallback ordering expression for `latest`/`earliest`/`first`/`last` rules without their own `order_by`.
  - `count_column` (optional string, `x-kind: "column"`, `x-new: true`): Optional output column name for `count(*)`.
- **Checks:** No duplicate `group_by` columns; `latest` and `earliest` require `order_by` or `default_order_by`; no output column name collision across `group_by`, rule `as`/effective output names, and `count_column` (case-insensitive).
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE {step} AS
  SELECT {group_cols}, {rule_exprs}[, count(*) AS {count_col}]
  FROM {t}
  GROUP BY {group_positions};
  ```

## Calls Made on Hugh's Behalf

Hugh is away during this build. Every call below is reversible and preserves the scope of the issue and existing catalogue conventions:

1. **Long names.** Chosen to match arc's two-word kebab-case `<verb>-<noun>` convention and align with `join-tables`: `join-positional`, `set-operation`, `compare-tables`, `join-range`, `join-fuzzy`, `group-matches`, `merge-tables`, and `pick-survivor`.
2. **Stage assignment.** All eight operations declare `Stage::Model`, matching `join-tables` and `append-rows` (including `group-matches` and `pick-survivor`, which are the linkage-clustering and golden-record steps of the `join` family).
3. **Second table role named `other`.** Every required two-table operation uses `other` as its second table role (`join-positional`, `set-operation`, `compare-tables`, `join-range`, `join-fuzzy`, `merge-tables`), so Brightfield's existing `Condition::AnotherTable` availability contract and `Start::Spine { role: "other" }` work without special cases. `group-matches` uses an optional `nodes` role so it runs on a single pairs table by default.
4. **Non-mutating `merge-tables`.** `merge-tables` copies `table` into the step's own output table inside a transaction and merges `other` into that new table, preserving arc's `writes: &[STEP_TABLE]` invariant and non-destructive preview model.
5. **No `BY NAME` option on `set-operation`.** Probed on DuckDB 2.0.1: `INTERSECT BY NAME` and `EXCEPT BY NAME` are parser errors. `set-operation` offers an explicit `columns` projection instead.
6. **Core-SQL scope for `join-fuzzy` and `merge-tables`.** RapidFuzz (`rapidfuzz` community extension) and DuckLake/PostgreSQL CDC are extension-backed variants outside this core-SQL batch; `join-fuzzy` covers DuckDB's five core similarity/distance functions and `merge-tables` covers all six core-SQL merge modes.
