# Shape-table and correlation catalogue operations implementation plan

**Design spec:** `docs/superpowers/specs/2026-12-12-shape-table-and-correlation-catalogue-design.md`

## Tasks

### Task 1: Update embedded operation words metadata (`src/operations.json`)

- Add entries for `pivot-table`, `unpivot-table`, `transpose-table`, `rollup-rows`, `window-column`, `normalise-table`, `split-table`, and `correlate-columns` to `src/operations.json` using the filtered aliases from the operation catalogue at commit `153fd41`, and update `landscape_commit` to `"153fd41"`.
- Keep `src/operations.json` valid format version 1, sorted and deduplicated, with every title non-empty and every sentence ending in a full stop.
- Note: `words::tests::every_catalogue_operation_has_words_and_every_entry_an_operation` enforces 1-to-1 parity with `CATALOGUE`, so this task is committed together with the catalogue entries or stubbed in lockstep with Tasks 2 and 3. Specifically: Task 1 prepares the words helper / data alongside Task 2 & Task 3 so every commit passes `cargo test`.
- **Actually, to keep every single commit green:** split the work cleanly into 4 commits where every commit compiles and passes all tests:
  - **Task 1:** Add `pivot-table`, `unpivot-table`, `transpose-table`, and `rollup-rows` (entries in `src/record.rs`, `src/record/table_ops.rs`, `src/operations.json`, and unit tests in `src/record/table_ops.rs` + `src/words.rs` + `tests/operation_catalogue.rs` + `tests/mcp_operation_describe.rs`).
    - Verification: `DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --lib record:: && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --lib words:: && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --features mcp --test operation_catalogue --test mcp_operation_describe`
    - Expected: all unit, words, catalogue, and MCP describe tests pass with 17 operations.
  - **Task 2:** Add `window-column`, `normalise-table`, `split-table`, and `correlate-columns` (entries in `src/record.rs`, `src/record/table_ops.rs`, `src/operations.json`, and unit tests in `src/record/table_ops.rs` + `src/words.rs` + `tests/operation_catalogue.rs` + `tests/mcp_operation_describe.rs`).
    - Verification: `DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --lib record:: && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --lib words:: && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --features mcp --test operation_catalogue --test mcp_operation_describe`
    - Expected: all unit, words, catalogue, and MCP describe tests pass with 21 operations.
  - **Task 3:** Add end-to-end integration tests (`tests/table_operations.rs`) verifying CLI + MCP recording, `operation_model` byte parity, `arc operation read` round-trip, DuckDB 2.0 execution and result assertions for all eight operations (including reserved keywords, nulls, mixed types, edge cases, and refusals), and `read_protocol` / `duckdb_lineage` parity (`read_by: duckdb` for every generated model).
    - Verification: `DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --features mcp --test table_operations --test operation_model --test operation_read --test operation_record`
    - Expected: all integration tests pass on DuckDB 2.0.1.
  - **Task 4:** Fold design and rulings into `docs/ARCHITECTURE.md` and `CHANGELOG.md`, delete the temporary spec and plan files, run the full verification gate (`python3 -I scripts/check_wiring.py`, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --features mcp,opendal -- -D warnings`, `cargo test --no-default-features --test public_surface`, `cargo test --workspace --features mcp`, and `python3 scripts/check-mutation-coverage.py --base origin/main`).
    - Verification: full gate commands exit 0 (noting any pre-existing macOS `DYLD_LIBRARY_PATH` `tests/skills.rs` behaviour if observed, and 0 unmeasured/actionable mutation survivors).

## Dependencies

- Task 2 depends on Task 1 (extends `src/record/table_ops.rs`, `CATALOGUE`, and `src/operations.json`).
- Task 3 depends on Task 2 (tests all eight operations end-to-end).
- Task 4 depends on Task 3 (folds docs and runs the full gate before opening the PR).
