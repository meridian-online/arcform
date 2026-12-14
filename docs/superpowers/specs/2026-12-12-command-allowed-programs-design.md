# Allowed programs for `command:` lines

## Intent and why

`arc` runs every `command:` line (on a step, a hook or a precondition, and a `tool:` precondition's `version:`) on an embedded, pinned version of `brush` (`0.6.0`), and parses every line before the first step runs. Bundling the shell pins shell syntax, not external binaries on `PATH`: a Protocol can still silently call `curl`, `awk`, `jq`, `python3` or another tool that behaves differently or is missing on another machine.

To protect local-cloud parity and make external dependencies explicit without making basic file plumbing painful, `arc run` (and `arc test`) will refuse any `command:` line that calls a program outside an allowed set before step 1 runs. `command:` remains an unsandboxed escape hatch, not a security boundary; this rule is a reproducibility and transparency guardrail.

No line-length or multi-line limit is enforced. A hard character cap is arbitrary and frustrates valid one-liners that carry long file paths or flags without improving reproducibility. Docs and skills continue to steer authors to `sql:` and `op:` steps first and short one-liners when `command:` is needed.

## Goals

- Refuse, before the first step runs (exit 2), any `command:` line in `arcform.yaml` that invokes a program outside its allowed set, reporting every offending call in one pass with its location (`step '<name>', command`, `hook <slot>, command`, `step '<name>', precondition command`, `step '<name>', tool version`), the disallowed program or construct, and a hint pointing to `tool:` preconditions.
- Allow a small core set without declaration:
  - Brush shell builtins (`BuiltinSet::BashMode`), excluding builtins that execute unparsed code strings, alias or remap commands, disable builtins, or run interactive callbacks (`eval`, `source`, `.`, `trap`, `alias`, `hash`, `enable`, `fc`, `complete`, `compgen`, `compopt`, `bind`, `mapfile`, `readarray`); `command`, `exec` and `builtin` are unwrapped as wrapper builtins.
  - `arc run` (for triggering another Protocol; `arc shell` and any other or dynamic `arc` subcommand are refused).
  - 11 POSIX file and path utilities: `mkdir`, `cp`, `mv`, `rm`, `touch`, `ln`, `cat`, `head`, `tail`, `basename`, `dirname`.
- On steps, additionally allow external programs declared in that step's `tool:` preconditions (both in the step's `command:` and in its `command:` preconditions), and allow `$ARC_TOOL` inside a `tool:` precondition's own `version:` command.
- Restrict lifecycle hooks (`on_init`, `on_success`, `on_failure`, `on_exit`) to the core set (hooks forbid `preconditions:` by design).
- Update `docs/COMMAND_SHELL.md`, `examples/almanac`, and existing tests so the full suite passes under the new rule.

## Non-goals

- **No length or multi-line refusal:** multi-line `command: |` blocks and long single lines stay allowed provided every program they call is allowed.
- **No security sandbox:** `arc` does not confine subprocesses or inspect child processes spawned by a declared tool such as `git` or `python3`.
- **No warning-only release phase:** refuse immediately on the next release.
- **No new manifest syntax:** reuse `preconditions: [{ tool: ... }]` rather than adding a separate `tools:` key on steps, hooks or the manifest root.
- **No bundled Rust implementations of the 11 file utilities** in this change, and no new pre-processing operators (which are separate operator work).
- **No restriction on standalone `arc shell -c '<line>'`:** interactive line testing has no manifest or `tool:` context and stays unrestricted.

## Anti-goals

- Breaking valid Protocols that use only core utilities (for example `mkdir -p build && cp data/orders.csv build/prepared_orders.csv`) or properly declared `tool:` preconditions.
- Letting `eval`, `source`/`.`, `trap`, `alias`, `hash`, `enable`, `fc`, `complete`/`compgen`/`compopt`, `bind`, `mapfile`/`readarray`, `arc shell`, `PATH` reassignment, dynamic command words (`$cmd`), wrapper builtins (`command`, `exec`, `builtin`), or calls inside command substitutions (`$(...)`, backticks), process substitutions (`<(...)`, `>(...)`), compound commands or shell function bodies slip past the check unchecked.
- Altering `tool:` precondition staleness behaviour (a `command:` step with a `tool:` precondition continues to skip on re-run when its command text, declared outputs and tool identity are unchanged).

## Constraints

