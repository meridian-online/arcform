# Shape-table and correlation catalogue operations design

## Goal

Add eight DuckDB SQL catalogue operations in one family batch to `arcform`'s operation catalogue, matching the catalogue contract, parser-gated argument validation, metadata (`stage`, `title`, `sentence`, `aliases`), model rendering, and DuckDB execution test coverage of the existing thirteen operations:

- `pivot-table` (`shape.table.pivot`)
- `unpivot-table` (`shape.table.unpivot`)
- `transpose-table` (`shape.table.transpose`)
- `rollup-rows` (`shape.table.rollup`)
- `window-column` (`shape.table.window`)
- `normalise-table` (`shape.table.normalise`)
- `split-table` (`shape.table.split`)
- `correlate-columns` (`shape.inspect.correlation`)

All eight operations belong to `Stage::Shape`, read one required table (`table`) and one optional column of that table (`column`, `of: Some("table")`), and write one table (`STEP_TABLE`) named for the step. Each is reachable through `arc operation list|describe|search|record|read`, `arcform::spec::operation_model`, `arcform::words`, and `arc mcp`'s operation tools without any CLI or MCP handler edits.

## Non-goals

- File-writing sink operations (`COPY ... TO ... PARTITION_BY` writing files rather than a table). Sink operations belong to a separate design that extends `writes` beyond `STEP_TABLE`.
- SQL statement recognition (`recognised: Some(...)`) for the new operations. As with the prior eleven operations added after `filter-rows`, `recognised` stays `None`.
- Changing `arcform`'s frozen public Rust surface (`arcform::spec` and `arcform::words`).

## Module layout

`src/record.rs` already exceeds 8,300 lines. The parameter schemas, SQL generators, argument checks, and unit tests for the eight new operations live in a private submodule `src/record/table_ops.rs` (`mod table_ops;` declared in `src/record.rs`). `CATALOGUE` in `src/record.rs` appends the eight `Operation` entries in batch order, and `src/operations.json` carries their corresponding word entries (`long_name`, `title`, `sentence`, `aliases`) extracted from the operation catalogue's filtered aliases.

## Operation contracts

Every column name parameter carries `"x-kind": "column"` and exactly one of `"x-of": ["table"]` or `"x-new": true`, and reaches SQL solely through `column_ident`. Every SQL fragment parameter uses an existing `x-kind` (`condition`, `order`, `expression`, `select-list`, `partition`, `type`) so downstream form builders read every parameter shape without new schema kinds. No boolean parameters are used; binary choices use `enum` strings with explicit `default` values so `--arg key=val` on the command line, JSON over MCP, and choice pickers all agree.

### 1. `pivot-table`

- **Title:** Pivot a table
- **Sentence:** Turn distinct values of one or more columns into new columns, aggregating a measure for each cell.
- **Summary:** Reshapes a table from long to wide by turning values of key columns into new columns with DuckDB `PIVOT`.
- **Parameters:**
  - `on` (required): `array` of `string` (`x-kind: "column"`, `x-of: ["table"]`, `minItems: 1`). Columns whose distinct values become output columns. Duplicate names (case-insensitive) are refused.
  - `values` (required): `string` (`x-kind: "select-list"`). Aggregate expression(s) for each pivoted cell (e.g. `sum(amount)`, `sum(amount) AS total, count(*) AS n`).
  - `group_by` (optional): `array` of `string` (`x-kind: "column"`, `x-of: ["table"]`, `minItems: 1`). Row-grouping columns; omitted lets DuckDB group by all columns not in `on` or `values`. Duplicate names or overlap with `on` (case-insensitive) are refused.
