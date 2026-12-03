# Reading DuckDB Steps with DuckDB's Own Parser

**Date:** 2026-12-01  
**Status:** Approved (2026-12-01)  
**Size:** Project

## Intent and why

For DuckDB SQL, `arc` should learn what a step reads and writes from DuckDB's own parse of the SQL, and never maintain custom DuckDB grammar patches inside a forked third-party SQL parser. For other SQL dialects (Postgres, BigQuery, Redshift, and similar engines used to extract data for pipelines), `arc` should use upstream `sqlparser-rs` directly.

Since `arc` v0.2.2, DuckDB 2.0's own reader (`src/duckdb_lineage.rs`, built on DuckDB's `sql_tokenize` and `json_serialize_sql`) has been the default for the asset graph and extension/setting refusals. However, four remnants of the transition still tie `arc` to the old parser:

1. `Cargo.toml` still depends on a vendored fork of `sqlparser` 0.55.0 (`vendor/sqlparser-0.55.0/`, published separately as `arcform-sqlparser`) carrying seven Meridian-authored DuckDB grammar patches, plus bespoke CI and release checks to keep that fork published in lockstep.
2. A handful of DuckDB statements in the repository's own examples and fixtures still fall back to that fork because `src/duckdb_lineage.rs` does not frame them yet, most notably `CREATE OR REPLACE TABLE ... AS WITH ... PIVOT ...` in `examples/brewtrend/models/trending.sql`.
3. The transition escape hatch `ARC_SQL_READER=sqlparser` still exists, forcing `tests/reader_parity.rs` to run `sqlparser-rs` over DuckDB SQL and maintain a growing exception table of upstream parser gaps.
4. `src/introspect.rs` ignores `manifest.engine` and always invokes DuckDB's reader, even when a manifest declares a non-DuckDB engine.

Removing the vendored fork, closing those remaining DuckDB reader gaps, dropping `ARC_SQL_READER=sqlparser`, and wiring non-DuckDB `engine:` routing finishes the switch to DuckDB's own parser cleanly and prepares `arc` for tools that display per-statement lineage of hand-written Protocols.

## Goals

- **Zero custom DuckDB grammar in `sqlparser`.** Delete `vendor/sqlparser-0.55.0/`, `scripts/check_fork_published.py`, and all `arcform-sqlparser` packaging, CI, and release steps, and depend on upstream `sqlparser` (`0.64.x`, the latest release on crates.io).
- **Zero fallback on repository DuckDB SQL.** Teach `src/duckdb_lineage.rs` to frame `WITH ... PIVOT` (both standalone and inside `CREATE TABLE|VIEW ... AS`) and the remaining utility/DDL forms (`CREATE FUNCTION`, `CREATE MACRO`, `DROP`, `CALL`, `ATTACH`, `DETACH`) so every statement across `examples/` and `tests/fixtures/` is read with `read_by: "duckdb"`.
- **Single DuckDB reader path, with safe fallback kept.** Remove `ARC_SQL_READER` (`duckdb` / `sqlparser` override) while retaining upstream `sqlparser-rs` as the per-statement safety net when DuckDB's reader marks a statement `Unread` and as the offline reader outside `arc run` when no DuckDB 2 binary is installed.
- **Direct verification of DuckDB's reader.** Replace the DuckDB-vs-sqlparser comparison in `tests/reader_parity.rs` with a direct verification suite over every `.sql` file in `examples/` and `tests/fixtures/` asserting `read_by == "duckdb"` and pinned expected reads/produces.
- **Dialect routing for non-DuckDB Protocols.** Route SQL introspection by `manifest.engine`: `"duckdb"` (case-insensitive) uses DuckDB's reader; any other engine routes directly to upstream `sqlparser-rs` using the matching built-in dialect (`postgres`/`postgresql`, `bigquery`, `redshift`, `sqlite`/`sqlite3`, `snowflake`, `mysql`, and `GenericDialect` for any other name) without starting DuckDB.
- **End-to-end verification on the DuckDB proof corpus.** Update the Meridian operations catalogue's lineage proof runner for default-DuckDB `arc` (without `ARC_SQL_READER`) and re-run the proof count against released DuckDB 2.x and the fork-free `arc` binary.

## Non-goals

