# SQL Modelling Catalogue Operations (9 Classes) — Design

## Goal

Add nine DuckDB core-SQL analytical and modelling operations to arcform's operation catalogue (`CATALOGUE`), unblocking their window forms and reaching CLI (`arc operation list|describe|search|record|read`), library (`arcform::spec::operation_model`, `arcform::words`), and MCP (`arc mcp`) surfaces through the single catalogue path.

The nine classes covered:

| Class | Operation (`long_name`) | Title | Shape | Reads |
|---|---|---|---|---|
| `model.similarity` | `find-similar` | Find similar rows | combine | `table`, optional `column`, optional `other` |
| `model.anomaly` | `find-outliers` | Find outliers | same | `table`, optional `column` |
| `model.associate` | `find-itemsets` | Find items that occur together | regrain | `table`, optional `column` |
| `model.evaluate` | `evaluate-model` | Evaluate a model | about | `table`, optional `column` |
| `model.features` | `build-features` | Build features for a model | same | `table`, optional `column` |
| `model.graph` | `walk-graph` | Analyse a network | regrain | `table`, optional `column` |
| `model.stats.regression` | `fit-regression` | Fit a regression | about | `table`, optional `column` |
| `model.supervised.neighbours` | `classify-neighbours` | Classify by nearest neighbours | apply | `table`, optional `column`, required `train` |
| `model.timeseries.transform` | `resample-series` | Resample a time series | regrain | `table`, optional `column` |

## Non-goals

- Extension-backed variants (`vss` HNSW index, `onager`/`duckpgq` graph extensions, `stats_duck` GLM/multi-predictor regression) stay out of this batch; every generated statement runs on DuckDB 2.0.1 core SQL with zero installed extensions.
- No new `x-kind` schema vocabulary or CLI `--arg` types are added; every parameter uses existing JSON Schema types (`string`, `integer`, `number`, `boolean`, `array` of strings or integers) and existing `x-kind` annotations (`column` with `x-of` or `x-new: true`, `expression`, `order`, `partition`).
- SQL recognisers (`recognised`) remain `None` (only `filter-rows` recognises arbitrary typed SQL).

## Architecture and shared invariants

- **Private submodule `src/record/model_ops.rs`:** Follows `src/record/table_ops.rs` so `src/record.rs` stays focused on the recording pipeline while every entry lives in `CATALOGUE`. Registered in `tests/public_surface.rs` (`MODULE_FILES`).
- **Stage:** All nine entries declare `Stage::Model` in `CATALOGUE`, matching `src/words.rs`.
- **Determinism:** Every ranking, tie-break, pair listing, and output ordering uses deterministic sort keys (never bare `mode(...)` with unspecified tie-breaking, never `HashMap` iteration).
- **Column-collision safety:** Whenever an operation keeps upstream columns and appends new output column(s) (`find-outliers`, `build-features`, `fit-regression` in `predict` mode, `classify-neighbours`, `resample-series` in `difference` mode), the model runs in `BEGIN TRANSACTION; ... ALTER TABLE <out> RENAME COLUMN __arc_* TO <col>; COMMIT;` so a clash with an existing column fails the run instead of DuckDB silently suffixing `_1`.
- **Null and edge-case safety:**
  - Vector operations (`find-similar`, `classify-neighbours`) exclude rows with NULL vectors, NULL vector elements (via DuckDB 2.0.1 `lambda` syntax `list_transform(..., lambda __v: __v IS NULL)`), or empty vectors before calling `list_distance`/`list_cosine_*`/`list_inner_product`, and exclude `isnan` scores (such as zero-norm vectors under cosine).
  - Divisions guard zero denominators with `nullif(..., 0)`.
  - Recursive graph walks guard cycles with `NOT list_contains(__arc_path, ...)` and `max_depth`.
  - Time-series intervals are validated on the in-memory DuckDB reader as valid positive `INTERVAL` literals and emitted through `CAST('<escaped>' AS INTERVAL)`.
- **Operation words (`src/operations.json`):** Each operation gets its catalogue title, one-sentence description, and sorted aliases using only permitted named open-source tool sources (`DuckDB`, `Polars`, `Ibis`, `DataFusion`, `dbt`, `SQLMesh`, `OpenRefine`, `VisiData`, `KNIME`, `Apache Hop`, `Apache NiFi`, `subtoken`, `mlpack`, `YDF`, `SQL`) and unnamed aliases for withheld tools.

