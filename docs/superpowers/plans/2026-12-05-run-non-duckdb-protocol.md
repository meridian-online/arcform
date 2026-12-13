# Run a Non-DuckDB Protocol on Its Own Engine Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Enable `arc run`, `arc test`, `arc protocol read`, `arc sql query`, and `arc table describe` to work with engine-neutral `connections:`, per-step remote-dialect passthrough (`connection:`), and top-level non-DuckDB `engine:` shorthand on a DuckDB-hub execution model, removing `Manifest::refuse_engine_arc_cannot_run`.

**Architecture:** `arcform.yaml` stays DuckDB-centred (`engine: duckdb` default) and gains an engine-neutral `connections:` block plus optional per-step `connection: <name>`, with top-level `engine: <other>` acting as a single-connection shorthand for independent remote extracts into local DuckDB. A pure module `src/connection.rs` owns the connection schema, per-engine descriptor table, `connection_prelude` SQL/env generator (exported via `arcform::spec` for downstream tools), and `sqlparser-rs` passthrough query extractor; `asset.rs`, `runner.rs`, `check.rs`, `protocol_test/`, `inspect.rs`, and `contract.rs` consume that single source of truth.

**Tech Stack:** Rust (edition 2024), `duckdb = "=1.20001.0"` (DuckDB 2.0.1 CLI and linked library; arc still accepts a 2.0.0 CLI), `sqlparser` 0.64.x, `serde` / `serde_yaml` / `serde_json`, `indexmap`, `sha2`, `dotenvy`, `tempfile`.

**Spec:** `docs/superpowers/specs/2026-12-05-run-non-duckdb-protocol-design.md`

## Global Constraints

- The linked DuckDB is `2.0.1` and the oldest CLI arc accepts is `2.0.0` (`>=2.0, <3`); `arc` runs real unmodified DuckDB releases and never persists `ATTACH` across processes.
- Connection names match `[a-z][a-z0-9_]*` and must not be `memory`, `temp`, `system`, `main`, or `manifest.name`; implicit top-level `engine: <other>` alias is `_engine`.
- No inline secret values in `arcform.yaml` (`#[serde(deny_unknown_fields)]` on `Connection`, valid env-var names `[A-Za-z_][A-Za-z0-9_]*` under `credentials:`, and `contract::is_secret_key` refused in `options:`).
- Credentials resolve in `dotenv:` order then process environment; declared `credentials:` slots fail fast in `Strict` mode while omitted slots allow ambient auth; secrets go into `CREATE TEMP SECRET` or child env vars, never into `ATTACH` connection strings, run records, history, or published copies.
- `arcform::spec` stays strictly pure (no execution, no database open, no disk writes, no network) and every new module, exported symbol, `impl` block, and derive must be registered in `tests/public_surface.rs`.
- `manifest.db` always remains the Protocol's local DuckDB working database (`Manifest::db_path`, `protocol_db_path`, `arc test`); `engine: sqlite` never overloads `db:`.
- Existing `engine: duckdb` Protocols without `connections:` behave identically, start no extra DuckDB processes, and keep `contract_version` backward-compatible on read.
- Community connection extensions (`bigquery`, `snowflake`) remain gated by `src/vetted_extensions.json` and `manifest.extensions:` SHA-256 pins; vendor-signed repository extensions (`athena`, `redshift`) remain gated by pinned public keys and DuckDB `>=2.0.1`. No `aws.amazon.com` key is pinned in this change, so both stay refused before step 1 on every DuckDB version: on a `2.0.0` CLI the refusal names the `>=2.0.1` requirement, and on `2.0.1` or later it says arc has pinned no public key for the AWS extension repository yet. The pinned-repository table is the repository admission `src/engine.rs` already holds for Query.Farm, generalised, not a second path beside it.
- Line numbers under each task's **Files** were taken before the branch caught up with `main`; treat them as hints and find the code by name.
- Development builds require DuckDB 2.0.1 release `DUCKDB_LIB_DIR`, `DYLD_LIBRARY_PATH` (or `LD_LIBRARY_PATH`), and release `duckdb` first on `PATH`; run one `cargo` build at a time.

## Review Focus

1. **Escaping quotes, dollar signs, and semicolons in passthrough SQL:** A remote query containing single-quoted literals, doubled quotes (`'O''Brien'`), dollar-quoted Postgres strings, or a trailing semicolon must be escaped verbatim into `postgres_query('<conn>', '...')` without corrupting syntax or breaking out of the SQL string literal. (Pinned in Task 3.)
2. **CTAS passthrough with leading comments, CTEs, and schema-qualified target:** A `connection:` file containing `-- comment\nCREATE OR REPLACE TABLE analytics.recent_orders AS WITH base AS (...) SELECT * FROM base;` must extract bare local target `recent_orders` and send the exact `WITH base AS (...) SELECT * FROM base` slice verbatim without reformatting vendor dialect syntax. (Pinned in Task 3.)
3. **Secret values appearing in DuckDB stderr on connection failure:** If a DuckDB process echoes a secret value on stderr when a connection step fails, `arc run` must scrub that secret from `Error::StepFailed`, the local run record, and `ARC_TEST_ERROR_FILE`, and `public_record` must still refuse any leaked secret. (Pinned in Task 5.)
4. **Same bare table name across local DuckDB and multiple attached remote connections:** A DuckDB SQL step joining `app_db.public.orders`, `warehouse.raw.orders`, and local `orders` must keep all three distinct in `AssetGraph` (no false collision or cycle), and `arc table describe orders` must describe only the local `orders` table in `current_database()`. (Pinned in Task 4 and Task 7.)
5. **Offline read-only inspection with missing remote credentials or uninstalled extensions:** Running `arc table describe recent_orders` or `arc sql query "SELECT count(*) FROM recent_orders"` when `PG_PASSWORD` is unset and `postgres` is not installed must succeed for local tables, while querying `SELECT * FROM app_db.orders` must fail with an error naming `app_db` and the missing `PG_PASSWORD` or extension. (Pinned in Task 7.)

---

## File Structure

