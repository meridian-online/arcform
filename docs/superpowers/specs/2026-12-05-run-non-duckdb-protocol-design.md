# Run a Non-DuckDB Protocol on Its Own Engine

**Status:** Approved (2026-12-05)
**Date:** 2026-12-05
**Size:** Project

## Intent and the Why

`arc` already reads a Protocol whose `engine:` is not `duckdb` using `sqlparser-rs` in that engine's dialect (`postgres`/`postgresql`, `bigquery`, `redshift`, `sqlite`/`sqlite3`, `snowflake`, `mysql`, and a generic fallback), with `asset.rs`, `contract.rs`, `check.rs`, and `protocol_test/plan.rs` threading `manifest.engine` through every read path. However, `arc run` and `arc test` currently refuse any non-DuckDB Protocol that holds SQL (`Manifest::refuse_engine_arc_cannot_run`) because `arc` only executes SQL on DuckDB.

Explorers and analysts regularly need to:

1. **Extract from online databases into local DuckDB modelling** (pulling slices from PostgreSQL, MySQL, BigQuery, Snowflake, Redshift, or Athena, joining them with local files or DuckLake tables, and running transforms, checks, and measures locally).
2. **Visualise online databases in Brightfield via local snapshots** (landing filtered or aggregated results into the Protocol's `.duckdb` file so charts, grids, and interactive Mosaic brushes run at local DuckDB speed with offline viewing, content hashes, and zero per-click warehouse bills).
3. **Query and visualise large remote datasets live via federation** (attaching remote catalogues without copying whole tables locally, including scaling out with MotherDuck or Amazon Athena powered by DuckDB).
4. **Combine data across multiple backends in one Protocol**, while keeping the connection contract reusable for ad-hoc database browsing and querying.

At the same time, `arcform` is not trying to compete with warehouse-first ELT orchestrators where every transformation materialises inside a remote cloud warehouse. DuckDB 2.0's extension ecosystem (`postgres`, `mysql`, `sqlite`, `ducklake`, built-in `md:`/`quack:`, community `bigquery` and `snowflake`, and AWS's signed `athena` and `redshift` extensions on `aws.amazon.com`) plus DuckDB 2.0's `CONNECT` and remote pushdown optimizer make DuckDB a viable hub engine for all four goals above.

## Goals, Non-Goals, and Anti-Goals

### Goals

- Declare named external database connections in `arcform.yaml` under an engine-neutral `connections:` block so one Protocol can read from and combine multiple backends while preserving `arcform`'s asset-centric model.
- Run a step's SQL either as federated DuckDB SQL over attached catalogues (`pg.orders`, `warehouse.events`) or as native remote-dialect SQL via a step-level `connection: <name>` passthrough whose results land as a local table in the Protocol's DuckDB database.
- Support top-level `engine: <other>` (for supported non-DuckDB engines) as a single-default-connection shorthand for independent remote extract steps into the Protocol's local DuckDB database, allowing `Manifest::refuse_engine_arc_cannot_run` to be removed cleanly.
- Prepend a deterministic session prelude (`CREATE TEMP SECRET`, extension `INSTALL`/`LOAD`, `ATTACH`) across `arc run` (steps, checks, measures, hooks) and read-only inspection (`arc sql query`, `arc table describe`), and export the same pure prelude builder through `arcform::spec` so Brightfield can open live federated views and browse attached catalogues on the exact same contract.
- Keep credentials strictly out of `arcform.yaml`, SQL files, local history, and run records: manifest entries hold only environment-variable references, resolved from `dotenv:` and the process environment (and fed from the OS Keychain by Brightfield).
- Keep the asset graph, staleness tracking, `arc test` offline guarantees (including table fixtures for remote-connection steps), extension allowlist/pinning, and run contract honest for remote connections.

### Non-Goals

- **In-database ELT pipelines (deferred):** Running multi-statement remote-dialect DDL/DML transformations (`INSERT`, `UPDATE`, `DELETE`, `ALTER`, `DROP`, remote `CREATE TABLE`) in passthrough steps that materialise transforms inside PostgreSQL, BigQuery, Snowflake, or Redshift rather than local DuckDB. Writing tables back to databases or cloud warehouses belongs to separate publish operations and operators (for example writing Parquet to object storage for Athena/BigQuery/Snowflake, or scanner writes riding on `read_only: false` connections).
- **Brightfield UI implementation:** Brightfield's Keychain credentials panel, saved connection profiles, live-view session wiring, and ad-hoc database browser UI are follow-on work in Brightfield that consume the `arcform::spec` prelude contract defined here.
- **Native per-engine CLI runners or external Rust/ADBC drivers:** `arc` does not shell out to `psql`, `bq`, `snowsql`, or `mysql`, nor link `adbc_core` in this project. Databases without a DuckDB extension (such as Oracle or ClickHouse) wait for future extract operators.
- **Admitting unvetted community extensions or bumping DuckDB's pinned version in this change:** `bigquery` and `snowflake` remain gated by `arc`'s vetted extension allowlist until their admission proofs land, and `athena`/`redshift` (which require DuckDB `>=2.0.1` and a pinned repository entry for AWS) remain cleanly gated until the AWS repository keys are pinned; the pinned DuckDB release has since advanced to `2.0.1`, so the missing key is what holds them.

### Anti-Goals

