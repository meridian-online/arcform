# Implementation Plan: Extension-backed columnar read, XML parse, and text tokenise catalogue operations

**Spec:** `docs/superpowers/specs/2026-12-17-extension-backed-columnar-xml-tokenise-design.md`

## Local test environment

Where `libduckdb` is not on the default linker path, point `DUCKDB_LIB_DIR`, `DYLD_LIBRARY_PATH` (or `LD_LIBRARY_PATH`), and `PATH` at the unpacked official DuckDB v2.0.1 shared library and CLI directory as documented in `CLAUDE.md` ("Known issues").

## Task list and dependencies

- **Task 1** (independent): Admit `orc` and `nanoarrow` to the vetted list and add columnar file readers to SQL lineage.
- **Task 2** (depends on Task 1): Implement `read-columnar`, `parse-xml`, and `tokenise-text` in `src/record/extension_ops.rs` and wire them into `src/record.rs`, `src/operations.json`, `src/words.rs`, and `tests/public_surface.rs`.
- **Task 3** (depends on Task 2): Update catalogue, MCP, and `operation_model` contract tests and add offline + live DuckDB v2.0.1 end-to-end integration tests in `tests/extension_operations.rs`.
- **Task 4** (depends on Task 3): Fold final design notes and rulings into `docs/ARCHITECTURE.md` and `CHANGELOG.md`, remove temporary spec and plan files, run the full gate, and pass branch review.

---

### Task 1: Admit `orc` and `nanoarrow` and add columnar file readers to SQL lineage

**Files:**
- Modify `src/vetted_extensions.json`
- Modify `docs/VETTED_EXTENSIONS.md`
- Modify `tests/vetted_extensions.rs`
- Modify `src/introspect.rs`

**Steps:**
1. Add `nanoarrow` (`community`, `MIT`, `paleolimbot/duckdb-nanoarrow`, `["v2.0.0", "v2.0.1"]`) and `orc` (`community`, `MIT`, `alitrack/duckdb_orc`, `["v2.0.0", "v2.0.1"]`) in alphabetical order to `src/vetted_extensions.json`, updating `registry_commit` (`"ee95adbcaaf2"`) and `probed` (`"2026-12-17"`).
2. Add the matching rows and updated probe prose to `docs/VETTED_EXTENSIONS.md` so the markdown table matches `src/vetted_extensions.json` byte-for-byte.
3. Update `tests/vetted_extensions.rs`: raise the list count assertions in `the_page_and_the_list_arc_holds_are_the_same_list` from 12 to 14, and add `"orc"` and `"nanoarrow"` to `each_extension_the_proofs_added_starts_its_step`.
4. Add `"read_avro"`, `"read_orc"`, `"read_arrow"`, `"iceberg_scan"`, and `"delta_scan"` to `is_file_reader` in `src/introspect.rs`.
5. Add unit tests in `src/introspect.rs` proving each of the five readers lifts file paths, glob patterns, and URLs as `File`, `Pattern`, and `Remote` inputs rather than opaque table names.
6. Run verification and commit.

**Verification command:**
```bash
cargo test --lib -- extension_meta:: introspect::tests:: && cargo test --test vetted_extensions -- the_page_and_the_list_arc_holds_are_the_same_list each_extension_the_proofs_added_starts_its_step
```
**Expected result:** All `extension_meta`, `introspect`, and vetted-list sync/proof tests pass with 0 failures.

---

### Task 2: Implement `read-columnar`, `parse-xml`, and `tokenise-text`

**Files:**
- Create `src/record/extension_ops.rs`
- Modify `src/record.rs`
- Modify `src/operations.json`
- Modify `src/words.rs`
- Modify `tests/public_surface.rs`

**Steps:**
1. Create `src/record/extension_ops.rs` implementing:
   - `READ_COLUMNAR_OP` (`read-columnar`, `Stage::Connect`, `ExtensionHint::ByArgument(&["avro", "delta", "iceberg", "nanoarrow", "orc"])`): schema, format-specific option checks (refusing named options on `orc`, `version` outside `delta`, `snapshot_id`/`allow_moved_paths` outside `iceberg`, `timestamp` outside `delta`/`iceberg`, and mutually exclusive time-travel options), `extensions` resolver, and `LOAD`-only SQL renderer.
   - `PARSE_XML_OP` (`parse-xml`, `Stage::Shape`, `ExtensionHint::Fixed(&["webbed"])`): schema covering `extract` (single `xpath`/`into`/`type` or multi `fields`), `extract_all`, `extract_elements`, `attributes`, `to_json`, `validate`, optional `namespaces` (`[{prefix, uri}]`), and `keep_source`; argument checks; `LOAD webbed;\n` + transactional `__arc_xml*` rename SQL with `NULL` and malformed-XML guards.
   - `TOKENISE_TEXT_OP` (`tokenise-text`, `Stage::Model`, `ExtensionHint::ByArgument(&["fts"])`): schema covering `tokens`, `stem`, `ngrams`, `tfidf`, closed 36-stemmer + `none` enum, `tokenizer` (`standard`, `whitespace`, `regex` + `pattern`), `lowercase`, `strip_accents`, `stop_words`, `min_length`, `n`, `id_column`, `into`, `keep_source`, `token_column`, `position_column`, `keep_empty`; argument checks; conditional `LOAD fts;\n` + DuckDB v2.0.1 `lambda` SQL + transactional rename for added columns.
   - Focused unit tests in `src/record/extension_ops.rs` covering parameter schemas, extension resolution, SQL rendering, and argument refusals.
