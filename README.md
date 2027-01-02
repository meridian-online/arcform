# Arcform

> Local-first data analysis in one binary, for people and their agents.

On the `main` branch, this README can describe changes that are not in a release yet: the `[Unreleased]` section of [CHANGELOG.md](https://github.com/meridian-online/arcform/blob/main/CHANGELOG.md) lists them. For a released version, read the README at its tag, linked from the [releases page](https://github.com/meridian-online/arcform/releases).

Arcform's command, `arc`, is for anyone working with data, whether it is new or already in place, and whether the job is a quick look or the upkeep of a larger data asset. Batteries are included: one binary fetches data, models it in SQL on DuckDB, runs advanced analytics through its operators, exports the results, and keeps a local history of every change. The work is kept as a Protocol, a folder holding `arcform.yaml` and its SQL, which `arc run` runs again from the top. That makes arc a good framework for agentic data analysis: an agent that explores data through arc leaves behind a versioned Protocol anyone can re-run, not a scratchpad.

## Install

```sh
curl -fsSL https://install.meridian.online/arc | bash
```

This installs a release build for macOS (Apple silicon and Intel) or Linux (x86_64 and aarch64, glibc 2.35 or later) and links `arc` into `~/.local/bin`. When no `duckdb` is on `PATH`, or the one there cannot read SQL into tokens, it then installs DuckDB's v2.0.1 release build with DuckDB's own installer, into `~/.duckdb/cli/2.0.1`, and says what to put on `PATH` if another `duckdb` comes first. Set `ARC_SKIP_DUCKDB=1` (`curl -fsSL https://install.meridian.online/arc | ARC_SKIP_DUCKDB=1 bash`) to leave DuckDB alone. To build from source instead:

```sh
cargo install arcform --locked --features mcp,bundled-duckdb,opendal
```

From a checkout of this repository, with `make` and C and C++ compilers installed, build what a release ships, `parse_international_address` included, into `target/release/arc`:

```sh
cargo build --release --locked --features mcp,bundled-duckdb,opendal,libpostal
```

The `mcp`, `opendal` and `libpostal` features (which add `arc mcp`, the `opendal_fetch`, `opendal_list` and `opendal_put` operators, `arc storage ls`, and `parse_international_address`) are off by default, and `bundled-duckdb` compiles DuckDB into `arc` so the build needs no DuckDB library. From v0.4.0, to run `parse_international_address` in an arc installed with `cargo install`, add `libpostal` to the features; it needs `make` and a C compiler, and with GCC 14 or later `CFLAGS=-Wno-incompatible-pointer-types` in the environment.

What arc needs beside it:

- the `duckdb` command on `PATH`, which runs a Protocol's SQL steps (v2.0.1 recommended; arc accepts `>=2.0, <3`). It must be DuckDB's release build, or another build that includes DuckDB's autocomplete extension: arc reads each SQL step's tokens from that extension's `sql_tokenize` to check what the step installs, and refuses to run SQL steps on a `duckdb` built without it, such as Homebrew's 2.0.0 at the time of writing. The refusal names the fix: install the release build with `curl https://install.duckdb.org | DUCKDB_VERSION=2.0.1 sh`, then put `~/.duckdb/cli/2.0.1` first on `PATH` or set `ARC_DUCKDB_BIN=~/.duckdb/cli/2.0.1/duckdb`;
- [`finetype`](https://github.com/meridian-online/finetype) 0.6.54 or later, for the five FineType tools `arc mcp` serves and the operators that use it (a `datapackage_describe` step with `nominations:` needs 0.6.60 or later);
- [`uv`](https://docs.astral.sh/uv/), for the Python operators;
- [Bun](https://bun.com) 1.3.3 or later, for a JavaScript or TypeScript step, and [`uvr`](https://github.com/nbafrank/uvr) 0.4.8 or later, for an R step.

Both builds carry DuckDB v2.0.1 inside `arc`, with its parquet, json and ICU extensions.

## What's in the box

- **Ingress:** DuckDB's `read_*` functions, plus operators that fetch over HTTP, discover links on a page and unpack archives.
- **Modelling:** SQL steps run on DuckDB, and arc reads each query for the tables it loads and makes, so it knows how the steps connect and which ones a change makes stale.
- **Text:** SQL steps that turn text into vectors, classify it and search it, plus operators for [sentiment and language detection](operators/analyse_text/README.md) and [topic modelling](operators/find_topics/README.md), on this machine.
- **Advanced analytics:** operators for image embeddings, UMAP projection, [reducing many columns to a few](operators/reduce_columns/README.md) with PCA, SVD or t-SNE, entity resolution with [Splink](operators/splink/README.md), [forecasting](operators/statsforecast/README.md), [recommendations](operators/surprise/README.md), [hidden Markov models](operators/hmmlearn/README.md), [optimisation](operators/highs/README.md), small [neural networks](operators/sklearn_mlp/README.md) and [rules that describe a group](operators/rules/README.md), and any Python, JavaScript, TypeScript or R script of your own, pinned with its packages.
- **Egress:** DuckDB's `COPY`, plus operators that export Parquet and publish to DuckLake.
- **Data description:** semantic types and validation through FineType, and Frictionless Data Package descriptors.
- **Local history:** every change arc makes to `arcform.yaml` is a version `arc history` can list and restore, with a log in the folder that travels with it through git, and a tool that writes files beside it, such as chart specs, can keep their history there too.
- **Agents:** `arc mcp` serves all of this to an AI agent over the Model Context Protocol.

## First steps

With a CSV of your own (here `orders.csv`, with `region` and `amount` columns):

```sh
arc create-protocol shop
cd shop
cp ~/Downloads/orders.csv .

# Record two steps. Recording writes SQL files and arcform.yaml; nothing runs yet.
arc sql record "SELECT * FROM read_csv('orders.csv')" --name orders
arc sql record "SELECT region, count(*) AS orders, sum(amount) AS revenue FROM orders GROUP BY region" --name revenue

# Run the Protocol: each step makes the table it is named after.
arc run

# Look at what the run made, read-only. Both print JSON.
arc table describe revenue
arc sql query "SELECT * FROM revenue ORDER BY revenue DESC"
```

Beyond recording and running, the rest of the loop has a verb each, and each has a matching `arc mcp` tool. `arc operator describe` lists the operators and `arc operator describe <operator>` prints the JSON Schema of its `with:`; `arc operator check <operator> --with '<json>' [--json]` validates a candidate `with:` block (and reports resolved reads/produces assets) without writing or running anything; `arc operator record <operator> --name <step> --with '<json>'` records an operator step (accepting `name` or `name@<semver>`), its `with:` checked against both the operator's JSON Schema and typed config parser; `arc operator update --step <step> --with '<json>'` updates an existing operator step's `with:` (and optionally its `description:`, with `--description` or `--clear-description`) in place while preserving surrounding manifest comments. `arc edit-protocol` makes one edit to `arcform.yaml`, and `arc history list --json` and `arc history restore` list and roll back its versions. `arc protocol write-file <path>` writes `schemas/<name>.json`, a chart at `charts/<name>.yaml`, a dashboard at `dashboards/<name>.yaml`, a check query at `checks/<name>.sql` or `README.md` from standard input, and keeps what it replaces in history. `arc table profile <table>` types a table's columns with FineType (`--format json-schema` gives a schema its rows pass), and `arc table validate <table> --schema <file>` checks a table against such a schema in DuckDB with FineType's extension (installed from DuckDB's community repository on first use, or set via `FINETYPE_DUCKDB_EXT`). `arc chart check` reports a chart or dashboard that names a table, column or chart the Protocol does not make; a Protocol written before those folders, with its charts under `panels/`, is checked with those files read as dashboards, and `arc chart move-panels` moves them to `dashboards/`. `arc chart render <file>` has [Brightfield](https://github.com/meridian-online/brightfield) draw a chart or dashboard to a PNG in light and in dark, under `build/.arcform/renders/`, and prints each path, so whoever composed it can look at it; it needs a Brightfield release after v0.1.10 on `PATH`, or at `BRIGHTFIELD_BIN`, and a GPU. `arc report write` validates a Protocol-bound Markdown report (with live `{{ measures.* }}`, `{{ tables.* }}` and `{{ run.* }}` value bindings, standalone `{{ table(...) }}` directives, inline chart embeds and `<!-- guard: ... -->` narrative guards) from `--file`, `--prose` or standard input against the latest green run, database and charts, and writes it verbatim to `report.md` (or the manifest's `report:` path), keeping what it replaces in history; `arc report check` validates that report on disk and fails on errors or failed/unrun guards.

`arc protocol read [--dir <dir>] [--json]` reads a Protocol without running it, opening its database or writing to the folder: each step's kind, resolved operator, SQL statements, reads, creates, changes and declared dependencies, together with the pipeline's assets and any graph warnings, and refuses the same graph and manifest defects `arc run` refuses before running. With `--json` it prints the reading as JSON, matching the `protocol_read` tool.

`arc protocol check [DIR]... [--min N] [--floor DIR=N]` loads and validates one Protocol or every `arcform.yaml` under one or more directories through arc's loader, reporting each loaded manifest and every refusal with the loader's own message without reading SQL files or running steps. Each directory must exist and hold at least one manifest (or its `--floor` count), and the command exits 1 when any manifest is refused or 2 when the walk itself is refused. Manifest loading also refuses any `arcform.yaml` in which two steps declare the same written file or directory unless each is in a distinct conditional (`only_if:`) block, so an earlier step cannot be made stale on every run by a later writer.

`arc protocol readme [DIR]... [--write] [--min N]` checks or rewrites the generated step-list block (the shell-step summary sentence and step table, with a 12-character SHA-256 fingerprint for any `command:` step) between `<!-- protocol-steps:... -->` and `<!-- /protocol-steps -->` in each Protocol's `README.md`. Check mode compares the block byte for byte and exits 1 on disagreement or 2 on a missing README, invalid manifest or ambiguous markers; `--write` regenerates each block in place (appending `## The step list` when no markers exist yet).

`arc test` runs the Protocol's tests from `tests.yaml` beside `arcform.yaml`. Each test runs the real steps in a temporary copy of the Protocol, with checked-in files in place of what its fetch steps would download and its publishing steps left out, and asserts either that the run succeeds with its checks passing or that it fails with a given message. A `break:` changes a fixture with SQL first, so you can show a loader refuses a bad file without keeping one; arc also runs the test once without the break, to prove the failure comes from it. `arc test --junit <file>` writes JUnit XML for CI, and the command exits 1 when any test fails.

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

`arc history list` shows each recording as a version, and `protocol-versions.jsonl` in the folder lists them, so the record goes with the Protocol through git. The database lives outside the folder, in `~/.arcform/db`, unless `arc create-protocol --db <file>` names one.

## Using arc from an agent

An explorer working through an agent needs three things: arc with its MCP server, arc's agent skills, and the agent connected to `arc mcp`.

1. **Install arc with its MCP server.** The install script above gives you a release build, which includes it; from source, build with `--features mcp`. `arc mcp --help` exits 0 when the server is in your build. Put `duckdb` (and `finetype` and `uv`, if you use them) on `PATH`.
2. **Give your agent the skills and the server.** Install arc's plugin, which brings both (the next section), or run `arc skills install` and connect `arc mcp` yourself (the two sections after it). Choose one: with both, the agent holds two copies of every skill.
3. **Ask a question about your data.** The `using-arcform` skill picks it up and works through a Protocol.

### Plugins

This repository is a plugin for each of these agents. Each one installs the six [agent skills](#agent-skills) and starts `arc mcp` from `PATH`; arc itself is not part of the plugin, so install it first. A plugin route installs the skills of a released arc from a release tag: the one you name for Gemini CLI and Cursor (`v` and the version `arc --version` prints), and the newest release's for Claude Code and Codex. These routes work from v0.3.0.

| Agent | Install |
| --- | --- |
| Claude Code | `claude plugin marketplace add meridian-online/arcform`, then `claude plugin install arcform@arcform` |
| Codex | `codex plugin marketplace add meridian-online/arcform`, then `codex plugin add arcform@arcform` |
| Gemini CLI | `gemini extensions install https://github.com/meridian-online/arcform --ref vX.Y.Z`, with the version `arc --version` prints |
| Cursor | Untested. Install from this repository at the tag `vX.Y.Z` matching `arc --version`, as [Cursor's plugin docs](https://cursor.com/docs/reference/plugins) describe |

The Claude Code and Codex marketplace names the plugin at the tag of the newest release, so those two install that release's skills. When your arc is older, upgrade arc, or remove the plugin and then run `arc skills install`; with both, the agent holds two copies of every skill. Gemini CLI and Cursor install at the tag you name, so when arc and the skills differ, reinstall at the tag matching `arc --version`.

Each manifest (`.claude-plugin/`, `.codex-plugin/`, `.cursor-plugin/`, `gemini-extension.json` and `plugin/codex-mcp.json`) is generated from [`plugin/plugin.meta.json`](plugin/plugin.meta.json) by `python3 scripts/generate-plugins.py`, and CI fails when a committed manifest differs from what it generates. Per-agent notes, such as what each agent calls the arc tools, are in [`skills/using-arcform/references/agents/`](skills/using-arcform/references/agents/), with one for a desktop chat app, which has no plugin route.

### Connecting `arc mcp` yourself

Add it to Claude Code:

```sh
claude mcp add arc -- arc mcp
```

An agent started from a desktop app may not see your shell's `PATH`. In that case, give the absolute path of `arc` (`which arc` prints it) and a `PATH` that holds `duckdb`, `finetype` and `uv`, as in this `.mcp.json`:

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

For Codex, add this to `~/.codex/config.toml`. A run can take longer than Codex's default 60-second tool timeout, so raise it:

```toml
[mcp_servers.arc]
command = "/Users/you/.local/bin/arc"
args = ["mcp"]
tool_timeout_sec = 600
```

Through these tools an agent can start a Protocol, look at its tables, query them read-only, record steps and run them, and every change it makes to a Protocol is a version in arc's local history.

| Tool | What it does |
| --- | --- |
| `protocol_create` | Make a new Protocol, as `arc create-protocol` does. |
| `protocol_read` | Read a Protocol without running it: each step's kind, statements and asset dependencies, plus the pipeline's assets and warnings. |
| `protocol_spec` | Read a Protocol's `arcform.yaml` and, when asked, its SQL models. |
| `protocol_run` | Run a Protocol and return its run log: each step's outcome, the assets and the engine. |
| `run_checks` | Read a run's checks, their risks and sample rows, and its measures. |
| `table_describe` | A table's row count, columns, types, null counts and five sample rows, read-only. |
| `sql_query` | Run SELECT statements against a Protocol's database, read-only, and return the rows. |
| `sql_recognise` | Say what arc reads a SQL statement as: an operation it holds, or none. |
| `sql_record` | Record a SQL statement as a new step. Runs nothing. |
| `sql_rewrite` | Rewrite an existing SQL step's model in place: a statement arc reads as an operation keeps the generated header, anything else (a script of several statements included) becomes your own SQL. A check or measure step's query is rewritten in place as typed. The replaced text stays in history. Runs nothing. |
| `operation_describe` | List the SQL operations and explorer-facing operators arc holds, or describe what one takes. |
| `operation_search` | Find the SQL operations and explorer-facing operators a word names, such as `keep only`, `fill_null` or `write_parquet`, best first, with each hit's `kind` (`operation` for `operation_record`, `operator` for `operator_record`) and how it matched. |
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
| `protocol_write_file` | Write a table schema (`schemas/<name>.json`), a chart (`charts/<name>.yaml`), a dashboard (`dashboards/<name>.yaml`), a check query (`checks/<name>.sql`) or `README.md`, keeping what it replaces in history. |
| `table_profile` | Profile a table's columns with FineType, or give a JSON Schema its rows pass, read-only. |
| `table_validate` | Check a table against a schema file with FineType's DuckDB extension, read-only. |
| `chart_check` | Report each chart or dashboard that names a table, column or chart the Protocol does not make. |
| `chart_render` | Draw a chart or dashboard with Brightfield in light and dark, and return the pictures as images. |
| `chart_move_panels` | Move the files of an older Protocol's `panels/` folder to `dashboards/`. |
| `report_write` | Validate and write the Protocol's bound Markdown report (`report.md`, or the manifest's `report:` path) verbatim from `prose`. Replaces one already there, keeping it in history. |
| `report_check` | Validate the Protocol's bound Markdown report on disk against its latest run, database and charts. |
| `infer` | Infer the semantic type of string values, through `finetype infer`. |
| `profile` | Profile each column of a CSV or JSON file, through `finetype profile`. |
| `taxonomy` | Browse FineType's type taxonomy, or export a type's JSON Schema. |
| `validate` | Validate CSV or Parquet data against a JSON Schema and report its quality. |
| `generate` | Generate synthetic sample data from FineType's taxonomy. |

### Agent skills

[`skills/`](skills/) holds six agent skills that teach an agent the workflow through these tools: `using-arcform`, the entry point, then `scoping-an-analysis`, `profiling-and-typing-data`, `building-and-checking-a-protocol` and `presenting-findings`, one for each stage from agreeing the question to handing over the answer, and `dashboard-from-data`, which turns a dataset into a linked dashboard when the user asks to see what is in it. Each shows every step both as an `arc` command and as the matching tool, and `cargo test --features mcp --test cli skills::` checks what they name and runs their examples against this binary. FineType's five tools (`infer`, `profile`, `taxonomy`, `validate`, `generate`) are taught in [`skills/profiling-and-typing-data/`](skills/profiling-and-typing-data/), whose [`references/what-finetype-teaches.md`](skills/profiling-and-typing-data/references/what-finetype-teaches.md) routes everything FineType's own agent skills teach through arc, so an agent working through arc does not need FineType's skills.

Each release tag also publishes the skills to the public `meridian-online/data-analysis-skills` repository, so `npx skills add meridian-online/data-analysis-skills` installs the newest release's skills without arc; they match your arc only when it is the newest release.

The skills ship inside `arc`, at its version. Without a [plugin](#plugins), install them into each agent found on this machine:

```sh
arc skills install
```

It finds Claude Code (`~/.claude/skills`), Codex, Cursor and Gemini CLI (all three read the shared `~/.agents/skills`, so they share one copy) and `~/.agents` itself by their folders under your home directory, and prints each skill folder it writes. When it finds none it says where it would install and exits 1: name an agent with `--agent claude-code` (repeatable), or a folder with `--target <dir>`. Each folder it writes holds a `.arc-skill` file recording the arc version, and only such a folder is replaced, whole, when you upgrade arc and run the command again; a skill of the same name you wrote yourself is refused, nothing is written into that agent's skills folder, and the command exits 1 after installing for the other agents. `arc skills list` prints the skills this arc carries and the version each was written for.

---

## Design Principles

**Local-first.** Arcform runs on your machine: no managed services, no cloud accounts, no ops overhead. What it does need is a DuckDB CLI, the one `ARC_DUCKDB_BIN` names or else `duckdb` on `PATH` (see [Engine](#engine)), and whatever binaries your steps invoke.

**Asset-aware.** Inspired by Dagster's software-defined asset model, Arcform treats data outputs — not tasks — as the primary unit of work. The pipeline graph reflects data dependencies, not just execution order.

**Structurally transparent.** A SQL step is not a black box. Reading DuckDB's own parse of each statement, Arcform can inspect and decompose queries into their constituent parts — load operations, CTE dependencies, and export targets — enabling fine-grained lineage and partial re-execution.

**Composable by design.** Pipelines are defined in YAML and composed from discrete, reusable steps. Each stage has a clear input contract and output contract.

---

## Execution model

Arcform runs your steps on your machine, as you. There is no sandbox and no container — **running a Protocol you did not write is running a shell script you did not read.** This is deliberate; the table names the fields it covers.

| Field | How Arcform runs it |
| --- | --- |
| `command:` on a step | `arc shell -c <command>`: arc's own shell (below), in a process of its own |
| `command:` on a precondition, and a `tool:` precondition's `version:` | `arc shell -c <command>`, evaluated while Arcform works out what is stale — so it runs even when the step it guards is then skipped |
| `command:` on a hook (`on_init`, `on_success`, `on_failure`, `on_exit`) | `arc shell -c <command>`, the same path as a step |
| `sql:` on a step or hook | passed to the DuckDB CLI arc was told to run or found on `PATH` (see [Engine](#engine)), which reads and writes whatever the SQL directs |
| `op:` on a step | a catalog operator: in this process — which may itself spawn a tool (`datapackage_describe` and `describe_write` run `finetype`) — or `uv run --script` on a script embedded in the `arc` binary, which may spawn tools of its own too. No shell, and no confinement either |

A command line runs on brush, a bash-compatible shell built into arc at a pinned version, not on the machine's `sh`, so a line behaves the same on every machine arc runs on; the external programs it calls still come from `PATH`. `arc run` parses every command line in `arcform.yaml` before its first step and refuses the run, exit 2, naming each line it cannot parse or that calls a program outside the core set (allowed shell builtins, `arc run` and 11 core file utilities) unless the step declares that binary in a `tool:` precondition (hooks are restricted to the core set). `arc shell -c '<line>'` runs a line standalone on the same shell. A `command:` step is the less preferred way to write a step: use an operator or a SQL step where one does the work. [docs/COMMAND_SHELL.md](docs/COMMAND_SHELL.md) says why brush, lists the allowed programs and rules, and notes what differs from `sh`.

Each of those inherits the environment Arcform assembled, including the `ARC_PARAM_*` values from `params:`, your dotenv files and `--param` — and the stdout of any earlier step that declared `output:`, which is captured into `ARC_PARAM_<OUTPUT>` for everything that runs after it. `arc registry run` fetches a Protocol and runs it through the same path, so read one before you run it. It runs in the fetched Protocol's own folder, so a file a step writes by a relative path lands there, not where you ran the command; the run ends by printing that folder as `output folder:`.

### Engine

Arcform runs SQL through the DuckDB CLI, and finds it in this order:

1. `ARC_DUCKDB_BIN`, when set, names the executable. A program that ships Arcform sets it, because an app started from the desktop does not see the `PATH` a terminal does. A set value is final: if it names something that is not an executable file, the run is refused with the variable and the path in the message, and `PATH` is not tried instead.
2. Otherwise, `duckdb` on `PATH`.

The version preflight, the SQL steps and Arcform's reading of each SQL file run the same executable, each with `DUCKDB_AGENT_MODE=0`, so DuckDB's agent mode, which a variable such as `AI_AGENT` or `CLAUDECODE` turns on, does not change its output. A `command:` step that calls `duckdb` by name still gets the one on `PATH`; Arcform does not rewrite commands.

A program that runs Arcform for its users, an app among them, sets `ARC_USER_AGENT` to its own product token (`MyApp/1.4`, say), and Arcform puts it first in the User-Agent of each request a run makes: `http_fetch`, `html_link_discover` and the freshness checks send `MyApp/1.4 arcform-http_fetch/1 (+https://meridian.online)`, the lake store sends `MyApp/1.4 arc/<version>`, asset-pack downloads and the `notify:` webhook put it before their own, and a SQL step's DuckDB sends `MyApp/1.4 duckdb/<version>(<platform>) cli` when the step's file names an address (`https://`, `s3://` and the like) or httpfs, since setting the header loads httpfs; a step that builds its address at run time, or reaches the network only through a view, macro or lake catalogue made in another step, sends DuckDB's own. A server's logs then count those requests as the program's and still show that Arcform made them. A request header a Protocol sets itself, an `http_fetch` `User-Agent` or the SQL step's own `extra_http_headers`, still wins. Spaces at either end are trimmed. A value with a line break, a control character or anything but ASCII anywhere in it, or one over 200 characters, refuses the run before anything is sent; unset or empty, Arcform sends what it always has.

Arcform is tested on DuckDB `>=2.0, <3`, and a run with a SQL step on any other version is refused before a step runs. The oldest version it accepts is 2.0.0, the major release of the DuckDB library Arcform links: Arcform links DuckDB 2.0, and a database it creates cannot be opened by DuckDB 1.x, so a 1.x engine is refused even with `ARC_ALLOW_UNTESTED_ENGINE=1` set. Arcform 0.2.1 is the release for DuckDB 1.5 (`cargo install arcform --version 0.2.1`). A Protocol's `engine_version:` narrows that range and cannot widen it: `">=2.1"` refuses 2.0 as well, `">=1.2"` still refuses 3.0, and `">=1.2"` on DuckDB 1.5 is refused by Arcform's own range. Set `ARC_ALLOW_UNTESTED_ENGINE=1` to run on an engine above the range at your own risk; the run prints a warning naming the version and the range, and a Protocol's own `engine_version:` still applies. A development build such as `2.1.0-dev` is outside the range, except a development build of a released commit: Homebrew's DuckDB 2.0.0 prints `v2.0.0-dev88614 (Development Version) d54cbbe3df`, the commit of the v2.0.0 tag, and Arcform treats it as 2.0.0. Such a build cannot download community extensions, since the registry does not serve a development build's commit, so a run of a Protocol that installs one warns first, naming DuckDB's installer for the release build, which can. Homebrew's 2.0.0 is also built without DuckDB's autocomplete extension, so a run with a SQL step is refused on it before a step runs, as on any `duckdb` that cannot answer `sql_tokenize` (see [Install](#install)). When Arcform cannot read the engine's version it warns and runs.

Arcform reads what each SQL statement reads and produces from DuckDB's own parse of it, asked of that same executable; a statement DuckDB gives no parse tree for is read by Arcform's own parser, [sqlparser-rs](https://github.com/sqlparser-rs/sqlparser-rs). `arc run` with a SQL step and no DuckDB 2 to ask is refused before a step runs; a command that reads the graph without running it, such as `arc sql record`, reads it with Arcform's own parser instead, and says so once, naming the missing autocomplete extension and the fix when that is why DuckDB gave no tokens. A step that runs on another database (see below) has its query read by sqlparser-rs in that database's dialect, without asking DuckDB. A Protocol whose `engine:` names a database Arcform cannot run (`custom`, say) is read the same way, and `arc run` and `arc test` refuse it when it holds SQL. When a Protocol last ran on a DuckDB of another major or minor version, `arc run` says so before the first step, since results can differ between them.

A Protocol can also read from other databases. `connections:` in `arcform.yaml` declares each one by type (`postgres`, `mysql`, `mssql`, `sqlite`, `duckdb`, `ducklake`, `motherduck`, `bigquery`, `databricks`, `snowflake`, `athena`, `redshift`, `mongodb`) with its non-secret settings, and names the environment variables that hold its credentials, never the values. For SQL databases, a DuckDB step reads an attached table as `<connection>.<schema>.<table>`; a step naming `connection:` holds one query in that database's own SQL, which runs there and lands as a table in the Protocol's DuckDB database; and a top-level `engine: postgres` (or another of those SQL types) is shorthand for one such connection. DuckDB runs every SQL step all the same, attaching the connections through its extensions. MongoDB has no SQL interface: SQL naming a MongoDB connection is refused, and Protocols read collections through `mongodb_read@1` and write through `database_write@1`. `bigquery` and `databricks` are on the vetted community list; `snowflake` waits on its community extension joining the vetted list, and `athena` and `redshift` wait on Arcform pinning the key of AWS's extension repository, so those three are refused before a step runs for now. A step that reaches a remote database runs on every run, and `arc test` never reaches one: such a step takes a table fixture instead. [Architecture](docs/ARCHITECTURE.md) has the detail.

Before writing a step against another database, `arc database` looks inside one, read-only, for PostgreSQL, MySQL, SQL Server, BigQuery, Databricks, SQLite, DuckDB files and MongoDB:

```sh
arc database tables --connection app_db                  # every table and view, with the server's row estimate
arc database describe public.orders --connection app_db  # columns, keys both ways, triggers, kept statistics
arc database sample public.orders --connection app_db --into samples/
arc database query "SELECT * FROM public.orders LIMIT 20" --connection app_db --into samples/
arc database serve                                       # long-lived JSON-lines browsing session on stdin/stdout
```

`--connection` names a connection the Protocol declares; `--connection-json '{"type": "sqlite", "path": "crm.db"}'` names one without a Protocol, in the same fields, credentials still given as the names of environment variables. `sample` writes up to 1,000 rows of the table to a Parquet file and, beside it, the rows of each parent table that the sample's foreign keys name, so a join between the files returns rows (a table with two keys to one parent gets a file for each, and each file's `columns` says which key chose its rows); `--with <table>` does the same for a table no key declares, by matching column names (SQL databases only; refused on MongoDB, which has no foreign keys). `query` runs one read-only `SELECT` either inside the database (`--in database`, the default; for MongoDB, pass JSON `{"collection": "<name>", "pipeline": [...]}`) or in DuckDB SQL over the connection and the Protocol's own tables (`--in duckdb`) and writes `query.parquet` into `--into`. `serve` holds one or more connections open over JSON lines on stdin and stdout with `tables`, `describe`, `sample`, `query`, `estimate` and `cancel`, ending when stdin closes or after five idle minutes; `arc mcp` exposes `database_browse` for agents. The connection is read-only whatever its `read_only:` says, each request stops after ten seconds (`--seconds` for `sample` and `query`), and `--json` prints the answer, or `{"error": "<code>", "message": "..."}` with exit 1, for a tool to read.

A Protocol's SQL may install a third-party DuckDB extension only when the extension is on the [vetted list](docs/VETTED_EXTENSIONS.md) and installed from its listed source (`FROM community`, or `FROM query_farm` with Query.Farm's two pinned public keys). Before a step runs, Arcform reads the SQL file of every step and hook as the DuckDB CLI reads it, with the tokens that DuckDB gives for it, and refuses a Protocol whose SQL installs or loads an extension off that list, registers an unvetted or unpinned extension repository (one named by its host among them), sets `allow_extension_repositories` to anything but `'allowed'`, `'hosts_only'` or `'forbidden'`, installs or loads one from an address or another repository, or names a switch that hands the SQL to a parser an extension supplies (`allow_parser_override_extension`, `current_dialect`), which can read comments and strings by other rules. A file DuckDB gives no tokens for, or tokens Arcform cannot read, is refused. It reads each step's and hook's own SQL file again just before that step or hook runs, and before each attempt of a step with `retry:`, so a file an earlier step writes over, or writes where there was none, is checked too: a step refused there fails with exit 2 and names itself in `ARC_FAILED_STEP`, the steps before it keep their tables, and a pinned extension first found there is checked against its pin there. It reads the SQL as written and confines nothing: a `command:` step, or a dot command such as `.shell` or `.read` in a SQL file, can run a DuckDB of its own, a process an earlier step leaves running can write over a step's file after Arcform has read it, SQL held in a database the step reads, such as a view's body, is not read, and SQL that a step builds while it runs, or writes to a file other than a step's or hook's own SQL file, is not read, though Arcform warns and runs the step when its SQL calls `query()` or `json_execute_serialized_sql()` on anything but a string literal, imports a database, or names `.duckdbrc`.

A Protocol pins the build of each vetted extension it installs under the `extensions:` key of `arcform.yaml`, beside `engine_version:`: extension name, then the DuckDB version as DuckDB prints it (`v2.0.0`), then the platform as `PRAGMA platform` prints it (`linux_amd64`), then the SHA-256 of the installed file as 64 lower-case hex digits. Before any step or hook runs, `arc run` installs each pinned extension the Protocol's SQL installs `FROM community` or installs or loads `FROM query_farm`, on the DuckDB the steps run on and without loading it (registering `query_farm` with both pinned public keys and reading `<extension_directory>/<version>/<platform>/repositories/query_farm/` for Query.Farm extensions), and refuses the run when the installed file's hash differs from its pin, naming `arc upgrade <name>`, or when the install fails or names no file. An extension with no pin for the engine's DuckDB version and platform draws a warning naming the `extensions:` key and `arc upgrade <name>`, and runs. `arc run` does not write a pin. `arc upgrade <name>` writes or replaces the pin of an extension on the vetted list for the machine's DuckDB version and platform, from the build its listed repository serves: it runs `FORCE INSTALL` and `LOAD` of that extension on the DuckDB the steps run on and writes the installed file's SHA-256, keeping every other byte of `arcform.yaml`, with the file as it was left as an `arc history` checkpoint. An author runs it on each platform a Protocol runs on. A step can replace a pinned file during the run with `FORCE INSTALL`, `UPDATE EXTENSIONS` or a `command:`; arc hashes each pinned file again when the run ends and fails the run on a change, by which time the steps after that one may have loaded the file. An arc older than this change ignores the `extensions:` key and runs a pinned Protocol without checking it. A step that sets `extension_directory`, `extension_directories`, `extension_repository_directory` or `home_directory` is refused. The [vetted list](docs/VETTED_EXTENSIONS.md#the-build-each-extension-is) gives the details.

---

## Pipeline Stages

Arcform pipelines are organised into four stage types, reflecting the natural flow of an analytical workflow.

### Pre-SQL
Preparation steps that operate outside the database.

- File retrieval via `curl`
- JSON and YAML transformation via `jq` / `yq`
- Data validation via JSON Schema (integrated with FineType)
- Remote storage sync via `rclone`

### SQL
Structured query steps executed against DuckDB.

- Data loading via DuckDB `read_*` functions
- Data modelling with standard SQL and CTEs
- Data export via DuckDB `COPY` functions

### Advanced Analytics
Compute-intensive steps for ML workflows.

- Vector embedding generation
- Decision forest training and prediction, forecasting and recommendations

### Export and Activation
Output steps that deliver results beyond the database.

- File exports via DuckDB `COPY`
- Remote sync via `rclone`
- Chart rendering
- Markdown report generation

---

## Architecture

Arcform models each pipeline as a directed acyclic graph (DAG) of data assets. Edges in the graph represent data dependencies between assets, not just task sequencing.

This distinction matters: when an upstream asset changes, Arcform knows which downstream assets are stale and can trigger selective re-materialisation rather than a full pipeline re-run.

For SQL steps, DuckDB's own parse of each statement, read from the DuckDB the step runs on, provides structural introspection — allowing Arcform to surface CTE-level dependencies and treat individual load and export operations as discrete graph nodes.

---

## Relationship to the Meridian Ecosystem

Arcform is part of the [Meridian](https://github.com/meridian-online) project family, alongside [FineType](https://github.com/meridian-online/finetype).

- **FineType** classifies and validates text data types, providing a transformation contract from raw text to typed DuckDB expressions.
- **Arcform** orchestrates the pipelines in which that data flows — from ingestion through modelling to output.

The two libraries are designed to complement each other. FineType's JSON Schema validation integrates directly into Arcform's Pre-SQL stage, enabling data quality checks as a first-class pipeline step.

---

## The version history in a Protocol's folder

Each version arc's local history records of `arcform.yaml`, or of a file beside it such as a chart file under `charts/`, adds one line to `protocol-versions.jsonl` in the Protocol's folder. The snapshots themselves stay outside the Protocol, in `$ARCFORM_HISTORY_DIR` or `~/.arcform/history`, where `arc history` lists, shows and restores them on the machine that recorded them. The version history goes with the folder, through git, a synced drive or an archive, and says which file was recorded, when, by whom, through which interface and with which steps. A line holds no contents of any file. The ignore list `arc create-protocol` and `arc init` write does not name the version history, so `git add` stages it beside `arcform.yaml`, and `arc history list` ends by saying where it is.

A folder renamed, moved or copied on the same machine keeps its versions. The snapshots are keyed to the folder's path, and `arc history` in the folder's new place finds them again through the version history: each version the version history names that this machine's store holds for a file of the same name is copied under the new path, so `arc history list` prints what it printed before and `arc history restore` writes the bytes it wrote before. A copy and its original list the same versions when the copy is made, and from the first version either records after it, each lists its own. A version is found by the id its line names and never by a file's contents, so a fresh Protocol with the same files, or a clone on another machine, lists from its own first version on.

Two people who share a Protocol through git record versions in their own clones, and both of their commits append to the version history. `arc create-protocol`, `arc init` and `arc init --from-descriptor` write a `.gitattributes` beside the ignore list with one line naming the version history, `/protocol-versions.jsonl merge=union`, which tells git to merge the version history by keeping both sides' lines. The merge then has no conflict on the version history, and the merged version history holds each clone's lines once. The lines stay in the order git leaves them, which is not time order, so a reader that wants time order sorts by `at`, the time each line carries. A `.gitattributes` already in the folder keeps its lines and gains that one after them, unless a line of it already sets the version history's `merge` attribute, which is then left as written. A Protocol made before arc wrote the file, or by hand, has no such line, and the first merge of two clones' version histories conflicts until the line is added to the folder's `.gitattributes`.

A folder whose version history is still `arcform-log.txt`, its earlier name, has its versions read from that file, and the next version arc records in the folder renames it to `protocol-versions.jsonl`, so git sees a rename in the next commit. If an older arc in another clone writes `arcform-log.txt` again after the rename, arc reads both files and leaves both in place, so that clone's later lines still merge.

Each line is one JSON object, so the version history is newline-delimited JSON that any JSON reader parses line by line:

```json
{"at":"2026-10-03T07:15:02.123Z","protocol":"orders","file":"arcform.yaml","kind":"save","author":"Ana Rivera","interface":"app","version":"1791011702123-000-save","step":"big_orders","change":"changed"}
```

At that time Ana Rivera saved the `arcform.yaml` of the Protocol `orders` in the app, as the version `arc history list` prints with that id, and the save changed the step `big_orders`. A save that touched several steps names each of them in one line, here one an agent made through `arc mcp`:

```json
{"at":"2026-10-03T07:16:40.456Z","protocol":"orders","file":"arcform.yaml","kind":"save","author":"claude-code","interface":"mcp","version":"1791011800456-000-save","steps":[{"step":"tally","change":"changed"},{"step":"big_orders","change":"added"}]}
```

The keys:

- `at`: the time the version was recorded, RFC 3339 in UTC to the millisecond.
- `protocol`: the Protocol's name, the `name:` its `arcform.yaml` held when the line was written, so a line read on its own says which Protocol it is about. The name is in each line rather than in the file's name, so renaming the Protocol leaves the file where it is. A line written before arc named the Protocol has no `protocol`.
- `file`: the file's path inside the folder, with `/` between its parts.
- `kind`: `save`, `checkpoint` or `unsaved`.
- `author`: who made the version, so an agent's change reads apart from the explorer's by name. See [Who made a version](#who-made-a-version) for where the name comes from. A line written before arc named authors, or by a library caller that names none, has no `author`.
- `interface`: the way arc was reached, `terminal` for the `arc` command line, `mcp` for a tool of `arc mcp`, or the word the app or another library caller names for itself. A version recorded with no way has no `interface`.
- `version`: the version's id, as `arc history list` prints it.
- `step` and `change`: the name of the one step the version touched and what happened to it, `added`, `removed` or `changed`. `arc operation record`, `arc sql record` and their `arc mcp` tools name the step they add. For a plain save of `arcform.yaml`, whether from the app or from a library caller, arc compares the saved text with the state its history held before and names each step the save added, removed or changed. A step that was renamed reads as one removed and one added.
- `steps`: instead of `step` and `change`, when a save touched more than one step, a list of objects each holding a `step` and its `change`.

A version with neither names the file and no step: a checkpoint, an unsaved text, a file that is not `arcform.yaml`, a save that touched no step, and a save of `arcform.yaml` when the history holds no earlier state to compare with, because it is new on this machine or because that state is gone. A key at the manifest's top, a comment, the order of a step's keys and the order of the steps are no change to a step.

The folder of a file not named `arcform.yaml` is the nearest directory at or above it that holds one, so a Protocol has one log, and each line names its file. A line is appended in one write, so a reader never sees half of one. A checkpoint taken before a write gets its line when the write lands, just before the save's, so a write arc refuses leaves the folder as it was. A version arc does not record, because its text equals the newest one, gets no line. A line outlives its snapshot: pruning and the merging of quick saves remove snapshots and never lines, so a line's id finds a version only on a machine that still holds it. When arc cannot write a line, because the folder is read-only, the version is recorded all the same.

### Who made a version

Each line names its author, found in this order, first found first:

1. `arc --author <NAME>`, which an agent running `arc` passes to declare its own name. The flag goes before or after the verb, and `arc mcp --author <NAME>` names every version that server writes.
2. `$ARCFORM_AUTHOR`, when set and not empty.
3. For `arc mcp`, the name the client gives for itself when it connects (its MCP `clientInfo.name`, such as `claude-code`), so an agent is named without being told to declare itself.
4. The explorer's name: `author` in arc's configuration file, `~/.arcform/config.yaml` unless `$ARCFORM_CONFIG` names another. The app sets the same file through arc's library, so a person is one author in the app and in their terminal.

   ```yaml
   author: Ana Rivera
   ```

5. The machine's account name, from `$USER`, `$USERNAME` or `$LOGNAME`.

A name is trimmed, holds 1 to 64 characters and no control character, and may hold spaces. A name given by `--author`, `$ARCFORM_AUTHOR` or the configuration that breaks this rule refuses the command and says where it came from; a client's or account's name that breaks it is passed over. An agent that declares nothing, and whose client gives no name, records under the explorer's name, so a flag or the handshake is how its versions read as its own.

---

## Using Arcform as a library

The `arcform` crate ships a library target alongside the `arc` binary, for one purpose: a tool that edits an `arcform.yaml` should not carry its own copy of the schema. Two schemas drift; one cannot.

```toml
[dependencies]
arcform = { version = "=0.4.0", default-features = false }
```

`default-features = false` turns off the `cli` feature. That feature exists for the `arc` binary; it also compiles a doc-hidden `cli_main` into the crate root, and `cli_main` parses the *calling* process's `argv` and can exit it. With the feature off the crate root is `spec` and `words` and nothing else, and `clap` leaves the dependency graph. `words` holds what each operation arc holds is called: its title, the sentence saying what it gives, and the words other tools use for it, taken from Meridian's operation catalogue. It also gives each operation's stage: connect, shape, model or publish.

```rust
use arcform::spec::{Manifest, Result, SpecEdit, edit_spec};

fn example() -> Result<()> {
    // A spec on disk.
    let dir = std::path::Path::new("examples/almanac");
    let manifest = Manifest::load(dir)?;
    println!("{} — {} steps", manifest.name, manifest.top_level_steps().len());

    // Edit it through the write path: applied to the original bytes, validated
    // by the same loader, written atomically — or refused with a reason.
    let edit = SpecEdit::Replace {
        path: vec!["params".into(), "port".into(), "default".into()],
        value: "\"hobart\"".into(),
    };
    edit_spec(dir, &[edit])?;
    Ok(())
}
```

`arcform::spec` and `arcform::words` are the entire public surface: the spec schema types, the loading entry points, the write path, the error type, and the operation catalogue words. Validation is a **gate, not a transform** — it parses raw YAML to reach a verdict and hands nothing back to write. The write path is built on that: a `SpecEdit` is a plain value, applied to the **original bytes** by splicing at tree-sitter node spans, so every byte an edit does not target — comments, blank lines, key order, quote style — survives verbatim, and a result that will not load is refused with the loader's reason, leaving the file untouched. Writes are atomic (temp file + rename). `create_spec` serialises a brand-new manifest directly — a spec with no prior authorship has nothing to preserve — through the same gate. Serialising an *existing* spec yourself remains out of contract: load-serialise-write-back destroys the author's bytes, which is the whole reason the write path exists. Everything else — the runner, the engine, SQL introspection, the operator catalogue, the registry — is private and moves without notice.

The surface is documented as a contract in `src/spec.rs` and enumerated by `tests/public_surface.rs`, which fails the build if it widens. Arcform is pre-1.0: **pin an exact version** (or, inside the same organisation, a git revision).

Two build-time facts come with the dependency. Every dependency of arcform is a published crate, `sqlparser` 0.64 among them, so the consuming workspace needs no patch entry. And the private engine still compiles into the library, so the build needs the DuckDB C library (`DUCKDB_LIB_DIR`/`DUCKDB_INCLUDE_DIR`) even for a consumer that only loads specs, or the `bundled-duckdb` feature, which compiles DuckDB in and takes tens of minutes from cold.

---

## Status

Pre-1.0. v0.2.0 is the first published release, and the command line, the `arc mcp` tools and the library's `spec` surface may still change between minor versions. [CHANGELOG.md](CHANGELOG.md) records each change.

---

## Contributing

Bug reports, fixes, documentation and tests are welcome directly; a new feature starts as an issue. [CONTRIBUTING.md](CONTRIBUTING.md) says how to build and test arc, and [docs/EXTENDING.md](docs/EXTENDING.md) shows how to add to what arc does, with a Protocol, a script or a DuckDB extension.

---

## Credits

Part of the [Meridian](https://meridian.online) project.

Built with [DuckDB](https://duckdb.org), [sqlparser-rs](https://github.com/sqlparser-rs/sqlparser-rs) (SQL introspection), and [Serde](https://serde.rs).

Pipeline model and step execution inspired by [Dagu](https://github.com/dagu-org/dagu). Asset-centric design influenced by [Dagster](https://dagster.io/)'s software-defined asset model. SQL-first approach informed by [SQLMesh](https://sqlmesh.com/) and [dbt](https://www.getdbt.com/). Local-remote parity pattern drawn from [nektos/act](https://github.com/nektos/act).

