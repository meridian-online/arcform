# Terminal Output, Colour Gating, and Structured Errors Plan

Spec: `docs/superpowers/specs/2026-12-07-terminal-output-and-structured-errors-design.md`

## Task Dependency Graph

- **Task 1** (`src/terminal.rs` + `--color` CLI flag + public surface registration) — foundational; Tasks 2, 3, 4 depend on it.
- **Task 2** (`Error::diagnostic` in `src/error.rs` + `cli_main` structured error output) — depends on Task 1.
- **Task 3** (`arc run` finished-step output, closing summary, `+` change list, and colour gating across `runner.rs`, `precondition.rs`, `introspect.rs`, `operator.rs`) — depends on Task 1 and Task 2.
- **Task 4** (Other progress commands: `arc test`, `arc assets`, `arc skills install`, `arc upgrade`, `arc registry fetch`, and `local_assets/run_plan.rs`) — depends on Task 1 and Task 2.
- **Task 5** (Update existing tests + add dedicated `tests/terminal_output.rs` covering piped output, `NO_COLOR=1`, real PTY colour, `--color`, step lines, summary/`+` list, and structured errors) — depends on Tasks 3 and 4.
- **Task 6** (Fold docs into `docs/ARCHITECTURE.md` and `CHANGELOG.md`, remove temporary spec/plan, run full verification gate) — depends on Task 5.

## Tasks

### Task 1: Add `src/terminal.rs` with colour gating, verb alignment, timing, and diagnostic rendering

- **Files**: `src/terminal.rs` (new), `src/lib.rs`, `src/cli.rs` (global `--color` flag), `tests/public_surface.rs` (register `terminal.rs` in `MODULE_FILES`).
- **Implementation**:
  - Implement `ColorChoice` (`Auto`, `Always`, `Never`), global atomic setter/getter, `Stream` (`Stdout`, `Stderr`), `resolve_color(...)`, and `colors_enabled(stream)`.
  - Implement `Style` (`stdout()`, `stderr()`, `plain()`, `colored()`) wrapping `owo-colors` only when `color` is true.
  - Implement `VERB_WIDTH = 11`, `VerbTone`, `format_verb_line`, `format_plus_line`, `format_duration`, `format_count`, `format_bytes`.
  - Implement `Diagnostic`, `write_diagnostic`, `eprintln_warning`, `format_warning_prefix`, `format_error_prefix`.
  - Add `--color <auto|always|never>` global flag on `Cli` in `src/cli.rs` and apply it in `cli_main` (`src/lib.rs`).
  - Add unit tests in `src/terminal.rs` covering `resolve_color` precedence, `format_duration` bands, `format_count`, `format_bytes`, verb alignment, and `write_diagnostic` (plain and coloured, multi-line causes, multiple hints).
- **Verification**:
  - `DUCKDB_LIB_DIR=/Volumes/Dev/duckdb-2.0.0 DYLD_LIBRARY_PATH=/Volumes/Dev/duckdb-2.0.0 PATH="/Volumes/Dev/duckdb-2.0.0:$PATH" cargo test --lib terminal:: && cargo test --test public_surface`
  - Expected: all `terminal::` unit tests and `public_surface` tests pass.

### Task 2: Add `Error::diagnostic()` and render structured errors in `cli_main`

- **Files**: `src/error.rs`, `src/terminal.rs` (`eprintln_error`), `src/lib.rs` (`cli_main`).
- **Implementation**:
  - Implement `pub(crate) fn diagnostic(&self) -> crate::terminal::Diagnostic` in `impl Error` inside `src/error.rs`, covering every `Error` variant with clear headline, indented cause chain, and actionable `hint:` where `arc` knows the fix.
  - Keep `Error::Display` unchanged so library callers, `arc mcp`, `arc test`'s `ERROR_FILE_ENV`, and `error::format_tests` keep working identically.
  - Update `cli_main` in `src/lib.rs` to call `terminal::eprintln_error(&e)` while still writing `e.to_string()` to `ERROR_FILE_ENV`.
  - Add unit tests in `src/error.rs` verifying `diagnostic()` causes and hints for representative variants (`ManifestNotFound`, `FileRead`, `StepFailed`, `CheckFailed`, `MissingParam`, `DependencyOrder`, `NoTokenizer`, `ExtensionRefused`, `LocalAssetNotInstalled`, `RegistryUnknownEntry`, `EngineTooOld`).
