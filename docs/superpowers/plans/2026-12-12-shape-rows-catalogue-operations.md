# Shape-rows catalogue operations implementation plan

**Design spec:** `docs/superpowers/specs/2026-12-12-shape-rows-catalogue-operations-design.md`

**Environment note:** Local builds and tests link DuckDB v2.0.1 via:
`DUCKDB_LIB_DIR=/Users/hugh/arc-builds/libduckdb-v2.0.1 DYLD_LIBRARY_PATH=/Users/hugh/arc-builds/libduckdb-v2.0.1 PATH="/Users/hugh/arc-builds/libduckdb-v2.0.1:$PATH"`

## Task list and dependencies

- **Task 1:** Extend `typed_arguments` (`number`, `boolean`) and `limit-rows` (`offset` / skip-only) — no dependencies.
- **Task 2:** Add `sample-rows` (`USING SAMPLE ... REPEATABLE`, stratified sampling, train/test split) — depends on Task 1 (`typed_arguments` number support).
- **Task 3:** Add `number-rows` (`row_number`, `rank`, `dense_rank`, `ntile`, `percent_rank`, `cume_dist`) — depends on Task 1.
- **Task 4:** Add `fill-rows` (`down`, `up`, `blank_down`), `expand-rows` (list, split, range, `keep_empty`), and `patch-rows` (patch table joined on keys + optional `action_column`) — depends on Task 1 (`typed_arguments` boolean support).
- **Task 5:** Update `src/operations.json`, `tests/operation_catalogue.rs`, `tests/operation_model.rs`, `tests/operation_record.rs`, and `tests/mcp_operation_describe.rs` with full CLI/MCP/model parity and end-to-end DuckDB execution tests — depends on Tasks 1–4.
- **Task 6:** Fold spec and rulings into `docs/ARCHITECTURE.md` and `CHANGELOG.md`, delete spec and plan, run wiring check and full gate — depends on Task 5.

## Task 1: Extend `typed_arguments` and `limit-rows`

1. In `src/record.rs`:
   - Extend `typed_arguments` to coerce `property["type"] == "number"` (finite decimal/whole numbers, no surrounding whitespace) and `property["type"] == "boolean"` (`"true"` / `"false"`).
   - Add `exclusiveMinimum` / `exclusiveMaximum` handling to `Operation::admit` (if present on a property).
   - Update `limit_rows_parameters` to add optional `offset` (`integer`, `minimum: 0`, `maximum: i64::MAX`), remove `required: ["count"]`, and document `count`, `offset`, and skip-only usage.
   - Update `limit_rows_sql` to emit `LIMIT <count>`, `LIMIT <count> OFFSET <offset>`, or `OFFSET <offset>` (keeping `count`-only byte-for-byte identical).
   - Update `limit_rows_checks` to require at least one of `count` or `offset` and retain the `order_by` probe.
   - Update `LIMIT_ROWS` summary to mention skipping rows.
   - Update unit tests in `src/record.rs` for `typed_arguments` (`number`, `boolean`) and `limit-rows` (`offset`, skip-only, neither refused, `order_by` probe with `offset`).
   - Update `tests/operation_record.rs` where the missing-`count` refusal wording is asserted, and add end-to-end DuckDB tests for `limit-rows` with `offset` and skip-only.
2. **Verification:**
   - `cargo test --lib record::tests` — passes with new `typed_arguments` and `limit-rows` tests.
   - `cargo test --test operation_record record_limit` — passes on DuckDB 2.0.1.

## Task 2: Add `sample-rows`

1. In `src/record.rs`:
   - Add `SAMPLE_ROWS` constant and `CATALOGUE` entry (`Stage::Shape`, reads `table` + optional `column` of `table`, writes `STEP_TABLE`).
   - Implement `sample_rows_parameters`, `sample_rows_sql`, and `sample_rows_checks` covering:
     - `count` / `percent` with `method` (`reservoir`, `bernoulli`, `system`) and optional `seed` (`USING SAMPLE ... REPEATABLE`).
     - `stratify_by` (`x-kind: "partition"`, probed in window, constants refused).
     - `split_column` (`x-kind: "column"`, `x-new: true`) with `percent` and optional `validation_percent`, transaction + `ALTER TABLE ... RENAME COLUMN __arc_split TO <split_column>`.
   - Add `sample-rows` entry to `src/operations.json` (and update `limit-rows` aliases in `src/operations.json` once or in Task 5; add stub/real entry now so `words::tests` stays green at every commit!).
   - Add unit tests in `src/record.rs` covering schema, SQL generation, all refusal cases (both `count` and `percent`, neither, `bernoulli` + `count`, `method` + `stratify_by`, `split_column` + `count`, `percent + validation_percent > 100`, constant in `stratify_by`, injection in `stratify_by`).
2. **Verification:**
   - `cargo test --lib record::tests` and `cargo test --lib words::tests` — all pass.

## Task 3: Add `number-rows`