- **Checks:** No duplicate column names in `on` or `group_by`; no column named in both `on` and `group_by`; `PIVOT __arc_t ON __arc_c USING <values>` counts as exactly one statement in DuckDB.
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE "<name>" AS
  PIVOT <from>
  ON <on_cols>
  USING <values>
  [GROUP BY <group_cols>];
  ```

### 2. `unpivot-table`

- **Title:** Unpivot a table
- **Sentence:** Melt chosen columns into rows with a name column and a value column.
- **Summary:** Reshapes a table from wide to long by turning chosen columns into name and value rows with DuckDB `UNPIVOT`.
- **Parameters:**
  - `columns` (required): `array` of `string` (`x-kind: "column"`, `x-of: ["table"]`, `minItems: 1`). Columns to melt into rows. Duplicate names (case-insensitive) are refused.
  - `name_column` (optional): `string` (`x-kind: "column"`, `x-new: true`), default `"name"`. Output column holding original column names.
  - `value_column` (optional): `string` (`x-kind: "column"`, `x-new: true`), default `"value"`. Output column holding unpivoted values.
  - `nulls` (optional): `string`, `enum: ["exclude", "include"]`, default `"exclude"`. Whether to drop or keep rows whose unpivoted value is null.
- **Checks:** No duplicate names in `columns` (case-insensitive); effective `name_column` and `value_column` must differ (case-insensitive).
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE "<name>" AS
  SELECT *
  FROM <from>
  UNPIVOT <EXCLUDE|INCLUDE> NULLS (<value_col> FOR <name_col> IN (<cols>));
  ```

### 3. `transpose-table`

- **Title:** Transpose a table
- **Sentence:** Swap a table's rows and columns so each row becomes a column and each column becomes a row.
- **Summary:** Swaps rows and columns of a table by unpivoting selected columns and pivoting them across row headers.
- **Parameters:**
  - `header_column` (optional): `string` (`x-kind: "column"`, `x-of: ["table"]`). Column whose values (cast to `VARCHAR`) name the transposed columns; when omitted, rows are named `row_1`, `row_2`, and so on.
  - `columns` (optional): `array` of `string` (`x-kind: "column"`, `x-of: ["table"]`, `minItems: 1`). Columns to become rows in the output; when omitted, all columns other than `header_column` are transposed.
  - `name_column` (optional): `string` (`x-kind: "column"`, `x-new: true`), default `"column"`. Output column holding the original column names.
  - `value_type` (optional): `string` (`x-kind: "type"`). DuckDB type to cast transposed columns to (such as `VARCHAR` when transposing mixed-type columns); when omitted, DuckDB keeps the columns' native common type.
- **Checks:** No duplicate names in `columns` (case-insensitive); `header_column` must not appear in `columns` (case-insensitive).
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE "<name>" AS
  WITH __arc_src AS (
    SELECT <header_expr> AS __arc_header, <selected_cols_expr>
    FROM <from>
  ),
  __arc_unpivoted AS (
    SELECT __arc_header, <name_col>, __arc_val
    FROM __arc_src
    UNPIVOT INCLUDE NULLS (__arc_val FOR <name_col> IN (<unpivot_in>))
  )
  PIVOT __arc_unpivoted ON __arc_header USING first(__arc_val) GROUP BY <name_col> ORDER BY <name_col>;
  ```
  Where `<header_expr>` is `coalesce(CAST(<header_col> AS VARCHAR), 'NULL')` when `header_column` is given, or `'row_' || CAST(row_number() OVER () AS VARCHAR)` otherwise. When `value_type` is provided, each selected column (or `COLUMNS(* EXCLUDE (<header_col>))` / `COLUMNS(*)`) is cast to `<value_type>`.

### 4. `rollup-rows`

- **Title:** Add subtotals
- **Sentence:** Summarise rows with hierarchical subtotals, all grouping combinations, or custom grouping sets.
- **Summary:** Summarises a table with subtotals and grand totals using SQL `GROUP BY ROLLUP`, `CUBE`, or `GROUPING SETS`.
- **Parameters:**
  - `aggregates` (required): `string` (`x-kind: "select-list"`). Aggregate expressions for each output row (e.g. `sum(amount) AS total, count(*) AS n`).
  - `group_by` (required): `array` of `string` (`x-kind: "column"`, `x-of: ["table"]`, `minItems: 1`). Grouping columns shown in the output. Duplicate names (case-insensitive) are refused.
  - `mode` (optional): `string`, `enum: ["rollup", "cube", "grouping_sets"]`, default `"rollup"`. Grouping modifier: hierarchical `ROLLUP`, full `CUBE`, or explicit `GROUPING SETS`.
  - `sets` (optional): `string`. Required when `mode` is `grouping_sets` and refused otherwise: the parenthesised grouping sets inside `GROUPING SETS (...)`, such as `(region), (product), ()`.
  - `grouping_column` (optional): `string` (`x-kind: "column"`, `x-new: true`). When given, appends `grouping(<group_cols>) AS <grouping_column>` to distinguish subtotal rows from null keys.
- **Checks:** No duplicates in `group_by` (case-insensitive); `grouping_column` must not duplicate any `group_by` column (case-insensitive); `sets` required iff `mode == "grouping_sets"`; when `sets` is given, it is refused if it contains `__arc_probe` or ends a statement, and probed via `SELECT 1 GROUP BY GROUPING SETS (<sets>\n)` verifying a single `SELECT_NODE` with empty `from_table`, no `where_clause`/`having`/`qualify`/`sample`/`modifiers`/`cte_map`, non-empty `group_sets`, and no literal constants in `group_expressions`.
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE "<name>" AS
  SELECT <group_cols>, <aggregates>[, grouping(<group_cols>) AS <grouping_col>]
  FROM <from>
  GROUP BY <ROLLUP (<group_cols>) | CUBE (<group_cols>) | GROUPING SETS (<sets>\n)>;
  ```