## Operation specifications

### 1. `find-similar` (`model.similarity`)

- **Reads:** `table` (required), `column` (optional, of `table`), `other` (optional). Refuses `table == other` in `reads_checks` (omit `other` to compare `table` against itself).
- **Arguments:**
  - `id_column` (required, `x-kind: column`, `x-of: ["table"]`): query row identifier.
  - `other_id_column` (optional, `x-kind: column`, `x-of: ["other"]`): candidate row identifier (defaults to `id_column` when `other` is read; refused when `other` is absent).
  - `columns` (required, `string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["table"]`): numeric feature columns, or one list/array column when `vector: true`.
  - `other_columns` (optional, `string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["other"]`): candidate feature/vector columns (defaults to `columns` when `other` is read; must match `columns.len()`; refused when `other` is absent).
  - `vector` (optional, `boolean`, default `false`): when `true`, `columns` must have length 1 and holds a vector column cast to `DOUBLE[]`.
  - `metric` (optional, `enum`: `euclidean` [default], `cosine_distance`, `cosine_similarity`, `inner_product`).
  - `mode` (optional, `enum`: `nearest` [default], `pairwise`).
  - `k` (optional, `integer`, `minimum: 1`, default `5` in `nearest`; refused in `pairwise`).
  - `threshold` (optional, `number`): keeps `score <= threshold` for distance metrics and `score >= threshold` for similarity metrics.
  - `score_column` (optional, `x-kind: column`, `x-new: true`, default `"score"`): refused if it clashes case-insensitively with `query_id`/`match_id`/`rank` (in `nearest`) or `left_id`/`right_id` (in `pairwise`).
- **SQL:** Materialises query and candidate vectors (`AS MATERIALIZED` with `row_number() OVER ()` for self-comparison), filters NULL/empty/NULL-element vectors and `isnan` scores, computes the metric with `list_distance`/`list_cosine_distance`/`list_cosine_similarity`/`list_inner_product`, and either ranks top-`k` per query row (`QUALIFY row_number() OVER (PARTITION BY __arc_qrn ORDER BY __arc_score ASC|DESC, __arc_mid ASC, __arc_crn ASC) <= k`) or emits pairs (`__arc_qrn < __arc_crn` on self-comparison, all pairs across two tables).

### 2. `find-outliers` (`model.anomaly`)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Arguments:**
  - `column` (required, `x-kind: column`, `x-of: ["table"]`): numeric column to test.
  - `method` (optional, `enum`: `iqr` [default], `zscore`, `modified_zscore`).
  - `threshold` (optional, `number`, `exclusiveMinimum: 0`): defaults to `1.5` (`iqr`), `3.0` (`zscore`), `3.5` (`modified_zscore`).
  - `partition_by` (optional, `x-kind: partition`): optional group partition (checked for no literal constants).
  - `action` (optional, `enum`: `flag` [default], `keep_outliers`, `drop_outliers`).
  - `flag_column` (optional, `x-kind: column`, `x-new: true`, default `"is_outlier"`): refused unless `action` is `flag`.
  - `score_column` (optional, `x-kind: column`, `x-new: true`): optional numeric anomaly score; refused unless `action` is `flag`, and refused if equal to `flag_column` case-insensitively.
- **SQL:** Computes group-level (or global) statistics via CTEs/windows (`quantile_cont` 0.25/0.75 for `iqr`, `avg`/`stddev_samp` for `zscore`, `median` + MAD for `modified_zscore`). NULL values in `column` (or zero spread) are never flagged (`false`). In `flag` mode, writes `__arc_outlier` (and optional `__arc_score`) and renames them in a transaction.