- **Verification**:
  - `DUCKDB_LIB_DIR=/Volumes/Dev/duckdb-2.0.0 DYLD_LIBRARY_PATH=/Volumes/Dev/duckdb-2.0.0 PATH="/Volumes/Dev/duckdb-2.0.0:$PATH" cargo test --lib error::`
  - Expected: all existing and new `error::` unit tests pass.

### Task 3: Redesign `arc run` terminal output and gate all colour calls in core modules

- **Files**: `src/runner.rs`, `src/precondition.rs`, `src/introspect.rs`, `src/operator.rs`.
- **Implementation**:
  - In `src/runner.rs`:
    - Replace all direct `owo_colors` calls with `crate::terminal` (`Style::stdout()`, `Style::stderr()`, `eprintln_warning`, `eprintln_error`).
    - Remove start-of-step `[i/N] <step> ...` and start-of-hook `[hook] <name> ...` lines.
    - Emit one completed line per finished step (right-aligned verb: `Ran`, `Checked`, `Measured`, `Warned`, `Skipped`, `Failed`) with step outputs (tables + row counts from `measure_section`, files + byte sizes, directories), stale reason if any, and elapsed time.
    - Emit one completed line per finished hook (`Ran` / `Failed` `hook <name> (<slot>) in <elapsed>`).
    - Emit structured retry line on stderr (`Retrying <step> (attempt k/n, backoff X.Xs)`).
    - Emit closing summary line (`Finished <N> step<s>[ (<M> skipped)] in <elapsed>`) followed by ` + table|file|dir ...` lines for outputs written by steps that executed in this run.
    - Keep `database: <path>` (colour-gated), `No steps defined.` (colour-gated), `contract::render_dag`, and `notify::write_flagged`.
  - Replace unconditional `owo_colors` calls in `src/precondition.rs`, `src/introspect.rs`, and `src/operator.rs` (`cached:` line).
- **Verification**:
  - `DUCKDB_LIB_DIR=/Volumes/Dev/duckdb-2.0.0 DYLD_LIBRARY_PATH=/Volumes/Dev/duckdb-2.0.0 PATH="/Volumes/Dev/duckdb-2.0.0:$PATH" cargo test --lib runner::`
  - Expected: all `runner::` unit tests pass.

### Task 4: Apply unified progress output and colour gating to remaining CLI commands

- **Files**: `src/cli.rs`, `src/local_assets/run_plan.rs`, `src/protocol_test/report.rs`, `src/registry/run.rs`.
- **Implementation**:
  - `src/cli.rs`: remove direct `owo_colors` import; update `arc assets pull/update/remove/clear/verify` (human mode), `arc skills install`, `arc upgrade`, and `arc test` summary line to use `crate::terminal` right-aligned verbs, elapsed timing, and colour-gated styling.
  - `src/local_assets/run_plan.rs`: update stderr download progress (`Downloading` / `Installed` with elapsed time and colour-gated styling).
  - `src/protocol_test/report.rs`: format per-test results as right-aligned `Passed <name> in <elapsed>` and `Failed <name> in <elapsed>` (with indented `  risk:` and failure lines); keep JUnit XML unchanged; update unit tests in `report.rs`.
  - `src/registry/run.rs`: update `handle_fetch` to emit right-aligned `Cached` / `Fetched` lines with elapsed time; update unit tests in `registry/run.rs`.