### 5. `window-column`

- **Title:** Calculate across rows
- **Sentence:** Add a new column computed across related rows, such as a running total, lag, lead, rank, or moving average.
- **Summary:** Adds one column computed over a SQL window (`OVER (...)`), keeping every other column and every row.
- **Parameters:**
  - `column` (required): `string` (`x-kind: "column"`, `x-new: true`). Name of the new column.
  - `expression` (required): `string` (`x-kind: "expression"`). Window or aggregate function call without `OVER (...)`, such as `sum(amount)`, `lag(amount)`, or `row_number()`.
  - `partition_by` (optional): `string` (`x-kind: "partition"`). `PARTITION BY` expressions; no aliases and no literal constants.
  - `order_by` (optional): `string` (`x-kind: "order"`, `x-directions`). `ORDER BY` clause inside `OVER (...)`; no literal constants.
  - `frame` (optional): `string`. Window frame clause, such as `ROWS BETWEEN 2 PRECEDING AND CURRENT ROW`.
- **Checks:** Any SQL fragment containing `__arc_probe` (case-insensitive) is refused; `order_by` and `frame` pass `ends_no_statement`; `SELECT <expression> OVER (<window_spec>\n) AS __arc_probe` must parse as a bare select of one item with `alias == "__arc_probe"` and `class == "WINDOW"`, with no literal constants in `partitions` or `orders`.
- **SQL:** Uses the same transaction + `__arc_derived` rename pattern as `derive-column` so a name clash fails the run instead of suffixing `_1`:
  ```sql
  BEGIN TRANSACTION;
  CREATE OR REPLACE TABLE "<name>" AS
  SELECT *, <expression> OVER (<window_spec>) AS __arc_derived
  FROM <from>;
  ALTER TABLE "<name>" RENAME COLUMN __arc_derived TO <column>;
  COMMIT;
  ```

### 6. `normalise-table`

- **Title:** Gather rows into columns
- **Sentence:** Flatten each group's values from a column into numbered columns on a single row.
- **Summary:** Groups rows by key columns and gathers a column's values into numbered positional columns using DuckDB `list()` indexing.
- **Parameters:**
  - `group_by` (required): `array` of `string` (`x-kind: "column"`, `x-of: ["table"]`, `minItems: 1`). Columns identifying each output row. Duplicate names (case-insensitive) are refused.
  - `value` (required): `string` (`x-kind: "column"`, `x-of: ["table"]`). Column whose values are gathered into numbered columns.
  - `count` (required): `integer` (`minimum: 1`, `maximum: 1000`). Number of positional columns (`1..=count`) to create.
  - `order_by` (optional): `string` (`x-kind: "order"`, `x-directions`). Order of rows within each group before gathering; no literal constants.
  - `prefix` (optional): `string`. Prefix for the generated numbered columns; defaults to `<value>_` (producing `<prefix>1`, `<prefix>2`, ...). Empty or control-character prefixes are refused.