### 3. `find-itemsets` (`model.associate`)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Arguments:**
  - `transaction_column` (required, `x-kind: column`, `x-of: ["table"]`).
  - `item_column` (required, `x-kind: column`, `x-of: ["table"]`): must differ from `transaction_column` case-insensitively.
  - `mode` (optional, `enum`: `pairs` [default], `rules`).
  - `min_count` (optional, `integer`, `minimum: 1`, default `1`).
  - `min_support` (optional, `number`, `minimum: 0`, `maximum: 1`).
  - `min_confidence` (optional, `number`, `minimum: 0`, `maximum: 1`): refused unless `mode` is `rules`.
  - `min_lift` (optional, `number`, `minimum: 0`).
  - `normalise` (optional, `boolean`, default `false`): normalises item text with `lower(strip_accents(regexp_replace(trim(CAST(... AS VARCHAR)), '\s+', ' ', 'g')))`.
- **SQL:** Deduplicates `(tx, item)` with NULLs removed, counts distinct baskets and per-item support, self-joins (`a.item < b.item` for `pairs`; `a.item <> b.item` for `rules`), computes `co_occurrences`, `support`, `lift` (and `confidence` in `rules`), applies minimum filters, and orders deterministically.

### 4. `evaluate-model` (`model.evaluate`)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Arguments:**
  - `actual_column` (required, `x-kind: column`, `x-of: ["table"]`).
  - `predicted_column` (required, `x-kind: column`, `x-of: ["table"]`): must differ from `actual_column` case-insensitively.
  - `task` (optional, `enum`: `classification` [default], `confusion_matrix`, `regression`, `roc_curve`).
  - `positive_label` (optional, `string`): non-empty string identifying the positive class; allowed in `classification` and `roc_curve`, refused in `confusion_matrix` and `regression`.
  - `group_by` (optional, `string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["table"]`): allowed in `classification`, `confusion_matrix`, `regression`; refused in `roc_curve` and must be disjoint from `actual_column`/`predicted_column` and output metric column names.
- **SQL:**
  - `classification`: filters rows with both non-null; with `positive_label`, outputs `n, correct, accuracy, tp, fp, tn, fn, precision, recall, f1`; without `positive_label`, outputs `n, correct, accuracy, macro_precision, macro_recall, macro_f1`.
  - `confusion_matrix`: outputs `[group_by...,] actual, predicted, n, share` ordered deterministically.
  - `regression`: outputs `[group_by...,] n, mae, mse, rmse, r2, mape`.
  - `roc_curve`: ranks distinct non-null score cut-offs descending, outputting `cutoff, tp, fp, tpr, fpr, precision, share_flagged, lift, auc` (trapezoid rule AUC).

### 5. `build-features` (`model.features`)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Arguments:**
  - `mode` (optional, `enum`: `scale` [default], `encode`, `lag_roll`, `weight_rows`, `bin`).
  - `columns` (optional, `string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["table"]`): required in `scale` and `lag_roll`; refused in `encode`, `weight_rows`, `bin`.
  - `column` (optional, `x-kind: column`, `x-of: ["table"]`): required in `encode`, `weight_rows`, `bin`; refused in `scale` and `lag_roll`.
  - `scaler` (optional, `enum`: `zscore` [default], `minmax`, `robust`, `log1p`): only in `scale`.
  - `suffix` (optional, `string`): non-empty suffix for `scale` output columns (defaults to `_<scaler>`).
  - `encoding` (optional, `enum`: `one_hot` [default], `frequency`): only in `encode`.
  - `categories` (optional, `string[]`, `minItems: 1`): required when `encode` + `one_hot`; refused otherwise; must be case-insensitively unique.
  - `prefix` (optional, `string`): prefix for `one_hot` columns (defaults to `<column>_`, validated via `validate_prefix`).
  - `into` (optional, `x-kind: column`, `x-new: true`): output column name for `encode` (`frequency`, default `<column>_freq`), `weight_rows` (default `"sample_weight"`), or `bin` (default `<column>_bin`).
  - `partition_by` (optional, `x-kind: partition`): allowed in `scale`, `lag_roll`, `bin`.
  - `order_by` (optional, `x-kind: order`, `x-directions`): required in `lag_roll`; refused elsewhere.
  - `lags` (optional, `integer[]`, `minItems: 1`, each `>= 1`): allowed in `lag_roll`.
  - `windows` (optional, `integer[]`, `minItems: 1`, each `>= 1`): allowed in `lag_roll` (at least one of `lags` or `windows` required in `lag_roll`).
  - `weight_scheme` (optional, `enum`: `balanced` [default], `equal_total`): only in `weight_rows`.
  - `buckets` (optional, `integer`, `minimum: 2`): required in `bin`.
  - `bin_strategy` (optional, `enum`: `quantile` [default], `width`): only in `bin`.
