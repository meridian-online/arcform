# Shape-columns SQL catalogue operations plan

Spec: `docs/superpowers/specs/2026-12-12-shape-columns-sql-catalogue-design.md`

## Tasks and dependencies

1. **Task 1: Extend CLI coercion, nested schema admission and window partition probe** (no dependencies)
   - Files: `src/record.rs`
   - Add `boolean`, `number`, integer-array and object-array coercion to `typed_arguments`.
   - Extend `Operation::admit_items` to check numeric bounds and nested object schemas (including `column`, `type` and `expression` probes).
   - Add `probe_partition_in_window` helper for window `PARTITION BY` validation.
   - Verification: `cargo test --lib record::` (~10 s, all unit tests pass).

2. **Task 2: Add `reorder-columns`, `split-column`, `promote-headers` and `set-column-metadata`** (depends on Task 1)
   - Files: `src/record.rs`, `src/operations.json`
   - Add constants, `CATALOGUE` entries, schemas, checks, SQL builders, unit tests and `src/operations.json` entries for the first four operations.
   - Verification: `cargo test --lib record:: words::` (~10 s, all unit tests pass).

3. **Task 3: Add `encode-column`, `scale-column`, `map-schema` and `cluster-values`** (depends on Task 2)
   - Files: `src/record.rs`, `src/operations.json`
   - Add constants, `CATALOGUE` entries, schemas, checks, SQL builders, unit tests and `src/operations.json` entries for the remaining four operations.
   - Verification: `cargo test --lib record:: words::` (~10 s, all unit tests pass).

4. **Task 4: Add integration tests and update catalogue/MCP/model parity suites** (depends on Task 3)
   - Files: `tests/shape_columns.rs`, `tests/operation_catalogue.rs`, `tests/mcp_operation_describe.rs`, `tests/operation_model.rs`
   - Update exhaustive operation lists in `tests/operation_catalogue.rs` and `tests/mcp_operation_describe.rs`.
   - Extend `tests/operation_model.rs` with cases covering boolean, number, integer-array and object-array arguments.
   - Add `tests/shape_columns.rs` testing CLI + MCP recording, `operation read` round-trip, refusals with directory untouched, real `arc run` execution against DuckDB 2.0.1 verifying output columns/rows/metadata, and asset-graph lineage for all eight operations.
   - Verification: `cargo test --features mcp --test shape_columns --test operation_catalogue --test mcp_operation_describe --test operation_model --test operation_read --test operation_record` (~25 s, all pass).

5. **Task 5: Fold documentation, remove spec/plan and run full verification gate** (depends on Task 4)
   - Files: `docs/ARCHITECTURE.md`, `CHANGELOG.md` (and delete `docs/superpowers/specs/...` and `docs/superpowers/plans/...`)
   - Document the eight operations, their SQL patterns, schema extensions and rulings in `docs/ARCHITECTURE.md` and `CHANGELOG.md`.
   - Verification commands:
     - `python3 -I scripts/check_wiring.py` (~1 s)
     - `cargo fmt --all --check` (~1 s)
     - `cargo clippy --workspace --all-targets --features mcp,opendal -- -D warnings` (~30 s)
     - `cargo test --no-default-features --test public_surface` (~10 s)
     - `cargo test --workspace --features mcp --no-fail-fast` (~90 s)
