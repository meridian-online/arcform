# Terminal Output, Colour Gating, and Structured Errors Design

## Goals

1. **Completed-step progress lines.** Replace `arc run`'s start-only `[1/N] <step> ...` lines with one line per finished step (and hook) opening on a right-aligned past-tense verb (`Ran`, `Checked`, `Measured`, `Warned`, `Skipped`, `Failed`), naming the step, what it wrote (tables with row counts, files with byte sizes, directories, or metric/check counts), any stale reason, and its elapsed time.
2. **Closing summary and change list.** Close a successful `arc run` with a past-tense summary line (`Finished N steps [(M skipped)] in <duration>`) and a `+` list of the tables, files, and directories written by steps that executed in that run.
3. **Consistent progress shape across other CLI commands.** Bring the other progress-reporting commands (`arc test`, `arc assets pull/update/verify/remove/clear`, `arc run` local-asset downloads, `arc skills install`, `arc upgrade`, and `arc registry fetch`) onto the same right-aligned verb, timing, and stream-aware styling conventions without changing machine-readable outputs (`--json`, JUnit XML, `arc mcp`, inspection commands).
4. **Structured errors with indented causes and hints.** Render CLI errors on stderr with `error: <headline>`, each underlying cause indented on its own `  cause: <detail>` line (with multi-line causes indented neatly under the text column), and a blank line followed by `hint: <action>` wherever `arc` knows the remedy. Keep `Error`'s `Display` output unchanged for library callers, `arc mcp`, and `arc test`'s `ERROR_FILE_ENV` channel.
5. **Stream-aware colour gating.** Suppress all ANSI escape sequences when the target stream (`stdout` or `stderr`, checked independently) is not a terminal or when `NO_COLOR` is set to a non-empty value, while keeping colour on when writing to a terminal or forced via `--color always` / `CLICOLOR_FORCE` / `FORCE_COLOR`. Replace every unconditional `owo-colors` call across `src/`.

## Non-goals

- Adding new Cargo dependencies (such as `anstream` or `indicatif`). Rust's standard library (`std::io::IsTerminal`) and the existing `owo-colors` crate provide everything needed with zero dependency growth.
- Live animated spinners or cursor-rewriting progress bars. Line-per-completed-step output stays clean, deterministic, and log-friendly in both interactive terminals and piped CI logs.
- Changing `Asset graph` (`contract::render_dag`), `database: <path>`, flagged-check tables (`notify::write_flagged`), `arc mcp`, `--json` output, JUnit XML, or `Error::Display`.
- Widening the published library surface (`arcform::spec` and `arcform::words`). The new `src/terminal.rs` module and `Error::diagnostic` stay private (`pub(crate)`).

## Reference conventions studied

Before designing the layout, we read `astral-sh/uv`'s terminal output crates (`crates/uv-errors/src/lib.rs`, `crates/uv-warnings/src/lib.rs`, `crates/uv-command-support/src/lib.rs`, `crates/uv-command-support/src/printer.rs`, `crates/uv-command-support/src/progress.rs`, `crates/uv-install-operations/src/loggers.rs`, `crates/uv-configuration/src/color.rs`). The conventions carried over are:

- **11-character right-aligned verb column** (`{:>11}`): completed verbs in bold green, in-progress verbs in bold cyan, skipped/cached verbs dimmed, warnings/retries in bold yellow, failures in bold red.
- **Elapsed duration format**: `<1ms` as `0.XXms`, `<1s` as `Xms`, `<60s` as `X.XXs`, `>=60s` as `Xm XXs`.
- **Flush-left phase/closing summary**: dimmed verb, bold count, dimmed `in <elapsed>`, followed by ` + <item>` lines with green `+`, bold name, and dimmed details.
- **Error chain and hints**: `error:` (`error` red bold, `:` bold) with continuation lines indented by `level.len() + 2` (7 spaces), `  cause:` (`cause` red bold, `:` bold) with continuation lines indented by 9 spaces, and `\nhint:` (`hint` cyan bold, `:` bold) with continuation lines indented by 6 spaces.
- **Colour policy**: explicit `--color <auto|always|never>` flag overrides environment; in `auto` mode, non-empty `NO_COLOR` disables colour, non-empty non-`"0"` `CLICOLOR_FORCE`/`FORCE_COLOR` enables colour, `CLICOLOR=0` or `TERM=dumb` disables colour, otherwise `is_terminal()` for the specific stream decides.

## Architecture

### 1. `src/terminal.rs` (new private module)

Registered in `src/lib.rs` (private `mod terminal;`) and `tests/public_surface.rs` (`MODULE_FILES`). Zero new dependencies.