- **SQL:** Preserves every row of `table` and appends the generated feature column(s) through temporary `__arc_feat_<i>` columns renamed inside a transaction.

### 6. `walk-graph` (`model.graph`)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Arguments:**
  - `mode` (optional, `enum`: `reachability` [default], `hierarchy_paths`, `closure`, `rollup`, `degree`).
  - `source_column` / `target_column` (`x-kind: column`, `x-of: ["table"]`): required in `reachability` and `degree`; must differ.
  - `start` (`x-kind: expression`): required in `reachability`; refused elsewhere.
  - `directed` (`boolean`, default `true`): allowed in `reachability` only.
  - `id_column` / `parent_column` (`x-kind: column`, `x-of: ["table"]`): required in `hierarchy_paths`, `closure`, `rollup`; must differ.
  - `label_column` (`x-kind: column`, `x-of: ["table"]`): optional in `hierarchy_paths` (defaults to `id_column`); refused elsewhere.
  - `separator` (`string`, default `" > "`): optional in `hierarchy_paths`; refused elsewhere.
  - `value_column` (`x-kind: column`, `x-of: ["table"]`): required in `rollup` (disjoint from `id_column`/`parent_column`); refused elsewhere.
  - `max_depth` (`integer`, `minimum: 1`, `maximum: 1000`, default `50`): allowed in `reachability`, `hierarchy_paths`, `closure`, `rollup`; refused in `degree`.
- **SQL:** Uses `WITH RECURSIVE` with `NOT list_contains(__arc_path, ...)` cycle guards and `max_depth` limit. Output columns: `reachability` -> `(node, depth, path)`, `hierarchy_paths` -> `(id, depth, path)`, `closure` -> `(ancestor, descendant, distance)`, `rollup` -> `(id, total, descendants)`, `degree` -> `(node, in_degree, out_degree, total_degree)`.

### 7. `fit-regression` (`model.stats.regression`)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Arguments:**
  - `target_column` (required, `x-kind: column`, `x-of: ["table"]`).
  - `predictor_column` (required, `x-kind: column`, `x-of: ["table"]`): must differ from `target_column`.
  - `group_by` (optional, `string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["table"]`): disjoint from `target_column` and `predictor_column` (and summary output column names in `summary` mode).
  - `output` (optional, `enum`: `summary` [default], `predict`).
  - `predicted_column` (optional, `x-kind: column`, `x-new: true`, default `"predicted"`): allowed only in `predict` mode.
  - `residual_column` (optional, `x-kind: column`, `x-new: true`): optional in `predict` mode (refused if equal to `predicted_column` case-insensitively).
- **SQL:** Uses DuckDB core `regr_count`, `regr_slope`, `regr_intercept`, `regr_r2`, `corr`, `regr_avgx`, `regr_avgy`, `regr_syy`, `regr_sxy`. `summary` emits one row (or one per group); `predict` joins the fitted parameters back onto `table` (`IS NOT DISTINCT FROM` for group keys) and renames `__arc_pred` (and optional `__arc_resid`) inside a transaction.

### 8. `classify-neighbours` (`model.supervised.neighbours`)

- **Reads:** `table` (required), `column` (optional, of `table`), `train` (required). Refuses `table == train` in `reads_checks`.
- **Arguments:**
  - `features` (required, `string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["table"]`).
  - `train_features` (optional, `string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["train"]`): defaults to `features`; must match `features.len()`.
  - `label_column` (required, `x-kind: column`, `x-of: ["train"]`).
  - `k` (optional, `integer`, `minimum: 1`, default `5`).
  - `task` (optional, `enum`: `classify` [default], `regress`).
  - `metric` (optional, `enum`: `euclidean` [default], `cosine_distance`).
  - `weights` (optional, `enum`: `uniform` [default], `distance`).
  - `standardise` (optional, `boolean`, default `false`): z-scores features using `train`'s mean and sample standard deviation (guarding zero spread with `1.0`).
  - `prediction_column` (optional, `x-kind: column`, `x-new: true`, default `"predicted"`).