- **Verification**:
  - `DUCKDB_LIB_DIR=/Volumes/Dev/duckdb-2.0.0 DYLD_LIBRARY_PATH=/Volumes/Dev/duckdb-2.0.0 PATH="/Volumes/Dev/duckdb-2.0.0:$PATH" cargo test --lib protocol_test:: && cargo test --lib registry:: && cargo test --lib cli::`
  - Expected: all unit tests in `protocol_test::`, `registry::`, and `cli::` pass.

### Task 5: Update existing integration tests and add dedicated `tests/terminal_output.rs`

- **Files**: `tests/common/mod.rs`, `tests/vetted_extensions.rs`, `tests/assets_run.rs`, `tests/assets_cli.rs`, `tests/arc_test.rs`, `tests/step_describe.rs`, `tests/umap_project_neighbors_bound.rs`, `tests/terminal_output.rs` (new).
- **Implementation**:
  - Update `tests/common/mod.rs::step_outcome` to parse the new right-aligned step lines (`Skipped <step> (<reason>)` and `Ran|Checked|Measured|Warned <step> ...`).
  - Update exact-output expectations in `tests/vetted_extensions.rs` (removing pinned ANSI escapes on piped stdout and normalising elapsed durations), `tests/assets_run.rs`, `tests/assets_cli.rs`, `tests/arc_test.rs`, `tests/step_describe.rs`, and `tests/umap_project_neighbors_bound.rs`.
  - Create `tests/terminal_output.rs` testing:
    1. `arc run` finished-step lines with table row counts, file byte sizes, check/measure/skip verbs, closing summary, and `+` change list (and unchanged re-run with 0 executed steps and no `+` lines).
    2. Structured error output (`error:`, indented `  cause:`, `hint:`) across multiple failure modes (failed SQL step, missing manifest, missing required parameter, unknown asset pack).
    3. Piped stdout and stderr contain zero ANSI escape sequences (`\x1b`), including `database:` and warnings.
    4. `NO_COLOR=1` suppresses ANSI escapes even when stdout/stderr is attached to a real Unix PTY (`libc::openpty`).
    5. A real Unix PTY without `NO_COLOR` emits ANSI colour escapes on stdout and stderr.
    6. `--color always` emits ANSI colour escapes on a pipe, and `--color never` suppresses them on a PTY.
- **Verification**:
  - `DUCKDB_LIB_DIR=/Volumes/Dev/duckdb-2.0.0 DYLD_LIBRARY_PATH=/Volumes/Dev/duckdb-2.0.0 PATH="/Volumes/Dev/duckdb-2.0.0:$PATH" cargo test --test terminal_output --test vetted_extensions --test assets_run --test assets_cli --test arc_test --test step_describe --test umap_project_neighbors_bound --test working_database`
  - Expected: every integration test passes.

### Task 6: Fold docs, update changelog, delete temporary spec/plan, and run full verification gate

- **Files**: `docs/ARCHITECTURE.md`, `CHANGELOG.md`, remove `docs/superpowers/specs/2026-12-07-terminal-output-and-structured-errors-design.md` and `docs/superpowers/plans/2026-12-07-terminal-output-and-structured-errors.md`.
- **Implementation**:
  - Document `src/terminal.rs`, the completed-step output model, colour-gating precedence, and `Error::diagnostic()` in `docs/ARCHITECTURE.md` (in arcform's own words, without naming third-party tools).
  - Add a clear `CHANGELOG.md` entry under `## [Unreleased]` covering the terminal output redesign, structured error causes/hints, and colour suppression when piped or under `NO_COLOR`.
  - Remove the temporary spec and plan files under `docs/superpowers/`.
  - Run full verification gate:
    - `python3 -I scripts/check_wiring.py && python3 -I scripts/check_wiring_selftest.py`
    - `cargo fmt --all --check`
    - `cargo clippy --all-targets -- -D warnings` and `cargo clippy --features mcp --all-targets -- -D warnings`
    - `cargo build --no-default-features`
    - Full `cargo test` and `cargo test --features mcp --test skills --test public_surface --test mcp_stdout`
- **Verification**:
  - Every check and test suite exits 0 with zero warnings.