- **Checks:** No duplicates in `group_by` (case-insensitive); `prefix` (when given) is non-empty and has no control characters; none of the generated column names `<prefix>1..=count` collides with any `group_by` column (case-insensitive); when `order_by` is given, it is refused if it holds `__arc_probe` or ends a statement, and probed via `SELECT list(1 ORDER BY <order_by>\n) AS __arc_probe` verifying a bare select of one `FUNCTION` item named `list` with alias `__arc_probe`, 1 argument, null filter, non-empty `order_bys.orders`, and no literal constants.
- **SQL:**
  ```sql
  CREATE OR REPLACE TABLE "<name>" AS
  WITH __arc_grouped AS (
    SELECT <group_cols>, list(<value_col>[ ORDER BY <order_by>\n]) AS __arc_items
    FROM <from>
    GROUP BY <group_cols>
  )
  SELECT <group_cols>, __arc_items[1] AS <col_1>, ..., __arc_items[N] AS <col_N>
  FROM __arc_grouped;
  ```

### 7. `split-table`

- **Title:** Split a table
- **Sentence:** Divide a table into branches or chunks by a key, a row count, a number of parts, or a condition.
- **Summary:** Splits a table by key, fixed chunk size, equal or hash-partitioned parts, or a SQL condition, either tagging every row or extracting one branch.
- **Parameters:**
  - `mode` (optional): `string`, `enum: ["by_key", "by_size", "by_parts", "by_condition"]`, default `"by_key"`. How rows are divided.
  - `column` (optional): `string` (`x-kind: "column"`, `x-of: ["table"]`). Required for `by_key`; optional for `by_parts` (hash-partitions on `column` when given, keeping identical keys together); refused for `by_size` and `by_condition`.
  - `value` (optional): `string` (`x-kind: "expression"`). Only for `by_key` (mutually exclusive with `part` and `split_column`): extracts rows matching `<column> IS NOT DISTINCT FROM (<value>)`.
  - `size` (optional): `integer` (`minimum: 1`, `maximum: i64::MAX`). Required for `by_size` and refused otherwise: rows per chunk.
  - `parts` (optional): `integer` (`minimum: 2`, `maximum: i64::MAX`). Required for `by_parts` and refused otherwise: number of parts.
  - `part` (optional): `integer` (`minimum: 1`, `maximum: i64::MAX`). Optional for `by_key` (mutually exclusive with `value`), `by_size`, and `by_parts` (must be `<= parts`); refused for `by_condition`. Extracts only the 1-based part/chunk instead of tagging every row.
  - `condition` (optional): `string` (`x-kind: "condition"`). Required for `by_condition` and refused otherwise.
  - `branch` (optional): `string`, `enum: ["all", "matching", "remainder"]`, default `"all"`. Only for `by_condition` (refused otherwise): `"all"` tags every row with a boolean column, `"matching"` keeps matching rows, `"remainder"` keeps non-matching rows (including nulls).
  - `order_by` (optional): `string` (`x-kind: "order"`, `x-directions`). Optional for `by_size` and for `by_parts` without `column`; refused otherwise. No literal constants.
  - `split_column` (optional): `string` (`x-kind: "column"`, `x-new: true`), default `"split"`. Tag column name when keeping all rows; refused when extracting a single branch/part (`value`, `part`, or `branch` in `["matching", "remainder"]`).
- **Checks:** Mode-specific parameter rules above; `part <= parts` for `by_parts`; when `order_by` is given, probed in `SELECT row_number() OVER (ORDER BY <order_by>\n) AS __arc_probe` (no sentinel, no `;`, bare single `WINDOW`, no literal constants); when `condition` is given, verified via `ends_no_statement` and probed in `SELECT 1 WHERE (<condition>\n)` and `SELECT 1 WHERE <condition>` as a bare select with a non-null `where_clause` so parentheses cannot be broken out of.
- **SQL:** Single `CREATE OR REPLACE TABLE "<name>" AS SELECT ...` when extracting a branch/part, or the safe `BEGIN TRANSACTION; ... AS __arc_derived ...; ALTER TABLE ... RENAME COLUMN __arc_derived TO <split_col>; COMMIT;` transaction when adding the tag column.