- **`ColorChoice`**: `Auto` (default), `Always`, `Never`. Stored in a process-global `AtomicU8` configured by `cli_main` from `--color`.
- **`Stream`**: `Stdout` | `Stderr`. `colors_enabled(stream)` checks `ColorChoice`, env vars (`NO_COLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`, `CLICOLOR`, `TERM`), and `std::io::stdout().is_terminal()` / `std::io::stderr().is_terminal()` via a pure testable `resolve_color(...)` function.
- **`Style`**: lightweight `{ color: bool }` value (`Style::stdout()`, `Style::stderr()`, `Style::plain()`, `Style::colored()`) with formatting helpers (`bold`, `dimmed`, `green_bold`, `red_bold`, `yellow_bold`, `cyan_bold`, `green`, `yellow`, `red`) that return plain text verbatim when `!self.color`.
- **`VERB_WIDTH: usize = 11`** and **`VerbTone`** (`Done`, `Running`, `Skipped`, `Warn`, `Fail`), with `format_verb_line(style, tone, verb, subject, detail, elapsed)` so every progress command shares identical alignment and styling.
- **`format_duration(Duration) -> String`**, **`format_count(u64) -> String`** (thousands-grouped integers such as `1,234`), and **`format_bytes(u64) -> String`** (human-readable IEC sizes `B`, `KiB`, `MiB`, `GiB`).
- **`Diagnostic { message, causes, hints }`** and **`write_diagnostic(out, style, level, level_color, diag)`** plus convenience helpers `eprintln_error(&Error)`, `eprintln_warning(&str)`, `format_warning_prefix(style)`, `format_error_prefix(style)`, and `format_plus_line(style, kind, name, detail)`.

### 2. Structured diagnostics on `Error` (`src/error.rs`)

Add `pub(crate) fn diagnostic(&self) -> crate::terminal::Diagnostic` inside `impl Error` in `src/error.rs` (keeping `impl Error` in its owning file per `tests/public_surface.rs` and keeping `Display` untouched).

Every `Error` variant maps cleanly to `(message, causes, hints)`:
- Structural failures (`FileRead`, `ManifestParse`, `ManifestValidation`, `StepFailed`, `StepExecution`, `CheckFailed`, `Precondition`, `ToolPrecondition`, `OutputMissing`, `RunRecordUpload`, `MeasureHistoryFile`, `EditTarget`, `EngineQuery`, `EngineBinInvalid`, `SqlNotRead`, `ExtensionRefused*`, `ExtensionPinRefused*`, `ExtensionChanged`, `CommandNotParsed`, `LocalAsset*`, `Registry*`, `DbFolderWrite`, `DependencyOrder`, `MissingParam`, `EngineTooOld`, `NoTokenizer`) split their headline from their underlying cause(s) — preserving multi-line stderr or refusal lists cleanly as `  cause:` entries — and attach an actionable `hint:` wherever `arc` knows the fix.
- `cli_main` in `src/lib.rs` still writes `e.to_string()` to `ERROR_FILE_ENV` for `arc test`, and writes `terminal::eprintln_error(&e)` to stderr.

### 3. `arc run` progress and summary (`src/runner.rs`)

- Remove start-of-step `[i/total] <step> ...` and start-of-hook `[hook] <name> ...` prints.
- Keep `database: <path>` (with `database:` styled via `Style::stdout().dimmed(...)`) and `No steps defined.` (styled via `Style::stdout().dimmed(...)`).
- After each step finishes:
  - **Skipped**: `    Skipped <step> (<reason>)` (or `    Skipped <step>` if no skip reason).
  - **Check passed**: `    Checked <step> in <elapsed>`.
  - **Check warned**: `     Warned <step> (<rows> row<s>) in <elapsed>`.
  - **Measure**: `   Measured <step> (<N> metric<s>) in <elapsed>`.
  - **SQL / command / op succeeded**: `        Ran <step>[ -> <outputs>][ (stale: <reason>)] in <elapsed>`, where `<outputs>` summarises what the step wrote from `asset_graph.steps[&step.name]` + `measure_section` row counts + file metadata sizes (up to 3 items inline, `+ N more` if larger).
  - **Failed step** (SQL/command/op/check/timeout/refused): `     Failed <step> in <elapsed>` (or `     Failed <step> (<rows> row<s>) in <elapsed>` for a failed error check) before returning the error.
  - **Retry**: on stderr, `   Retrying <step> (attempt k/n, backoff X.Xs)`.
- After each hook finishes:
  - **Succeeded**: `        Ran hook <name> (<slot>) in <elapsed>`.
  - **Failed**: `     Failed hook <name> (<slot>) in <elapsed>`.
- Keep `contract::render_dag(&run_contract)` and `notify::write_flagged(...)`.
- Closing summary on success:
  - Blank line, then `Finished <executed> step<s>[ (<skipped> skipped)] in <elapsed>` (dimmed verb, bold step count, dimmed timing).
  - For every asset produced by steps that executed in this run (deterministic order matching step execution, deduplicated by `(kind, name)`): ` + table <name> (<rows>)`, ` + file <path> (<size>)`, or ` + dir <path>`.