- **Create `src/connection.rs`:** Owns `ConnectionType`, `Connection`, `ConnectionDescriptor`, `RequiredExtension`, `PreludeMode`, `PreludeOptions`, `PreludeTempFile`, `SkippedConnection`, `ConnectionPrelude`, `PassthroughQuery`, `connection_prelude(...)`, `extract_passthrough_query(...)`, `render_passthrough_sql(...)`, validation helpers, and ambient-secret enumeration.
- **Modify `src/lib.rs`:** Declare `mod connection;`.
- **Modify `src/manifest.rs`:** Add `Manifest.connections` and `Step.connection`, run connection validation in `Manifest::validate`, and delete `Manifest::refuse_engine_arc_cannot_run` (in Task 5).
- **Modify `src/spec.rs` & `tests/public_surface.rs`:** Re-export the pure connection types and `connection_prelude` through `arcform::spec` and update the frozen module/symbol/derive tables.
- **Modify `src/engine.rs`:** Add pinned vendor-signed extension repository allowlist, capability checks for `ConnectionPrelude.required_extensions`, prelude `skipped_installs` recording, and prelude-aware SQL execution (supporting `0600` temp prelude + `temp_files` + `env_vars` + stderr scrubbing).
- **Modify `src/introspect.rs` & `src/asset.rs`:** Pass connection catalog metadata into SQL reading and `AssetGraph::build_with_sql`; preserve remote `<conn>.<table>` qualifiers as `AssetKind::Remote`; map local file-backed connections to `AssetKind::File`; recognise direct `*_query` calls; enforce the multi-step local-table reference guard on passthrough steps; enforce dialect parity on runnable engines.
- **Modify `src/protocol_reading.rs`:** Expose `connections` on `ProtocolReading` and `connection` on `StepReading`; align check/measure/hook dialect selection with `arc run`.
- **Modify `src/check.rs`:** Support DuckDB dialect by default on runnable engines and passthrough wrapping when `step.connection` is `Some`.
- **Modify `src/runner.rs` & `src/contract.rs`:** Run pre-run connection capability + credential + extension-pin checks, execute SQL/passthrough/check/measure/hook steps with `ConnectionPrelude`, fold non-secret connection hashes into step config hashes, scrub secrets from stderr and extend `record_secrets`, and emit `run.engine.connections` and `StepEntry.connection`.
- **Modify `src/protocol_test/mod.rs`, `src/protocol_test/plan.rs`, `src/protocol_test/run.rs`:** Replace `refuse_engine_arc_cannot_run`, refuse unfixtured remote-connection steps/hooks and out-of-folder local DB paths, and support table fixtures (`.csv`/`.tsv`/`.parquet`/`.json`/`.jsonl`/`.ndjson`/`.xlsx`) replacing single-table remote-connection steps with generated local DuckDB SQL in test copies.
- **Modify `src/inspect.rs`:** Attach available connections in `BestEffort` + `force_read_only` + `include_install: false` mode on read-only open, augment skipped-catalog errors, and scope `find_table` to `current_database()`.
- **Create `tests/connections.rs`:** End-to-end integration tests with real SQLite + DuckDB 2.0, `arc test` table fixtures, and mock-`Engine` verification for all remote connection types.
- **Modify `docs/ARCHITECTURE.md`, `docs/VETTED_EXTENSIONS.md`, `CHANGELOG.md`:** Document connections, passthrough execution, vendor repository pinning, and table fixtures.

---

### Task 1: Connection Schema, Manifest Validation, and `arcform::spec` Registration

**Files:**
- Create: `src/connection.rs`
- Modify: `src/lib.rs:39-82`
- Modify: `src/manifest.rs:48-132`, `src/manifest.rs:255-340`, `src/manifest.rs:620-875`
- Modify: `src/spec.rs:50-160`
- Modify: `tests/public_surface.rs:48-160` (and its `MODULE_FILES` / `DERIVES` / `PUB_ITEMS` tables)

**Interfaces:**
- Consumes: `crate::manifest::check_protocol_name`, `crate::contract::is_secret_key`, `crate::error::Error`.
- Produces:
  - `pub enum ConnectionType { Postgres, Mysql, Sqlite, Duckdb, Ducklake, Motherduck, Bigquery, Snowflake, Athena, Redshift }` with `#[serde(rename_all = "lowercase")]`, `ConnectionType::from_engine_name(name: &str) -> Option<Self>` (accepting `postgresql` -> `Postgres`, `sqlite3` -> `Sqlite`), `ConnectionType::canonical_name(self) -> &'static str`, `ConnectionType::dialect_name(self) -> &'static str`, `ConnectionType::is_local_file(&self, path: Option<&str>) -> bool`.
  - `pub struct Connection { pub r#type: ConnectionType, pub host: Option<String>, pub port: Option<u16>, pub database: Option<String>, pub schema: Option<String>, pub path: Option<String>, pub read_only: Option<bool>, pub options: BTreeMap<String, String>, pub credentials: BTreeMap<String, String> }` (`#[serde(deny_unknown_fields)]`).
  - `pub(crate) fn validate_connections(manifest: &Manifest) -> Result<()>` called from `Manifest::validate`.
  - `Manifest.connections: IndexMap<String, Connection>` and `Step.connection: Option<String>`.

- [ ] **Step 1: Write failing unit tests for connection manifest parsing and validation**

Add a `#[cfg(test)] mod tests` in `src/connection.rs` covering:
- `valid_postgres_and_sqlite_connections_load`: `arcform.yaml` with `connections.app_db` (`type: postgres`, `host`, `port`, `database`, `options.sslmode`, `credentials: { user: PG_USER, password: PG_PASSWORD }`), `connections.local_crm` (`type: sqlite`, `path: data/crm.sqlite`), and a step with `connection: app_db` loads cleanly.
- `inline_secret_field_on_connection_is_refused`: `password: hunter2` directly under `connections.app_db` fails `Manifest::from_yaml_str` via `deny_unknown_fields`.
- `inline_secret_value_in_credentials_is_refused`: `credentials: { password: "postgres://u:p@h/db" }` fails validation because the value is not a valid `[A-Za-z_][A-Za-z0-9_]*` env-var name.
- `secret_looking_key_in_options_is_refused`: `options: { api_token: raw }` fails validation.
- `reserved_or_invalid_connection_names_are_refused`: names `memory`, `temp`, `system`, `main`, `Upper`, `bad-name`, and a name equal to `manifest.name` are each refused.
- `unknown_credential_slot_and_unknown_option_are_refused`: `credentials: { token: X }` on `postgres` and `options: { bogus: "1" }` on `postgres` fail validation.
- `step_connection_rules_enforced`: `connection:` referencing an undeclared connection fails; `connection:` on an `op:` step, `command:` step, or `on_init` hook fails; `connection:` on `sql:`, `check:`, and `measure:` succeeds.
- `sqlite_and_duckdb_require_path_and_forbid_host_or_credentials`: missing `path:` or setting `host:`/`credentials:` on `sqlite` fails; `motherduck` without `database:` or `path:` fails.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test connection::tests`
Expected: FAIL to compile (`src/connection.rs` / fields not defined yet).

- [ ] **Step 3: Implement `ConnectionType`, `Connection`, validation, and `arcform::spec` exports**

1. Create `src/connection.rs` with `ConnectionType`, `Connection`, the per-type allowed `credentials:` slots and allowlisted non-secret `options:` keys (matching the spec's Section 2 table), `ConnectionType::from_engine_name`, `is_local_file`, and `validate_connections(manifest: &Manifest) -> Result<()>`.
2. Add `mod connection;` to `src/lib.rs`.
3. Add `pub connections: IndexMap<String, Connection>` to `Manifest` and `pub connection: Option<String>` to `Step` in `src/manifest.rs`, and call `crate::connection::validate_connections(self)?;` inside `Manifest::validate` (also updating every `Manifest { ... }` / `Step { ... }` struct literal in `src/` and `tests/`).
4. Re-export `Connection` and `ConnectionType` in `src/spec.rs` and update `tests/public_surface.rs` (`MODULE_FILES`, `EXPORTED`, `DERIVES`, `PUB_ITEMS`).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test connection::tests && cargo test --test public_surface && cargo build --no-default-features`
Expected: All `connection::tests` pass, `public_surface` passes, and `--no-default-features` compiles with zero warnings.