2. Wire `mod extension_ops;` and append `READ_COLUMNAR_OP`, `PARSE_XML_OP`, `TOKENISE_TEXT_OP` to `CATALOGUE` in `src/record.rs`; remove `#[allow(dead_code)]` on `ExtensionHint` and `load_extensions_sql`; update `new_ones` unit test in `src/record.rs`.
3. Add entries for `read-columnar`, `parse-xml`, and `tokenise-text` to `src/operations.json` (plain titles, one-sentence descriptions, sorted open-source aliases) and update `each_operation_declares_its_stage` in `src/words.rs`.
4. Add `"record/extension_ops.rs"` to `tests/public_surface.rs`.
5. Run verification and commit.

**Verification command:**
```bash
cargo test --lib -- record:: words:: && cargo test --no-default-features --test public_surface
```
**Expected result:** All `record::`, `words::`, and `public_surface` tests pass with 0 failures.

---

### Task 3: Update catalogue/MCP/model tests and add offline + live DuckDB integration tests

**Files:**
- Modify `tests/operation_catalogue.rs`
- Modify `tests/mcp_operation_describe.rs`
- Modify `tests/operation_model.rs`
- Modify `.github/workflows/ci.yml`
- Create `tests/extension_operations.rs`

**Steps:**
1. Update `tests/operation_catalogue.rs` to add `READ_COLUMNAR`, `PARSE_XML`, `TOKENISE_TEXT`, allow `"extensions"` in the description key set for extension-backed operations (`DESCRIPTION_KEYS_WITH_EXTENSIONS`), and assert their exact `extensions` hints (`by_argument` + `candidates` for `read-columnar` and `tokenise-text`, `fixed` for `parse-xml`).
2. Update `tests/mcp_operation_describe.rs` with the three new operations so CLI and MCP listings and descriptions match identically.
3. Update `tests/operation_model.rs` with cases for `read-columnar`, `parse-xml`, and `tokenise-text` verifying byte-for-byte SQL parity, notes parity, and `extensions` parity between `operation_model` and `arc operation record`.
4. Create `tests/extension_operations.rs` with:
   - Offline tests (unconditional in CI): recording all three operations, verifying `arcform.yaml` `extensions:` sequence splicing (and omission for `read-columnar` `parquet` and `tokenise-text` pure-core modes), `LOAD`-only generated SQL, `arc operation read`, `rewrite_sql` updating `step.extensions` when format/stemmer changes, refusal matrix for every invalid combination, and end-to-end `arc run` execution of pure-core paths (`read-columnar` `parquet` with options/globs; `tokenise-text` `tokens`/`ngrams`/`tfidf` with `whitespace` and `regex` tokenisers, `stop_words`, `min_length`, `keep_empty`, NULLs, empty strings).
   - Live DuckDB v2.0.1 tests (`#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's build job runs it"]`, wired into `.github/workflows/ci.yml`'s DuckDB 2.0.1 step so `linux_amd64` CI runs them alongside local `osx_arm64` runs): end-to-end `arc operation record` + `arc run` proving:
     - `read-columnar` on real `avro`, `orc`, `arrow` (file, stream, hive-partitioned glob), `delta` (current + `version = 0` time travel), and `iceberg` (with `allow_moved_paths = true` and snapshot time travel).
     - `parse-xml` on `extract` (single, typed cast, multi-`fields`, namespace-bound XPath), `extract_all`, `extract_elements`, `attributes`, `to_json` (including malformed XML -> NULL), `validate`, `keep_source: false`, NULL preservation, and column-clash rollback.
     - `tokenise-text` with `fts` on `tokens` (`standard` tokeniser + English/French `stemmer` + `stop_words` + `min_length` + `keep_empty`), `stem` (English & Porter, NULL & empty string preservation, `keep_source: false`), `ngrams` (bigrams/trigrams + `stemmer`), and `tfidf` (exact values matching `tf * ln(total_docs / df)` + stemming).
5. Run both offline and live tests, plus `python3 -I scripts/check_wiring.py`, and commit.

**Verification command:**
```bash
python3 -I scripts/check_wiring.py && cargo test --features mcp --test operation_catalogue --test mcp_operation_describe --test operation_model --test extension_operations && cargo test --test extension_operations -- --include-ignored
```
**Expected result:** `check_wiring.py` passes, all offline catalogue/MCP/model/extension-operation tests pass, and all live DuckDB v2.0.1 extension-operation tests pass.

---

### Task 4: Fold docs, clean up spec/plan, and run full gate

**Files:**
- Modify `docs/ARCHITECTURE.md`
- Modify `CHANGELOG.md`
- Delete `docs/superpowers/specs/2026-12-17-extension-backed-columnar-xml-tokenise-design.md`
- Delete `docs/superpowers/plans/2026-12-17-extension-backed-columnar-xml-tokenise.md`

**Steps:**
1. Fold the operation contracts, lineage reader additions, and key design calls for `read-columnar`, `parse-xml`, and `tokenise-text` into `docs/ARCHITECTURE.md` ("The operation catalogue") and add an `[Unreleased]` entry in `CHANGELOG.md`.
2. Delete the temporary spec and plan files from `docs/superpowers/`.
3. Run the full local gate:
   - `python3 -I scripts/check_wiring.py`
   - `cargo fmt --all --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo clippy --workspace --all-targets --features mcp,opendal -- -D warnings`
   - `cargo test --no-default-features --test public_surface`
   - `cargo test --features mcp --test operation_catalogue --test mcp_operation_describe --test operation_model --test operation_record --test operation_read --test sql_rewrite --test vetted_extensions --test extension_operations`
   - `cargo test --test extension_operations -- --include-ignored`
   - `cargo test --lib -- record:: words:: introspect::tests:: extension_meta::`
4. Commit, push, run `roborev review --branch --wait --agent claude-code`, fix/answer any Medium+ findings, open the PR, watch CI checks, and finish the issue.
