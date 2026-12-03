# Reading DuckDB Steps with DuckDB's Own Parser Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remove the vendored `arcform-sqlparser` fork in favour of upstream `sqlparser` `0.64`, frame all remaining repository DuckDB forms in `src/duckdb_lineage.rs`, drop `ARC_SQL_READER=sqlparser`, route non-DuckDB `engine:` manifests to matching `sqlparser` dialects, and verify against the 133-operation DuckDB proof corpus.

**Architecture:** `src/duckdb_lineage.rs` owns DuckDB SQL lineage via one `sql_tokenize` + one batched `json_serialize_sql` call per file, extended to hold multiple CTE subqueries per framed statement (`WITH ... PIVOT`) and utility/DDL frames (`CREATE FUNCTION`/`MACRO`, `DROP`, `CALL`, `ATTACH`/`DETACH`). `src/introspect.rs` drops `ARC_SQL_READER` and dispatches on `manifest.engine` (`duckdb` to DuckDB's reader with upstream `sqlparser` `0.64` per-statement/offline fallback; non-DuckDB engines directly to upstream `sqlparser` `0.64` dialects without starting DuckDB). `vendor/sqlparser-0.55.0/` and all `arcform-sqlparser` CI/release checks are removed.

**Tech Stack:** Rust (edition 2024), DuckDB v2.0.0 (`duckdb = "=1.20000.0"`, CLI `ARC_DUCKDB_RECORD_BIN`), upstream `sqlparser = { version = "0.64", features = ["visitor"] }`, GitHub Actions, Python 3 (proof runner & release scripts).

**Spec:** `docs/superpowers/specs/2026-12-01-arc-reads-duckdb-steps-with-duckdbs-own-parser-design.md`

## Global Constraints

- One DuckDB process per file: `read_step_with` in `src/duckdb_lineage.rs` feeds all framed CTE and statement queries into its single `ask.trees(&texts)` call.
- DuckDB 2.0 release build: link against official v2.0.0 shared library (`DUCKDB_LIB_DIR`) and test against v2.0.0 CLI (`ARC_DUCKDB_RECORD_BIN`).
- Public library surface (`tests/public_surface.rs`) is unchanged: `introspect` remains private (`mod introspect;`).
- Run contract values stay backward compatible: `read_by` stays `"duckdb"`, `"sqlparser"`, or `"nothing"`.
- Offline `cargo test --lib` must run with zero `duckdb` binary on `PATH`, using `test_reading::with(test_reading::recorded, ...)` for DuckDB tests and upstream `sqlparser` for dialect/fallback tests.
- Public repository hygiene: no private repository names, private planning identifiers, or local filesystem paths in tracked files, commits, or PR descriptions.

## Review Focus

1. **Multi-CTE and `WITH RECURSIVE` chains before `PIVOT` (Task 1):** `WITH a AS (SELECT * FROM raw), b AS (SELECT * FROM a) PIVOT b ON k USING sum(v)` must filter both `a` and `b` out of `inputs` while recording `raw` as read in one `ask.trees` call.
2. **`DROP TABLE IF EXISTS s.t1, t2 CASCADE` vs `DROP MACRO IF EXISTS m` (Task 1):** `DROP TABLE`/`DROP VIEW` with multiple targets, schemas, `IF EXISTS`, or `CASCADE` must record every dropped table name (`t1`, `t2`) in `assets.destroys`, while `DROP MACRO`/`FUNCTION`/`INDEX` records nothing in `destroys`.
3. **Stale `ARC_SQL_READER` exported in the shell (Task 3):** `arc run` with `ARC_SQL_READER=sqlparser` or `ARC_SQL_READER=duckdb` exported must succeed using DuckDB's reader instead of refusing.
4. **Non-DuckDB SQL containing `#` operators or leading `.` tokens (Task 4):** Postgres SQL using `#>>` (e.g. `SELECT data #>> '{a,b}' FROM events`) must keep accurate `byte_range` and parse cleanly without DuckDB CLI `#`-line stripping corrupting the query.
5. **Case-insensitive and whitespace-trimmed non-DuckDB `engine:` values (Task 4):** `engine: PostgreSQL` or `engine: BigQuery` must dispatch to `PostgreSqlDialect` / `BigQueryDialect`, record `ReadBy::Sqlparser`, and never invoke DuckDB or emit a DuckDB warning.

---

### Task 1: Frame `WITH ... PIVOT` and utility/DDL forms in `src/duckdb_lineage.rs`

**Files:**
- Modify: `src/duckdb_lineage.rs` (`Form`, `Statement`, `Frame`, `read_step_with`, `frame`, `create`, `pivot`, `NO_DATA`, `read_statement`, `recorded_steps`)
- Modify: `src/introspect.rs` (`duckdb_statement`)
- Test: `src/duckdb_lineage.rs` (unit tests), `src/introspect.rs` (recorded DuckDB tests)

**Interfaces:**
- Consumes: existing `Words` cursor, `ask.trees(&texts)`, `walk(tree, text)`, `duckdb_statement` in `src/introspect.rs`.
- Produces:
  - `duckdb_lineage::Form::Drop`
  - `duckdb_lineage::Statement.destroys: Vec<Relation>`
  - `duckdb_lineage::Frame` supporting `queries: Vec<String>`, `with: Vec<String>`, `destroys: Vec<Relation>`
  - `duckdb_statement` populates `assets.destroys` from `statement.destroys`.

- [ ] **Step 1: Record DuckDB v2.0.0 fixture answers and write failing tests**

Record DuckDB v2.0.0 `tokens` and `trees` fixtures into `recorded_steps` in `src/duckdb_lineage.rs` (using the existing `ARC_DUCKDB_RECORD_BIN` recorder helper) and add unit tests covering:
- `with_pivot_inside_create_table_reads_base_table_and_hides_cte`: `CREATE OR REPLACE TABLE installs AS WITH install_counts AS (SELECT category, name, days, installs FROM categories) PIVOT install_counts ON days USING SUM(installs);` produces `["installs"]`, reads `["categories"]` (not `"install_counts"`), `form == Form::CreateTable`.
- `with_recursive_multi_cte_pivot_reads_only_base_tables`: `WITH a AS (SELECT * FROM raw), b AS (SELECT * FROM a) PIVOT b ON k USING sum(v);` reads `["raw"]` (not `"a"` or `"b"`), `form == Form::Pivot`.
- `utility_and_ddl_forms_frame_without_fallback`: `CREATE OR REPLACE FUNCTION f(v) AS v + 1;`, `CREATE MACRO m(x) AS x * 2;`, `CALL ducklake_add_data_files('open', 'naics', 'dist/naics.parquet');`, `ATTACH 'ducklake:dist/open.ducklake' AS open (DATA_PATH 'dist/', READ_ONLY);`, `DETACH open;` all frame as `Form::NoData` with empty reads/produces/destroys.
- `drop_table_and_view_record_destroys_while_drop_macro_is_no_data`: `DROP TABLE IF EXISTS open.naics, open.icd10cm CASCADE;` produces `Form::Drop` with `destroys == ["naics", "icd10cm"]` in `duckdb_statement`; `DROP VIEW IF EXISTS v;` records `destroys == ["v"]`; `DROP MACRO IF EXISTS m;` frames as `Form::NoData` with empty `destroys`.

- [ ] **Step 2: Run the new tests to confirm they fail**

Run: `cargo test --lib duckdb_lineage`
Expected: FAIL on the new tests (missing `Form::Drop`, `WITH ... PIVOT` returning `Form::Unread`, DDL forms returning `Form::Unread`).

- [ ] **Step 3: Generalise `Frame` and implement `with_pivot`, `drop`, and DDL framing in `src/duckdb_lineage.rs`**

- Add `Form::Drop` and `Statement.destroys: Vec<Relation>`.
- Change `Frame` from `query: Option<String>` to `queries: Vec<String>`, `with: Vec<String>`, `destroys: Vec<Relation>`.
- In `read_step_with`, extend `texts` with every query in `frame.queries` (tracking each frame's slice length so `read_statement` receives `&[(String, &Value)]`), keeping the single `ask.trees(&texts)` invocation.
- In `read_statement`, walk every held query tree; if any held query fails to serialise, mark `Form::Unread` as today; merge `reads`, `calls`, and `with`, and include `frame.with` in `statement.with`.
- Implement `with_pivot(w: &mut Words) -> Option<Frame>` parsing `WITH [RECURSIVE] <ident> [(<cols>)] AS [[NOT] MATERIALIZED] (<cte_query>) [, ...]` followed by `PIVOT`/`UNPIVOT`/`PIVOT_WIDER`/`PIVOT_LONGER` + `pivot(w)`. Call it from `frame()` when `w.is(0, "with")` and from `create()` after `AS` when the body opens with `WITH` or a `PIVOT` keyword (falling back cleanly to single-query `w.rest()` if `WITH` is followed by `SELECT`).
- In `create()`, return `Some(Frame::no_data())` for `FUNCTION` and `MACRO` (after optional `OR REPLACE`, `TEMP`/`TEMPORARY`/`LOCAL`/`GLOBAL`/`PERSISTENT`).
- Add `drop(w: &mut Words) -> Option<Frame>` handling `DROP [TABLE|VIEW] [IF EXISTS] name [, name ...]` -> `Form::Drop` with `destroys`, and other `DROP` object kinds (`MACRO`, `FUNCTION`, `INDEX`, `SCHEMA`, `SEQUENCE`, `TYPE`, `SECRET`, `DATABASE`) -> `Form::NoData`.
- Add `"attach"`, `"detach"`, and `"call"` to `NO_DATA`.
- In `src/introspect.rs` `duckdb_statement`, insert every table in `statement.destroys` (lowercased via last part) into `assets.destroys`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --lib duckdb_lineage && cargo test --lib introspect`
Expected: PASS (0 failures).

- [ ] **Step 5: Commit**

```bash
git add src/duckdb_lineage.rs src/introspect.rs
git commit -m "Frame WITH...PIVOT, DROP, CREATE FUNCTION/MACRO, CALL and ATTACH in DuckDB reader"
```

---

### Task 2: Delete `vendor/sqlparser-0.55.0` and upgrade to upstream `sqlparser` `0.64`

**Files:**
- Modify: `Cargo.toml`, `Cargo.lock`
- Delete: `vendor/sqlparser-0.55.0/` (whole directory), `scripts/check_fork_published.py`
- Modify: `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `scripts/check_release_tag.py`
- Modify: `src/introspect.rs`, `src/duckdb_lineage.rs` (recorded fixtures for migrated lib tests), `src/operator.rs`, `src/runner.rs`, `src/asset.rs`
- Modify: `tests/duckdb_statement_forms.rs`

**Interfaces:**
- Consumes: Task 1's `src/duckdb_lineage.rs` framing and `recorded_steps`.
- Produces: workspace building cleanly against upstream `sqlparser = { version = "0.64", features = ["visitor"] }` with zero vendored fork code or CI/release fork checks.

- [ ] **Step 1: Replace the dependency and delete the vendored fork and fork CI/release tooling**

- In `Cargo.toml`, replace `sqlparser = { package = "arcform-sqlparser", version = "=0.55.0", path = "vendor/sqlparser-0.55.0", features = ["visitor"] }` with `sqlparser = { version = "0.64", features = ["visitor"] }`, and update the comments above `include` and `sqlparser`.
- Delete `vendor/sqlparser-0.55.0/` and `scripts/check_fork_published.py`.
- In `.github/workflows/ci.yml`, remove the `check_fork_published.py --self-test` step, the fork version-pin check, the `arcform-sqlparser` dry-run publish step, and the tarball `[patch.crates-io]` rewrite in the `package` job (so `cargo publish --dry-run` checks `arcform` directly).
- In `.github/workflows/release.yml`, remove the `arcform-sqlparser` publish/check logic so `publish-crates` publishes only `arcform`.
- In `scripts/check_release_tag.py`, update the fixture referencing `arcform-sqlparser` to plain upstream `sqlparser`.

- [ ] **Step 2: Adapt `src/introspect.rs` to upstream `sqlparser` `0.64`**

- Delete `sqlparser_copy_options()`, remove `CopyOption::DuckDbOption`, `SetExpr::Pivot`, and `SetExpr::Unpivot` match arms, and classify `CopyTarget::File` in `sqlparser` using `read_path_kind` / `AssetKind::File` (preserving `Remote` for URLs).
- Update `extract_from_statement`, `extract_inputs_from_query`, `extract_inputs_from_set_expr`, `extract_inputs_from_table_factor`, `query_argument`, and `object_name_to_string` for upstream `sqlparser` `0.64` AST signatures (check `cargo check --all-targets` until compilation is clean).

- [ ] **Step 3: Migrate fork-dependent tests onto recorded DuckDB answers and remove fork-only parser unit tests**

- Delete `parquet_export_sql_parses_under_the_duckdb_dialect` in `src/operator.rs`.
- In `tests/duckdb_statement_forms.rs`, remove the fork-only `sqlparser::Parser` unit tests (`InstallRepository`, `CopyOption::DuckDbOption`, colon-lambda parser checks), keeping every real `arc run` integration test.
- Add recorded DuckDB v2.0.0 entries to `recorded_steps` in `src/duckdb_lineage.rs` for the ~27 `cargo test --lib` tests (`src/runner.rs` directory-hash `COPY ... PARTITION_BY` / `PER_THREAD_OUTPUT` tests, `src/asset.rs` `COPY ... PARTITION_BY` graph test, and `src/introspect.rs` DuckDB `COPY` / `PIVOT` / `lambda` tests) and wrap those tests with `test_reading::with(test_reading::recorded, || ...)` so they test DuckDB's real reader offline instead of the removed fork.

- [ ] **Step 4: Run formatting, clippy, unit tests, and script self-tests**

Run: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --lib && cargo test --test duckdb_statement_forms && python3 scripts/check_release_tag.py --self-test`
Expected: PASS (0 warnings, 0 failures).

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock vendor/ scripts/ .github/ src/ tests/
git commit -m "Remove vendored sqlparser fork and upgrade to upstream sqlparser 0.64"
```

---

### Task 3: Drop `ARC_SQL_READER` and replace `tests/reader_parity.rs` with direct DuckDB-reader verification

**Files:**
- Modify: `src/introspect.rs`, `src/runner.rs`, `src/check.rs`, `src/asset.rs`, `src/contract.rs`, `src/error.rs`
- Modify: `tests/duckdb_reader_switch.rs`, `tests/agent_mode.rs`, `tests/engine_contract.rs`, `tests/vetted_extensions.rs`
- Modify: `tests/reader_parity.rs`

**Interfaces:**
- Consumes: Task 1 and Task 2.
- Produces:
  - `pub fn read_sql(sql: &str) -> StepSql` (infallible; `SQL_READER_ENV`, `Reader`, `check_reader()` removed).
  - `tests/reader_parity.rs` asserting `read_by == "duckdb"` (zero fallback) across every `.sql` file in `examples/` and `tests/fixtures/` with pinned expected reads/produces.

- [ ] **Step 1: Write failing tests for ignoring stale `ARC_SQL_READER` and direct DuckDB-reader coverage**

- In `tests/duckdb_reader_switch.rs`, remove the `ARC_SQL_READER=sqlparser` and invalid-`ARC_SQL_READER`-refusal tests, and add `stale_arc_sql_reader_env_is_ignored` verifying that `arc run` with `ARC_SQL_READER=sqlparser` or `ARC_SQL_READER=duckdb` exported runs cleanly and records `read_by: "duckdb"`.
- Rewrite `tests/reader_parity.rs` (keeping `#[ignore]` gated on `ARC_DUCKDB_RECORD_BIN`) so it:
  1. Walks every `.sql` file under `examples/` and `tests/fixtures/` (skipping `build/`).
  2. Runs `arc run` with the failing-first-step contract harness against `ARC_DUCKDB_RECORD_BIN`.
  3. Asserts every statement in every file has `read_by == "duckdb"` (failing immediately on `"sqlparser"` or `"nothing"`).
  4. Asserts pinned expected `(produces, reads)` tables for `examples/brewtrend/models/trending.sql` (including statement 4 producing `installs` and reading `categories`), `examples/code-lists/models/catalog.sql`, `examples/code-lists/models/validate.sql`, and `tests/fixtures/open_analytics/edgar_gleif/models/load.sql`.

- [ ] **Step 2: Run the updated tests to verify they fail before code removal**

Run: `ARC_DUCKDB_RECORD_BIN="$DUCKDB_LIB_DIR/duckdb" cargo test --test duckdb_reader_switch stale_arc_sql_reader_env_is_ignored -- --include-ignored`
Expected: FAIL (because `ARC_SQL_READER=sqlparser` currently selects `sqlparser` instead of `duckdb`).

- [ ] **Step 3: Remove `ARC_SQL_READER` from `src/` and clean up test env references**

- In `src/introspect.rs`: delete `SQL_READER_ENV`, `DUCKDB_READER`, `SQLPARSER_READER`, `Reader`, `reader()`, and `check_reader()`; change `pub fn read_sql(sql: &str) -> StepSql`; update `unreadable_warning` to remove the `ARC_SQL_READER=sqlparser` hint.
- In `src/runner.rs`: remove the `introspect::check_reader()` call (keep `Error::SqlReader` for unreadable-step refusals).
- In `src/check.rs`, `src/asset.rs`, `src/contract.rs`, `src/protocol_test/plan.rs`, `src/bridge.rs`: simplify callers for infallible `read_sql`.
- Remove `ARC_SQL_READER` env setup/cleanup in `tests/agent_mode.rs`, `tests/engine_contract.rs`, and `tests/vetted_extensions.rs`.

- [ ] **Step 4: Run integration and DuckDB coverage tests**

Run: `cargo test --lib && cargo test --test duckdb_reader_switch --test engine_contract --test agent_mode --test vetted_extensions && ARC_DUCKDB_RECORD_BIN="$DUCKDB_LIB_DIR/duckdb" cargo test --test reader_parity --test duckdb_reader_switch -- --include-ignored`
Expected: PASS (every SQL file under `examples/` and `tests/fixtures/` reports `read_by == "duckdb"` with zero fallback).

- [ ] **Step 5: Commit**

```bash
git add src/ tests/
git commit -m "Drop ARC_SQL_READER override and test DuckDB reader coverage directly"
```

---

### Task 4: Route SQL introspection by `manifest.engine` to upstream `sqlparser` dialects

**Files:**
- Modify: `src/introspect.rs` (`read_sql_for_engine`, `read_sql`, `sqlparser_step_with_dialect`, `sqlparser_read_with_dialect`, `dialect_for_engine`)
- Modify: `src/asset.rs`, `src/contract.rs`, `src/check.rs`, `src/protocol_test/plan.rs`
- Test: `src/introspect.rs`, `src/asset.rs`

**Interfaces:**
- Consumes: Task 3's infallible `read_sql(sql: &str) -> StepSql`.
- Produces:
  - `pub fn read_sql_for_engine(sql: &str, engine: &str) -> StepSql`
  - `pub fn read_sql(sql: &str) -> StepSql` (delegates to `read_sql_for_engine(sql, "duckdb")`)
  - Engine dispatch table: `"duckdb"` -> DuckDB reader; `"postgres" | "postgresql"` -> `PostgreSqlDialect`; `"bigquery"` -> `BigQueryDialect`; `"redshift"` -> `RedshiftSqlDialect`; `"sqlite" | "sqlite3"` -> `SQLiteDialect`; `"snowflake"` -> `SnowflakeDialect`; `"mysql"` -> `MySqlDialect`; any other name -> `GenericDialect`.

- [ ] **Step 1: Write failing unit and asset-graph tests for non-DuckDB dialect routing**

Add tests in `src/introspect.rs` and `src/asset.rs`:
- `non_duckdb_engines_route_to_matching_sqlparser_dialects`: tests `postgres`, `PostgreSQL`, `bigquery`, `BigQuery`, `redshift`, `sqlite`, `sqlite3`, `snowflake`, `mysql`, and `custom` with dialect-specific SQL (`SELECT DISTINCT ON (k) k, v::text FROM raw_events`, `SELECT * FROM \`my_project\`.\`my_dataset\`.\`orders\``, Redshift `CREATE TABLE out AS SELECT * FROM src`, SQLite `SELECT * FROM [order items]`, Snowflake `SELECT v:a::string FROM events`, MySQL ``SELECT * FROM `orders` ``), asserting expected `inputs`/`outputs` and `read_by == vec![ReadBy::Sqlparser]`.
- `postgres_hash_operator_keeps_exact_byte_range_without_duckdb_cli_stripping`: `SELECT data #>> '{a,b}' FROM events;` under `engine: "postgres"` parses cleanly, reads `events`, and returns `byte_ranges == vec![Some((0, sql.len()))]`.
- `non_duckdb_engine_never_calls_duckdb_reader`: inside `test_reading::with(|_| panic!("must not call DuckDB"), || ...)` calling `read_sql_for_engine(sql, "postgres")` and `AssetGraph::build` on an `engine: postgres` manifest succeeds without touching DuckDB.

- [ ] **Step 2: Run the new tests to confirm they fail**

Run: `cargo test --lib non_duckdb`
Expected: FAIL (`read_sql_for_engine` not defined).

- [ ] **Step 3: Implement `read_sql_for_engine` and thread `&manifest.engine` through callers**

- In `src/introspect.rs`:
  - Add `dialect_for_engine(engine: &str) -> Box<dyn sqlparser::dialect::Dialect>` matching `engine.trim().to_ascii_lowercase().as_str()` across the 7 named dialects + `GenericDialect`.
  - Parameterise `sqlparser_read` and `sqlparser_step` with `dialect: &dyn Dialect` and `use_duckdb_cli_batches: bool` (`true` for DuckDB fallback, `false` for non-DuckDB engines so `statement_byte_ranges(sql)` runs directly without DuckDB `#`/dot-command batching).
  - Implement `pub fn read_sql_for_engine(sql: &str, engine: &str) -> StepSql` dispatching `"duckdb"` to `from_duckdb` (or `sqlparser_step` when `#[cfg(test)] && !test_reading::is_set()`) and all other engines directly to `sqlparser_step_with_dialect`.
  - Keep `pub fn read_sql(sql: &str) -> StepSql` calling `read_sql_for_engine(sql, "duckdb")`.
- Pass `&manifest.engine` at all four manifest-aware call sites: `src/asset.rs`, `src/contract.rs`, `src/check.rs`, and `src/protocol_test/plan.rs`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --lib introspect && cargo test --lib asset && cargo test --test public_surface`
Expected: PASS (0 failures).

- [ ] **Step 5: Commit**

```bash
git add src/introspect.rs src/asset.rs src/contract.rs src/check.rs src/protocol_test/plan.rs
git commit -m "Route non-DuckDB engine manifests to matching sqlparser-rs dialects"
```

---

### Task 5: Pre-merge proof-corpus check, docs fold, and full `arcform` gate

**Files:**
- Modify (only if the proof corpus reveals an unframed DuckDB statement): `src/duckdb_lineage.rs`
- Modify: `docs/ARCHITECTURE.md`, `CHANGELOG.md`
- Delete (on fold before PR): `docs/superpowers/specs/2026-12-01-arc-reads-duckdb-steps-with-duckdbs-own-parser-design.md`, `docs/superpowers/plans/2026-12-01-arc-reads-duckdb-steps-with-duckdbs-own-parser.md`

**Interfaces:**
- Consumes: Tasks 1 to 4.
- Produces: fork-free `arcform` branch with docs folded, clean `roborev` branch review, and green CI ready for merge.

- [ ] **Step 1: Build the branch `arc` binary and run the 133-operation DuckDB proof corpus check**

Run the Meridian operations catalogue's lineage proof corpus against this branch's built `arc` binary and released DuckDB v2.0.0. Inspect every proof's `read_by` and unread statements; if any proved DuckDB statement unexpectedly falls back or goes unread because of an unframed DuckDB form, frame it in `src/duckdb_lineage.rs` with a recorded unit test and re-run until clean.

- [ ] **Step 2: Fold outcomes and rulings into `docs/ARCHITECTURE.md` and `CHANGELOG.md`, and remove spec/plan**

- Update `docs/ARCHITECTURE.md` ("Reading a step's SQL" and "Runtime dependencies") to reflect upstream `sqlparser` `0.64`, removal of `arcform-sqlparser` and `ARC_SQL_READER`, the new DuckDB frames (`WITH ... PIVOT`, `DROP`, `CREATE FUNCTION`/`MACRO`, `CALL`, `ATTACH`/`DETACH`), direct DuckDB-reader coverage in `tests/reader_parity.rs`, and `manifest.engine` dialect routing, including the design rulings in plain public-repo terms.
- Add a concise `CHANGELOG.md` entry under Unreleased.
- Delete the spec and plan files from `docs/superpowers/`.

- [ ] **Step 3: Run the full verification gate**

Run:
```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --features mcp
ARC_DUCKDB_RECORD_BIN="$DUCKDB_LIB_DIR/duckdb" cargo test --test reader_parity --test duckdb_reader_switch -- --include-ignored
```
Expected: PASS (0 warnings, 0 failures across all unit, integration, MCP, and real-DuckDB tests).

- [ ] **Step 4: Commit and run branch review**

```bash
git add docs/ CHANGELOG.md src/
git commit -m "Fold DuckDB parser switch outcomes into architecture docs and changelog"
```
Run `roborev review --branch --wait`, address any Medium+ findings, close the review, push, and verify PR checks are green.

---

### Task 6: Post-merge update and proof re-measurement in the operations catalogue repo

**Files:**
- Modify (in the operations catalogue repository, after the `arcform` PR merges to `main`): lineage proof runner (`measure.py`, `compare.py`, `README.md`, `tests/test_lineage_measure.py`) and recorded measurement files (`results.jsonl`, `binary.json`).

**Interfaces:**
- Consumes: merged `arcform` `main` binary (Task 5) built against released DuckDB v2.0.0.
- Produces: updated proof runner without `ARC_SQL_READER` assumptions, green `pytest`, and freshly measured 133-proof lineage counts committed in a pull request in that repository.

- [ ] **Step 1: Verify the `arcform` PR has merged to `main`**

Do not start until the `arcform` PR from Task 5 is merged.

- [ ] **Step 2: Update the lineage proof runner and its tests for default-DuckDB `arc`**

Remove the runner's assumption that `ARC_SQL_READER` unset selects `sqlparser` and that `ARC_SQL_READER=duckdb` is required; record `"duckdb"` as the default reader when measuring `arc`. Update `tests/test_lineage_measure.py` accordingly.

- [ ] **Step 3: Re-run the 133-operation proof corpus on released DuckDB 2.x and verify tests pass**

Run the lineage measurement against the merged `arc` binary + released DuckDB v2.0.0, verify all proof counts and `pytest tests/test_lineage_measure.py` pass, open the PR, run `roborev review --branch --wait`, and wait for green CI.