- **One-way DuckDB lock-in in the manifest schema:** Putting raw DuckDB syntax (`ATTACH '...'`, `CREATE SECRET ...`, `postgres_query(...)`) into `arcform.yaml` would prevent adding an ADBC, native driver, or remote-engine executor behind `connections:` later.
- **Ambiguous asset identity across databases:** Letting an attached remote table strip its catalog qualifier into a local table name, or letting a step under top-level `engine: <other>` silently read a bare table name that collides between local DuckDB and the remote database.
- **Silent remote reads or false freshness:** Letting a remote table skip as fresh on re-run or hit the network during `arc test`.
- **Silent warehouse full-table scans without an escape hatch:** Failing to support raw remote-dialect passthrough (`*_query`) for BigQuery, Snowflake, Redshift, PostgreSQL, MySQL, and Athena, where DuckDB `ATTACH` does not push down complex joins, aggregations, or vendor syntax.
- **Secret leakage:** Writing credential values into `arcform.yaml`, `build/.arcform/runs/*.json`, published run records, DuckDB `ATTACH` error strings, or local history checkpoints.

## Constraints

- **DuckDB 2.0 runtime:** `arc` links DuckDB `2.0.1` (`duckdb = "=1.20001.0"`) and runs SQL steps through the DuckDB CLI (`>=2.0, <3`). DuckDB drops all `ATTACH` definitions when a process exits, so every DuckDB process that reads an attached catalogue or a view over one must execute the session prelude first.
- **Extension governance:** `arc` runs real, unmodified DuckDB releases. Core extensions (`postgres`, `mysql`, `sqlite`, `ducklake`) install from `core`; community extensions (`bigquery`, `snowflake`) must pass the vetted allowlist (`src/vetted_extensions.json`) and honour `extensions:` SHA-256 pins; vendor-signed repositories (`aws.amazon.com`) require pinned public keys and DuckDB `>=2.0.1`. Statically linked extensions (`install_mode = 'STATICALLY_LINKED'`) must have their `INSTALL` skipped cleanly as today.
- **Public library surface:** `arcform::spec` is tested by `tests/public_surface.rs` and must remain pure (no execution, no database open, no filesystem writes, no network access).
- **Backward compatibility:** Existing `engine: duckdb` Protocols without `connections:` behave identically, start no extra DuckDB processes, and keep `contract_version` backward-compatible on read.

## Approaches Considered

A fourth candidate, **per-engine native CLI runners (`psql`, `bq`, `snowsql`, `mysql`, `sqlite3`) with custom row-to-DuckDB loaders**, was dropped early: it forces users to install and authenticate six external CLIs, cannot combine multiple backends in one query, and duplicates DuckDB 2.0's own extension ecosystem.

| Approach | Summary | Trade-offs |
|---|---|---|
| **A. DuckDB-hub Protocols with engine-neutral `connections:` + extension passthrough (Chosen)** | Every Protocol stays DuckDB-centred (`engine: duckdb` is the hub). `arcform.yaml` adds engine-neutral `connections:` and optional per-step `connection: <name>`, with top-level `engine: <other>` supported as a single-default-connection shorthand. `arc` compiles `connections:` into a DuckDB `CREATE TEMP SECRET` + `ATTACH` prelude (also exported via `arcform::spec` for Brightfield) and runs `connection:` steps via `<ext>_query(...)` into local DuckDB tables. | Solves local modelling, Brightfield snapshots, live federation views, multi-backend combining, and ad-hoc browsing on one manifest shape; stays a two-way door because `connections:` is engine-neutral and `engine:` stays in the manifest. Larger initial scope than a narrow `engine:`-only fix; relies on DuckDB extensions for remote engines (and follow-on admission for community/AWS extensions). |
| **B. Narrow top-level `engine: <other>` via extension passthrough only** | Keep the single top-level `engine:` field with no `connections:` block; run every SQL step through the engine's DuckDB passthrough into local DuckDB tables. | Smallest change to ship and removes `refuse_engine_arc_cannot_run` fast; cannot combine multiple backends or mix remote extracts with DuckDB transforms in one Protocol, does not enable live views or ad-hoc browsing, and forces a manifest redesign later. |
| **C. Declared `connections:` with hybrid extensions + Rust ADBC/HTTP extractors** | Same `connections:` manifest as A, but use DuckDB core extensions only for Postgres/MySQL/SQLite and execute warehouse queries in Rust via `adbc_core` or vendor HTTP APIs into temp Parquet files loaded by DuckDB. | Avoids waiting on DuckDB community/AWS extension admission and reaches databases without DuckDB extensions; adds dynamic driver packaging, custom type mapping, and HTTP/ADBC maintenance to `arcform`, loses live `ATTACH` federation for warehouses, and goes against keeping DuckDB-capable data movement inside DuckDB. |

**Why Approach A was chosen:** The author confirmed Approach A on the basis that `arcform` targets explorers combining local and online data rather than competing with warehouse-first ELT tools. Keeping `connections:` engine-neutral ensures the DuckDB-hub execution layer is a two-way door that future native or ADBC executors, remote DuckDB endpoints (MotherDuck, Athena), or in-database engines can build on top of without breaking Protocols.

## Decisions Made

### Settled by the Author