- [ ] **Step 5: Commit**

```bash
git add src/connection.rs src/lib.rs src/manifest.rs src/spec.rs tests/public_surface.rs
git commit -m "feat: add engine-neutral connections schema and manifest validation"
```

---

### Task 2: Pure `connection_prelude` Builder and `arcform::spec` Export

**Files:**
- Modify: `src/connection.rs`
- Modify: `src/spec.rs`
- Modify: `tests/public_surface.rs`

**Interfaces:**
- Consumes: `Manifest`, `Connection`, `ConnectionType` from Task 1.
- Produces:
  - `pub enum PreludeMode { Strict, BestEffort }`
  - `pub struct PreludeOptions { pub mode: PreludeMode, pub force_read_only: bool, pub include_install: bool, pub statically_linked: BTreeSet<String>, pub installed_extensions: Option<BTreeSet<String>> }`
  - `pub struct RequiredExtension { pub name: String, pub repository: String, pub min_duckdb: Option<String>, pub connection: String }` (`repository` is `"core"`, `"community"`, or a vendor repository's alias such as `"aws"`, matching `contract::ExtensionEntry.repository`).
  - `pub struct ConnectionDescriptor { pub name: String, pub r#type: ConnectionType, pub read_only: bool, pub host: Option<String>, pub port: Option<u16>, pub database: Option<String>, pub schema: Option<String>, pub path: Option<String>, pub options: BTreeMap<String, String> }`
  - `pub struct PreludeTempFile { pub env_var: String, pub contents: String }`
  - `pub struct SkippedConnection { pub name: String, pub reason: String }`
  - `pub struct ConnectionPrelude { pub install_statements: Vec<String>, pub attach_statements: Vec<String>, pub env_vars: BTreeMap<String, String>, pub temp_files: Vec<PreludeTempFile>, pub required_extensions: Vec<RequiredExtension>, pub secret_values: Vec<String>, pub descriptors: Vec<ConnectionDescriptor>, pub skipped: Vec<SkippedConnection> }`
  - `pub const IMPLICIT_ENGINE_ALIAS: &str = "_engine";`
  - `pub fn connection_prelude(manifest: &Manifest, protocol_dir: &Path, env: &HashMap<String, String>, options: &PreludeOptions) -> Result<ConnectionPrelude>`
  - `pub(crate) fn resolved_step_connection<'a>(manifest: &'a Manifest, step: &'a Step) -> Option<(&'a str, ConnectionType)>` (returns explicit `step.connection`, or `connections.<canonical_engine>`, or `_engine` for top-level non-DuckDB `engine:` `sql:` steps).
  - `pub(crate) fn ambient_secret_env_vars(conn_type: ConnectionType) -> &'static [&'static str]`.

- [ ] **Step 1: Write failing unit tests for `connection_prelude`**

Add tests in `src/connection.rs` asserting exact SQL, env vars, temp files, secret values, and skip reasons:
- `postgres_prelude_uses_temp_secret_never_inline_password`: verifies `CREATE TEMP SECRET __arc_conn_app_db (TYPE postgres, HOST ..., USER ..., PASSWORD ...)` and `ATTACH '' AS "app_db" (TYPE postgres, SECRET __arc_conn_app_db, READ_ONLY);`, asserts password is in `secret_values` and absent from `attach_statements` containing `ATTACH`, and absent from `descriptors`.
- `postgres_ambient_auth_allowed_when_credentials_omitted`: no `credentials:` in YAML succeeds in `Strict` mode with `ATTACH '...' AS "app_db" (TYPE postgres, READ_ONLY);`.
- `declared_credential_missing_fails_in_strict_and_skips_in_best_effort`: missing `PG_PASSWORD` returns `Err` naming `app_db`, `password`, and `PG_PASSWORD` in `Strict` mode, and returns `Ok` with `skipped` entry in `BestEffort` mode.
- `statically_linked_extension_omits_install_and_best_effort_skips_uninstalled`: verifies `statically_linked: {"postgres"}` omits `INSTALL postgres;` while keeping `LOAD postgres;`, and `include_install: false` with `installed_extensions: Some({})` skips `app_db` in `BestEffort` mode.
- `bigquery_path_vs_raw_json_credential`: `service_account_path` populates `env_vars["GOOGLE_APPLICATION_CREDENTIALS"]` and `temp_files` is empty; `service_account_json` holding `{"type":"service_account",...}` emits a `PreludeTempFile { env_var: "GOOGLE_APPLICATION_CREDENTIALS", contents }` and adds the JSON to `secret_values` without touching disk.
- `snowflake_motherduck_athena_redshift_and_sqlite_preludes`: pins `CREATE TEMP SECRET` + `ATTACH` for each; verifies `redshift` omits `READ_ONLY` and emits `READ_WRITE` when `force_read_only: true`; verifies `motherduck` maps `credentials.token` to `env_vars["MOTHERDUCK_TOKEN"]`; verifies relative `sqlite` path resolves against `protocol_dir`.
- `implicit_engine_shorthand_synthesis`: top-level `engine: postgres` with a `sql:` step and no `connections.postgres` synthesises `_engine`; top-level `engine: sqlite` reads `ARC_SQLITE_PATH` and ignores `manifest.db`; top-level `engine: postgres` where every `sql:` step names `connection: prod` does not synthesise `_engine`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test connection::tests`
Expected: FAIL to compile (`connection_prelude` not defined).

- [ ] **Step 3: Implement `connection_prelude` and export through `arcform::spec`**

1. Implement all prelude types, `connection_prelude`, `resolved_step_connection`, and `ambient_secret_env_vars` in `src/connection.rs` (quoting SQL literals with `'` doubled and identifiers with `"` doubled; sorting deterministically; keeping `connection_prelude` 100% pure with zero disk I/O).
2. Re-export the prelude types and `connection_prelude` in `src/spec.rs` and register them in `tests/public_surface.rs`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test connection::tests && cargo test --test public_surface && cargo build --no-default-features`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/connection.rs src/spec.rs tests/public_surface.rs
git commit -m "feat: add pure connection_prelude builder and export via arcform::spec"
```

---

### Task 3: Passthrough SQL Extraction and Pinned Vendor Extension Repository Guard

**Files:**
- Modify: `src/connection.rs`
- Modify: `src/engine.rs:1100-1260`, `src/engine.rs:2070-2260`, `src/engine.rs:2500-2620`

**Interfaces:**
- Consumes: `ConnectionType`, `ConnectionPrelude`, `RequiredExtension` from Tasks 1-2; `crate::introspect::dialect_for_engine`; `crate::engine::VettedExtensions`, `check_extension_pins`.
- Produces:
  - `pub(crate) struct PassthroughQuery { pub target_table: String, pub remote_sql: String }`
  - `pub(crate) fn extract_passthrough_query(sql: &str, step_name: &str, conn_type: ConnectionType) -> Result<PassthroughQuery>`
  - `pub(crate) fn render_passthrough_sql(conn_alias: &str, conn_type: ConnectionType, query: &PassthroughQuery, local_catalog: Option<&str>) -> String`
  - `pub(crate) fn render_check_passthrough_expr(conn_alias: &str, conn_type: ConnectionType, remote_sql: &str) -> String`
  - `pub(crate) struct PinnedRepository { pub alias: &'static str, pub prefix: &'static str, pub public_keys: &'static [&'static str], pub min_duckdb: &'static str }` and `pub(crate) const PINNED_REPOSITORIES: &[PinnedRepository]` in `src/engine.rs`: the existing Query.Farm admission (`QUERY_FARM_ALIAS`, `QUERY_FARM_PREFIX`, `QUERY_FARM_PUBLIC_KEYS`) turned into the table's first entry, with `public_keys` holding the full keys `USING PUBLIC KEY` takes, not fingerprints. A repository is registered by alias and prefix, never by host name, so `scan_refuses_a_repository_named_by_its_host` keeps holding and `query_farm_setup_sql()` emits what it emits today. The AWS repository has no entry yet.
  - `pub(crate) fn check_connection_extensions(required: &[RequiredExtension], engine_version: Option<&semver::Version>, manifest_extensions: &BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>, engine: &dyn Engine) -> Result<(Vec<PinnedExtension>, Vec<String>)>` in `src/engine.rs`.

- [ ] **Step 1: Write failing unit tests for passthrough extraction, escaping, and extension gating**

Add tests in `src/connection.rs` and `src/engine.rs`:
- `passthrough_bare_select_targets_step_name`: `SELECT id FROM orders;` -> `target_table == "recent_orders"`, `remote_sql == "SELECT id FROM orders"`.
- `passthrough_escapes_quotes_dollars_and_trailing_semicolons` (**Review Focus #1**): Postgres query `SELECT $tag$O'Brien$tag$, name FROM orders WHERE status = 'paid' AND note LIKE '%O''Brien%';` renders valid `CREATE OR REPLACE TABLE "recent_orders" AS SELECT * FROM postgres_query('app_db', '...''...');` with every `'` doubled and no unescaped literal break.
- `passthrough_ctas_preserves_comments_cte_and_vendor_sql` (**Review Focus #2**): `-- pull\nCREATE OR REPLACE TABLE analytics.recent_orders AS WITH base AS (SELECT SAFE_DIVIDE(a, b) AS r FROM raw.t) SELECT * FROM base;` in `bigquery` dialect yields `target_table == "recent_orders"` and `remote_sql == "WITH base AS (SELECT SAFE_DIVIDE(a, b) AS r FROM raw.t) SELECT * FROM base"` verbatim (sliced from original bytes, not reformatted).
- `passthrough_refuses_mutating_dml_ddl_and_multi_statement`: `INSERT`, `UPDATE`, `DELETE`, `DROP TABLE`, `ALTER TABLE`, empty file, and two `SELECT` statements are each refused with a clear message.
- `passthrough_renders_snowflake_and_sqlite_signatures`: `snowflake` renders `snowflake_query('<sql>', '__arc_conn_sf')`; `sqlite` renders `USE "local_crm"; CREATE OR REPLACE TABLE "<local_catalog>".main."recent_orders" AS <query>;`.
- `connection_extension_guard_gates_community_and_vendor_repos`: `postgres`/`mysql`/`sqlite` pass on DuckDB `2.0.0`; `bigquery`/`snowflake` fail with vetted-list refusal until on `src/vetted_extensions.json`; `athena`/`redshift` fail on DuckDB `2.0.0` naming the `>=2.0.1` requirement for `aws.amazon.com`, and fail on DuckDB `2.0.1` saying no public key is pinned for the AWS extension repository.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test passthrough_ && cargo test connection_extension_guard`
Expected: FAIL to compile.

- [ ] **Step 3: Implement passthrough extractor, SQL renderers, and extension guard**

1. Implement `extract_passthrough_query` in `src/connection.rs` using `sqlparser::parser::Parser::parse_sql` with `dialect_for_engine(conn_type.dialect_name())`:
   - Enforce `statements.len() == 1`.
   - For `Statement::Query(_)`, slice the statement from original source bytes (trimmed, trailing `;` stripped) and set `target_table = step_name.to_string()`.
   - For `Statement::CreateTable(ct)` with `ct.query.is_some()`, set `target_table` to the last identifier of `ct.name` and slice `ct.query`'s exact byte span from `sql` (using `Spanned::span()` -> line/column byte offset helper, falling back to token scan after `AS` if span is empty).
   - Refuse every other statement kind with a message explaining that passthrough steps hold one `SELECT` or `CREATE TABLE ... AS SELECT` query landing in local DuckDB.
2. Implement `render_passthrough_sql` and `render_check_passthrough_expr` in `src/connection.rs`.
3. Add `PINNED_REPOSITORIES` and `check_connection_extensions` in `src/engine.rs`, delegating community extensions to `vetted_extensions()` and `check_extension_pins`, and validating vendor-repo extensions against `PINNED_REPOSITORIES` (a repository alias with no entry refuses) and `engine_version >= min_duckdb`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test passthrough_ && cargo test connection_extension_guard`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/connection.rs src/engine.rs
git commit -m "feat: add passthrough SQL extraction and connection extension capability guard"
```

---

### Task 4: Catalog-Aware Introspection, `AssetGraph`, `protocol_reading`, and Multi-Step Guard

**Files:**
- Modify: `src/introspect.rs:340-410`, `src/introspect.rs:840-980`, `src/introspect.rs:1470-1580`
- Modify: `src/asset.rs:170-360`
- Modify: `src/protocol_reading.rs:25-180`
- Modify: `src/spec.rs` & `tests/public_surface.rs` (if `ConnectionDescriptor` / new field affects `ProtocolReading` / `StepReading`)

**Interfaces:**
- Consumes: `ConnectionType`, `ConnectionDescriptor`, `resolved_step_connection`, `extract_passthrough_query` from Tasks 1-3.
- Produces:
  - `pub(crate) enum ConnectionAssetTarget { Remote, LocalFile(String) }`
  - `pub(crate) type ConnectionCatalog = BTreeMap<String, ConnectionAssetTarget>;` (lowercased alias -> remote or local file path).
  - `pub(crate) fn read_sql_with_connections(sql: &str, engine: &str, duckdb: Option<&Path>, connections: &ConnectionCatalog) -> StepSql` in `src/introspect.rs` (keeping `read_sql_for_engine_with` as a thin wrapper passing an empty catalog).
  - `pub(crate) fn connection_catalog(manifest: &Manifest) -> ConnectionCatalog` in `src/connection.rs`.
  - `AssetGraph::validate_passthrough_refs(&self, manifest: &Manifest) -> Result<()>` (refuses any passthrough step whose remote read table matches an earlier step's local `AssetKind::Table` output, directing the author to `engine: duckdb` + `connections:`).
  - `ProtocolReading.connections: Vec<ConnectionDescriptor>` and `StepReading.connection: Option<String>`.

- [ ] **Step 1: Write failing tests for catalog-aware lineage, multi-step guard, and `protocol_reading`**

Add unit tests in `src/asset.rs`, `src/introspect.rs`, and `src/protocol_reading.rs`:
- `same_bare_table_name_across_local_and_two_remote_connections` (**Review Focus #4**): DuckDB step `SELECT * FROM app_db.public.orders JOIN warehouse.raw.orders USING (id) JOIN orders USING (id)` records `app_db.public.orders` (`Remote`), `warehouse.raw.orders` (`Remote`), and `orders` (`Table`) with zero case collision and zero cycle.
- `remote_write_on_attached_catalog_preserves_qualifier_and_remote_kind`: DuckDB step `CREATE TABLE app_db.summary AS SELECT * FROM local_t;` records `creates: ["app_db.summary"]` with `AssetKind::Remote` and `reads: ["local_t"]` with `AssetKind::Table`.
- `local_sqlite_connection_maps_read_to_file_asset_and_wires_upstream`: `http_fetch` (or `command:` with `produces: [data/crm.sqlite]`) followed by DuckDB step `SELECT * FROM local_crm.customers` wires `data/crm.sqlite` (`AssetKind::File`) as a dependency edge in `AssetGraph`, while `StatementReading` retains `local_crm.customers`.
- `direct_postgres_query_call_records_remote_asset_without_unread_warning`: DuckDB step `CREATE TABLE t AS SELECT * FROM postgres_query('app_db', 'SELECT 1');` records `app_db:` (`Remote`) and produces zero `unread_table_functions` warnings.
- `passthrough_step_graph_outputs_local_table_and_prefixed_remote_reads`: `connection: app_db` step holding `SELECT * FROM orders` produces `recent_orders` (`Table`) and reads `app_db.orders` (`Remote`); `SELECT 1` reads `app_db:` (`Remote`).
- `top_level_non_duckdb_multi_step_referencing_local_table_is_refused`: `engine: postgres` with step 1 producing `raw_orders` and step 2 `SELECT * FROM raw_orders` fails `validate_passthrough_refs` with a message pointing to `engine: duckdb` + `connections:`.
- `read_protocol_exposes_connections_and_runnable_check_dialect_parity`: `read_protocol` populates `ProtocolReading.connections` and `StepReading.connection`, reads `check:`/`measure:` on runnable `engine: postgres` in DuckDB dialect when `connection` is `None`, and keeps `manifest.engine` dialect for unrunnable `engine: custom`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test same_bare_table_name_across && cargo test top_level_non_duckdb_multi_step && cargo test read_protocol_exposes_connections`
Expected: FAIL to compile.

- [ ] **Step 3: Implement catalog-aware introspection, `AssetGraph` wiring, and `protocol_reading` updates**

1. In `src/introspect.rs`, update DuckDB-lineage relation lowering and sqlparser fallback lowering to consult `connections: &ConnectionCatalog`:
   - Preserve `<conn>.<schema>.<table>` or `<conn>.<table>` with `AssetKind::Remote` when the relation's catalog (or first qualifier part) matches a `ConnectionAssetTarget::Remote` alias (on reads, creates, changes, destroys).
   - Map `ConnectionAssetTarget::LocalFile(path)` reads to `AssetKind::File` on `path` in `SqlAssets` while keeping qualified table names available for `StatementReading`.
   - Recognise `postgres_query`, `mysql_query`, `bigquery_query`, `snowflake_query`, `redshift_query`, `athena_query` table-function calls whose alias/secret argument names a declared connection, recording `<conn>:` (`Remote`) and suppressing `unread_table_functions`.
2. In `src/asset.rs`, update `AssetGraph::build_with_sql`:
   - Build `ConnectionCatalog` from `manifest`.
   - Route each step's effective engine: passthrough `sql:` steps use `conn_type.dialect_name()` (no DuckDB process started) and record local table output from `extract_passthrough_query` plus prefixed remote/local-file reads; DuckDB `sql:` steps use `read_sql_with_connections(..., "duckdb", duckdb, &catalog)`; `check:`/`measure:` steps use `step.connection`'s dialect if set, else `"duckdb"` when `manifest.engine` is runnable, else `&manifest.engine`.
   - Implement `AssetGraph::validate_passthrough_refs`.
3. Update `src/protocol_reading.rs` (`ProtocolReading.connections`, `StepReading.connection`), `src/spec.rs`, and `tests/public_surface.rs`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test asset::tests && cargo test introspect::tests && cargo test protocol_reading && cargo test --test public_surface`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/connection.rs src/introspect.rs src/asset.rs src/protocol_reading.rs src/spec.rs tests/public_surface.rs
git commit -m "feat: add catalog-aware SQL lineage, multi-step guard, and protocol_read connection metadata"
```

---

### Task 5: `arc run` Execution, Checks/Measures/Hooks, Staleness, Secret Scrubbing, and Run Contract

**Files:**
- Modify: `src/manifest.rs:858-875` (delete `refuse_engine_arc_cannot_run`)
- Modify: `src/engine.rs:190-220`, `src/engine.rs:780-900` (prelude execution + temp `0600` files + `env_vars` + stderr scrubbing)
- Modify: `src/check.rs:189-260`, `src/check.rs:610-676`, `src/check.rs:720-760`
- Modify: `src/runner.rs:200-260`, `src/runner.rs:455-580`, `src/runner.rs:640-740`, `src/runner.rs:885-985`, `src/runner.rs:1495-1545`
- Modify: `src/contract.rs:185-235`, `src/contract.rs:290-340`, `src/contract.rs:1060-1140`
- Modify: `src/protocol_test/mod.rs` (replace the `refuse_engine_arc_cannot_run` call with the runnable-engine check, so this commit builds)

**Interfaces:**
- Consumes: `connection_prelude`, `extract_passthrough_query`, `render_passthrough_sql`, `render_check_passthrough_expr`, `check_connection_extensions`, `AssetGraph::validate_passthrough_refs`, `ambient_secret_env_vars` from Tasks 1-4.
- Produces:
  - `pub(crate) struct SqlExecutionExtra<'a> { pub prelude_sql: Option<&'a str>, pub env_vars: &'a BTreeMap<String, String>, pub temp_files: &'a [PreludeTempFile], pub secrets_to_scrub: &'a [String] }` threaded into `execute_prepared_sql` and `DuckDbEngine`.
  - `EngineInfo.connections: Vec<ConnectionDescriptor>` and `StepEntry.connection: Option<String>` in `src/contract.rs`.
  - Shared credential lookup helper `resolve_env_value(dotenv: &HashMap<String, String>, var: &str) -> Option<String>` (matching `ducklake_write@1`: `dotenv` first, then `std::env::var`).
  - `pub(crate) fn refuse_unrunnable_engine(manifest: &Manifest, also_sql: bool) -> Result<()>` in `src/connection.rs`, the one runnable-engine check `arc run` and `arc test` both call.
  - Removal of `Manifest::refuse_engine_arc_cannot_run` and both of its call sites (`src/runner.rs`, `src/protocol_test/mod.rs`).

- [ ] **Step 1: Write failing tests for execution, checks, staleness, secret scrubbing, and contract**

Add tests in `src/runner.rs`, `src/check.rs`, and `src/contract.rs`:
- `unsupported_engine_with_sql_is_refused_before_step_one`: `engine: custom` with a `sql:` step refuses cleanly listing runnable engines; `engine: postgres` is no longer refused by `refuse_engine_arc_cannot_run`.
- `passthrough_step_runs_wrapped_sql_with_prelude_and_records_contract`: mock `Engine` captures executed SQL for a `connection: app_db` step, asserting `CREATE TEMP SECRET`, `ATTACH`, `CREATE OR REPLACE TABLE "recent_orders" AS SELECT * FROM postgres_query(...)`, `run.engine.connections` populated (without secrets), and `steps[0].connection == Some("app_db")`.
- `remote_connection_step_is_always_stale_and_descriptor_change_invalidates`: mock `Engine` run twice re-runs a step reading `app_db.orders`; changing `connections.local_crm.options` changes step config hash.
- `secret_in_duckdb_stderr_is_scrubbed_everywhere` (**Review Focus #3**): mock `Engine` returning a `StepFailed` error containing the resolved `PG_PASSWORD` verifies `Error::StepFailed`, the written run record JSON, and `ARC_TEST_ERROR_FILE` contain `[redacted]` in place of the password, and `public_record` refuses any record containing a connection secret.
- `check_step_runs_duckdb_by_default_and_passthrough_when_connection_set`: verifies `check:` on `engine: postgres` without `connection:` reads as DuckDB SQL; `check:` with `connection: app_db` reads in Postgres dialect and wraps `postgres_query(...)` inside `__arc_rows`.
- `contract_statements_follow_the_steps_connection`: a `connection: app_db` step holding `SELECT * FROM orders` records `steps[].sql.statements[].reads == ["app_db.orders"]` and produces `recent_orders`; a DuckDB step reading `app_db.public.orders` in an `engine: duckdb` Protocol records `app_db.public.orders`, agreeing with `AssetGraph`.
- Update `src/check.rs::a_non_duckdb_protocols_check_is_read_in_its_dialect_without_duckdb` to test an unrunnable engine (`custom`) for read-only fallback and add a test for runnable `postgres` dialect parity.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test unsupported_engine_with_sql && cargo test secret_in_duckdb_stderr && cargo test check::tests`
Expected: FAIL.

- [ ] **Step 3: Implement runner, check, engine prelude execution, secret scrubbing, and contract recording**

1. Delete `Manifest::refuse_engine_arc_cannot_run` in `src/manifest.rs`, add `refuse_unrunnable_engine` in `src/connection.rs`, and call it from `src/runner.rs` and `src/protocol_test/mod.rs` in place of the deleted method (Task 6 adds the rest of `arc test`'s connection handling).
2. In `src/runner.rs`:
   - Before preflight / step 1, verify `manifest.engine` is `duckdb` or a runnable `ConnectionType` when `manifest.has_sql_steps()`.
   - Resolve `dotenv_vars` + process env into a merged lookup map (preserving `dotenv` > process env precedence), call `connection_prelude` with `PreludeMode::Strict`, `statically_linked: engine.statically_linked_extensions()`, `include_install: true`, `force_read_only: false`.
   - Call `check_connection_extensions` and `graph.validate_passthrough_refs(&manifest)` before step 1; register prelude `skipped_installs` entries.
   - Verify DuckDB 2.0.0 CLI `-init <prelude> -f <step>` vs single combined `0600` temp file empirically with `duckdb` (ensuring `.bail on`, exit code propagation, and `LoadedExtensions` reporting), and wire the verified approach into `execute_prepared_sql` (writing `temp_files` with `0600` inside `AnswerDir`, injecting `env_vars`, and scrubbing `secret_values` from stderr before returning `Error::StepFailed` or writing `ARC_TEST_ERROR_FILE`).
   - Wrap passthrough `sql:` steps via `extract_passthrough_query` + `render_passthrough_sql`.
   - Fold deterministic SHA-256 of referenced non-secret `ConnectionDescriptor`s into step `sql_hash` for staleness.
   - Add `prelude.secret_values` + ambient `_engine` secret env values into `record_secrets`.
3. In `src/check.rs`, update `check_query`, `run_check`, and `run_measure` to apply the prelude, use DuckDB dialect when `step.connection.is_none()` on runnable engines, and wrap `render_check_passthrough_expr` inside `CREATE TEMP TABLE __arc_rows AS ...` when `step.connection.is_some()`.
4. In `src/contract.rs`, add `EngineInfo.connections` and `StepEntry.connection` (both `#[serde(default, skip_serializing_if = ...)]`) and ensure `build_assets` skips local DuckDB table stats for `AssetKind::Remote` outputs/inputs. Route the per-statement reading that fills `steps[].sql.statements` through the same per-step choice `AssetGraph` makes (one shared helper, not a second copy): a passthrough step is read in its connection's dialect with remote reads prefixed `<conn>.` and its local target as the produced table; a DuckDB step goes through `read_sql_with_connections` with the connection catalogue.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test runner::tests && cargo test check::tests && cargo test contract::tests && cargo test protocol_test::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/manifest.rs src/connection.rs src/engine.rs src/check.rs src/runner.rs src/contract.rs src/protocol_test/mod.rs
git commit -m "feat: execute connection preludes, passthrough steps, checks, secret scrubbing, and run contract"
```

---

### Task 6: `arc test` Remote-Connection Refusals and Table Fixtures

**Files:**
- Modify: `src/protocol_test/mod.rs:35-65`
- Modify: `src/protocol_test/plan.rs:1-360`
- Modify: `src/protocol_test/run.rs:155-360`

**Interfaces:**
- Consumes: `ConnectionType::from_engine_name`, `AssetGraph` remote/local-file classification from Task 4, `extract_passthrough_query` from Task 3.
- Produces:
  - Extended `Placement` in `src/protocol_test/plan.rs` with `pub table_target: Option<String>` and `pub step_name: String`, distinguishing file placements (`table_target: None`) from single-table remote-connection step replacements (`table_target: Some(target)`).
  - Test-copy manifest rewriting in `src/protocol_test/run.rs` generating `.arc-test/steps/<step>.sql` (`CREATE OR REPLACE TABLE "<target>" AS SELECT * FROM '<placed_fixture>';`), removing unused remote `connections:`, and rewriting `engine:` to `duckdb` in the copy when all remote steps are fixtured.

- [ ] **Step 1: Write failing tests for `arc test` planning and rewriting**

Add unit tests in `src/protocol_test/plan.rs` and `src/protocol_test/run.rs`:
- `unfixtured_remote_connection_step_refuses_test`: Protocol with `connection: app_db` and no fixture refuses in `plan_test` naming the step and connection.
- `remote_connection_hook_always_refuses_test`: `on_init` SQL hook reading `app_db.orders` refuses in `plan_test`.
- `local_sqlite_connection_outside_folder_refuses_test`: `connections.ext` with `path: ../outside.sqlite` refuses in `plan_test`, while `path: data/crm.sqlite` is allowed.
- `table_fixture_replaces_single_table_remote_step`: fixture keyed by step name `recent_orders` (or produced table name) on a `connection: app_db` step succeeds in `plan_test`, rewrites the copy's step to local DuckDB `CREATE OR REPLACE TABLE "recent_orders" AS SELECT * FROM '.arc-test/fixtures/recent_orders.csv';`, strips `connections.app_db` from the copy's manifest, and rewrites `engine: postgres` -> `engine: duckdb` in the copy.
- `table_fixture_refused_for_local_duckdb_table_step`: a fixture keying a normal local DuckDB step that reads no remote connection is still refused as before.
- Update `src/protocol_test/plan.rs::a_non_duckdb_protocols_hook_and_break_are_read_without_duckdb` to test an unrunnable engine (`custom`) and add a test confirming runnable `postgres` breaks/hooks read in DuckDB dialect.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test protocol_test::`
Expected: FAIL.

- [ ] **Step 3: Implement `arc test` remote refusals and table-fixture replacement**

1. `src/protocol_test/mod.rs` already calls `refuse_unrunnable_engine` (Task 5); confirm `engine: <runnable>` proceeds into `plan_test`.
2. In `src/protocol_test/plan.rs`:
   - Allow `refuse_unfixturable` to admit a step when it does not publish, reads at least one `AssetKind::Remote` asset (and writes no remote asset), and produces exactly one `AssetKind::Table` and zero `AssetKind::File` outputs.
   - Check every kept step, check, measure, and SQL hook for `AssetKind::Remote` reads or writes (refusing with step + connection name) and check local file-backed connections with `leaves_the_folder`.
   - Use DuckDB dialect for hooks and breaks on runnable engines; keep `manifest.engine` dialect for unrunnable read-only manifests.
3. In `src/protocol_test/run.rs`:
   - Place table fixtures under `.arc-test/fixtures/<step>.<ext>` through `fixture::place` (supporting `break:` and control-run verification unchanged).
   - Write `.arc-test/steps/<step>.sql` with `CREATE OR REPLACE TABLE "<target>" AS SELECT * FROM '<placed_fixture>';` (using `read_xlsx` for `.xlsx` if needed, or DuckDB's `FROM '<path>'` matching `read-file`).
   - Rewrite the copy's `arcform.yaml`: swap the fixtured step's `sql:` and remove its `connection:`, prune remote `connections:` not referenced by any kept step/hook, and set `engine: duckdb` in the copy when no unfixtured non-DuckDB step remains.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test protocol_test:: && cargo test --test arc_test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/protocol_test/mod.rs src/protocol_test/plan.rs src/protocol_test/run.rs
git commit -m "feat: add remote-connection guards and table fixtures to arc test"
```

---

### Task 7: Read-Only Inspection (`arc sql query` and `arc table describe`)

**Files:**
- Modify: `src/inspect.rs:25-60`, `src/inspect.rs:150-290`

**Interfaces:**
- Consumes: `connection_prelude`, `PreludeOptions`, `PreludeMode::BestEffort`, `SkippedConnection` from Task 2; `resolve_env_value` / `load_dotenv_files` from Task 5.
- Produces:
  - Updated `open_read_only(dir: &Path) -> Result<(Connection, PathBuf, Vec<SkippedConnection>, Option<tempfile::TempDir>)>` (keeping temp files alive for the duration of the connection and dropping them cleanly).
  - Catalog-scoped `find_table` filtering `table_catalog = current_database()`.

- [ ] **Step 1: Write failing tests for offline resilience and catalog scoping in `src/inspect.rs`**

Add unit tests in `src/inspect.rs`:
- `describe_and_query_local_table_succeed_offline_with_missing_remote_creds` (**Review Focus #5**): Protocol with `connections.app_db` (`type: postgres`, `credentials.password: MISSING_PG_PW`) and an existing local `.duckdb` table `recent_orders` succeeds on `describe_table(dir, "recent_orders")` and `query_sql(dir, "SELECT count(*) FROM recent_orders")`, while `query_sql(dir, "SELECT * FROM app_db.orders")` fails with an error mentioning `app_db` and `MISSING_PG_PW`.
- `describe_bare_local_table_ignores_attached_catalog_with_same_table_name` (**Review Focus #4**): Protocol with attached local `sqlite` connection holding table `orders` AND local `.duckdb` holding table `orders` (with different row counts) returns the **local** `orders` table from `describe_table(dir, "orders")`.
- `describe_local_view_over_attached_sqlite_succeeds`: Protocol with a local view `v_customers` reading `local_crm.customers` succeeds on `describe_table(dir, "v_customers")` and `query_sql(dir, "SELECT * FROM v_customers")` because `open_read_only` attaches `local_crm` automatically.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test inspect::tests`
Expected: FAIL.

- [ ] **Step 3: Implement best-effort prelude attach and `current_database()` scoping in `src/inspect.rs`**

1. In `open_read_only`, after opening the DuckDB connection read-only (`autoinstall_known_extensions = false`), query `SELECT lower(extension_name) FROM duckdb_extensions() WHERE installed` (falling back to empty set on error), load `manifest.dotenv` + process env, and call `connection_prelude` with `PreludeMode::BestEffort`, `force_read_only: true`, `include_install: false`, `installed_extensions: Some(installed)`.
2. Materialise any `temp_files` at mode `0600` in a `TempDir` held for the lifetime of the open connection, execute each statement in `attach_statements` (catching per-connection errors into `skipped` if an extension cannot load), and return `(conn, path, skipped, temp_dir)`.
3. In `query_sql` and `describe_table`, when DuckDB returns an error referencing a skipped connection alias (for example `Catalog "<name>" does not exist`), append that connection's skip reason to the returned error.
4. In `find_table`, add `AND table_catalog = current_database()` to the `information_schema.tables` query so attached catalogues never shadow or collide with bare local table names.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test inspect::tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/inspect.rs
git commit -m "feat: attach connections best-effort and scope table describe to local catalog"
```

---

### Task 8: End-to-End Integration Tests, Documentation Fold, and Full Gate

**Files:**
- Create: `tests/connections.rs`
- Modify: `docs/ARCHITECTURE.md`
- Modify: `docs/VETTED_EXTENSIONS.md`
- Modify: `CHANGELOG.md`

**Interfaces:**
- Consumes: All public and CLI behaviours from Tasks 1-7.
- Produces: Comprehensive end-to-end test suite in `tests/connections.rs` and updated architecture/extension documentation.

- [ ] **Step 1: Write end-to-end integration tests in `tests/connections.rs`**

Cover:
1. **Real DuckDB 2.0.1 + real SQLite end-to-end (no network, runs on every CI build):**
   - Multi-backend DuckDB Protocol (`connections.local_crm` -> `sqlite`) joining attached SQLite table with local DuckDB table, running a check and a measure, verifying `contract.json` (`run.engine.connections`, loaded `sqlite` extension, `AssetKind::File` staleness skip on second run, invalidation when SQLite file changes).
   - Top-level `engine: sqlite` shorthand with `ARC_SQLITE_PATH` landing tables into the Protocol's separate local DuckDB working database (`manifest.db` untouched as SQLite source) and passing DuckDB checks.
   - Live view (`CREATE VIEW v_crm AS SELECT * FROM local_crm.customers`) inspected across processes via `arc table describe v_crm` and `arc sql query "SELECT * FROM v_crm"`.
   - `arc protocol read` reporting `connections` and step `connection` without opening a database.
2. **Real `arc test` end-to-end with remote `postgres` Protocol (no network):**
   - Unfixtured `connection: app_db` step refuses `arc test` before touching network.
   - Table-fixtured `connection: app_db` step (and top-level `engine: postgres` Protocol) passes `arc test` with a checked-in CSV fixture, and catches a `break:` mutation with a passing control run.
3. **Mock-`Engine` / CLI refusal coverage for all remote types:**
   - Community extension (`bigquery`, `snowflake`) refused cleanly before step 1 when not on `src/vetted_extensions.json`.
   - Vendor-repo (`athena`, `redshift`) refused cleanly: on DuckDB `2.0.0` naming the `>=2.0.1` requirement, on `2.0.1` naming the unpinned AWS repository key.
   - Multi-step top-level `engine: postgres` reading an upstream local table refused with guidance to use `engine: duckdb` + `connections:`.
4. **Optional `#[ignore]` live-Postgres smoke test** gated on `ARC_TEST_PG_DSN` env var so maintainers can verify live `postgres` `ATTACH` + `postgres_query` against a real Postgres instance on demand.

- [ ] **Step 2: Run the new integration test suite**

Run: `cargo test --test connections`
Expected: All non-ignored tests PASS.

- [ ] **Step 3: Update `docs/ARCHITECTURE.md`, `docs/VETTED_EXTENSIONS.md`, and `CHANGELOG.md`**

- Document `src/connection.rs`, `connections:`, per-step `connection:`, top-level `engine:` shorthand, `arcform::spec::connection_prelude`, catalog-aware lineage, table fixtures in `arc test`, and pinned vendor repositories in `docs/ARCHITECTURE.md` and `docs/VETTED_EXTENSIONS.md`.
- Add a concise `Unreleased` entry in `CHANGELOG.md`.

- [ ] **Step 4: Run the full verification gate**

Run (one cargo command at a time, with DuckDB 2.0.1 release `DUCKDB_LIB_DIR`, `DYLD_LIBRARY_PATH`, and `PATH` configured):
1. `cargo fmt --check` (fast, ~1s)
2. `cargo clippy --all-targets --all-features -- -D warnings` (medium, ~30-90s warm)
3. `cargo build --no-default-features` (fast, ~10-20s warm)
4. `cargo test` (medium, ~1-3m warm)
5. `cargo test --features mcp` (medium, ~1-3m warm)
Expected: All five pass with zero warnings and zero failures.

- [ ] **Step 5: Commit**

```bash
git add tests/connections.rs docs/ARCHITECTURE.md docs/VETTED_EXTENSIONS.md CHANGELOG.md
git commit -m "test: add end-to-end connection tests and document non-DuckDB execution"
```
