# Arcform

> Local-first data analysis and SQL pipelines in one binary, for people and their agents.

Arcform's command, `arc`, runs a data workflow from one folder: `arcform.yaml` and the SQL files beside it (a Protocol). One binary fetches external data, models it in DuckDB SQL, runs analytics through built-in operators, exports results, and records a local version history of every change. Because `arc` reads each SQL query to trace the tables it loads and writes, `arc run` verifies that declared step order matches those dependencies (refusing out-of-order steps) and skips steps whose inputs and SQL have not changed. When an AI agent explores data through `arc mcp`, it leaves behind a versioned Protocol anyone can inspect and re-run.

Full documentation and the operations catalogue live at [meridian.online/docs/arcform](https://meridian.online/docs/arcform). Arcform is MIT-licensed and pre-1.0: on `main`, this README can describe changes not yet in a release (listed under `[Unreleased]` in [CHANGELOG.md](https://github.com/meridian-online/arcform/blob/main/CHANGELOG.md)). For a released version, read the README at its tag on the [releases page](https://github.com/meridian-online/arcform/releases).

## Install

```sh
curl -fsSL https://install.meridian.online/arc | bash
```

This installs a release build for macOS (Apple silicon and Intel) or Linux (x86_64 and aarch64, glibc 2.35 or later) and links `arc` into `~/.local/bin`. When no `duckdb` is on `PATH`, or the one there cannot tokenise SQL, the installer also installs DuckDB's v2.0.1 release build into `~/.duckdb/cli/2.0.1` and prints what to put on `PATH` if another `duckdb` comes first. Set `ARC_SKIP_DUCKDB=1` to leave DuckDB alone:

```sh
curl -fsSL https://install.meridian.online/arc | ARC_SKIP_DUCKDB=1 bash
```

### Build from source

Install from crates.io with Cargo:

```sh
cargo install arcform --locked --features mcp,bundled-duckdb,opendal
```

From a checkout of this repository, with `make` and C and C++ compilers installed, build the full release feature set (including `parse_international_address`) into `target/release/arc`:

```sh
cargo build --release --locked --features mcp,bundled-duckdb,opendal,libpostal
```

The `mcp`, `opendal`, and `libpostal` features (adding `arc mcp`, the `opendal_fetch`, `opendal_list`, and `opendal_put` operators, `arc storage ls`, and `parse_international_address`) are off by default, and `bundled-duckdb` compiles DuckDB into `arc` so the build needs no external DuckDB library. From v0.4.0, add `libpostal` to `cargo install` if you want `parse_international_address`; it needs `make` and a C compiler, and on GCC 14 or later `CFLAGS=-Wno-incompatible-pointer-types` in the environment. Both the release binary and the `bundled-duckdb` source build embed DuckDB v2.0.1 with its parquet, json, and ICU extensions.

### Runtime requirements

- **DuckDB CLI (`duckdb` on `PATH`):** runs a Protocol's SQL steps (v2.0.1 recommended; `arc` accepts `>=2.0, <3`). It must be DuckDB's release build or another build carrying DuckDB's autocomplete extension, because `arc` reads each SQL step's tokens via `sql_tokenize` to verify extension rules and refuses SQL steps on builds without it (such as Homebrew's 2.0.0 at the time of writing). Install the release build with `curl https://install.duckdb.org | DUCKDB_VERSION=2.0.1 sh`, then put `~/.duckdb/cli/2.0.1` first on `PATH` or set `ARC_DUCKDB_BIN=~/.duckdb/cli/2.0.1/duckdb`.
- **[FineType](https://github.com/meridian-online/finetype) 0.6.54 or later:** required for the five FineType tools served by `arc mcp` and operators that call it (`datapackage_describe` with `nominations:` requires 0.6.60 or later).
- **[uv](https://docs.astral.sh/uv/):** required for Python operators.
- **[Bun](https://bun.com) 1.3.3 or later:** required for JavaScript and TypeScript steps.
- **[uvr](https://github.com/nbafrank/uvr) 0.4.8 or later:** required for R steps.

## Quick start

Create a new Protocol directory and write a small CSV file to analyse:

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

Run the Protocol. Each step creates the table it is named after:

```sh
arc run
```

Inspect the resulting table read-only. Both commands print JSON:

```sh
arc table describe revenue
arc sql query "SELECT * FROM revenue ORDER BY revenue DESC"
```

The database lives outside the Protocol folder, in `~/.arcform/db`, unless `arc create-protocol --db <file>` names another location. Run `arc history list` to see each recorded change; `protocol-versions.jsonl` in the folder records those versions so history travels with the Protocol through git. For a multi-step example that fetches live data, caches downloads, and exports Parquet, see [`examples/brewtrend`](examples/brewtrend) or the [Arcform docs](https://meridian.online/docs/arcform).

## Commands

Beyond creating, recording, and running a Protocol, each part of the workflow has its own CLI verb; most also have a matching `arc mcp` tool (`arc protocol check`, `arc protocol readme`, and `arc test` are CLI-only).

### Authoring and running Protocols

| Command | What it does |
| --- | --- |
| `arc create-protocol <dir> [--db <file>]` | Create a new Protocol folder with `arcform.yaml`, `.gitignore`, and `.gitattributes`. |
| `arc run` | Validate declared step order against inferred data dependencies, run stale steps in declared order, and skip steps whose inputs and SQL have not changed. |
| `arc sql record "<sql>" --name <step>` | Record a SQL query as a new step in `arcform.yaml` without running it. |
| `arc sql query "<sql>"` | Run read-only `SELECT` statements against the Protocol's database and print rows as JSON. |
| `arc operator describe [<operator>]` | List available operators, or print the JSON Schema of one operator's `with:` block. |
| `arc operator check <operator> --with '<json>' [--json]` | Validate a candidate `with:` block and report its resolved `reads` and `produces` assets without writing or running anything. |
| `arc operator record <operator> --name <step> --with '<json>'` | Record an operator step (`name` or `name@<semver>`), checking `with:` against both the operator's JSON Schema and its typed config parser. |
| `arc operator update --step <step> --with '<json>'` | Update an existing operator step's `with:` block (and optionally its `description:` via `--description` or `--clear-description`) in place while preserving manifest comments. |
| `arc edit-protocol` | Apply one format-preserving edit to `arcform.yaml`. |
| `arc protocol write-file <path>` | Write `schemas/<name>.json`, `charts/<name>.yaml`, `dashboards/<name>.yaml`, `checks/<name>.sql`, or `README.md` from standard input, keeping replaced text in history. |

### Checking, profiling, and testing

| Command | What it does |
| --- | --- |
| `arc protocol read [--dir <dir>] [--json]` | Read a Protocol without running it, opening its database, or writing to the folder: prints each step's kind, resolved operator, SQL statements, reads, creates, changes, declared dependencies, assets, and graph warnings. Refuses the same defects `arc run` refuses; `--json` matches `protocol_read`. |
| `arc protocol check [DIR]... [--min N] [--floor DIR=N]` | Load and validate one Protocol or every `arcform.yaml` under one or more directories without reading SQL files or running steps (CLI-only). Each directory must exist and hold at least one manifest (or its `--floor` count). Exits 1 if any manifest is refused, or 2 if the walk itself is refused. Refuses two steps declaring the same written file or directory unless each sits in a distinct `only_if:` block. |
| `arc protocol readme [DIR]... [--write] [--min N]` | Compare byte for byte (or rewrite with `--write`) the generated step-list block (shell-step summary sentence and step table, with a 12-character SHA-256 fingerprint for any `command:` step) between `<!-- protocol-steps:... -->` and `<!-- /protocol-steps -->` in each Protocol's `README.md` (CLI-only). Exits 1 on disagreement or 2 on a missing README, invalid manifest, or ambiguous markers; `--write` appends `## The step list` when no markers exist yet. |
| `arc table describe <table>` | Print a table's row count, column names, types, null counts, and up to five sample rows as JSON (read-only). |
| `arc table profile <table> [--format json-schema]` | Profile a table's columns with FineType; `--format json-schema` outputs a JSON Schema its rows pass. |
| `arc table validate <table> --schema <file>` | Validate a table against a JSON Schema in DuckDB using FineType's extension (installed from DuckDB's community repository on first use, or set via `FINETYPE_DUCKDB_EXT`). |
| `arc test [--junit <file>]` | Run Protocol tests from `tests.yaml` in a temporary copy (CLI-only); exits 1 on any failure (`--junit` writes JUnit XML for CI). |

### Charts, reports, and history

| Command | What it does |
| --- | --- |
| `arc chart check` | Report any chart or dashboard naming a table, column, or chart the Protocol does not produce. Protocols written before `charts/` and `dashboards/` have their `panels/` files checked as dashboards. |
| `arc chart move-panels` | Move an older Protocol's `panels/` files to `dashboards/`. |
| `arc chart render <file>` | Draw a chart or dashboard with [Brightfield](https://github.com/meridian-online/brightfield) to light and dark PNGs under `build/.arcform/renders/` and print each path (requires a Brightfield release after v0.1.10 on `PATH` or `BRIGHTFIELD_BIN`, and a GPU). |
| `arc report write [--file <path> \| --prose <text>]` | Validate a Protocol-bound Markdown report (live `{{ measures.* }}`, `{{ tables.* }}`, and `{{ run.* }}` bindings, `{{ table(...) }}` directives, inline chart embeds, and `<!-- guard: ... -->` narrative guards) from `--file`, `--prose`, or standard input against the latest green run, database, and charts, then write it verbatim to `report.md` (or the manifest's `report:` path), keeping replaced text in history. |
| `arc report check` | Validate the report on disk and fail on errors or failed or unrun guards. |
| `arc history list [--json]` | List recorded versions of `arcform.yaml` (or `--file <path>`). |
| `arc history restore <id>` | Roll `arcform.yaml` (or `--file <path>`) back to a recorded version. |

### Testing a Protocol with `arc test`

`arc test` reads `tests.yaml` beside `arcform.yaml`. Each test executes the real steps inside a temporary copy of the Protocol, substituting checked-in fixture files for fetch steps and skipping publishing steps, and asserts either that the run and its checks pass or that the run fails with an expected message. A `break:` block mutates a fixture with SQL before the run, so you can prove a loader rejects bad input without checking in broken data; `arc` also runs the test without the break to verify the failure came from it:

```yaml
- name: an unknown status is refused
  risk: a status the load does not know is published as blank
  fixtures:
    fetch_codes: testdata/codes.csv
  break:
    fetch_codes: UPDATE fixture SET status = 'retired' WHERE code = '11-0000'
  expect:
    fails_with: unknown status
```

## What's in the box

- **Ingress:** DuckDB's `read_*` functions, plus operators that fetch over HTTP and object storage, discover links on a page, and unpack archives.
- **Modelling:** SQL steps run on DuckDB, and `arc` reads each query for the tables it loads and writes, so it tracks dependencies and knows which steps a change makes stale.
- **Text:** SQL steps that turn text into vectors, classify it, and search it, plus local operators for [sentiment and language detection](operators/analyse_text/README.md) and [topic modelling](operators/find_topics/README.md).
- **Advanced analytics:** operators for image embeddings, UMAP projection, [reducing many columns to a few](operators/reduce_columns/README.md) with PCA, SVD, or t-SNE, entity resolution with [Splink](operators/splink/README.md), [forecasting](operators/statsforecast/README.md), [recommendations](operators/surprise/README.md), [hidden Markov models](operators/hmmlearn/README.md), [optimisation](operators/highs/README.md), small [neural networks](operators/sklearn_mlp/README.md), [rules that describe a group](operators/rules/README.md), and custom Python, JavaScript, TypeScript, or R scripts with pinned packages.
- **Egress:** DuckDB's `COPY`, plus operators that export Parquet, publish to DuckLake, and write back to supported databases and files.
- **Data description:** semantic column types and validation through FineType, and Frictionless Data Package descriptors.
- **Local history:** every change `arc` makes to `arcform.yaml` (and chart, schema, check, or report files beside it) is a version `arc history` can list and restore, backed by a git-friendly log in the Protocol folder.
- **Agents:** `arc mcp` exposes the workflow to AI agents over the Model Context Protocol.

## Using arc from an agent

An explorer working through an agent needs three things: `arc` with its MCP server, `arc`'s agent skills, and the agent connected to `arc mcp`.

1. **Install `arc` with its MCP server.** Release builds from the install script include it; from source, build with `--features mcp`. Run `arc mcp --help` to confirm the server is compiled in (it exits 0). Put `duckdb` (plus `finetype` and `uv` if you use them) on `PATH`.
2. **Give your agent the skills and the server.** Install `arc`'s plugin, which brings both (next section), or run `arc skills install` and connect `arc mcp` yourself (the two sections after it). Choose one route: installing both gives the agent two copies of every skill.
3. **Ask a question about your data.** The `using-arcform` skill picks it up and works through a Protocol.

### Plugins

This repository is a plugin for each agent below. Each plugin installs the six [agent skills](#agent-skills) and starts `arc mcp` from `PATH`; `arc` itself is not bundled in the plugin, so install it first. A plugin route installs the skills of a released `arc` from a release tag: the tag you specify for Gemini CLI and Cursor (`v` followed by `arc --version`), and the newest release for Claude Code and Codex. These routes work from v0.3.0.

| Agent | Install |
| --- | --- |
| Claude Code | `claude plugin marketplace add meridian-online/arcform`, then `claude plugin install arcform@arcform` |
| Codex | `codex plugin marketplace add meridian-online/arcform`, then `codex plugin add arcform@arcform` |
| Gemini CLI | `gemini extensions install https://github.com/meridian-online/arcform --ref vX.Y.Z`, matching `arc --version` |
| Cursor | Untested. Install from this repository at the tag `vX.Y.Z` matching `arc --version`, as [Cursor's plugin docs](https://cursor.com/docs/reference/plugins) describe |

The Claude Code and Codex marketplace tracks the newest release tag. If your installed `arc` is older, upgrade `arc`, or remove the plugin and run `arc skills install` instead. Gemini CLI and Cursor install at the tag you pass, so reinstall at the tag matching `arc --version` whenever `arc` and the skills diverge.

Each manifest (`.claude-plugin/`, `.codex-plugin/`, `.cursor-plugin/`, `gemini-extension.json`, and `plugin/codex-mcp.json`) is generated from [`plugin/plugin.meta.json`](plugin/plugin.meta.json) by `python3 scripts/generate-plugins.py`, and CI fails when a committed manifest differs from the generated output. Per-agent notes, including what each agent names the `arc` tools, live in [`skills/using-arcform/references/agents/`](skills/using-arcform/references/agents/), including a note for desktop chat apps with no plugin route.

### Connecting `arc mcp` yourself

Add the server to Claude Code:

```sh
claude mcp add arc -- arc mcp
```

An agent started from a desktop app may not inherit your shell's `PATH`. Give the absolute path to `arc` (`which arc` prints it) and a `PATH` containing `duckdb`, `finetype`, and `uv`, as in this `.mcp.json`:

```json
{
  "mcpServers": {
    "arc": {
      "command": "/Users/you/.local/bin/arc",
      "args": ["mcp"],
      "env": {
        "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
      }
    }
  }
}
```

For Codex, add this block to `~/.codex/config.toml`. A pipeline run can exceed Codex's default 60-second tool timeout, so raise it:

```toml
[mcp_servers.arc]
command = "/Users/you/.local/bin/arc"
args = ["mcp"]
tool_timeout_sec = 600
```

Through `arc mcp`, an agent can start a Protocol, inspect its tables, run read-only queries, record steps, and run them, with every manifest edit saved in local history.

| Tool | What it does |
| --- | --- |
| `protocol_create` | Make a new Protocol, as `arc create-protocol` does. |
| `protocol_read` | Read a Protocol without running it: each step's kind, statements, and asset dependencies, plus the pipeline's assets and warnings. |
| `protocol_spec` | Read a Protocol's `arcform.yaml` and, when asked, its SQL models. |
| `protocol_run` | Run a Protocol and return its run log: each step's outcome, the assets, and the engine. |
| `run_checks` | Read a run's checks, their risks and sample rows, and its measures. |
| `table_describe` | A table's row count, columns, types, null counts, and five sample rows, read-only. |
| `sql_query` | Run `SELECT` statements against a Protocol's database, read-only, and return the rows. |
| `sql_recognise` | Say what `arc` reads a SQL statement as: an operation it holds, or none. |
| `sql_record` | Record a SQL statement as a new step. Runs nothing. |
| `sql_rewrite` | Rewrite an existing SQL step's model in place: a statement `arc` reads as an operation keeps the generated header; anything else (a multi-statement script included) becomes your own SQL. Check and measure queries are rewritten in place as typed. Replaced text stays in history. Runs nothing. |
| `operation_describe` | List the SQL operations and explorer-facing operators `arc` holds, or describe what one takes. |
| `operation_search` | Find the SQL operations and explorer-facing operators a word names (such as `keep only`, `fill_null`, or `write_parquet`), best first, with each hit's `kind` (`operation` for `operation_record`, `operator` for `operator_record`) and how it matched. |
| `operation_record` | Record an operation, such as `filter-rows`, as a new step. Runs nothing. |
| `operation_read` | Say what operation a recorded step holds, and its arguments. |
| `operation_update` | Change a recorded operation step's arguments in place. Runs nothing. |
| `operator_describe` | List the operator catalogue, or give an operator's `with:` JSON Schema. |
| `step_describe` | Describe one operator step: the operator's description, each role's path or columns, each value as set and in force, and any bound worked out on the input it reads. Runs nothing. |
| `operator_record` | Record an operator as a new step, its `with:` checked against the operator's schema. Runs nothing. |
| `operator_check` | Check an operator's `with:` and report what it would read and make, without recording it. |
| `operator_update` | Change a recorded operator step's `with:` in place. Runs nothing. |
| `protocol_edit` | Make one edit to a Protocol's `arcform.yaml`, as `arc edit-protocol` does. The previous text stays in history. |
| `history_list` | List the recorded versions of `arcform.yaml`, or of one file beside it. |
| `history_show` | Read the recorded contents of one version of `arcform.yaml`, or of one file beside it. |
| `history_restore` | Roll `arcform.yaml`, or one file beside it, back to a recorded version. |
| `protocol_write_file` | Write a table schema (`schemas/<name>.json`), a chart (`charts/<name>.yaml`), a dashboard (`dashboards/<name>.yaml`), a check query (`checks/<name>.sql`), or `README.md`, keeping what it replaces in history. |
| `table_profile` | Profile a table's columns with FineType, or give a JSON Schema its rows pass, read-only. |
| `table_validate` | Check a table against a schema file with FineType's DuckDB extension, read-only. |
| `chart_check` | Report each chart or dashboard that names a table, column, or chart the Protocol does not make. |
| `chart_render` | Draw a chart or dashboard with Brightfield in light and dark, and return the pictures as images. |
| `chart_move_panels` | Move the files of an older Protocol's `panels/` folder to `dashboards/`. |
| `report_write` | Validate and write the Protocol's bound Markdown report (`report.md`, or the manifest's `report:` path) verbatim from `prose`. Replaces one already there, keeping it in history. |
| `report_check` | Validate the Protocol's bound Markdown report on disk against its latest run, database, and charts. |
| `database_browse` | Browse a declared database connection read-only: list tables, describe columns and keys, sample rows, or run a read-only `SELECT`. |
| `infer` | Infer the semantic type of string values, through `finetype infer`. |
| `profile` | Profile each column of a CSV or JSON file, through `finetype profile`. |
| `taxonomy` | Browse FineType's type taxonomy, or export a type's JSON Schema. |
| `validate` | Validate CSV or Parquet data against a JSON Schema and report its quality. |
| `generate` | Generate synthetic sample data from FineType's taxonomy. |

### Agent skills

[`skills/`](skills/) holds six agent skills that teach the workflow through these tools: `using-arcform` (the entry point), `scoping-an-analysis`, `profiling-and-typing-data`, `building-and-checking-a-protocol`, `presenting-findings`, and `dashboard-from-data`. Each shows every step both as an `arc` command and as the matching MCP tool, and `cargo test --features mcp --test cli skills::` verifies what they name and runs their examples against this binary. FineType's five tools (`infer`, `profile`, `taxonomy`, `validate`, `generate`) are covered in [`skills/profiling-and-typing-data/`](skills/profiling-and-typing-data/), whose [`references/what-finetype-teaches.md`](skills/profiling-and-typing-data/references/what-finetype-teaches.md) routes everything FineType's own skills teach through `arc`, so an agent working through `arc` does not need FineType's skills separately.

Each release tag also publishes the skills to the public `meridian-online/data-analysis-skills` repository, so `npx skills add meridian-online/data-analysis-skills` installs the newest release's skills without `arc`; they match your `arc` only when it is the newest release.

The skills ship inside `arc` at its version. Without a [plugin](#plugins), install them into each detected agent on this machine:

```sh
arc skills install
```

This finds Claude Code (`~/.claude/skills`), Codex, Cursor, and Gemini CLI (those three read the shared `~/.agents/skills`, sharing one copy), and `~/.agents` itself under your home directory, printing each skill folder written. If none are found, it prints where it would install and exits 1; target a specific agent with `--agent claude-code` (repeatable) or a folder with `--target <dir>`. Each written folder holds a `.arc-skill` file recording the `arc` version, and only those folders are replaced when you upgrade `arc` and re-run the command; any skill of the same name you wrote yourself is left untouched, nothing is written to that agent's skills folder, and the command exits 1 after installing for other agents. Run `arc skills list` to see the skills bundled in your `arc` binary and the version each was written for.

---

## Execution model

Arcform runs your steps on your machine, as you. There is no sandbox and no container: **running a Protocol you did not write is running a shell script you did not read.** This is deliberate; the table lists how each manifest field runs.

| Field | How Arcform runs it |
| --- | --- |
| `command:` on a step | `arc shell -c <command>`: `arc`'s built-in shell (below), in its own process |
| `command:` on a precondition, and a `tool:` precondition's `version:` | `arc shell -c <command>`, evaluated while Arcform works out what is stale, so it runs even when the guarded step is later skipped |
| `command:` on a hook (`on_init`, `on_success`, `on_failure`, `on_exit`) | `arc shell -c <command>`, using the same shell path as a step |
| `sql:` on a step or hook | Passed to the DuckDB CLI Arcform was told to run or found on `PATH` (see [Engine](#engine)), which reads and writes whatever the SQL directs |
| `op:` on a step | A catalogue operator, run either in-process (which may spawn a tool, as `datapackage_describe` and `describe_write` run `finetype`) or via `uv run --script` on an embedded script, which may spawn its own tools. No shell, and no confinement either |

Every `command:` line runs on brush, a bash-compatible shell built into `arc` at a pinned version rather than the machine's `sh`, so commands behave consistently across machines while still resolving external programs from `PATH`. Before running the first step, `arc run` parses every command line in `arcform.yaml` and refuses the run (exit 2) if any line fails to parse or calls a program outside the core set (allowed shell builtins, `arc run`, and 11 core file utilities) without declaring that binary in a `tool:` precondition (hooks are restricted to the core set). `arc shell -c '<line>'` runs a command line standalone on the same shell. Prefer an operator or SQL step over `command:` wherever one covers the job. [docs/COMMAND_SHELL.md](docs/COMMAND_SHELL.md) explains why brush is used, lists the allowed programs and rules, and notes differences from `sh`.

Each step and hook inherits the environment Arcform assembled, including `ARC_PARAM_*` values from `params:`, dotenv files, and `--param`, plus the stdout of any earlier step declaring `output:`, captured into `ARC_PARAM_<OUTPUT>` for later steps. `arc registry run` fetches a Protocol and runs it through the same path, so read a remote Protocol before running it. It executes in the fetched Protocol's folder (relative output paths land there rather than your current working directory) and prints that directory at the end as `output folder:`.

### Engine

Arcform runs SQL through the DuckDB CLI, resolved in this order:

1. `ARC_DUCKDB_BIN`, when set, names the executable. Desktop apps bundling Arcform set this because desktop launches do not see a terminal's `PATH`. A set value is final: if it does not point to an executable file, the run is refused with the variable and path in the error message, without falling back to `PATH`.
2. Otherwise, `duckdb` on `PATH`.

The version preflight, SQL steps, and Arcform's parsing of each SQL file all invoke that same executable with `DUCKDB_AGENT_MODE=0`, so DuckDB's agent mode (triggered by variables such as `AI_AGENT` or `CLAUDECODE`) cannot alter output. A `command:` step calling `duckdb` directly still receives whichever `duckdb` is on `PATH`; Arcform does not rewrite shell commands.

A host program running Arcform on behalf of users can set `ARC_USER_AGENT` to its product token (for example, `MyApp/1.4`), and Arcform prepends it to the `User-Agent` of requests a run makes: `http_fetch`, `html_link_discover`, and freshness checks send `MyApp/1.4 arcform-http_fetch/1 (+https://meridian.online)`; the lake store sends `MyApp/1.4 arc/<version>`; asset-pack downloads and `notify:` webhooks prepend it to their own headers; and a SQL step's DuckDB sends `MyApp/1.4 duckdb/<version>(<platform>) cli` when the step's SQL file names a network address (`https://`, `s3://`, and similar) or `httpfs` (setting the header loads `httpfs`). A step that constructs a URL at run time, or reaches the network only through a view, macro, or lake catalogue from another step, sends DuckDB's default header. Any request header a Protocol sets explicitly (`http_fetch` `User-Agent` or SQL `extra_http_headers`) takes precedence. Leading and trailing spaces are trimmed; values containing line breaks, control characters, non-ASCII characters, or exceeding 200 characters refuse the run before any request is sent. When unset or empty, Arcform sends its default headers.

Arcform is tested on DuckDB `>=2.0, <3`, and refuses a run with a SQL step on any other version before step 1. Because Arcform links DuckDB 2.0, databases it creates cannot be opened by DuckDB 1.x, so a 1.x CLI is refused even when `ARC_ALLOW_UNTESTED_ENGINE=1` is set. Arcform 0.2.1 is the release for DuckDB 1.5 (`cargo install arcform --version 0.2.1`). A Protocol's `engine_version:` can narrow the accepted range but never widen it: `">=2.1"` refuses 2.0, `">=1.2"` still refuses 3.0, and `">=1.2"` on DuckDB 1.5 is still refused by Arcform's floor. Setting `ARC_ALLOW_UNTESTED_ENGINE=1` allows running on a DuckDB above `<3` at your own risk (with a warning, while still enforcing `engine_version:`). Development builds such as `2.1.0-dev` are refused, except a development build of a released commit (for example Homebrew's DuckDB 2.0.0 reporting `v2.0.0-dev88614 (Development Version) d54cbbe3df`, which Arcform treats as 2.0.0). Because development builds cannot download community extensions from DuckDB's registry, a Protocol installing one warns first and points to DuckDB's release installer; Homebrew's 2.0.0 also lacks DuckDB's autocomplete extension and is refused before step 1 on SQL steps (see [Install](#install)). If Arcform cannot parse the engine version string, it warns and proceeds.

Arcform determines what each SQL statement reads and produces from DuckDB's own parse tree via that same CLI executable; statements DuckDB does not frame are parsed by [sqlparser-rs](https://github.com/sqlparser-rs/sqlparser-rs). `arc run` with a SQL step and no DuckDB 2 CLI refuses to start; offline graph-reading commands such as `arc sql record` fall back to `sqlparser-rs` and print a one-time notice naming the missing autocomplete extension and its fix when `sql_tokenize` fails. Steps targeting another database (below) are parsed by `sqlparser-rs` in that database's dialect without calling DuckDB. A Protocol whose `engine:` names a database Arcform cannot execute (`custom`, for example) is read the same way, and `arc run` and `arc test` refuse it when it holds SQL. When a Protocol last ran on a DuckDB with a different major or minor version, `arc run` notes the change before step 1.

#### Connecting to and browsing other databases

A Protocol can read from external databases declared under `connections:` in `arcform.yaml` by type (`postgres`, `mysql`, `mssql`, `sqlite`, `duckdb`, `ducklake`, `motherduck`, `bigquery`, `databricks`, `snowflake`, `athena`, `redshift`, `mongodb`), keeping non-secret settings in the manifest and naming environment variables for credentials rather than storing values. For SQL databases, a DuckDB step reads an attached table as `<connection>.<schema>.<table>`; a step with `connection:` runs one query in that database's native SQL and lands its result as a table in the Protocol's DuckDB database; and a top-level `engine: postgres` (or another supported SQL type) is shorthand for one such connection. DuckDB executes every SQL step by attaching connections through its extensions. MongoDB has no SQL interface: SQL referencing a MongoDB connection is refused, and Protocols read collections with `mongodb_read@1` and write with `database_write@1`. `bigquery` and `databricks` are on the vetted community extension list; `snowflake` awaits its community extension joining the vetted list, and `athena` and `redshift` await pinning the key of AWS's extension repository, so those three are refused before step 1 for now. Remote-database steps execute on every run, and `arc test` never connects to them (pass a table fixture instead). See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for details.

Before writing steps against an external database, browse it read-only with `arc database` (PostgreSQL, MySQL, SQL Server, BigQuery, Databricks, SQLite, DuckDB files, and MongoDB):

```sh
arc database tables --connection app_db                  # every table and view, with the server's row estimate
arc database describe public.orders --connection app_db  # columns, keys both ways, triggers, kept statistics
arc database sample public.orders --connection app_db --into samples/
arc database query "SELECT * FROM public.orders LIMIT 20" --connection app_db --into samples/
arc database serve                                       # long-lived JSON-lines browsing session on stdin/stdout
```

Pass `--connection` for a connection declared in the Protocol, or `--connection-json '{"type": "sqlite", "path": "crm.db"}'` outside a Protocol (using the same fields, with credentials still passed as environment-variable names). `sample` writes up to 1,000 rows to Parquet alongside matching rows from each parent table referenced by foreign keys so joins return rows (a table with two keys to one parent gets one file per key, recording which key chose its rows); `--with <table>` extends this to undeclared joins by matching column names (SQL databases only; refused on MongoDB). `query` runs one read-only `SELECT` either inside the database (`--in database`, default; for MongoDB pass JSON `{"collection": "<name>", "pipeline": [...]}`) or in DuckDB SQL across the connection and the Protocol's own tables (`--in duckdb`), writing `query.parquet` into `--into`. `serve` holds connections open over JSON lines on stdin/stdout (`tables`, `describe`, `sample`, `query`, `estimate`, `cancel`), exiting on EOF or after five idle minutes; `arc mcp` exposes `tables`, `describe`, `sample`, and `query` on a declared connection as `database_browse`. Connections always open read-only regardless of `read_only:`, requests time out after ten seconds (`--seconds` adjusts `sample` and `query`), and `--json` emits structured output or `{"error": "<code>", "message": "..."}` with exit 1.

#### Vetted DuckDB extensions and pinning

A Protocol's SQL may install a third-party DuckDB extension only if it is on the [vetted list](docs/VETTED_EXTENSIONS.md) and installed from its listed source (`FROM community`, or `FROM query_farm` with Query.Farm's two pinned public keys). Before step 1, Arcform tokenises every step and hook SQL file using the DuckDB CLI and refuses any Protocol whose SQL installs or loads an unvetted extension, registers an unvetted or unpinned repository (including by host), sets `allow_extension_repositories` to anything other than `'allowed'`, `'hosts_only'`, or `'forbidden'`, installs or loads from a URL or unlisted repository, or enables parser-override switches (`allow_parser_override_extension`, `current_dialect`). Any SQL file DuckDB cannot tokenise, or whose tokens Arcform cannot read, is refused. Arcform re-checks each step's and hook's SQL file immediately before running it (and before each retry attempt), catching files created or modified by earlier steps: a refusal there exits 2, sets `ARC_FAILED_STEP`, preserves earlier steps' tables, and checks any newly encountered extension against its pin. This checks SQL files as written without sandboxing execution: a `command:` step or a dot command (`.shell`, `.read`) can spawn its own DuckDB process, background processes can overwrite files after checking, SQL inside database views is not inspected, and dynamically constructed SQL is not parsed (Arcform warns and runs when SQL calls `query()` or `json_execute_serialized_sql()` on a non-literal, imports a database, or references `.duckdbrc`).

Protocols pin vetted extension builds under `extensions:` in `arcform.yaml` (beside `engine_version:`): extension name, DuckDB version (`v2.0.0`), platform as `PRAGMA platform` reports it (`linux_amd64`), and the 64-character lower-case hex SHA-256 of the installed file. Before any step or hook runs, `arc run` installs each pinned extension referenced `FROM community` or `FROM query_farm` without loading it (registering `query_farm` with both pinned public keys and reading `<extension_directory>/<version>/<platform>/repositories/query_farm/`), and refuses the run if the installed file's hash differs from the pin (naming `arc upgrade <name>`) or if installation fails. An unpinned extension for the current DuckDB version and platform warns (naming `extensions:` and `arc upgrade <name>`) and runs; `arc run` never writes pins. Run `arc upgrade <name>` on each target platform to install the vetted build (`FORCE INSTALL` and `LOAD`) and write its SHA-256 into `arcform.yaml` while preserving all other bytes and checkpointing the prior file in `arc history`. Arcform re-hashes each pinned file at the end of the run and fails if a step replaced it mid-run (via `FORCE INSTALL`, `UPDATE EXTENSIONS`, or `command:`), though intermediate steps may already have loaded it. Setting `extension_directory`, `extension_directories`, `extension_repository_directory`, or `home_directory` in SQL is refused. See [docs/VETTED_EXTENSIONS.md](docs/VETTED_EXTENSIONS.md#the-build-each-extension-is) for details.

---

## How Arcform works

### Design principles

- **Local-first:** Arcform runs on your machine with no managed services, cloud accounts, or ops overhead. It requires only the DuckDB CLI (from `ARC_DUCKDB_BIN` or `PATH`; see [Engine](#engine)) and whatever tools your steps invoke.
- **Asset-aware:** Arcform models each pipeline as a directed acyclic graph (DAG) of data outputs. Edges track data dependencies between tables and files, so when an upstream asset changes, `arc run` knows which downstream assets are stale and re-materialises only what changed.
- **Structurally transparent:** Using DuckDB's own parse of each SQL statement, Arcform inspects table loads, CTE dependencies, and export targets directly, turning individual loads and exports into graph nodes for lineage and partial re-execution.
- **Composable by design:** Pipelines are defined in `arcform.yaml` from discrete SQL, operator, and script steps, each with explicit inputs and outputs.

### Relationship to Meridian

Arcform is part of the [Meridian](https://meridian.online) project alongside [FineType](https://github.com/meridian-online/finetype) and [Brightfield](https://github.com/meridian-online/brightfield).

- **FineType** infers semantic types from raw text columns and generates DuckDB cast expressions and JSON Schemas.
- **Arcform** orchestrates the pipelines those datasets move through, running FineType profiling and schema validation as pipeline steps and exporting tables, charts, and reports.

---

## Version history in a Protocol folder

Each version `arc`'s local history records of `arcform.yaml`, or of a file beside it such as a chart under `charts/`, appends one line to `protocol-versions.jsonl` in the Protocol's folder. The snapshots themselves live outside the Protocol, in `$ARCFORM_HISTORY_DIR` or `~/.arcform/history`, where `arc history` lists, shows, and restores them on the machine that recorded them. The log file travels with the folder through git, a synced drive, or an archive, recording which file changed, when, by whom, through which interface, and which steps were touched. A log line holds no file contents. The `.gitignore` written by `arc create-protocol` and `arc init` does not ignore `protocol-versions.jsonl`, so `git add` stages it beside `arcform.yaml`, and `arc history list` prints its location.

A folder renamed, moved, or copied on the same machine keeps its versions. Snapshots are keyed to the folder's path, and `arc history` in the new location reconnects them through `protocol-versions.jsonl`: each version named in the log that still exists in the machine's store for the same filename is copied under the new path, so `arc history list` and `arc history restore` work identically. A copy starts with the same history as its original and diverges from the first version recorded after copying. Versions are matched strictly by the id in each line, never by file contents, so a fresh Protocol or a clone on another machine starts its snapshot store from its first local version.

When two people collaborate on a Protocol through git, both append lines to `protocol-versions.jsonl`. `arc create-protocol`, `arc init`, and `arc init --from-descriptor` write a `.gitattributes` file containing `/protocol-versions.jsonl merge=union`, telling git to merge the log by keeping lines from both sides without conflict. Because union merges preserve git's line order rather than timestamp order, readers that want chronological order sort by `at`. An existing `.gitattributes` keeps its lines and gains that rule unless it already sets a `merge` attribute for `protocol-versions.jsonl`. Older or hand-authored Protocols without that line will conflict on concurrent edits until the rule is added.

Protocols still carrying the earlier log filename `arcform-log.txt` continue to read from it, and the next recorded version renames it to `protocol-versions.jsonl` so git tracks the rename. If an older `arc` in another clone writes `arcform-log.txt` again afterwards, `arc` reads both files and leaves both in place so later lines still merge.

Each line is one JSON object (newline-delimited JSON):

```json
{"at":"2026-10-03T07:15:02.123Z","protocol":"orders","file":"arcform.yaml","kind":"save","author":"Ana Rivera","interface":"app","version":"1791011702123-000-save","step":"big_orders","change":"changed"}
```

That line records Ana Rivera saving `arcform.yaml` for the `orders` Protocol in the app, modifying the `big_orders` step. A save touching multiple steps lists each one under `steps`, as in this line recorded by an agent through `arc mcp`:

```json
{"at":"2026-10-03T07:16:40.456Z","protocol":"orders","file":"arcform.yaml","kind":"save","author":"claude-code","interface":"mcp","version":"1791011800456-000-save","steps":[{"step":"tally","change":"changed"},{"step":"big_orders","change":"added"}]}
```

The keys:

- `at`: timestamp when the version was recorded, RFC 3339 in UTC to the millisecond.
- `protocol`: the Protocol's `name:` from `arcform.yaml` when the line was written, so a line read on its own identifies its Protocol even if the Protocol is renamed. Omitted on lines written before `arc` recorded protocol names.
- `file`: the file's path inside the folder, separated with `/`.
- `kind`: `save`, `checkpoint`, or `unsaved`.
- `author`: who made the version, separating agent edits from human edits (see [Who made a version](#who-made-a-version)). Omitted on older lines or library calls that supply no author.
- `interface`: how `arc` was invoked (`terminal` for the CLI, `mcp` for `arc mcp`, or the name supplied by an app or library caller). Omitted when no interface was recorded.
- `version`: the version id printed by `arc history list`.
- `step` and `change`: the single step touched by the version and what happened to it (`added`, `removed`, or `changed`). `arc operation record`, `arc sql record`, and their MCP tools name the step they add. For plain saves of `arcform.yaml`, `arc` compares the saved text against the previous snapshot in history; a renamed step appears as one removed and one added.
- `steps`: replaces `step` and `change` when a save touches multiple steps, holding a list of objects each with a `step` and `change`.

Versions carry neither `step` nor `steps` for checkpoints, unsaved texts, files other than `arcform.yaml`, saves that modified no steps, and saves with no earlier snapshot in local history to diff against. Top-level manifest keys, comments, key order within a step, and step order do not count as step changes.

The folder for any non-manifest file is the nearest directory at or above it containing `arcform.yaml`, so one Protocol shares one log. Each line is appended in a single write so readers never observe partial lines. A pre-write checkpoint gets its line only when the write succeeds, right before the save's line, leaving refused writes absent from the log. Identical saves record no duplicate version or line. Log lines outlive snapshots: pruning and quick-save compaction delete snapshots without deleting lines, so a line's id resolves only on machines still holding that snapshot. If the Protocol folder is read-only, the snapshot is still recorded locally even when the log cannot be appended.

### Who made a version

Each line resolves its author in this order, stopping at the first match:

1. `arc --author <NAME>`, passed by an agent to identify itself (valid before or after the subcommand; `arc mcp --author <NAME>` names every version that server writes).
2. `$ARCFORM_AUTHOR`, when set and non-empty.
3. For `arc mcp`, the client's MCP `clientInfo.name` (such as `claude-code`), naming agents automatically on handshake.
4. `author` in `arc`'s configuration file (`~/.arcform/config.yaml`, or `$ARCFORM_CONFIG` when set), which desktop apps using the library share so your name matches across app and terminal:

   ```yaml
   author: Ana Rivera
   ```

5. The OS account name from `$USER`, `$USERNAME`, or `$LOGNAME`.

Author names are trimmed, must be 1 to 64 characters with no control characters, and may contain spaces. An invalid name from `--author`, `$ARCFORM_AUTHOR`, or the config file refuses the command and reports its source; an invalid MCP client or OS account name is skipped. An agent that passes neither a flag nor a client name falls back to the user's configured name, so pass `--author` or set `clientInfo.name` to attribute agent edits distinctly.

---

## Using Arcform as a library

The `arcform` crate exports a library target beside the `arc` binary so tools that edit `arcform.yaml` share one schema instead of maintaining drifting copies.

```toml
[dependencies]
arcform = { version = "=0.4.0", default-features = false }
```

Setting `default-features = false` disables the `cli` feature (which exists for the `arc` binary and compiles a doc-hidden `cli_main` that parses the calling process's `argv` and can exit it). With default features off, the crate root exports only `spec` and `words`, and `clap` drops out of the dependency tree. `words` exposes the catalogue metadata for each operation: its title, summary sentence, stage (`connect`, `shape`, `model`, or `publish`), and equivalent terms used in other tools.

```rust
use arcform::spec::{Manifest, Result, SpecEdit, edit_spec};

fn example() -> Result<()> {
    // A spec on disk.
    let dir = std::path::Path::new("examples/almanac");
    let manifest = Manifest::load(dir)?;
    println!("{} ({} steps)", manifest.name, manifest.top_level_steps().len());

    // Edit it through the write path: applied to the original bytes, validated
    // by the same loader, and written atomically, or refused with a reason.
    let edit = SpecEdit::Replace {
        path: vec!["params".into(), "port".into(), "default".into()],
        value: "\"hobart\"".into(),
    };
    edit_spec(dir, &[edit])?;
    Ok(())
}
```

`arcform::spec` and `arcform::words` form the entire public surface: spec schema types, loading entry points, the format-preserving write path, the error type, and the operation catalogue words. Validation acts as a strict gate: it parses raw YAML to reach a verdict without re-serialising it. A `SpecEdit` splices the original bytes at tree-sitter node spans, so untouched comments, blank lines, key order, and quote style survive verbatim; any edit that fails validation is refused with the loader's error, leaving the file untouched. Writes are atomic (temp file plus rename). `create_spec` serialises a brand-new manifest directly through the same gate, since a new file has no prior formatting to preserve. Re-serialising an existing spec directly is out of contract because load-serialise-write destroys hand-authored bytes. Everything else (the runner, engine, SQL introspection, operator catalogue, and registry) is private and may change without notice.

The public contract is documented in `src/spec.rs` and enforced by `tests/public_surface.rs`, which fails the build if exports widen. Because Arcform is pre-1.0, **pin an exact version** (or a git revision within the same organisation).

Two build-time notes apply to library consumers: every dependency of `arcform` is a published crate (`sqlparser` 0.64 included), so no `[patch]` entries are needed; and the private engine still compiles into the library, so builds require the DuckDB C library (`DUCKDB_LIB_DIR`/`DUCKDB_INCLUDE_DIR`) or the `bundled-duckdb` feature (which compiles DuckDB from source and takes tens of minutes cold).

---

## Status

Pre-1.0. v0.2.0 was the first published release; the CLI, `arc mcp` tools, and library `spec` surface may still change between minor versions. See [CHANGELOG.md](CHANGELOG.md) for release history.

## Contributing

Bug reports, fixes, documentation improvements, and tests are welcome directly; start new features as an issue. See [CONTRIBUTING.md](CONTRIBUTING.md) for build and test setup, and [docs/EXTENDING.md](docs/EXTENDING.md) for extending `arc` with Protocols, scripts, or DuckDB extensions.

## Licence

MIT. See [LICENSE](LICENSE).

## Credits

Part of the [Meridian](https://meridian.online) project.

Built with [DuckDB](https://duckdb.org), [sqlparser-rs](https://github.com/sqlparser-rs/sqlparser-rs) (SQL introspection), and [Serde](https://serde.rs).

Pipeline model and step execution inspired by [Dagu](https://github.com/dagu-org/dagu). Asset-centric design influenced by [Dagster](https://dagster.io/)'s software-defined asset model. SQL-first approach informed by [SQLMesh](https://sqlmesh.com/) and [dbt](https://www.getdbt.com/). Local-remote parity pattern drawn from [nektos/act](https://github.com/nektos/act).