- **No change to step execution.** `arc` continues executing DuckDB SQL steps via the DuckDB command line and keeping its shell-framing layer (`cli_lines`, `sql_is_complete`, `cli_batches`) in `src/engine.rs`.
- **No upstream PRs for the deleted fork patches.** The DuckDB grammar additions in `vendor/sqlparser-0.55.0/MERIDIAN_PATCH.md` are deleted without drafting upstream pull requests (git history preserves them if ever needed).
- **No multi-engine step execution.** Non-DuckDB `engine:` values gain SQL introspection routing only; executing SQL steps against Postgres, BigQuery, Redshift, or SQLite remains separate future work.
- **No write-kind (`creates` vs `mutates`) redesign.** Classifying `UPDATE`, `DELETE`, and `MERGE` write kinds is handled in parallel work on hand-written Protocol reading; this design keeps `src/duckdb_lineage.rs` changes cleanly disjoint.
- **No changes to `arc`'s public library surface (`tests/public_surface.rs`).** `introspect` remains private (`mod introspect;`), so `default-features = false` exports stay unchanged.

## Anti-goals

- **Silent lineage loss on `brewtrend` or other DuckDB examples.** Deleting the fork must never leave `CREATE TABLE ... AS WITH ... PIVOT` or any existing example statement unread or missing an asset edge.
- **Starting DuckDB for a non-DuckDB Protocol.** Introspecting a Protocol with `engine: postgres` or `engine: bigquery` must never spawn a DuckDB process or emit a "no DuckDB 2 answered" warning.
- **Regressing `DROP` tracking.** Framing `DROP TABLE` / `DROP VIEW` in `src/duckdb_lineage.rs` must record `destroys` just as `sqlparser-rs` does, rather than silently treating `DROP` as `NoData`.
- **Breaking offline unit tests.** Library unit tests (`cargo test --lib`) must continue running without a `duckdb` binary on `PATH`, using `test_reading::with` for recorded DuckDB answers and upstream `sqlparser-rs` for dialect/fallback unit tests.

## Constraints

- **DuckDB 2.0 release library and CLI:** Development and CI tests run against the official DuckDB v2.0.0 shared library (`DUCKDB_LIB_DIR`) and release CLI (`ARC_DUCKDB_RECORD_BIN`).
- **One DuckDB process per file:** Framing `WITH ... PIVOT` must feed all CTE queries into the single existing `ask.trees(&texts)` call in `read_step_with`, never spawning extra DuckDB processes per CTE.
- **Public repository hygiene:** No private planning references, private repository names, or local filesystem paths may appear in `arcform`'s tracked files, commit messages, or pull request descriptions.
- **Backward-compatible run contracts:** The run contract's `read_by` values (`"duckdb"`, `"sqlparser"`, `"nothing"`) and `byte_range` format stay unchanged.

## Approaches considered

Two alternatives were ruled out up front: keeping a stripped copy of `vendor/sqlparser-0.55.0` (pointless once Meridian carries zero patches), and replacing `sql_tokenize` + `json_serialize_sql` with DuckDB's C API `duckdb_v2_parse_sql` (measured earlier as splitting statements only without exposing table references, and outside the CLI-boundary scope).

Two viable approaches remained for replacing the vendored fork:

| Approach | Summary | Trade-offs |
|---|---|---|
| **Approach A: Upstream `sqlparser` 0.55** | Swap `arcform-sqlparser = "=0.55.0"` for upstream `sqlparser = "0.55"` in place. | Minimal diff (only 3 AST match arms in `src/introspect.rs` plus fork unit tests), low risk, but leaves `arc` pinned on an older `sqlparser` release when non-DuckDB dialects start getting wired up. |
| **Approach B: Latest upstream `sqlparser` (`0.64.x`)** *(Chosen)* | Delete the fork and upgrade straight to the latest crates.io `sqlparser` release (`0.64.0`) in the same change. | Adapts `src/introspect.rs`'s AST visitor to upstream changes between `0.55` and `0.64` in this PR, in exchange for current Postgres, BigQuery, Redshift, SQLite, Snowflake, MySQL, and DuckDB grammar immediately and avoiding a second `sqlparser` churn pass later. |

Hugh selected **Approach B** on 2026-12-01.

## Design

### 1. Replace `arcform-sqlparser` with upstream `sqlparser` 0.64

