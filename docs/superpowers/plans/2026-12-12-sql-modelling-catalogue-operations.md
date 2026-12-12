# SQL Modelling Catalogue Operations (9 Classes) — Implementation Plan

**Spec:** `docs/superpowers/specs/2026-12-12-sql-modelling-catalogue-operations-design.md`

## Task list and dependencies

| Task | Scope | Depends on | Verification command & expected result |
|---|---|---|---|
| 1 | Scaffold `src/record/model_ops.rs`, wire shared helpers + Batch A (`find-similar`, `find-outliers`, `find-itemsets`), update `CATALOGUE`, `src/operations.json`, `src/words.rs`, `tests/public_surface.rs`, catalogue/MCP/`operation_model` tests, and create `tests/model_operations.rs` with end-to-end DuckDB + lineage tests for Batch A | — | `DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --lib record:: words:: && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --features mcp --test operation_catalogue --test mcp_operation_describe --test operation_model --test public_surface --test model_operations` — all pass, 0 failed |
| 2 | Add Batch B (`evaluate-model`, `build-features`, `walk-graph`) to `src/record/model_ops.rs`, wire into `CATALOGUE`, `src/operations.json`, `src/words.rs`, catalogue/MCP/`operation_model` tests, and extend `tests/model_operations.rs` with end-to-end DuckDB + lineage tests for Batch B | Task 1 | Same focused test command — all pass, 0 failed |
| 3 | Add Batch C (`fit-regression`, `classify-neighbours`, `resample-series`) to `src/record/model_ops.rs`, wire into `CATALOGUE`, `src/operations.json`, `src/words.rs`, catalogue/MCP/`operation_model` tests, and extend `tests/model_operations.rs` with end-to-end DuckDB + lineage tests for Batch C | Task 2 | Same focused test command — all pass, 0 failed |
| 4 | Fold design and rationale into `docs/ARCHITECTURE.md` and `CHANGELOG.md`, remove temporary spec and plan files, and run the full local CI gate | Task 3 | `cargo fmt --all --check && python3 -I scripts/check_wiring.py && python3 -I scripts/check_wiring_selftest.py && python3 -I scripts/check_duckdb_version.py && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo clippy --workspace --all-targets -- -D warnings && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo clippy --workspace --all-targets --features mcp,opendal -- -D warnings && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --workspace && DUCKDB_LIB_DIR=/opt/homebrew/lib DYLD_LIBRARY_PATH=/opt/homebrew/lib cargo test --workspace --features mcp && cargo test --no-default-features --lib operator:: && cargo test --no-default-features --test transport_free_reading` — all pass, 0 failed |

## Notes on execution

- Every commit leaves the entire test suite green (1-to-1 sync between `CATALOGUE`, `src/operations.json`, `src/words.rs`, and catalogue/MCP tests).
- After each task's commit, wait for `roborev wait <sha>`, address valid findings, record responses, and close the review before advancing.
- Run one `cargo` invocation at a time to respect build slots.