- **Use cases in scope:** Local modelling from online databases, Brightfield visualisation over extracted local snapshots, live federated views for large remote tables, combining multiple backends in one Protocol, and keeping the connection contract suitable for ad-hoc browsing and querying.
- **Deferred:** In-database ELT pipelines (materialising transforms inside remote warehouses).
- **Approach:** Approach A, with top-level `engine: <other>` supported as a single-default-connection shorthand.
- **Two-layer connection and credential boundary:** Non-secret connection definitions and credential env-var names live in `arcform.yaml`; secret values live outside the Protocol in `.env`/process env (CLI and hosted runs) or the OS Keychain plus reusable app profiles (Brightfield).
- **Passthrough SQL file rules:** A single `SELECT` / `WITH ... SELECT` lands in local DuckDB as table `<step.name>`; a single `CREATE [OR REPLACE] TABLE <target> AS <select>` extracts `<target>` and `<select>` via `sqlparser-rs`, runs `<select>` remotely via `<ext>_query`, and creates `<target>` in local DuckDB; mutating DDL/DML (`INSERT`, `UPDATE`, `DELETE`, `DROP`, `ALTER`) in a passthrough step is refused cleanly.
- **Multi-step Protocols under top-level `engine: <other>`:** Restricted to independent remote extract steps. If a passthrough step references a table produced locally by an earlier step, `arc` refuses it clearly and directs the author to `engine: duckdb` with `connections:` for extract-then-transform pipelines (preserving unambiguous asset identity across databases).
- **Writes to `read_only: false` connections from DuckDB SQL steps:** Allowed when the connection explicitly sets `read_only: false` (default remains `read_only: true`). Any created or changed `<conn>.<table>` on a remote connection is recorded as `AssetKind::Remote` (refused by `arc test`, always stale, never measured locally in the run contract), so future scanner-based publish operations ride straight on `connections:`.
- **Checks, measures, and hooks:** Run in DuckDB SQL against the Protocol's local DuckDB (with `connections:` attached via prelude) by default, even on a top-level non-DuckDB `engine:` Protocol. Setting `connection: <name>` on a check or measure runs its one query remotely via `<ext>_query`.

### Calls Made on the Author's Behalf

Please review these calls while reading the design:

1. **Connection name syntax:** Connection names in `connections:` follow `[a-z][a-z0-9_]*` (matching Protocol names) and cannot be DuckDB reserved catalogue names (`memory`, `temp`, `system`, `main`) or match `manifest.name`, so catalog qualification (`<conn>.<table>`) is never ambiguous.
2. **Inline secret refusal:** `Connection` uses `#[serde(deny_unknown_fields)]`, rejecting literal `password:`, `token:`, `secret:`, etc. directly on a connection entry; `credentials:` maps logical slots to valid env-var names only, and `options:` rejects secret-looking keys via `contract::is_secret_key`.
3. **Ambient auth vs fail-fast credentials:** Any credential slot declared under `credentials:` is **fail-fast** before step 1 (missing env var refuses the run naming the connection, slot, and env var). Omitting a slot allows DuckDB's extension to use **ambient auth** (local Postgres peer/trust/`.pgpass`, BigQuery ADC, AWS IAM role / `aws_profile`).
4. **Implicit connection for top-level `engine: <other>`:** Synthesised under the internal alias **`_engine`** (which cannot collide with `manifest.name`, since Protocol names cannot start with `_`) **only** when `!engine_is_duckdb(&manifest.engine)`, no `connections.<canonical_engine>` exists, and at least one `sql:` step has `connection: None`. `manifest.db` always remains the Protocol's local DuckDB working database (`Manifest::db_path`, `protocol_db_path`, `arc test`), never overloaded as a SQLite source; implicit `engine: sqlite` reads `ARC_SQLITE_PATH` (or `connections.sqlite.path`).
5. **Pure `arcform::spec::connection_prelude` API shape:** Takes `PreludeOptions { mode: PreludeMode (Strict | BestEffort), force_read_only: bool, include_install: bool, statically_linked: BTreeSet<String>, installed_extensions: Option<BTreeSet<String>> }` and returns `ConnectionPrelude` with separated `install_statements` and `attach_statements`, `env_vars`, `temp_files` (for raw BigQuery JSON key text without doing disk I/O inside `arcform::spec`), `secret_values`, `descriptors`, and `skipped` (populated in `BestEffort` mode). This lets one pure function serve `arc run`, `arc sql query`, `arc table describe`, and Brightfield without duplication.
6. **Dialect parity for checks, measures, hooks, and test breaks:** For **runnable** engines (`duckdb` and every supported `ConnectionType`), checks, measures, hooks, and test breaks with `step.connection == None` parse in **DuckDB dialect** across both `arc run` and `arc protocol read` (removing any contradiction between read and run; existing read-only dialect tests update to cover unrunnable engines like `custom`, which still parse in `manifest.engine` dialect without starting DuckDB).
7. **Local file-backed connections in `AssetGraph`:** When a step reads `local_crm.customers` from a local `sqlite`, `duckdb`, or local `ducklake` connection (`path: data/crm.sqlite`), `step_assets.reads` records `data/crm.sqlite` as `AssetKind::File` (so staleness hashes the file directly, `contract.rs` measures it, and upstream steps producing `data/crm.sqlite` wire into the DAG automatically), while `StatementReading` keeps the table-level `local_crm.customers` provenance.
8. **Read-only inspection (`arc sql query`, `arc table describe`):** Always passes `force_read_only: true`, `include_install: false`, and `PreludeMode::BestEffort` to `connection_prelude` (still emitting `READ_WRITE` on Redshift handles where DuckDB requires it), so inspecting local tables works offline without live credentials; a query failing with a catalog error matching a skipped connection augments the error with the missing env var or extension hint. `inspect.rs::find_table` filters `table_catalog = current_database()` so attaching remote catalogues never breaks bare local `arc table describe` or triggers accidental full-table remote scans.
9. **Table fixtures in `arc test`:** Relaxes `refuse_unfixturable` specifically for a step that reads a remote connection and produces exactly one `AssetKind::Table` (and does not publish): a checked-in `.csv`/`.tsv`/`.parquet`/`.json`/`.jsonl`/`.ndjson`/`.xlsx` fixture replaces that step in the test copy with a generated local DuckDB SQL step (`CREATE OR REPLACE TABLE "<target>" AS SELECT * FROM '<placed_fixture>';`), preserving `break:` and control-run verification.

## Detailed Design

### 1. Manifest Schema (`src/manifest.rs`)

Add `connections` to `Manifest` and `connection` to `Step`:

```yaml
name: revenue_audit
engine: duckdb              # default "duckdb"; supported non-duckdb engines act as single-connection shorthand
dotenv: [.env]

connections:
  app_db:
    type: postgres          # required: ConnectionType
    host: db.internal       # optional (or via standard libpq env)
    port: 5432              # optional
    database: app           # optional
    schema: public          # optional (attached schema filter where supported)
    read_only: true         # optional, default true
    options:                # optional, non-secret allowlisted engine options
      sslmode: require
    credentials:            # optional map of logical credential slot -> env var name
      user: PG_USER
      password: PG_PASSWORD
  local_crm:
    type: sqlite
    path: data/crm.sqlite   # local file path (relative to Protocol dir or absolute)
    read_only: true

steps:
  - name: recent_orders
    connection: app_db      # runs in postgres dialect via postgres_query(), lands table `recent_orders` in DuckDB
    sql: models/recent_orders.sql

  - name: combined_metrics
    sql: models/combined_metrics.sql

  - name: check_totals
    check: checks/totals.sql
    risk: "Totals disagree with ledger"
    # connection: app_db    # optional: runs check remotely via *_query instead of local DuckDB
```

#### Struct shapes (published in `arcform::spec`)

- `Manifest.connections: IndexMap<String, Connection>` (`#[serde(default, skip_serializing_if = "IndexMap::is_empty")]`). `IndexMap` preserves declaration order for deterministic prelude generation and contract output.
- `Connection` (`#[serde(deny_unknown_fields)]`):
  - `r#type: ConnectionType` (serialized as `type:`)
  - `host: Option<String>`
  - `port: Option<u16>`
  - `database: Option<String>`
  - `schema: Option<String>`
  - `path: Option<String>` (for `sqlite`, `duckdb`, `ducklake`, `motherduck` target URI, or `athena`/`redshift` path)
  - `read_only: Option<bool>` (effective default `true`)
  - `options: BTreeMap<String, String>` (non-secret allowlisted engine options per `ConnectionType`)
  - `credentials: BTreeMap<String, String>` (logical credential slot -> env var name)
- `Step.connection: Option<String>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).

#### Manifest validation rules (enforced at `Manifest::load` / `Manifest::from_yaml_str`)

- Every connection name matches `[a-z][a-z0-9_]*` and is not one of `memory`, `temp`, `system`, `main`, or `manifest.name`.
- Unknown fields on `Connection` are rejected (automatically refusing inline `password:`, `token:`, `secret:`, `key_id:`, `service_account_json:`, etc.).
- Every key in `credentials:` must be in the allowed slot list for that `ConnectionType`, and its value must be a valid environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`), rejecting inline URLs or tokens.
- Every key in `options:` must be in the non-secret allowlist for that `ConnectionType` and must not match `contract::is_secret_key`.
- `step.connection` is allowed only on `sql:`, `check:`, and `measure:` steps (refused on `op:`, `command:`, and all hooks), and must reference a key in `manifest.connections`.
- For `sqlite` and `duckdb` connections, `path:` is required and non-blank; `host`, `port`, and `credentials` are refused.
- For `motherduck`, `database:` or `path:` is required.
- Removing `Manifest::refuse_engine_arc_cannot_run`: `Manifest::load` continues to accept any `engine:` string (keeping `arc protocol read` working for arbitrary dialects such as `custom`), while `arc run` and `arc test` validate that `engine` is either `duckdb` or a runnable `ConnectionType` (refusing unknown names such as `engine: oracle` on Protocols that hold SQL with a clear message listing the runnable engines).

### 2. Supported Connection Types and Engine Table

One central descriptor table (`src/connection.rs`) drives validation, extension governance, prelude generation, passthrough execution, dialect routing, and `arcform::spec` export.

| `ConnectionType` (`engine:` aliases) | DuckDB extension & repo | Min DuckDB | `ATTACH` catalogue | Passthrough call | Local or Remote | Allowed `credentials:` slots |
|---|---|---|---|---|---|---|
| `postgres` (`postgresql`) | `postgres` (`core`) | `2.0.0` | Yes (`TYPE postgres`) | `postgres_query('<conn>', '<sql>')` | Remote | `user`, `password`, `oauth_token` |
| `mysql` | `mysql` (`core`) | `2.0.0` | Yes (`TYPE mysql`) | `mysql_query('<conn>', '<sql>')` | Remote | `user`, `password` |
| `sqlite` (`sqlite3`) | `sqlite` (`core`) | `2.0.0` | Yes (`TYPE sqlite`) | *(DuckDB query over attached sqlite)* | Local (`File`) | *(none)* |
| `duckdb` | *(built-in)* | `2.0.0` | Yes (native) | *(DuckDB query over attached duckdb)* | Local (`File`) or Remote (`https://`/`s3://`) | *(none)* |
| `ducklake` | `ducklake` (`core`) | `2.0.0` | Yes (`TYPE ducklake`) | *(DuckDB query)* | Local if local path, else Remote | `key_id`, `secret`, `session_token` |
| `motherduck` | `motherduck` (`core`/built-in) | `2.0.0` | Yes (`md:<db>`) | *(DuckDB query)* | Remote | `token` |
| `bigquery` | `bigquery` (`community`, vetted) | `2.0.0` | Yes (`TYPE bigquery`) | `bigquery_query('<conn>', '<sql>')` | Remote | `service_account_path`, `service_account_json` |
| `snowflake` | `snowflake` (`community`, vetted) | `2.0.0` | Yes (`TYPE snowflake`, read-only) | `snowflake_query('<sql>', '__arc_conn_<conn>')` | Remote | `user`, `password`, `private_key`, `private_key_password`, `token` |
| `athena` | `athena` (`aws.amazon.com`, pinned) | `2.0.1` | Yes (`TYPE athena`) | `athena_query('<conn>', '<sql>')` | Remote | `key_id`, `secret`, `session_token` |
| `redshift` | `redshift` (`aws.amazon.com`, pinned) | `2.0.1` | Handle only (`TYPE redshift`, no `READ_ONLY`) | `redshift_query('<conn>', '<sql>')` | Remote | `key_id`, `secret`, `session_token` |

