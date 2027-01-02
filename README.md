# Arcform

> Local-first data analysis and SQL pipelines in one binary, for people and their agents.

Arcform's command, `arc`, runs a data workflow from one folder: `arcform.yaml` and the SQL files beside it (a Protocol). One binary fetches external data, models it in DuckDB SQL, runs built-in analytics operators, exports results, and records a local version history of every change. Because `arc` reads each SQL query to trace the tables it loads and writes, `arc run` verifies declared step order against those dependencies and skips steps whose inputs and SQL have not changed. When an AI agent explores data through `arc mcp`, it leaves behind a versioned Protocol anyone can inspect and re-run.

**Docs:** [Overview](https://meridian.online/docs/arcform) | [Quick start](https://meridian.online/docs/arcform/quick-start) | [Guides](https://meridian.online/docs/arcform/guides) | [CLI reference](https://meridian.online/docs/arcform/cli) | [Operations catalogue](https://meridian.online/docs/arcform/operations)

Arcform is MIT-licensed and pre-1.0. On `main`, this repository can describe changes not yet in a release (listed under `[Unreleased]` in [CHANGELOG.md](CHANGELOG.md)); for a released version, read the README at its tag on the [releases page](https://github.com/meridian-online/arcform/releases).

## Install

```sh
curl -fsSL https://install.meridian.online/arc | bash
```

This installs a release build for macOS (Apple silicon and Intel) or Linux (`x86_64` and `aarch64`, glibc 2.35 or later) into `~/.local/bin`. If no suitable `duckdb` is on `PATH`, the installer also installs DuckDB v2.0.1 into `~/.duckdb/cli/2.0.1`; set `ARC_SKIP_DUCKDB=1` to leave DuckDB alone.

Or build from source with Cargo:

```sh
cargo install arcform --locked --features mcp,bundled-duckdb,opendal
```

From a repository checkout (with `make` and C/C++ compilers), build the full release feature set (adding `parse_international_address`):

```sh
cargo build --release --locked --features mcp,bundled-duckdb,opendal,libpostal
```

**Runtime requirements:**

- **DuckDB CLI (`duckdb` on `PATH`):** `>=2.0, <3` (v2.0.1 recommended), with DuckDB's autocomplete extension (`arc` uses `sql_tokenize` to inspect SQL steps). Set `ARC_DUCKDB_BIN` to point at a specific binary.
- **Optional tools:** [FineType](https://github.com/meridian-online/finetype) 0.6.54+ for semantic typing and validation (`0.6.60+` for `nominations:`), [uv](https://docs.astral.sh/uv/) for Python operators, [Bun](https://bun.com) 1.3.3+ for JS/TS steps, and [uvr](https://github.com/nbafrank/uvr) 0.4.8+ for R steps.

## Quick start

Create a Protocol folder and write a small CSV:

```sh
arc create-protocol shop
cd shop
printf 'region,amount\nnorth,120\nsouth,85\nnorth,45\n' > orders.csv
```

Record two SQL steps. Recording writes SQL files and updates `arcform.yaml` without running anything yet:

```sh
arc sql record "SELECT * FROM read_csv('orders.csv')" --name orders
arc sql record "SELECT region, count(*) AS orders, sum(amount) AS revenue FROM orders GROUP BY region" --name revenue
```

Run the Protocol, then inspect the resulting table read-only (both inspection commands print JSON):

```sh
arc run
arc table describe revenue
arc sql query "SELECT * FROM revenue ORDER BY revenue DESC"
```

The database lives in `~/.arcform/db` unless `arc create-protocol --db <file>` sets another path, and every recorded change appends to `protocol-versions.jsonl` so `arc history` can list and restore versions. See the [Quick start](https://meridian.online/docs/arcform/quick-start) for the full walkthrough, [CLI reference](https://meridian.online/docs/arcform/cli) for every command, and [`examples/brewtrend`](examples/brewtrend) for a multi-step Protocol that fetches live data, caches downloads, and exports Parquet.

## What's in the box

- **Ingress:** DuckDB's `read_*` functions, external database connections and read-only browsing (`arc database`), plus operators for HTTP, object storage, archives, and APIs.
- **Modelling:** DuckDB SQL steps with automatic lineage and staleness tracking, plus `arc test` for fixture-backed checks and `break:` refusal tests.
- **Text and analytics:** SQL text embeddings and classification, local operators for [sentiment and language](operators/analyse_text/README.md), [topics](operators/find_topics/README.md), [UMAP](operators/umap_project/README.md), [PCA/SVD/t-SNE](operators/reduce_columns/README.md), [Splink](operators/splink/README.md), [forecasting](operators/statsforecast/README.md), [optimisation](operators/highs/README.md), and pinned Python, JS/TS, or R scripts.
- **Egress and reporting:** Parquet export, DuckLake publishing, database writes, Frictionless Data Package descriptors, FineType validation, charts, and bound Markdown reports.
- **Local history and agents:** git-friendly version history (`arc history`) and a stdio MCP server (`arc mcp`) with six bundled workflow skills.

Browse every operation and operator in the [operations catalogue](https://meridian.online/docs/arcform/operations).

## Using arc from an agent

Release builds include `arc mcp` and six workflow skills ([`skills/`](skills/)). Give your agent both by choosing **either** a plugin **or** manual setup, not both.

### Plugins

| Agent | Install |
| --- | --- |
| Claude Code | `claude plugin marketplace add meridian-online/arcform`, then `claude plugin install arcform@arcform` |
| Codex | `codex plugin marketplace add meridian-online/arcform`, then `codex plugin add arcform@arcform` |
| Gemini CLI | `gemini extensions install https://github.com/meridian-online/arcform --ref vX.Y.Z` (matching `arc --version`) |
| Cursor | Untested; install from this repository at tag `vX.Y.Z` per [Cursor's plugin docs](https://cursor.com/docs/reference/plugins) |

For manual setup (`arc skills install` plus connecting `arc mcp`, including Codex timeout settings and desktop chat apps), follow [Connect an agent to arc](https://meridian.online/docs/arcform/guides/connect-an-agent) and the [Agents CLI reference](https://meridian.online/docs/arcform/cli/agents).

## Execution model

Arcform runs your steps on your machine, as you. There is no sandbox and no container: **running a Protocol you did not write is running a shell script you did not read.**

| Field | How Arcform runs it |
| --- | --- |
| `sql:` on a step or hook | Passed to the DuckDB CLI (`ARC_DUCKDB_BIN` or `duckdb` on `PATH`), which reads and writes whatever the SQL directs |
| `op:` on a step | Built-in operator, run in-process or via `uv run --script` on an embedded script; no shell and no confinement |
| `command:` on a step, precondition, or hook | `arc shell -c <command>` on Arcform's built-in bash-compatible shell (`brush`), validated against an allowlist and declared `tool:` preconditions |

See [docs/COMMAND_SHELL.md](docs/COMMAND_SHELL.md), [docs/VETTED_EXTENSIONS.md](docs/VETTED_EXTENSIONS.md), and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for shell rules, vetted DuckDB extensions, and engine details.

## Where to read more

- **User docs on meridian.online:** [Overview](https://meridian.online/docs/arcform), [Quick start](https://meridian.online/docs/arcform/quick-start), [Connect an agent](https://meridian.online/docs/arcform/guides/connect-an-agent), [Test a Protocol](https://meridian.online/docs/arcform/guides/test-a-protocol), [Undo a change](https://meridian.online/docs/arcform/guides/undo-a-change), [CLI reference](https://meridian.online/docs/arcform/cli), and [Operations](https://meridian.online/docs/arcform/operations).
- **Repository docs:** [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) (internals, connections, version history, and Rust library API), [docs/PRODUCTION.md](docs/PRODUCTION.md), [docs/EXTENDING.md](docs/EXTENDING.md), [docs/VETTED_EXTENSIONS.md](docs/VETTED_EXTENSIONS.md), and [CONTRIBUTING.md](CONTRIBUTING.md).

## Licence

Part of the [Meridian](https://meridian.online) project alongside [FineType](https://github.com/meridian-online/finetype) and [Brightfield](https://github.com/meridian-online/brightfield). Built with [DuckDB](https://duckdb.org), [sqlparser-rs](https://github.com/sqlparser-rs/sqlparser-rs), and [Serde](https://serde.rs). Released under the MIT licence; see [LICENSE](LICENSE).