- **Dependency swap (`Cargo.toml`):** Replace `sqlparser = { package = "arcform-sqlparser", version = "=0.55.0", path = "vendor/sqlparser-0.55.0", features = ["visitor"] }` with `sqlparser = { version = "0.64", features = ["visitor"] }`, and update `Cargo.lock`.
- **Delete vendored fork and fork tooling:**
  - Remove `vendor/sqlparser-0.55.0/` in full.
  - Remove `scripts/check_fork_published.py`.
  - Remove the `arcform-sqlparser` version-pin check, self-test, dry-run publish, and tarball `[patch.crates-io]` workaround from `.github/workflows/ci.yml`.
  - Remove the `arcform-sqlparser` publish/check step from `.github/workflows/release.yml` so `publish-crates` publishes only `arcform`.
  - Remove the `arcform-sqlparser` fixture/check references in `scripts/check_release_tag.py` (if any assert on the fork entry) and update `Cargo.toml` comments and `docs/ARCHITECTURE.md` accordingly.
- **Adapt `src/introspect.rs` and tests to `sqlparser` 0.64:**
  - Remove the three fork-only AST arms (`CopyOption::DuckDbOption`, `SetExpr::Pivot`, `SetExpr::Unpivot`) and delete `sqlparser_copy_options()`, which matched only `CopyOption::DuckDbOption` (upstream `sqlparser` 0.64 accepts PostgreSQL `COPY` options only; DuckDB `COPY` directory-writing options such as `PARTITION_BY`, `PER_THREAD_OUTPUT`, `FILE_SIZE_BYTES`, `ROW_GROUPS_PER_FILE`, and `KV_METADATA` are read by `src/duckdb_lineage.rs`, and `COPY` in `sqlparser` classifies targets as `Remote` or `File` via `read_path_kind` / `AssetKind::File` without a second DuckDB option scanner).
  - Update `extract_from_statement`, `extract_inputs_from_query`, `extract_inputs_from_set_expr`, `extract_inputs_from_table_factor`, and `object_name_to_string` for any AST structural changes between `0.55` and `0.64` (preserving exact extraction semantics for `CREATE TABLE`, `CREATE VIEW`, `INSERT`, `COPY`, `DROP`, `ALTER TABLE`, `ALTER VIEW`, `MERGE`, `SELECT`/CTEs/subqueries/table functions).
  - Migrate the ~27 `cargo test --lib` tests (`src/runner.rs`, `src/asset.rs`, `src/introspect.rs`) that previously relied on `#[cfg(test)]` falling back to the forked `sqlparser` for DuckDB `COPY` options, `PIVOT`, or `lambda x:` onto recorded DuckDB v2.0.0 answers via `test_reading::with(test_reading::recorded, ...)` (adding the needed recorded fixtures to `recorded_steps` in `src/duckdb_lineage.rs`).
  - Delete `parquet_export_sql_parses_under_the_duckdb_dialect` in `src/operator.rs` (which explicitly pinned the vendored fork's `KV_METADATA` patch; `parquet_export` runs through DuckDB's reader in production) and remove the fork-only `sqlparser::Parser` grammar unit tests (`InstallRepository`, `CopyOption::DuckDbOption`, colon-lambda parser checks) from `tests/duckdb_statement_forms.rs`, while keeping every real `arc run` integration test verifying DuckDB's reader handles `INSTALL ... FROM`, `FORCE INSTALL`, empty `COPY` options, multi-arg `PRAGMA`, and `SET VARIABLE`.

### 2. Frame the remaining DuckDB forms in `src/duckdb_lineage.rs`

`Frame` currently holds `query: Option<String>`. Generalising it to `queries: Vec<String>` plus `with: Vec<String>` and `destroys: Vec<Relation>` lets a single statement pass multiple CTE subqueries into the existing single `ask.trees(&texts)` call without adding any DuckDB process:

- **`WITH ... PIVOT` / `CREATE TABLE|VIEW ... AS WITH ... PIVOT`:**
  - Add a token framing helper `with_pivot(w: &mut Words) -> Option<Frame>` that parses:
    `WITH [RECURSIVE] <ident> [(<cols>)] AS [[NOT] MATERIALIZED] (<cte_query>) [, ...]`
    followed by `PIVOT` / `UNPIVOT` / `PIVOT_WIDER` / `PIVOT_LONGER` and calls the existing `pivot(w)` helper.
  - Each `<cte_query>` is pushed into `Frame.queries` (to be serialised by DuckDB's `json_serialize_sql` in the same batch), each `<ident>` is pushed into `Frame.with`, and if `pivot(w)` itself yields a parenthesised subquery it is also pushed into `Frame.queries`.
  - Call this helper in two places:
    1. From `frame()` when a statement opens with `WITH` (only succeeds if a `PIVOT`/`UNPIVOT`/`PIVOT_WIDER`/`PIVOT_LONGER` follows the CTE list; normal `WITH ... SELECT` returns `None` and is already handled directly by DuckDB's top-level `json_serialize_sql` tree).
    2. From `create()` after `AS` when the query body opens with `WITH` or a `PIVOT` keyword (if `WITH` is followed by `SELECT`, it falls back cleanly to passing the whole `WITH ... SELECT` text as one `query` to `json_serialize_sql`, unchanged from today).
  - In `read_statement()`, walk the tree of every held query in `Frame.queries` (if any held query fails to serialise, mark the statement `Form::Unread` as today), merge their `reads`, `calls`, and `with`, and include `frame.with` in `statement.with` so `duckdb_statement()` in `src/introspect.rs` filters CTE names (like `install_counts`) out of `inputs` while keeping base tables (like `categories`).
  - Also ensure `CREATE TABLE ... AS PIVOT t ON ...` (already tested in `duckdb_lineage.rs`) continues to work identically through the same path.
- **Utility and DDL forms currently falling back:**
  - **`CREATE [OR REPLACE] [TEMP|TEMPORARY|LOCAL|GLOBAL] FUNCTION|MACRO ...`:** Framed in `create()` as `Form::NoData` (unless it is `CREATE MACRO ... AS TABLE <query>`, which can optionally extract the table macro's query or stay `Form::NoData`; see "Calls made on Hugh's behalf").
  - **`DROP [TABLE|VIEW] [IF EXISTS] <name> [, <name> ...]`:** Add `Form::Drop` (with `destroys: Vec<Relation>`) so `duckdb_statement()` populates `assets.destroys`, matching `sqlparser-rs`'s `Statement::Drop` handling. Other `DROP` kinds (`DROP MACRO`, `DROP FUNCTION`, `DROP INDEX`, `DROP SCHEMA`, `DROP SEQUENCE`, `DROP TYPE`, `DROP SECRET`, `DROP DATABASE`) frame as `Form::NoData`.
  - **`CALL ...`:** Frame as `Form::NoData` (matching `sqlparser-rs`, which extracts no table assets from `Statement::Call`).
  - **`ATTACH ...` and `DETACH ...`:** Add `"attach"` and `"detach"` to `NO_DATA` so DuckDB `ATTACH 'ducklake:...' AS open (DATA_PATH 'dist/', READ_ONLY)` frames cleanly as `Form::NoData` instead of failing both readers and emitting an unread-statement warning.
- **Per-statement safety fallback stays:** If DuckDB's reader returns `Form::Unread(_)` or `Form::NotParsed(_)` on any other statement form, `duckdb_step()` in `src/introspect.rs` continues to try upstream `sqlparser-rs` (with `DuckDbDialect`) and falls back to `ReadBy::Nothing` + warning if that also fails.

### 3. Drop `ARC_SQL_READER` and replace `tests/reader_parity.rs`

- **Remove `ARC_SQL_READER`:**
  - Delete `SQL_READER_ENV`, `DUCKDB_READER`, `SQLPARSER_READER`, `Reader`, `reader()`, and `check_reader()`'s env check in `src/introspect.rs`.
  - Update `src/error.rs`, `src/asset.rs`, `src/contract.rs`, and `src/introspect.rs`'s warning text (`unreadable_warning` no longer suggests `ARC_SQL_READER=sqlparser`).
  - Update `tests/duckdb_reader_switch.rs` to keep the DuckDB 2.0 refusal, missing-binary, and fallback tests while removing the `ARC_SQL_READER` override and invalid-env-value tests.
  - Remove `ARC_SQL_READER` env references from `tests/agent_mode.rs`, `tests/engine_contract.rs`, `tests/vetted_extensions.rs`, and `docs/ARCHITECTURE.md`.
- **Replace `tests/reader_parity.rs` with direct DuckDB-reader verification:**
  - Rename or rewrite `tests/reader_parity.rs` (keeping it `#[ignore]`d on `ARC_DUCKDB_RECORD_BIN` so CI's build job runs it with `--include-ignored` just as today).
  - For every `.sql` file under `examples/` and `tests/fixtures/` (skipping `build/`):
    1. Run `arc run` with a failing first step (the existing no-execution contract harness) against the real DuckDB 2.0 CLI.
    2. Assert every statement's contract `read_by` is `"duckdb"` (no silent fallback to `"sqlparser"` or `"nothing"`), failing immediately if any new fixture or example falls out of DuckDB's reader.
    3. Pin expected produces/reads for representative multi-statement files (including `examples/brewtrend/models/trending.sql` proving `installs` reads `categories` and produces `installs`, `examples/code-lists/models/catalog.sql` and `validate.sql`, and `tests/fixtures/open_analytics/edgar_gleif/models/*.sql`) so regressions in table extraction are caught directly rather than by comparing against `sqlparser-rs`.

### 4. Route SQL introspection by `manifest.engine`

- **New entry point in `src/introspect.rs`:**
  - Add `pub fn read_sql_for_engine(sql: &str, engine: &str) -> StepSql` (or `Result<StepSql, String>` if any error path remains; once `ARC_SQL_READER` validation is gone, `read_sql_for_engine` is infallible and returns `StepSql` directly!).
  - Keep `read_sql(sql: &str) -> StepSql` as a convenience wrapper calling `read_sql_for_engine(sql, "duckdb")` for DuckDB-only callers (such as `bridge.rs` tests and DuckDB-specific hooks/breaks where the engine is known to be DuckDB).
  - Routing rule (case-insensitive on trimmed `engine`):
    - `"duckdb"` -> DuckDB's reader (`from_duckdb`, with upstream `sqlparser-rs` `DuckDbDialect` per-statement and offline fallback).
    - `"postgres"` | `"postgresql"` -> `sqlparser_step_with_dialect(sql, &PostgreSqlDialect {})`
    - `"bigquery"` -> `sqlparser_step_with_dialect(sql, &BigQueryDialect {})`
    - `"redshift"` -> `sqlparser_step_with_dialect(sql, &RedshiftSqlDialect {})`
    - `"sqlite"` | `"sqlite3"` -> `sqlparser_step_with_dialect(sql, &SQLiteDialect {})`
    - `"snowflake"` -> `sqlparser_step_with_dialect(sql, &SnowflakeDialect {})`
    - `"mysql"` -> `sqlparser_step_with_dialect(sql, &MySqlDialect {})`
    - Any other value -> `sqlparser_step_with_dialect(sql, &GenericDialect {})`
  - Non-DuckDB paths never call `duckdb_reading`, never emit the "no DuckDB 2 answered" warning, and record `ReadBy::Sqlparser` (or `ReadBy::Nothing` on parse failure).
  - Note on byte ranges for non-DuckDB steps: `sqlparser_step_with_dialect` uses `statement_byte_ranges(sql)` directly (without DuckDB CLI dot-command / `#` batch stripping from `engine::cli_batches_mapped`), so Postgres `#` operators or non-DuckDB comments are not mangled by DuckDB shell rules.
- **Thread `manifest.engine` through all callers:**
  - `src/asset.rs` (`AssetGraph::build`): pass `&manifest.engine`.
  - `src/contract.rs` (per-step SQL contract recording): pass `&manifest.engine`.
  - `src/check.rs` (check/measure single-query validation): pass `&manifest.engine`.
  - `src/protocol_test/plan.rs` (hooks and breaks): pass `&manifest.engine`.
- **Tests:** Section 4 wires `manifest.engine` dialect selection into the existing `extract_from_statement` and `object_name_to_string` rules without adding new dialect-specific AST statement extractors (such as Redshift `UNLOAD` string re-parsing) or new identifier-splitting rules (such as splitting a single BigQuery `` `project.dataset.table` `` token). Add unit and asset-graph tests proving that `engine: postgres`, `engine: bigquery`, `engine: redshift`, `engine: sqlite`, `engine: snowflake`, `engine: mysql`, and an unknown engine (e.g. `engine: custom`) parse dialect-specific `SELECT`/`CREATE`/`COPY` syntax (for example Postgres `DISTINCT ON` and `::type`, BigQuery separately backtick-quoted `` `my_project`.`my_dataset`.`orders` `` and `STRUCT<...>`, Redshift dialect `SELECT`/`CREATE`, SQLite `[bracket]` identifiers, Snowflake `v:a::string`, and MySQL backtick identifiers), extract the expected reads/produces under existing rules, record `ReadBy::Sqlparser`, and never spawn DuckDB or emit DuckDB warnings.

### 5. Verification on the DuckDB proof corpus

Verification against Meridian's 133-operation DuckDB proof corpus happens in two stages:

1. **Pre-merge check (before opening the `arcform` PR):** Run the proof corpus against this branch's fork-free `arc` binary and released DuckDB 2.x to verify that every proved statement parses and extracts lineage without falling back to `sqlparser-rs`; if any proved statement reveals an unframed DuckDB form, frame it in `src/duckdb_lineage.rs` on this branch before the PR is marked ready.
2. **Post-merge closing task (in the operations catalogue repository):** Once the `arcform` PR merges to `main`, update the catalogue's lineage proof runner and its tests for default-DuckDB `arc` (removing its old assumption that `ARC_SQL_READER` unset meant `sqlparser` and `ARC_SQL_READER=duckdb` selected DuckDB), re-run the proof corpus against the merged `arc` binary, and commit the refreshed measurement there.

## Calls made on Hugh's behalf

- **Accept offline fallback degradation for DuckDB-only `COPY` options rather than building a second parser.** Once `CopyOption::DuckDbOption` is removed, `sqlparser_copy_options()` is dead code and deleted; DuckDB `COPY` options (`PARTITION_BY`, `PER_THREAD_OUTPUT`, `KV_METADATA`, etc.) are read by `src/duckdb_lineage.rs` with DuckDB 2.0, and the ~27 `cargo test --lib` unit tests that relied on the forked offline fallback migrate onto `test_reading::with(test_reading::recorded, ...)`.
- **Keep Section 4 to dialect routing over existing extraction rules.** Non-DuckDB `engine:` routing selects the matching upstream `sqlparser` dialect and feeds its AST through the existing `extract_from_statement` and `object_name_to_string` rules, without introducing new Redshift `UNLOAD` recursive re-parsing or custom BigQuery single-token identifier splitting.
- **Run the 133-operation proof corpus pre-merge as a check, then commit the updated runner and counts post-merge.** Running the corpus against this branch's binary before opening the PR catches any remaining DuckDB framing gaps early, while keeping the operations catalogue's own PR cleanly sequenced after `arcform` merges.
- **Make `read_sql_for_engine` infallible (`-> StepSql` instead of `-> Result<StepSql, String>`).** Previously the only `Err` came from an invalid `ARC_SQL_READER` value; with `ARC_SQL_READER` removed, returning `StepSql` simplifies every caller and deletes dead `Error::SqlReader` plumbing.
- **Keep DuckDB CLI batch stripping (`cli_batches_mapped`) only for DuckDB steps, not non-DuckDB engines.** Non-DuckDB SQL (such as Postgres `#` operators or non-DuckDB line comments) uses plain lexical `statement_byte_ranges` rather than DuckDB's shell `#` and dot-command rules.
- **Frame `CREATE MACRO` and `CREATE FUNCTION` as `Form::NoData`.** Neither creates a table or view asset in the graph; a table macro's referenced tables are read when a step calls the macro, not at definition time.
- **Frame `DROP TABLE` / `DROP VIEW` with `Form::Drop` (recording `destroys`), and all other `DROP` objects (`MACRO`, `FUNCTION`, `INDEX`, `SCHEMA`, `SECRET`, `SEQUENCE`, `TYPE`, `DATABASE`) as `Form::NoData`.** Preserves existing `SqlAssets.destroys` behaviour without leaking non-table object drops into asset destruction.
- **Frame `ATTACH` and `DETACH` as `Form::NoData` rather than `Unread`.** Matches `sqlparser-rs` (which extracts no assets from `ATTACH`), eliminates the two spurious unread-statement warnings in `examples/code-lists/models/catalog.sql` and `validate.sql`, and keeps `read_by: "duckdb"` at 100% across the repo.
- **Ignore `ARC_SQL_READER` silently rather than refusing if set.** Once the override is removed, `arc` should not fail if a stale shell environment or external script still has `ARC_SQL_READER=duckdb` exported.

## Left to the builder

- Exact `sqlparser` `0.64.x` patch version resolved in `Cargo.lock` and exact AST pattern updates required in `src/introspect.rs` for `0.55 -> 0.64`.
- Whether to keep the rewritten DuckDB-reader verification test at `tests/reader_parity.rs` or rename it (for example `tests/duckdb_reader_coverage.rs`), provided CI runs it with `--include-ignored` against `ARC_DUCKDB_RECORD_BIN`.
- Helper factoring inside `src/duckdb_lineage.rs` for `with_pivot`, `drop`, and `create`, and exact recorded test fixtures added to `recorded_steps` in `src/duckdb_lineage.rs` for offline unit tests.
- Exact `CHANGELOG.md` and `docs/ARCHITECTURE.md` edits (folded before the branch is marked ready).
