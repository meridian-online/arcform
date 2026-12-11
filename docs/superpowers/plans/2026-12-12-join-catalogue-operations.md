# Join Catalogue Operations (8 Classes) - Implementation Plan

**Spec:** `docs/superpowers/specs/2026-12-12-join-catalogue-operations-design.md`

## Task List and Dependencies

```
Task 1 (shared machinery)
  ├── Task 2 (join-positional, set-operation, compare-tables, join-range)
  └── Task 3 (join-fuzzy, group-matches, merge-tables, pick-survivor)
        └── Task 4 (operations.json, words, catalogue/MCP/model tests)
              └── Task 5 (end-to-end DuckDB record+run tests, docs fold, full gate)
```

Tasks 2 and 3 build on Task 1 and are implemented sequentially in `src/record.rs` to keep commits small, clean, and easy to review with `roborev`.

---

### Task 1: Shared catalogue machinery in `src/record.rs`

**Scope:**
- Add `list_of_objects` in `typed_arguments` for `array` properties whose `items.type == "object"`.
- Extend `Operation::admit_items` to validate object items against `items.properties`, `items.required`, `items.additionalProperties`, nested types, `enum`, `x-kind` (`column`, `expression`, `condition`, `order`, `select-list`, `partition`, `type`), and numeric bounds.
- Add `Reads::maybe_one(&self, role: &str) -> Option<&str>` and pass `arguments` into `reads_checks` (`fn(&Reads, &serde_json::Map<String, serde_json::Value>) -> Result<()>`).
- Extract reusable `validate_prefix(operation, prefix)` (from `join_tables_checks`) and `probe_order_alone(operation, key, order)` (from `limit_rows_checks`).
- Extend `every_column_argument_says_whether_it_names_a_column_of_a_read_or_a_new_one` to also inspect properties of array-of-object items.
- Add focused unit tests for `list_of_objects`, nested object item admission/refusal, and `validate_prefix`/`probe_order_alone`.

**Verification:**
- `DUCKDB_LIB_DIR=/opt/homebrew/opt/duckdb/lib DYLD_LIBRARY_PATH=/opt/homebrew/opt/duckdb/lib cargo test --lib record::tests` (~5s incremental)
- Expected: all `record::tests` pass, including new tests for array-of-object coercion and admission.

---

### Task 2: Add `join-positional`, `set-operation`, `compare-tables`, and `join-range`

**Scope:**
- Add `JOIN_POSITIONAL`, `SET_OPERATION`, `COMPARE_TABLES`, `JOIN_RANGE` constants and `CATALOGUE` entries (`Stage::Model`) in `src/record.rs`, along with their parameter schemas, SQL generators, argument checks, and read checks per the spec.
- Add `src/operations.json` entries for these four operations (or add temporary matching entries so `words::tests` stays green at every commit — yes! Add their four `src/operations.json` entries and update `words::tests::each_operation_declares_its_stage` in the same commit so every commit compiles and passes all unit tests!).
- Add comprehensive unit tests in `src/record.rs` covering valid SQL generation, quoting/escaping, edge cases, and all refusal paths for all four operations.

**Verification:**
- `DUCKDB_LIB_DIR=/opt/homebrew/opt/duckdb/lib DYLD_LIBRARY_PATH=/opt/homebrew/opt/duckdb/lib cargo test --lib record::tests words::tests` (~5s incremental)
- Expected: all unit tests pass, including schema checks, SQL generation, refusal cases, and `operations.json` parity.

---

### Task 3: Add `join-fuzzy`, `group-matches`, `merge-tables`, and `pick-survivor`

**Scope:**
- Add `JOIN_FUZZY`, `GROUP_MATCHES`, `MERGE_TABLES`, `PICK_SURVIVOR` constants and `CATALOGUE` entries (`Stage::Model`) in `src/record.rs`, along with their parameter schemas, SQL generators, argument checks, and read checks per the spec.
- Add their four `src/operations.json` entries (from landscape commit `153fd41`, keeping only allowed tool sources, sorted case-folded, distinct) and update `words::tests::each_operation_declares_its_stage`.
- Add comprehensive unit tests in `src/record.rs` covering valid SQL generation, all modes/strategies, quoting/escaping, and every refusal path for all four operations.

**Verification:**
- `DUCKDB_LIB_DIR=/opt/homebrew/opt/duckdb/lib DYLD_LIBRARY_PATH=/opt/homebrew/opt/duckdb/lib cargo test --lib record::tests words::tests` (~5s incremental)
- Expected: all unit tests pass, including nested `x-of`/`x-new` check on `pick-survivor` `rules`.

---

### Task 4: Update catalogue, MCP, and `operation_model` integration tests

**Scope:**
- Update `tests/operation_catalogue.rs` with the eight new operation constants and listing/describe assertions.
- Update `tests/mcp_operation_describe.rs` with the eight new operation names in both list and describe assertions.
- Add `Case` entries in `tests/operation_model.rs` for all eight new operations (including CLI `--arg` JSON array-of-objects for `pick-survivor`, `--read nodes=...` for `group-matches`, etc.) proving `operation_model` matches `arc operation record` byte for byte.

**Verification:**
- `DUCKDB_LIB_DIR=/opt/homebrew/opt/duckdb/lib DYLD_LIBRARY_PATH=/opt/homebrew/opt/duckdb/lib cargo test --features mcp --test operation_catalogue --test mcp_operation_describe --test operation_model --test public_surface` (~10s incremental)
- Expected: all 4 integration test binaries pass with zero failures.

---

### Task 5: End-to-end DuckDB record + run tests, doc fold, and full verification gate

**Scope:**
- Add end-to-end integration tests in `tests/operation_record.rs` for all eight operations:
  - Record each operation via `arc operation record`, run `arc run` on real DuckDB 2.0.1, query the resulting table and verify exact rows/columns/edge cases (NULL keys, duplicates, cycles, tolerance, nearest, SCD2 history, sync flags, replace slice, survivorship ignore_nulls, etc.).
  - Verify `arc protocol read --json` reads every generated model cleanly via DuckDB lineage (`read_by: duckdb`) and extracts every read/created table.
  - Verify refusal paths leave the Protocol directory untouched and runtime guards (duplicate keys, unknown flags, score-column collisions) fail the run cleanly.
- Fold the design summary and rulings into `docs/ARCHITECTURE.md` ("The operation catalogue" and "What an operation is called") and add a `CHANGELOG.md` `[Unreleased]` entry.
- Delete `docs/superpowers/specs/2026-12-12-join-catalogue-operations-design.md` and `docs/superpowers/plans/2026-12-12-join-catalogue-operations.md`.
- Run the full verification gate:
  - `python3 -I scripts/check_wiring.py` (~1s)
  - `cargo fmt --all --check` (~1s)
  - `cargo clippy --workspace --all-targets --features mcp,opendal -- -D warnings` (~15s)
  - `cargo test --workspace --features mcp` (~45s)
  - `cargo test --no-default-features --test transport_free_reading --test public_surface` (~10s)
  - `python3 scripts/check-mutation-coverage.py --base origin/main` (~10s, if applicable)

**Verification:**
- All gate commands exit 0 with zero warnings and zero test failures.