- The check must use `brush-parser` (already a non-optional dependency in `Cargo.toml`) so it compiles and runs in library-only builds (`default-features = false`) as well as CLI builds.
- The allowed, wrapper and refused builtin lists live as hard-coded constants in `src/shell.rs` (available in library-only builds where `brush-builtins` is not compiled), pinned by a `#[cfg(feature = "cli")]` unit test against `brush_builtins::default_builtins(BuiltinSet::BashMode)` (run by CI's `build` job under both default features and `--features mcp`) so future brush upgrades cannot silently drift.
- Every refusal happens before the first step runs and exits 2, matching parse-error refusals.
- `examples/almanac/arcform.yaml` is the byte-preservation test corpus for `tests/edit_contract.rs` (and is also exercised by `cli_authoring`, `record_contract` and `working_database`), so updating it for the allowed-programs rule must keep its multi-line `command: |` block scalar with an interior blank line and comment shapes intact.

## Approaches

- **Approach A: Parse-time AST check before the first step (chosen).** Extend `src/shell.rs` and the pre-run command check in `src/runner.rs` using `brush_parser::Parser` and `brush_parser::word::parse`. Walk every `command:` line in the manifest (steps, hooks, command preconditions and `tool:` `version:` lines), recurse into compound commands, function bodies, process substitutions and command substitutions inside words and redirects, resolve command names against the line's allowed set, and exit 2 before step 1 if any call is disallowed. **Trade-offs:** fast, zero runtime surface, catches violations in skipped steps and `on_failure`/`on_exit` hooks before anything touches disk or DuckDB, works in library builds, and keeps `arc shell -c` clean; genuinely dynamic command names (`$cmd arg`) cannot be resolved statically and are refused.
- **Approach B: Parse-time AST check plus a runtime `ProcessLauncher` guard in `arc shell` (not chosen).** Runs Approach A and also passes each line's allowed set into `arc shell` so `started::Launcher` refuses spawning unlisted binaries at run time. **Trade-offs:** widens the `arc shell` interface across process boundaries and implies a sandbox boundary that `arcform` explicitly does not promise, since any declared tool (`git`, `python3`) can still spawn child processes `Launcher` never sees.
- **Dropped: Runtime-only enforcement in `ProcessLauncher`.** Fails mid-run after earlier steps have already mutated files or DuckDB, and misses skipped steps and `on_failure`/`on_exit` hooks.

**Why Approach A:** it enforces the contract before any step executes, matches `arcform`'s non-sandbox posture, and keeps the change small and self-contained.

## Decisions

### Decided with the author

- **Core set (allowed without declaration):** brush builtins (`BashMode`) excluding the refused runtime-code/remapping/interactive builtins below; `arc run`; and the 11 file/path utilities `mkdir`, `cp`, `mv`, `rm`, `touch`, `ln`, `cat`, `head`, `tail`, `basename`, `dirname`.
- **External programs:** steps declare programs outside the core set via `preconditions: [{ tool: ... }]`; hooks are restricted to the core set.
- **Short-line limit:** dropped (guidance stays in docs and skills only).
- **Rollout:** refuse immediately (exit 2 before step 1).
- **Implementation approach:** Approach A (parse-time AST check).

### Calls made on the author's behalf

- **Mapping `tool:` preconditions to allowed command words:**
  - `tool: { name: foo, ... }` allows the bare program name `foo` (not an arbitrary path such as `/tmp/foo`).
  - `tool: { path: p, ... }` allows invoking that declared path `p` (matched after lexical normalisation, so `./bin/faketool` matches `bin/faketool`). Because `ToolConfig.path` resolves relative paths against the manifest directory, invoking a relative declared path after `cd`, `pushd`, `popd`, or a call to a local function that runs one of them, in the same shell scope is refused (absolute declared paths and `cd` inside a subshell `( cd ... )` are unaffected).
  - `tool: { env: VAR, ... }` allows a command word that expands solely `"$VAR"` or `${VAR}` (quoted or unquoted). Because `ToolConfig` also resolves relative `env:` values against the manifest directory, invoking an `env:` tool command word after a directory change in the same shell scope is likewise refused.
  - Inside a `tool:` precondition's own `version:` command, `"$ARC_TOOL"` / `${ARC_TOOL}` is allowed alongside the core set (and does not inherit other `tool:` preconditions on the step), subject to the same directory-change rule.
- **Staleness interaction when migrating a precondition-free `command:` step:** adding a `tool:` precondition to a `command:` step that previously had no `preconditions:` turns on `arc`'s existing `tool:` staleness check (so the step skips on re-run when its command text, declared outputs and tool identity are unchanged). This is preserved deliberately (no new manifest syntax and no change to `tool:` staleness behaviour). Authors who want a `command:` step with a `tool:` precondition to re-run unconditionally (for example an uncached network fetch) pair it with `- command: "false"` in `preconditions:` (or use `modified_after:` / `fresh:` / an `op:` operator). Document this clearly in `docs/COMMAND_SHELL.md`.
- **Step `command:` preconditions:** a `preconditions: [{ command: ... }]` entry on a step shares that step's allowed set (core set plus that step's `tool:` preconditions).
- **Wrapper builtins, refused builtins, `arc` subcommands, `PATH` and edge cases:**
  - Refused builtins (14): `eval`, `source`, `.` (unparsed code/file execution), `trap` (runtime signal/EXIT command string), `alias` (runtime command rewriting with `shopt -s expand_aliases`), `hash` (`hash -p` remaps bare command names to arbitrary paths), `enable` (`enable -n` disables builtins so PATH binaries run instead; `enable -f` loads shared objects), `fc` (`fc -s` executes history strings), `complete`, `compgen`, `compopt` (interactive completion; `compgen -C` executes a command string in brush 0.6.0), `bind` (interactive keybindings), `mapfile`, `readarray` (support `-C` command callbacks; `read` covers line reading).
  - `arc` in the core set allows only `arc run` (accepting global flags `--verbose`, `--color`, `--author` before `run`). `arc shell` (which executes an arbitrary shell string) and any other or dynamic `arc` subcommand are refused.
  - `command` (without `-v`/`-V`), `exec` and `builtin` are unwrapped so their target is checked against the allowed set (`command -v`/`-V` only inspects existence without running a program and is allowed; bare `exec` with only redirections is allowed; `builtin <name>` requires an allowed core builtin and refuses any refused builtin).
  - Modifying or unsetting `PATH` — or any variable trusted as an allowed command word for that line (`tool: { env: VAR }` variables, and `ARC_TOOL` inside a `tool:` `version:` command) — inside a `command:` line is refused so bare core names, `tool: { name: ... }`, `tool: { env: ... }` and `$ARC_TOOL` resolve to what preconditions identified. This covers standalone or prefix `V=...` / `V+=...`, declaration builtins (`export`/`declare`/`typeset`/`local`/`readonly`) assigning `V`, bare `local V`/`declare V`/`typeset V` (which shadow `V` with an empty value in a function), `unset` targeting `V` (including `unset -v V` or a dynamic non-`-f` operand), any nameref (`-n` on `declare`/`local`/`typeset`, which could alias a protected variable), `printf -v V` (or dynamic `-v` target), `read` targeting `V` (including `read -a V` or dynamic targets), `getopts` naming `V` as its variable, `for V in ...`, `${V:=...}` / `${V=...}`, and arithmetic assignments (`let`, `((...))`, `$((...))`) targeting `V`. Reading those variables and bare `export V` (without assignment) stay allowed.
  - Shell functions defined inside the same `command:` line (`f() { ... }; f`) may be called within that line, and their bodies are checked against the same allowed set.
  - Assignment-only commands (`x=1`, except `PATH`) and bare redirects with no command name are allowed (any substitutions inside their words or redirects are still checked).
  - Dynamic or unresolvable command words (`$cmd`, `foo$bar`, `$(echo rm)`) are refused, except the allowed `$ARC_TOOL` and `tool: { env: ... }` forms above.
  - Sub-shells (`sh`, `bash`, `zsh`, `dash`) and wrapper binaries (`env`, `nohup`, `xargs`, `timeout`) are external programs outside the core set and are refused unless declared via `tool:`.
- **Standalone `arc shell -c`:** stays unrestricted because it runs outside a manifest.
- **`examples/almanac` and repo tests:** `examples/almanac` keeps its multi-line `command: |` blocks (preserving `tests/edit_contract.rs`'s corpus) and declares `tool:` preconditions on `join_report` (or equivalent) so it passes under the new rule. Existing tests calling non-core binaries either switch to core utilities/builtins where the binary does not matter or declare `tool:` preconditions where testing an external tool is the point.

## Left to the builder

- Exact `Error` variant layout (a new `Error::CommandNotAllowed` variant alongside `Error::CommandNotParsed`, or a shared pre-run command refusal variant; both exit 2 with a structured `Diagnostic`) and exact message wording.
- Exact AST and word-piece traversal in `src/shell.rs`, covering nested command substitutions, backticks, process substitutions, double-quoted expansions, parameter-expansion operands (`${x:-$(cmd)}`), arithmetic expressions, and heredoc bodies (where unquoted delimiters expand substitutions).
- Per-test choices across `src/` and `tests/` on whether to simplify a test fixture's command to core utilities/builtins or add a `tool:` precondition.