1. In `src/record.rs`:
   - Add `NUMBER_ROWS` constant and `CATALOGUE` entry (`Stage::Shape`, reads `table` + optional `column` of `table`, writes `STEP_TABLE`).
   - Implement `number_rows_parameters`, `number_rows_sql`, and `number_rows_checks` covering `column` (`x-new: true`), `kind` (`row_number`, `rank`, `dense_rank`, `ntile`, `percent_rank`, `cume_dist`), `order_by`, `partition_by`, `buckets`, `start`.
   - Extract/share window-probing helper with `dedupe_rows_checks` so `partition_by` and `order_by` are probed in the exact window expression with constants and frame escapes refused.
   - Add `number-rows` entry to `src/operations.json`.
   - Update `every_column_argument_says_whether_it_names_a_column_of_a_read_or_a_new_one` count in `src/record.rs`.
   - Add unit tests in `src/record.rs` covering schema, SQL for all 6 kinds, `start` offsets (including 0 and negative), `buckets` checks, missing `order_by` for ranking kinds, window probe refusals.
2. **Verification:**
   - `cargo test --lib record::tests` and `cargo test --lib words::tests` — all pass.

## Task 4: Add `fill-rows`, `expand-rows`, and `patch-rows`

1. In `src/record.rs`:
   - Add `FILL_ROWS`, `EXPAND_ROWS`, `PATCH_ROWS` constants and `CATALOGUE` entries (`Stage::Shape`).
   - `fill-rows`: `columns` (`x-of: ["table"]`), `direction` (`down`, `up`, `blank_down`), optional `order_by`, optional `partition_by`; checks duplicate columns and probes window frame & constants; writes `SELECT * REPLACE (...)`.
   - `expand-rows`: column mode (`column`, optional `separator`, optional `into`) and range mode (`range_start`, `range_stop`, optional `range_step`, required `into`), both with optional `keep_empty`; checks mutual exclusivity, NUL in `separator`, and probes `generate_series` expression; writes `SELECT * REPLACE` (in-place) or transaction + `__arc_expanded` rename (with `into`).
   - `patch-rows`: reads `table`, optional `column` of `table`, required `patch` table (`reads_checks` refuses self-patch); parameters `keys` (`x-of: ["table", "patch"]`), optional `columns` (`x-of: ["table", "patch"]`), optional `action_column` (`x-of: ["patch"]`); checks disjointness, deduplication, and at least one of `columns` or `action_column`; writes `LEFT JOIN ... USING` with `REPLACE` and optional `action_column` delete/replace/insert handling.
   - Add `fill-rows`, `expand-rows`, and `patch-rows` entries to `src/operations.json` (and update `limit-rows` aliases/sentence in `src/operations.json`).
   - Update `every_column_argument_says_whether_it_names_a_column_of_a_read_or_a_new_one` count in `src/record.rs`.
   - Add comprehensive unit tests for all three in `src/record.rs`.
2. **Verification:**
   - `cargo test --lib record::tests` and `cargo test --lib words::tests` — all pass.

## Task 5: Integration tests across CLI, `operation_model`, `arc mcp`, and DuckDB 2.0.1

1. Update `tests/operation_catalogue.rs`: list and describe all 18 operations (the 13 existing + 5 new), verify `stage`, `reads`, `writes`, `parameters`, `title`, `sentence`, `aliases`.
2. Update `tests/operation_model.rs`: add parity cases for `limit-rows` with `offset`, `sample-rows`, `number-rows`, `fill-rows`, `expand-rows`, and `patch-rows` (confirming `operation_model` matches `arc operation record` byte for byte).
3. Update `tests/operation_record.rs`: add end-to-end `arc operation record` + `arc run` (on real DuckDB 2.0.1) + `arc operation read` + `arc mcp` `operation_record` tests for every new operation and mode, including reserved column/table names, column name clashes failing cleanly, and refusal tests leaving the directory untouched.
4. Update `tests/mcp_operation_describe.rs` if any operation list or assertion needs updating.
5. **Verification:**
   - `cargo test --features mcp --test operation_catalogue --test operation_model --test operation_record --test mcp_operation_describe --test public_surface` — all pass.

## Task 6: Fold docs, clean up spec/plan, and run full gate

1. Update `docs/ARCHITECTURE.md` (catalogue list, new operations, `typed_arguments` number/boolean coercion, `limit-rows` offset/skip, reserved temp column names, `operations.json` count).
2. Update `CHANGELOG.md` with entries for `limit-rows` offset/skip and the five new operations.
3. Delete `docs/superpowers/specs/2026-12-12-shape-rows-catalogue-operations-design.md` and `docs/superpowers/plans/2026-12-12-shape-rows-catalogue-operations.md`.
4. Run full verification gate:
   - `python3 -I scripts/check_wiring.py` (1 s)
   - `cargo fmt --all --check` (1 s)
   - `cargo clippy --workspace --all-targets --features mcp,opendal -- -D warnings` (~15 s)
   - `cargo test --workspace --features mcp --no-fail-fast` (~60 s)
   - `cargo test --no-default-features --test public_surface` (~10 s)
   - `roborev review --branch --wait`