- **SQL:** Numbers query rows (`__arc_rn`), filters valid non-null feature vectors (and non-null training labels), computes pairwise distance to `train`, keeps top-`k` per query row deterministically, aggregates via deterministic tie-broken vote (`classify`) or (weighted) mean (`regress`), left-joins back onto `table`, and renames `__arc_pred` inside a transaction.

### 9. `resample-series` (`model.timeseries.transform`)

- **Reads:** `table` (required), `column` (optional, of `table`).
- **Arguments:**
  - `time_column` (required, `x-kind: column`, `x-of: ["table"]`).
  - `value_column` (required, `x-kind: column`, `x-of: ["table"]`): must differ from `time_column`.
  - `mode` (optional, `enum`: `bucket` [default], `fill_gaps`, `difference`, `decompose`, `autocorrelation`).
  - `interval` (`string`): required in `bucket` and `fill_gaps`, refused elsewhere; validated via DuckDB in-memory reader as a positive `INTERVAL`.
  - `aggregate` (`enum`: `sum` [default], `avg`, `min`, `max`, `count`, `first`, `last`): only in `bucket`.
  - `fill` (`enum`: `none`, `null`, `zero`, `ffill`, `bfill`, `linear`): allowed in `bucket` (default `none`) and `fill_gaps` (default `null`; `none` refused in `fill_gaps`).
  - `inserted_column` (`x-kind: column`, `x-new: true`): optional boolean flag in `fill_gaps` marking inserted spine rows.
  - `transform` (`enum`: `diff` [default], `pct_change`, `cumsum`, `rolling_avg`): only in `difference`.
  - `lag` (`integer`, `minimum: 1`, default `1`): only in `difference` with `diff` or `pct_change`.
  - `window` (`integer`, `minimum: 2`, default `3`): only in `difference` with `rolling_avg`.
  - `into` (`x-kind: column`, `x-new: true`, default `"transformed"`): only in `difference`.
  - `period` (`integer`, `minimum: 2`): required in `decompose`; refused elsewhere.
  - `max_lag` (`integer`, `minimum: 1`, default `10`): only in `autocorrelation`.
  - `group_by` (`string[]`, `minItems: 1`, `x-kind: column`, `x-of: ["table"]`): allowed across all modes; disjoint from `time_column`, `value_column`, and mode output columns.
- **SQL:** Pure DuckDB core SQL using `time_bucket`, `generate_series`, `ASOF LEFT JOIN` (for `linear` interpolation), `last_value`/`first_value` with `IGNORE NULLS` (for `ffill`/`bfill`), classical additive seasonal decomposition (handling both odd and even periods), and lag `0..=max_lag` sample autocorrelation.

## Calls made on Hugh's behalf

All calls below are reversible and leave the deliverable aligned with the issue, repo conventions, and sibling catalogue batches:

1. **Operation `long_name`s:** Chosen as concise two-word verb-first kebab names (`find-similar`, `find-outliers`, `find-itemsets`, `evaluate-model`, `build-features`, `walk-graph`, `fit-regression`, `classify-neighbours`, `resample-series`), matching the existing catalogue style and landscape titles.
2. **Module split (`src/record/model_ops.rs`):** Kept in a private submodule of `src/record` (mirroring `src/record/table_ops.rs`), rather than growing `src/record.rs` past 16,000 lines.
3. **Optional `other` on `find-similar`:** Allows both cross-table top-k search (two tables) and single-table pairwise/nearest comparison (one table) under one operation while keeping `other` as a standard spine-pick role for window forms.
4. **Deterministic tie-breaking in `classify-neighbours`:** Uses explicit `ORDER BY count(*) DESC, sum(dist) ASC, label ASC` instead of bare `mode(label)` so results are byte-identical across runs.
5. **Mode breadth per class:** Each compound class covers the core-SQL variants proven in the operation catalogue (such as `pairs`/`rules` for `find-itemsets`, `classification`/`confusion_matrix`/`regression`/`roc_curve` for `evaluate-model`, `reachability`/`hierarchy_paths`/`closure`/`rollup`/`degree` for `walk-graph`, `bucket`/`fill_gaps`/`difference`/`decompose`/`autocorrelation` for `resample-series`) through flat string-enum modes without introducing new schema types.