#### Implicit connection rules for top-level `engine: <other>`

When `!introspect::engine_is_duckdb(&manifest.engine)`:
- If `manifest.connections` contains a key equal to the canonical engine name (for example `postgres` for `engine: postgresql`), steps with `connection: None` use that connection.
- Otherwise, if at least one `sql:` step has `connection: None`, `arc` synthesises an implicit connection aliased `_engine` of that `ConnectionType`:
  - `postgres`: uses standard libpq ambient env (`PGHOST`, `PGPORT`, `PGDATABASE`, `PGUSER`, `PGPASSWORD`, `PGOAUTHTOKEN`) via `ATTACH '' AS _engine (TYPE postgres, READ_ONLY)`.
  - `mysql`: uses standard MySQL ambient env (`MYSQL_HOST`, `MYSQL_TCP_PORT`, `MYSQL_DATABASE`, `MYSQL_USER`, `MYSQL_PWD`) via `ATTACH '' AS _engine (TYPE mysql, READ_ONLY)`.
  - `sqlite`: requires `ARC_SQLITE_PATH` in `dotenv:` or process env (never reads `manifest.db`, which remains the Protocol's local DuckDB working database).
  - `bigquery`: requires `GOOGLE_CLOUD_PROJECT` (and uses `GOOGLE_APPLICATION_CREDENTIALS` or ADC).
  - `snowflake`: reads `SNOWFLAKE_ACCOUNT`, `SNOWFLAKE_USER`, `SNOWFLAKE_DATABASE`, and auth env (`SNOWFLAKE_PASSWORD` / `SNOWFLAKE_PRIVATE_KEY` / `SNOWFLAKE_TOKEN`).
  - `athena` / `redshift`: reads `AWS_REGION` (or `AWS_DEFAULT_REGION`) plus `ARC_ATHENA_WORKGROUP` / `ARC_REDSHIFT_TARGET` and uses AWS default credential chain (`CREATE SECRET ... (TYPE aws, PROVIDER credential_chain)`).
- If no `sql:` step has `connection: None` (every step already names an explicit `connection:`), no implicit `_engine` connection is synthesised.

#### Capability and rollout gates (fail fast before any step runs)

- **Core types (`postgres`, `mysql`, `sqlite`, `duckdb`, `ducklake`, `motherduck`):** runnable immediately on DuckDB `2.0.0`.
- **Community types (`bigquery`, `snowflake`):** checked against `src/vetted_extensions.json` and `manifest.extensions:` pins through the existing `check_extension_installs` / `check_extension_pins` pipeline before step 1. Until admitted to the vetted list, `arc run` refuses before any step runs with a message naming the extension and vetted list.
- **Vendor-signed repository types (`athena`, `redshift`):** checked against the pinned repository table (alias, prefix and full public keys; see Section 10) and against the detected DuckDB CLI version (`>=2.0.1`). On a DuckDB `2.0.0` CLI, `arc run` refuses before step 1 naming the `>=2.0.1` requirement; on `2.0.1` or later it refuses saying no public key is pinned for the AWS extension repository yet.

### 3. Session Prelude Generation and `arcform::spec` Export

Create a pure module `src/connection.rs` exporting the prelude builder through `arcform::spec` (and enumerating every new public type in `tests/public_surface.rs`):

```rust
pub enum PreludeMode {
    /// Fail on any missing declared credential or unavailable extension (used by `arc run`).
    Strict,
    /// Skip connections missing credentials or uninstalled extensions, recording each in `skipped` (used by `arc sql query`, `arc table describe`, and offline Brightfield).
    BestEffort,
}

pub struct PreludeOptions {
    pub mode: PreludeMode,
    /// Force `READ_ONLY` on every `ATTACH` (except Redshift handles, which reject `READ_ONLY` and require `READ_WRITE` on a read-only DuckDB).
    pub force_read_only: bool,
    /// Emit `INSTALL` statements (true for `arc run`, false for read-only inspection where `autoinstall_known_extensions = false`).
    pub include_install: bool,
    /// Lowercased names/aliases of statically linked extensions whose `INSTALL` must be omitted.
    pub statically_linked: BTreeSet<String>,
    /// Optional set of extensions already installed locally (used in `BestEffort` mode when `include_install == false` to skip uninstalled extensions cleanly).
    pub installed_extensions: Option<BTreeSet<String>>,
}

pub struct PreludeTempFile {
    /// Env var to bind to the written temp file path (for example `GOOGLE_APPLICATION_CREDENTIALS`).
    pub env_var: String,
    /// File contents (for example raw BigQuery service-account JSON); callers write with mode 0600 inside their temp dir.
    pub contents: String,
}

pub struct SkippedConnection {
    pub name: String,
    pub reason: String,
}

pub struct ConnectionPrelude {
    /// Extension repository + `INSTALL` statements (empty when `include_install == false` or all required extensions are statically linked).
    pub install_statements: Vec<String>,
    /// `LOAD`, `CREATE TEMP SECRET`, and `ATTACH` statements, in manifest connection order.
    pub attach_statements: Vec<String>,
    /// Environment variables callers must inject into the DuckDB process (for example `MOTHERDUCK_TOKEN`, `GOOGLE_APPLICATION_CREDENTIALS`).
    pub env_vars: BTreeMap<String, String>,
    /// Temp files callers must materialise at mode 0600 before running the prelude (for example raw BigQuery `service_account_json`).
    pub temp_files: Vec<PreludeTempFile>,
    /// Extensions required by attached connections, for extension-guard vetting and pin checks.
    pub required_extensions: Vec<RequiredExtension>,
    /// Every resolved secret value embedded in secrets, env vars, or temp files, for redaction and stderr scrubbing.
    pub secret_values: Vec<String>,
    /// Non-secret descriptors for `run.engine.connections`.
    pub descriptors: Vec<ConnectionDescriptor>,
    /// Connections skipped in `BestEffort` mode, with human-readable reasons.
    pub skipped: Vec<SkippedConnection>,
}
```

#### Security and execution rules for the prelude

- **Credentials go into `CREATE TEMP SECRET`, never into `ATTACH` connection strings.** For `postgres`, `mysql`, `snowflake`, `athena`/`redshift` (`TYPE aws`), and `ducklake` S3 (`TYPE s3`), `arc` emits `CREATE TEMP SECRET __arc_conn_<name> (...);` and attaches with `SECRET __arc_conn_<name>` so a connection error never echoes a password or key in DuckDB's stderr.
- **Process-env auth and BigQuery JSON:** `motherduck` maps `credentials.token` to `env_vars["MOTHERDUCK_TOKEN"]`. `bigquery` supports `credentials.service_account_path` (passed directly in `env_vars["GOOGLE_APPLICATION_CREDENTIALS"]`) and `credentials.service_account_json` (if the resolved value starts with `{`, emitted in `temp_files` for `GOOGLE_APPLICATION_CREDENTIALS` so both CLI `.env` paths and Keychain raw JSON work seamlessly; otherwise passed as a path in `env_vars`).
- **Temp prelude file handling in `arc run`:** Write the prelude (and any `temp_files`) inside `AnswerDir` under the system temporary directory at file mode `0600`, never inside the Protocol directory, and delete them when the step exits. The Protocol's own `.sql` files are never modified.
- **Skipping `INSTALL` for statically linked extensions:** Prelude `INSTALL` statements consult `engine.statically_linked_extensions()` via `PreludeOptions.statically_linked`, omitting `INSTALL` (and recording `skipped_installs` with `place: "connection '<name>'"`) when statically linked.

### 4. Passthrough SQL Execution (`connection:` Steps and Top-Level Non-DuckDB `engine:`)

A `sql:` step runs in **passthrough mode** when:
- `step.connection` is `Some(conn_name)`, OR
- `step.connection` is `None` and `!introspect::engine_is_duckdb(&manifest.engine)` (using the resolved default connection for `manifest.engine`).

#### Parsing and classifying the passthrough SQL file

`arc` parses the file with `sqlparser-rs` in the connection's dialect (`introspect::dialect_for_engine`) and classifies its statements:

1. **Single `SELECT` / `WITH ... SELECT`:**
   - Target table in local DuckDB: `step.name` (quoted as `"<step.name>"`).
   - Query text sent to remote engine: the trimmed statement text without trailing `;`.
2. **Single `CREATE [OR REPLACE] TABLE <target> AS <query>` (CTAS):**
   - Target table in local DuckDB: last identifier of `<target>`, case-preserved as in `AssetGraph` (quoted as `"<target>"`).
   - Query text sent to remote engine: exact `<query>` substring from the original file (preserving vendor dialect syntax verbatim).
3. **Anything else (0 statements, >1 statement, or mutating DDL/DML such as `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `ALTER`, `DROP`, `CREATE VIEW` without `SELECT`):**
   - Refused before execution with a clear message stating that a remote-connection step holds one `SELECT` or `CREATE TABLE ... AS SELECT` query whose result lands in local DuckDB, and that writing back to a remote database requires a publish step or a `read_only: false` DuckDB step.
4. **Upstream local-table reference check (multi-step guard):**
   - If a passthrough step's SQL reads an unqualified table name matching a local `AssetKind::Table` created or changed by an earlier step in the Protocol, `arc` refuses it during graph validation with a clear message explaining that passthrough steps run on the remote connection (where local DuckDB tables do not exist) and directing the author to `engine: duckdb` with `connections:` for extract-then-transform pipelines.

#### Wrapper SQL executed on DuckDB

For a connection `<conn>` with a string-passthrough table function:

```sql
CREATE OR REPLACE TABLE "<target>" AS
SELECT * FROM postgres_query('<conn>', '<escaped_remote_sql>');
```

(Using each `ConnectionType`'s exact passthrough signature from the table in Section 2, such as `snowflake_query('<escaped_remote_sql>', '__arc_conn_<conn>')`.)

For `sqlite`, `duckdb`, `ducklake`, and `motherduck` (which DuckDB reads directly with no string passthrough):
- Attach `<conn>` in the prelude, record the local database alias (`current_database()`, or explicit `main` target after `USE <conn>`), and run `CREATE OR REPLACE TABLE "<local_catalog>".main."<target>" AS <query>;` so the table lands in the Protocol's local DuckDB database.

#### Removing `Manifest::refuse_engine_arc_cannot_run`

Delete `Manifest::refuse_engine_arc_cannot_run` from `src/manifest.rs` and its call sites in `src/runner.rs` and `src/protocol_test/mod.rs`. Replace it with a pre-run capability check in `src/runner.rs` and `src/protocol_test/mod.rs` that validates every active connection (and implicit `_engine` connection when `engine != duckdb`) for supported `ConnectionType`, extension vetting/pins, DuckDB version floor, and required credentials before any step runs.

### 5. Checks, Measures, and Lifecycle Hooks

- **Checks and measures (`src/check.rs`, `src/runner.rs`):**
  - When `step.connection` is `None` (on any runnable Protocol, including top-level `engine: postgres`): `check.rs` reads the file in **DuckDB dialect** and runs it against the Protocol's local DuckDB database with the `connections:` prelude loaded. `measures` and `measure_history` temp tables, 20-row sampling, and `severity` work identically across all runnable engines.
  - When `step.connection` is `Some(conn_name)`: `check.rs` reads the file in `<conn_name>`'s `sqlparser-rs` dialect (enforcing one query statement) and wraps the query inside `CREATE TEMP TABLE __arc_rows AS SELECT * FROM <passthrough_call>;` within `check.rs`'s existing DuckDB wrapper, keeping row counts, sampling, and measure history intact.
  - On **unrunnable** read-only manifests (`engine: custom`, `engine: oracle`), `arc protocol read` continues to read checks and measures in `manifest.engine` dialect without starting DuckDB.
- **Lifecycle hooks (`on_init`, `on_success`, `on_failure`, `on_exit`):**
  - `connection:` is refused on hooks at manifest load.
  - SQL hooks on runnable Protocols run in DuckDB SQL with the `connections:` prelude loaded (and are read in DuckDB dialect in `arc protocol read` and `arc test`; unrunnable read-only manifests keep `manifest.engine` dialect).

### 6. SQL Introspection, Asset Graph, and Staleness

#### Catalog-aware introspection (`src/duckdb_lineage.rs`, `src/introspect.rs`, `src/asset.rs`)

Pass the Protocol's declared connection map (alias -> local file path or remote) into `AssetGraph::build_with_sql`:

- **DuckDB SQL step (`step.connection.is_none()` and `engine: duckdb`):**
  - `duckdb_lineage.rs` already records `catalog: Option<String>` and `schema: Option<String>` on each `Relation` (reads, creates, changes, destroys).
  - When a table reference's `catalog` matches a declared connection `<conn>` (case-insensitively):
    - **If `<conn>` is remote:** preserve the qualifier (`<conn>.<schema>.<table>` or `<conn>.<table>`) on reads, creates, changes, and destroys, and classify the asset as `AssetKind::Remote`. Never strip `<conn>` into a bare local table name.
    - **If `<conn>` is a local file (`sqlite`, `duckdb`, local `ducklake`):** record the connection's resolved manifest path (for example `data/crm.sqlite`) as `AssetKind::File` in `step_assets.reads` (or `changes` if written with `read_only: false`), so staleness hashes the file bytes and upstream file-producing steps wire into the DAG automatically. Preserve `<conn>.<table>` in `StatementReading` (`arc protocol read`) for table-level provenance.
  - Recognise direct DuckDB SQL calls to passthrough table functions (`postgres_query`, `mysql_query`, `bigquery_query`, `snowflake_query`, `redshift_query`, `athena_query`) when their catalog/secret argument names a declared remote connection: record a remote input asset `<conn>:` (`AssetKind::Remote`) and do not emit a false `unread_table_functions` warning for that call.
- **Passthrough step (`step.connection.is_some()`, or top-level non-DuckDB `engine:`):**
  - Parse SQL with `introspect::read_sql_for_engine_with(&sql_content, conn.dialect_name(), None)` (pure `sqlparser-rs`).
  - **Produced asset:** `AssetKind::Table` named `<step.name>` (for `SELECT`) or `<target>` (for `CREATE TABLE <target> AS <select>`).
  - **Read assets:**
    - If `<conn>` is remote: prefix each discovered input table with `<conn>.` and record it as `AssetKind::Remote`. If the query reads no tables (for example `SELECT 1`), still record `<conn>:` as `AssetKind::Remote` so staleness and `arc test` always recognise the remote dependency.
    - If `<conn>` is a local file (`sqlite`, `duckdb`, local `ducklake`): record the connection's `path` as `AssetKind::File` in `step_assets.reads` (and keep table names in `StatementReading`).

#### Staleness (`src/state.rs`, `src/runner.rs`)

- Any step reading or writing an `AssetKind::Remote` asset is **never fresh** (always re-runs unless gated by explicit step `preconditions:`), matching existing remote-URL behaviour.
- A step reading a local `sqlite`/`duckdb` connection hashes the connection's file on disk (`AssetKind::File`), skipping as `hash_clean` when unchanged.
- Include a deterministic hash of each referenced connection's non-secret `ConnectionDescriptor` in the step's config hash so changing a connection's host, port, database, schema, path, or options invalidates dependent steps.

### 7. `arc test` Offline Guarantees and Table Fixtures (`src/protocol_test/`)

- **Network refusal (`src/protocol_test/plan.rs`):**
  - Any kept step, check, measure, or hook reading or writing an `AssetKind::Remote` asset refuses the test with a clear message naming the step and connection, unless the step is replaced by a fixture.
  - Hooks reading or writing a remote connection cannot be fixtured and always refuse the test.
- **Table fixtures for remote-connection steps:**
  - In `refuse_unfixturable`, allow a fixture to key a step (by step name or produced table name) when the step: (a) does not publish, (b) reads at least one `AssetKind::Remote` connection asset (and writes no remote asset), and (c) produces **exactly one** `AssetKind::Table` (and no files).
  - Copy the checked-in fixture (`.csv`, `.tsv`, `.parquet`, `.json`, `.jsonl`, `.ndjson`, `.xlsx`) into `.arc-test/fixtures/<step>.<ext>` and apply any `break:` statements through `fixture.rs`'s existing round-trip + control-run machinery.
  - In the test copy's rewritten `arcform.yaml` (`src/protocol_test/run.rs`), replace the fixtured step's `connection:` and `sql:` with a generated `.arc-test/steps/<step>.sql` containing `CREATE OR REPLACE TABLE "<target>" AS SELECT * FROM '<placed_fixture>';`, strip unreferenced remote `connections:` from the copy's manifest, and rewrite top-level non-DuckDB `engine:` to `duckdb` in the copy when all remote steps were fixtured.
  - Local `sqlite`/`duckdb` file connections stay runnable in `arc test` when their path stays inside the Protocol folder (refused if `leaves_the_folder` holds).

### 8. Credentials, Secrets, and Run Contract (`src/runner.rs`, `src/contract.rs`)

- **Credential resolution precedence:** Match `ducklake_write@1`'s exact precedence (`dotenv:` files in declared order, then process environment for any key not set in `dotenv:`, reusing one shared lookup helper).
- **Secret redaction (`record_secrets` + stderr scrubbing):**
  - Collect every resolved value from `ConnectionPrelude.secret_values` (plus ambient secret env vars for implicit `_engine` connections such as `PGPASSWORD`, `MYSQL_PWD`, `MOTHERDUCK_TOKEN`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `SNOWFLAKE_PASSWORD`, `SNOWFLAKE_PRIVATE_KEY`) into `record_secrets`.
  - Scrub any secret value present in captured DuckDB stderr before persisting `Error::StepFailed`, run records, or `ARC_TEST_ERROR_FILE`.
  - `public_record` refuses upload if any secret value appears anywhere in the JSON, reusing the existing gate.
- **Run contract additions (`src/contract.rs`):** Backward-compatible optional fields (no `CONTRACT_VERSION` bump required):
  - `run.engine.connections: Vec<ConnectionDescriptor>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`), non-secret summaries only.
  - `StepEntry.connection: Option<String>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`), naming the connection when the step ran in passthrough mode.
  - Extensions loaded by the prelude are automatically recorded in `run.engine.extensions` via `LoadedExtensions`.
  - `build_assets` skips local DuckDB `SELECT count(*)` / content-hash measurement for `AssetKind::Remote` assets (existing behaviour for URLs, now covering remote `<conn>.<table>` reads and writes too).

### 9. Read-Only Commands (`arc protocol read`, `arc sql query`, `arc table describe`)

- **`arc protocol read` (`src/protocol_reading.rs`):**
  - Validates `connections:` and step `connection:` without opening a database or requiring credentials.
  - Exposes `connections: Vec<ConnectionDescriptor>` on `ProtocolReading` (the same non-secret descriptor `run.engine.connections` carries) and `connection: Option<String>` on `StepReading`.
  - Uses each step's effective dialect (`step.connection`'s type; else `manifest.engine` for passthrough `sql:` steps and unrunnable manifests; else `"duckdb"` for checks, measures, and hooks on runnable manifests).
- **`arc sql query` and `arc table describe` (`src/inspect.rs`):**
  - Opens the Protocol's `.duckdb` file read-only (`open_read_only`), queries `duckdb_extensions()` on the open connection for installed extensions, and calls `connection_prelude` with `PreludeMode::BestEffort`, `force_read_only: true`, `include_install: false`.
  - Executes `attach_statements` on the read-only connection (writing any `temp_files` into a scoped temp dir cleaned up on drop).
  - If the user's query fails with a DuckDB catalog error naming a `SkippedConnection`, appends the exact skip reason (missing env var or uninstalled extension) to the error message.
  - Updates `inspect.rs::find_table` to filter `table_catalog = current_database()` so attached remote catalogues never break bare local `arc table describe <table>` or trigger full-table remote scans; local live federated views in `current_database()` remain describable.

### 10. Extension Guard Updates (`src/engine.rs`)

- Keep all existing user-SQL refusals unchanged (`INSTALL ... FROM <unvetted>`, repository settings, directory settings, parser switches).
- Generalise the repository admission `src/engine.rs` already enforces for Query.Farm (an alias, a `WITH PREFIX` URL and the full `USING PUBLIC KEY` keys, registered under `SET allow_extension_repositories = 'allowed'`) into a table of pinned repositories, each entry holding an alias, a prefix, its full public keys and a minimum DuckDB version, with Query.Farm as the first entry. A repository is never registered by host name, which arc refuses because DuckDB 2.0.1 would fetch and trust that host's keys unasked. The AWS repository that publishes `athena` and `redshift` gets an entry when its keys are pinned; until then both types are refused before step 1.
- Route `ConnectionPrelude.required_extensions` through the same pre-run `check_extension_installs` / `check_extension_pins` pipeline before step 1, and hash-verify any pinned community extensions again at run end.

## What Is Left to the Builder

- Exact Rust module decomposition inside `src/connection.rs` (for example splitting manifest types, descriptor table, prelude builder, and passthrough SQL extractor).
- Verifying DuckDB 2.0.0 CLI `-init <prelude> -f <step>` vs combined temp-file behaviour empirically (confirming `.bail on`, exit codes, error line numbers, and `LoadedExtensions` reporting on DuckDB 2.0.0) and picking the cleaner execution wrapper.
- Exact non-secret `options:` allowlist per `ConnectionType` against DuckDB 2.0.0 extension documentation.
- Exact wording of manifest validation and runtime error messages, keeping them consistent with `arcform`'s plain-language style.
- Test suite layout: unit tests for manifest parsing, secret refusal, `connection_prelude` (Strict and BestEffort), catalog-aware lineage, staleness, and `arc test` planning; real end-to-end tests against a local SQLite file (using DuckDB's real `sqlite` extension, testing `connections:` federation, top-level `engine: sqlite` shorthand, `arc test` table fixtures + `break:`, and `arc sql query`/`arc table describe`); mock-`Engine` integration tests pinning prelude and passthrough SQL for `postgres`, `mysql`, `bigquery`, `snowflake`, `athena`, and `redshift`; and an optional ignored live-Postgres test gated on an env var.