### 8. `correlate-columns`

- **Title:** Measure correlation
- **Sentence:** Compute pairwise correlations, covariances, or a cross-tabulation across chosen columns.
- **Summary:** Computes pairwise Pearson or Spearman correlation, sample or population covariance, or a two-column contingency table, as pairs or a matrix.
- **Parameters:**
  - `columns` (required): `array` of `string` (`x-kind: "column"`, `x-of: ["table"]`, `minItems: 2`). Columns to compare. Duplicate names (case-insensitive) are refused.
  - `method` (optional): `string`, `enum: ["pearson", "spearman", "covariance_sample", "covariance_population", "crosstab"]`, default `"pearson"`. Association measure.
  - `shape` (optional): `string`, `enum: ["pairs", "matrix"]`, default `"pairs"`. Long pair table (`column_a`, `column_b`, `value`, `n`; or `<row_col>`, `<col_col>`, `n` for `crosstab`) or wide pivoted matrix.
- **Checks:** No duplicate names in `columns` (case-insensitive); when `method` is `crosstab`, `columns` must contain exactly two columns.
- **SQL:**
  - Numeric methods (`pearson`, `spearman`, `covariance_sample`, `covariance_population`): unpivots selected columns via `LATERAL (VALUES ...)` with `CAST(<col> AS DOUBLE)` and `row_number() OVER ()`, self-joins on `__arc_row_id`, aggregates with `corr`, mid-rank `corr` (for `spearman`), `covar_samp`, or `covar_pop`, and for `matrix` pivots `column_b` across `column_a`.
  - `crosstab`: builds the full Cartesian grid of distinct values for the two columns, left-joins the source with a `1 AS __arc_hit` marker so null values count accurately without false matches, and for `matrix` pivots the second column (nulls labelled `'NULL'`).

## Calls made on Hugh's behalf

All calls below are reversible and stay within the issue's contract and existing repository conventions:

1. **Long names follow `<verb>-<noun>` and keep working vocabulary:** `pivot-table`, `unpivot-table`, `transpose-table`, `rollup-rows`, `window-column`, `normalise-table`, `split-table`, and `correlate-columns`. Titles match the catalogue's plain-English titles (`Pivot a table`, `Unpivot a table`, `Transpose a table`, `Add subtotals`, `Calculate across rows`, `Gather rows into columns`, `Split a table`, `Measure correlation`).
2. **Embedded `src/operations.json` carries aliases from the operation catalogue's filtered class exports** (commit `153fd41`, already filtered for withheld tool names and URLs), updated to `landscape_commit: "153fd41"`. Adding the eight entries back into the private catalogue's `vocabulary.yaml` `operations:` list is left as a follow-up in that repo so this PR stays scoped to `arcform`.
3. **All eight operations write one `STEP_TABLE` (`writes: &[STEP_TABLE]`).** `split-table` therefore implements SQL table splitting (tagging rows with split/chunk/part labels or extracting a single branch/part as a table step) rather than `COPY ... PARTITION_BY` file sinks, which await the file-sink design.
4. **No boolean parameters in operation schemas:** choices such as `unpivot-table`'s `nulls` (`exclude` / `include`) use `enum` strings with explicit `default` values so `typed_arguments` on the CLI and Brightfield's existing `ValueShape` enum handle all eight operations with zero breaking changes.
5. **Private submodule `src/record/table_ops.rs`:** keeps `src/record.rs` maintainable without altering the crate's public surface (`tests/public_surface.rs`).
6. **`transpose-table` keeps native column types by default and offers optional `value_type`:** numeric tables transpose as numbers (matching the catalogue proof), while mixed-type tables can specify `value_type: "VARCHAR"` (or any DuckDB type) to cast cleanly.
7. **`correlate-columns` supports Pearson, Spearman (mid-rank), sample/population covariance, and 2-column crosstab in both `pairs` and `matrix` shapes:** covers the four core variants of `shape.inspect.correlation` within one crisp schema.
8. **`window-column` and `split-table` (when tagging rows) reuse `derive-column`'s transaction + `__arc_derived` rename pattern:** prevents DuckDB from silently suffixing `_1` on column name clashes and leaves no partial table on failure.
