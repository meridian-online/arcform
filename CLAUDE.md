# Arcform

Local-first data pipeline engine for analytical workflows. Part of the [Meridian](https://meridian.online) project.

**Binary:** `arc` | **Version:** 0.4.0 | **Language:** Rust (edition 2024)

## Design principles

1. **Asset-centric, not step-centric.** Nodes are data outputs; edges are data dependencies. The engine understands what data flows where, not just what commands run when.
2. **Local-first.** Single binary, no cloud dependencies, no ops overhead.
3. **Structurally transparent.** SQL steps are not black boxes: arc reads what each statement loads, depends on and exports from DuckDB's own parse of it (sqlparser-rs for a query sent to another database through a connection).
4. **Composable by design.** YAML manifests, discrete reusable steps, clear input/output contracts.

## Decisions

Design decisions and their rationale live in the project's private planning repo. Two vocabulary/standard notes worth stating inline: *assets* (not "asset registry") names within-pipeline data declarations, freeing *registry* for the user-facing pipeline catalogue; and meridian describes data via Frictionless Data Package — a description format, not an execution format.

## Roadmap

The build track is maintained in the project's private planning repo. In plain terms:

- **Shipped:** scaffolding, step execution, manifest validation, engine preflight, SQL passthrough, shell commands, progress feedback, assets, SQL introspection, run state, local-remote parity, step preconditions, execution resilience, parameterisation, lifecycle hooks, connections to other databases (run through DuckDB), local secrets management (manifest declarations, DuckDB secret preludes, per-step isolation, central scrubbing, and operator auth).
- **Resequenced:** the registry — scaffolding merged; the distribution phase (fetching and running a registry pipeline, and a web catalogue) is deferred behind content.
- **Planned:** extract operators for databases DuckDB has no extension for, transforms run inside another database, lineage visualisation, parallel execution, typed executors, scheduling.

## Known issues

- **Development builds need libduckdb to link** — where the DuckDB shared library is not on the linker search path, `cargo build` and `cargo test` fail with `cannot find -lduckdb`. Point the linker at DuckDB's official v2.0.1 release library: unpack `duckdb-shared-libs-<os>-<arch>.tar.gz` from github.com/duckdb/duckdb/releases/tag/v2.0.1 into a directory and set `DUCKDB_LIB_DIR` (and `DYLD_LIBRARY_PATH` or `LD_LIBRARY_PATH` when running tests) to it, and the suite compiles and runs. Homebrew's library has reported a development version (2.0.0's was `v2.0.0-dev88614`), which fails `the_linked_duckdb_reports_the_release_version`; its `duckdb` command also lacks the tokenizer arc needs, so also unpack `duckdb-cli-<os>-<arch>.tar.gz` from the same release into that directory and put it first on PATH for tests that run one. A `DUCKDB_LIB_DIR` left on a 1.5 library links the wrong library: the build may succeed, and the suite then runs against the wrong DuckDB. Release builds use `--features mcp,bundled-duckdb,opendal,libpostal`, which compiles DuckDB into the binary and needs no library, but takes tens of minutes from cold; keep it off for everyday work, and run one such build at a time.

## Pitfalls reviews keep finding

Reviews of this repository fail on the same few defects again and again. Get these right on the first attempt; `REVIEW.md` (`## Repo-specific`) asks reviewers to check each one.

- **Run the wiring check before committing a test or an embed.** `python3 -I scripts/check_wiring.py` (a second, no build) fails when an `#[ignore]`d test is selected by no `cargo test ... -- --include-ignored` (or `--ignored`) or `cargo nextest run ... --run-ignored all|only` in `.github/workflows/` that also turns on the features its `#[cfg(...)]` gates need, when `include_str!`, `include_bytes!` or `include!` outside test code names a file Cargo.toml's `include` list leaves out, when a file under `tests/` is in no test target or a filter names no test, or when `.roborev.toml` sets `review_guidelines` without carrying `REVIEW.md`. Adding an ignored test means adding its filter to the CI job that has what it needs, in the same commit; a new file under `tests/` is a module of `tests/cli.rs`, `tests/tools.rs` or `tests/library.rs`, or it never compiles; one CI deliberately never runs says why in a reason starting `not run by CI:`. `scripts/check_wiring_selftest.py` is its self-test.
- **One outcome in every record a run writes.** The DuckDB state, the run log in `build/.arcform/runs/`, its published copy, the `.jsonl` status stream and `run.checks` must agree on the outcome, the run id, the snapshot and what was published. Test two paths whenever you touch one of them: a failure after a commit has landed (snapshot committed, then an upload, hook or record write fails), and an unchanged re-run that commits nothing.
- **Keep paths inside their root.** Canonicalise the part of a path that exists, so a symbolic link cannot carry it out, and compare it with the canonicalised root. Use one shared lexical normaliser for every place that checks, skips or rewrites the same kind of path. Refuse a leading `/`, an empty segment, `.` and `..` in a key, prefix or name before it becomes a URL or object key.
- **Redirects, retries and conditional writes.** Handle HTTP 3xx apart from 2xx, and never follow a redirect carrying credentials. Inside each attempt of an `IfMatch` or `IfAbsent` retry, read the target's version and freshness again; never reuse the first attempt's ETag.
- **Keep secrets where they were loaded.** Dotenv values reach only what asked for them, never every subprocess's environment. A new published field (published run log, commit metadata, webhook body) goes through the scrubbing `public_record` in `src/runner/run_log.rs` applies, which refuses the home directory and secret values.

## Tier-2 references — load on demand

**Before modifying the runner, manifest parser, SQL introspection, or asset dependency graph:** Read `docs/ARCHITECTURE.md`.

**Before writing code that reads SQL (parsing, tokenising, tracing column sources, classifying keywords, reading output schemas, profiling, or sniffing CSVs):** Check the DuckDB SQL-reading reference guide in the project's private planning repo (search for `duckdb sql reading`) and use DuckDB's own functions (`json_serialize_sql`, `json_deserialize_sql`, `json_serialize_plan`, `sql_tokenize`, `duckdb_keywords()`, `DESCRIBE`, `SUMMARIZE`, `sniff_csv`) where they fit; state in the pull request why any hand-written reading is needed.

**Before changing `connections:`, the connection prelude, passthrough steps or how a connection is inspected or tested:** Read the "Connections to other databases" section of `docs/ARCHITECTURE.md`, including its design decisions.

**Before changing blocks of steps (`for_each`, `only_if`, a block's `retry`), `wait:` steps, how a list's steps are checked before its items are known, or which steps a reader of the manifest sees:** Read the "Blocks of steps and waits" section of `docs/ARCHITECTURE.md`.

**Before changing `database_write@1`, how an operator is handed a connection (`Operator::connection`, `OpConnection`), or the record of a table a step made in another database:** Read the "`database_write@1`" section of `docs/ARCHITECTURE.md`.

**Before changing manifest `secrets:`, secret resolution, DuckDB secret preludes, `SecretScrubber`, or operator authentication:** Read the "Local secrets management" section of `docs/ARCHITECTURE.md`.

**Before changing targets, retries, or what a run records for a scheduler:** Read `docs/PRODUCTION.md`.

**Before changing `arc lake check`, `arc lake row-counts`, `arc lake edge-check` or how their findings sort:** Read `docs/LAKE_CHECK.md`.

**Before changing `arc lake reference-index` or `ducklake_write@1`'s `reference_index:` option:** Read `docs/REFERENCE_INDEX.md`.

**Before changing who can extend arc or how (operator proposals, the vetted list's nomination route, editor support), `CONTRIBUTING.md` or an issue template:** Read `docs/EXTENDING.md`.

**Before cutting a release, or changing `release.yml`:** Read `docs/RELEASE.md`.

**Before adding or changing a vetted DuckDB extension:** Read `docs/VETTED_EXTENSIONS.md`.

**Before linking a machine learning library into arc, or replacing a modelling operator's Python script with one:** Read `docs/NATIVE_ML.md`.

**Before changing how a `command:` line runs, or moving the pinned brush version:** Read `docs/COMMAND_SHELL.md`. Unit tests that run a command start the `arc` binary Cargo builds beside the test harness, so run them through `cargo test`, which builds it, rather than `cargo test --lib` alone.

## Prose style — how to talk to the author

British English. Direct, warm, never chatty. Lead with the answer or the recommendation — don't restate the question, apologise, or bury the lede behind context. Recommendations are imperative and singular ("Run X on Y"), not a menu; if two paths genuinely matter, lay them out *and* pick one. Keep it short: name any load-bearing assumption inline rather than sanding the call into mush, and keep detail available on request instead of dumping it. Use plain words a peer outside the project would understand; define a term of art the first time you reach for it. No corporate hedging, no stacked qualifiers, no apologetic preambles.