- Replace all remaining unconditional `owo_colors` calls across `src/runner.rs`, `src/precondition.rs`, `src/introspect.rs`, `src/cli.rs`, and `src/operator.rs`.

### 4. Other progress commands (`src/cli.rs`, `src/local_assets/run_plan.rs`, `src/protocol_test/report.rs`, `src/registry/run.rs`)

- **`arc test`**: per-test right-aligned `     Passed <name> in <elapsed>` / `     Failed <name> in <elapsed>` (with indented `  risk:` and detail lines on failure), followed by closing `Finished <total> test<s> (<passed> passed, <failed> failed) in <elapsed>`. JUnit XML unchanged.
- **`arc assets pull/update/remove/clear/verify`** (human mode, non-`--json`): right-aligned `Downloading` / `Installed` / `Removed` / `Cleared` / `Verified` / `Failed` lines with elapsed times, plus `arc run` pack downloads in `src/local_assets/run_plan.rs`.
- **`arc skills install`**: right-aligned `  Installed <agent> <path>` lines plus closing `Installed <N> skill folder<s> at arc <version> in <elapsed>`.
- **`arc upgrade`**: right-aligned `     Pinned` / `       Kept` line with elapsed time (preserving the pin summary text).
- **`arc registry fetch`**: right-aligned `    Fetched` / `     Cached` line with elapsed time.

## Calls made on Hugh's behalf

Hugh is away for this session; these reversible presentation calls follow the issue description, reference conventions, and existing test contracts:

1. **Keep `arc run` progress on `stdout` and diagnostics/warnings/retries on `stderr`.** Matches the colour-gating issue (`stdout` pipe and `grep '^database:'`), existing integration tests, and the hosted runner log capture, while gating colour independently on `stdout` and `stderr`.
2. **Keep `Asset graph` (`contract::render_dag`) and `database: <path>` in `arc run`.** Six integration suites assert on `Asset graph` and `working_database` asserts on `database: <path>`; keeping both preserves lineage visibility and existing contracts while adding the per-step lines and `+` change list.
3. **Add global `--color <auto|always|never>` flag.** Matches standard CLI conventions and gives users and scripts an explicit override alongside `NO_COLOR` / `CLICOLOR_FORCE` / `FORCE_COLOR`.
4. **Use an 11-character right-aligned verb column (`VERB_WIDTH = 11`).** Accommodates every verb across `arc` (`Ran` through `Downloading`) without overflow while matching the reference column width.
5. **Keep `Error::Display` unchanged and add `Error::diagnostic()` for CLI rendering.** Protects library consumers, `arc mcp`, `arc test`'s `ERROR_FILE_ENV` / `fails_with:`, and `error.rs` format tests while giving terminal users structured `error:` / `  cause:` / `hint:` output.
6. **Leave `arc init`, `arc create-protocol`, `arc edit-protocol`, and inspection/JSON commands' stdout unchanged.** The issue scopes the verb/timing shape to `arc run` and progress-reporting commands; errors from every command get structured diagnostics and colour gating.

## Testing strategy

- **Unit tests in `src/terminal.rs`**: `resolve_color` precedence (`--color`, `NO_COLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`, `CLICOLOR=0`, `TERM=dumb`, TTY), `format_duration` across all 4 bands, `format_count`, `format_bytes`, verb alignment with colour on and off, and `write_diagnostic` formatting for single-line, multi-line, multi-cause, and multi-hint errors (plain and coloured).
- **Unit tests in `src/error.rs`**: verify `diagnostic()` produces structured causes and hints across key variants while `Display` format tests stay green.
- **Integration tests (`tests/terminal_output.rs`)**:
  - Real `arc run` produces right-aligned finished-step lines with table row counts, file byte sizes, check/measure/skip verbs, closing summary line, and `+` change list; unchanged re-run reports `Skipped ... (hash_clean)` and `Finished 0 steps (N skipped)` with no `+` lines.
  - Failed `arc run` (and manifest/missing-param/unknown-pack errors) renders `error:`, indented `  cause:`, and `hint:` on stderr.
  - Colour gating: piped `arc run` emits zero ANSI escape bytes on stdout and stderr (including `database:` and warnings); `NO_COLOR=1` suppresses colour even inside a real Unix PTY; a real Unix PTY (`libc::openpty`) with no `NO_COLOR` emits ANSI colour escapes on stdout and stderr; `--color always` forces colour on a pipe and `--color never` suppresses colour on a PTY.
- **Update existing output-pinning tests**: `tests/common/mod.rs::step_outcome`, `tests/vetted_extensions.rs`, `tests/assets_run.rs`, `tests/assets_cli.rs`, `tests/arc_test.rs`, `tests/step_describe.rs`, `tests/umap_project_neighbors_bound.rs`, `src/registry/run.rs`, `src/protocol_test/report.rs`, `tests/public_surface.rs`.
