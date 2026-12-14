# Command Allowed-Programs Guardrail Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Refuse any `command:` line in `arcform.yaml` (step `command:`, hook `command:`, `command:` precondition, or `tool:` `version:`) that invokes a program or construct outside its allowed set before the first step runs (exit 2), while keeping standalone `arc shell -c` unrestricted and enforcing no line-length limit.

**Architecture:** Extend `src/shell.rs` with a parse-time AST and word-piece checker built on `brush-parser` (always compiled, including `--no-default-features`), using hard-coded builtin lists pinned by a `#[cfg(feature = "cli")]` test against `brush_builtins::default_builtins(BuiltinSet::BashMode)`. Add `Error::CommandNotAllowed` (exit 2) in `src/error.rs` and run the checker across all manifest command lines in `src/runner.rs` right after `refuse_unparsed_commands`, then update `examples/almanac`, existing tests, and `docs/COMMAND_SHELL.md`.

**Tech Stack:** Rust (edition 2024), `brush-parser =0.5.0`, `brush-core =0.6.0` (`cli`), `brush-builtins =0.3.0` (`cli`), `thiserror`, `cargo test`.

**Spec:** `docs/superpowers/specs/2026-12-12-command-allowed-programs-design.md`

## Global Constraints

- Uses `brush-parser` (non-optional) so the checker compiles and runs under `--no-default-features` as well as default/`mcp` CLI builds.
- Builtin lists live as hard-coded sorted constants in `src/shell.rs`, pinned against `brush_builtins::default_builtins(BuiltinSet::BashMode)` by a `#[cfg(feature = "cli")]` unit test.
- Core allowed set: 44 allowed `BashMode` builtins (excluding 14 refused builtins: `.`, `alias`, `bind`, `compgen`, `complete`, `compopt`, `enable`, `eval`, `fc`, `hash`, `mapfile`, `readarray`, `source`, `trap`; unwrapping 3 wrapper builtins: `builtin`, `command`, `exec`), `arc run` (refusing `arc shell` and any other or dynamic `arc` subcommand), and 11 POSIX file/path utilities (`basename`, `cat`, `cp`, `dirname`, `head`, `ln`, `mkdir`, `mv`, `rm`, `tail`, `touch`).
- Step `command:` and step `command:` preconditions additionally allow that step's `tool:` preconditions (`name:` bare name only; `path:` lexically normalised path containing `/` — refused for relative paths after `cd`/`pushd`/`popd` or a directory-changing local function in the same shell scope; `env:` solely `"$VAR"`/`${VAR}` — also refused after a directory change in the same scope). `tool:` `version:` allows core set plus `"$ARC_TOOL"`/`${ARC_TOOL}` only (subject to the same directory-change rule). Hooks allow core set only.
- Modifying or unsetting `PATH` or any allowed tool variable for the line (`allowed.env_vars`: declared `tool: { env: VAR }` variables, and `ARC_TOOL` in `version:` lines) is refused across all write forms (standalone/prefix assignment, declaration builtins `export`/`declare`/`typeset`/`local`/`readonly` assigning a protected variable, bare `local`/`declare`/`typeset` naming one, `unset` targeting one or a dynamic non-`-f` operand, nameref `-n` on `declare`/`local`/`typeset`, `printf -v`, `read` including `-a`, `getopts`, `for`, `${V:=...}`/`${V=...}`, and `let`/`((...))`/`$((...))` arithmetic assignments). Reading protected variables and bare `export V` stay allowed.
- Refusals run before step 1, report every offending call in one pass with location, and exit 2.
- No line-length or multi-line refusal; `examples/almanac/arcform.yaml` keeps its multi-line `command: |` block scalar (including its interior blank line) and comment shapes intact for `tests/edit_contract.rs`.
- Standalone `arc shell -c` stays unrestricted.
- Do not change `tool:` precondition staleness behaviour.

## Review Focus

1. **Nested substitutions in non-obvious positions:** command substitutions (`$(...)`, backticks) inside double quotes, parameter-expansion defaults/patterns/replacements (`${x:-$(curl y)}`, `${x/$(curl y)/z}`), array indices (`${a[$(curl y)]}`, `a[$(curl y)]=1`), arithmetic expressions (`$(( $(curl y) ))`, `(( $(curl y) ))`, `for (( i=$(curl y); ... ))`), redirect targets (`> $(curl y)`), here-strings (`<<< "$(curl y)"`), and unquoted heredocs (`<<EOF\n$(curl y)\nEOF`) must be caught, while quoted heredocs (`<<'EOF'\n$(curl y)\nEOF`) and single-quoted strings (`'$(curl y)'`) must not false-positive.
2. **Function definition order and scoping:** `curl x; curl() { echo ok; }` (called before definition), `if false; then curl() { echo ok; }; fi; curl x` (conditional definition), `( f() { echo ok; }; f ); f` (subshell leakage), and `f() { echo ok; }; unset -f f; f` (unset after definition) must all refuse the call outside valid scope, while `f() { echo ok; }; f` and self-recursion pass.
3. **Wrapper chaining and flags:** `command command curl`, `command -p curl`, `command builtin eval x`, `exec -a fake curl`, `exec -- curl`, `builtin eval x`, `command "$flag" echo` must all be refused, while `command -v curl`, `command -V curl`, `command -pv curl`, `command mkdir x`, `exec >log 2>&1`, and `builtin echo hi` pass.
4. **`arc` global flags and subcommand smuggling:** `arc shell -c 'curl x'`, `arc --verbose shell -c 'curl x'`, `arc --author a shell -c 'curl x'`, `arc "$sub" -c 'curl x'`, and `arc test` must be refused, while `arc run`, `arc --verbose run --dir sub`, and `arc --color=never --author ci run` pass.
5. **Path matching, working directory changes, and bare name confusion:** `tool: { name: faketool }` must refuse `./faketool` and `/tmp/faketool`; `tool: { path: ./faketool }` must allow `./faketool` and refuse bare `faketool`; `tool: { path: bin/faketool }` must allow `./bin/faketool` and `bin//faketool` via the shared `normalize_declared_path` normaliser, refuse `cd sub && ./bin/faketool` and `f() { cd sub; }; f; ./bin/faketool`, and still allow `(cd sub); ./bin/faketool` (subshell) and `cd sub && /abs/tool` (absolute path); `tool: { env: MY_TOOL }` must allow `$MY_TOOL`, `"$MY_TOOL"`, `${MY_TOOL}`, `"${MY_TOOL}"` and refuse `cd sub && "$MY_TOOL"`, `"$MY_TOOL/extra"`, `${!MY_TOOL}`, and `$OTHER`.

---

### Task 1: AST allowed-programs checker and builtin pin test

**Files:**
- Modify: `src/manifest.rs:826-860` (change `fn normalize_declared_path` to `pub(crate) fn normalize_declared_path`)
- Modify: `src/shell.rs` (add `AllowedPrograms`, builtin/utility constants, AST/word checker, and unit tests)

**Interfaces:**
- Consumes: `crate::manifest::normalize_declared_path(&str) -> String`, `brush_parser::Parser`, `brush_parser::word::{parse, parse_double_quoted_text, parse_heredoc}`
- Produces:
  - `pub(crate) struct AllowedPrograms` in `src/shell.rs` with `pub(crate) names: BTreeSet<String>`, `pub(crate) paths: BTreeSet<String>`, `pub(crate) env_vars: BTreeSet<String>`, plus constructors `AllowedPrograms::core()`, `AllowedPrograms::with_arc_tool()`, `AllowedPrograms::from_tools<'a>(tools: impl IntoIterator<Item = &'a crate::precondition::ToolConfig>)`.
  - `pub(crate) fn check_allowed(line: &str, allowed: &AllowedPrograms) -> std::result::Result<(), Vec<String>>` in `src/shell.rs`.

- [ ] **Step 1: Expose `normalize_declared_path` and write failing unit tests in `src/shell.rs`**

Change `fn normalize_declared_path` to `pub(crate) fn normalize_declared_path` in `src/manifest.rs`.
Add unit tests to `src/shell.rs` (`mod tests`):
- `#[cfg(feature = "cli")] fn builtin_lists_match_brush_bash_mode()` — asserts `ALLOWED_BUILTINS`, `WRAPPER_BUILTINS`, `REFUSED_BUILTINS` are sorted, pairwise disjoint, and match `brush_builtins::default_builtins::<brush_core::extensions::DefaultShellExtensions>(BuiltinSet::BashMode)` (exact on `#[cfg(unix)]`, superset differing only by `kill`/`suspend`/`ulimit`/`umask` on non-unix).
- `fn core_utilities_and_allowed_builtins_pass()` — tests `mkdir -p data && cp a b && mv b c && rm -f c && touch d && ln -s d e && cat d | head -n 1 | tail -n 1`, `basename`, `dirname`, `echo`, `printf`, `test`, `[`, `[[ ]]`, `for`/`while`/`if`/`case`, assignments (`x=1`), bare redirects (`> out`), `arc run`, `arc --verbose --color=never --author bot run --dir sub`.
- `fn disallowed_programs_and_refused_builtins_are_refused()` — tests `curl`, `python3`, `awk`, `sh`, `bash`, `env`, `nohup`, `xargs`, `timeout`, and all 14 refused builtins (`eval`, `source`, `.`, `trap`, `alias`, `hash`, `enable`, `fc`, `complete`, `compgen`, `compopt`, `bind`, `mapfile`, `readarray`), plus `arc shell -c 'curl x'`, `arc --verbose shell -c 'curl x'`, `arc --author a shell -c 'curl x'`, `arc "$sub"`, `arc test`, and multiple violations in one line reported together.
- `fn tool_preconditions_allow_declared_name_path_env_and_arc_tool()` — tests `name: faketool` (allows `faketool`, refuses `./faketool` and `/tmp/faketool`), `path: bin/faketool` (allows `bin/faketool`, `./bin/faketool`, `bin//faketool`, refuses `faketool`, refuses `cd sub && ./bin/faketool` and `f() { cd sub; }; f; ./bin/faketool`, allows `(cd sub); ./bin/faketool`), `path: /abs/faketool` (allows `cd sub && /abs/faketool`), `path: ./faketool` (allows `./faketool`, refuses bare `faketool`), `env: MY_TOOL` (allows `$MY_TOOL`, `"$MY_TOOL"`, `${MY_TOOL}`, `"${MY_TOOL}"`, refuses `cd sub && "$MY_TOOL"`, `MY_TOOL=curl; "$MY_TOOL" x`, `"$MY_TOOL/x"`, `${!MY_TOOL}`, `$OTHER`), and `AllowedPrograms::with_arc_tool()` (allows `"$ARC_TOOL" --version`, refuses `cd sub && "$ARC_TOOL" --version`, `ARC_TOOL=python3; "$ARC_TOOL" -c 1`, refuses `faketool`).
- `fn wrapper_builtins_unwrap_their_targets()` — tests `command -v curl` (pass), `command -V curl` (pass), `command -pv curl` (pass), `command mkdir d` (pass), `command -p curl` (refuse), `command command curl` (refuse), `command builtin eval x` (refuse), `command "$flag" echo` (refuse), `exec >log 2>&1` (pass), `exec mkdir d` (pass), `exec -a f curl` (refuse), `exec -- curl` (refuse), `builtin echo hi` (pass), `builtin eval x` (refuse), `builtin mkdir d` (refuse).
- `fn nested_substitutions_and_heredocs_are_checked()` — tests `$(curl x)`, `` `curl x` ``, `"$(curl x)"`, `<(curl x)`, `>(curl x)`, `${x:-$(curl y)}`, `${x/$(curl y)/z}`, `${a[$(curl y)]}`, `a[$(curl y)]=1`, `$(( $(curl y) ))`, `(( $(curl y) ))`, `for (( i=$(curl y); i<1; i++ )); do :; done`, `echo hi > "$(curl y)"`, `cat <<< "$(curl y)"`, unquoted heredoc `cat <<EOF\n$(curl y)\nEOF` (all refuse), and single-quoted `'$(curl y)'` and quoted heredoc `cat <<'EOF'\n$(curl y)\nEOF` (both pass).
- `fn path_reassignment_is_refused()` — tests `PATH=./bin mkdir x`, `PATH=./bin`, `PATH+=:/tmp`, `export PATH=/tmp`, `declare -x PATH=/tmp`, `declare -n p=PATH; p=/tmp`, `local -n p=PATH`, `typeset PATH=/tmp`, `local PATH=/tmp`, `readonly PATH=/tmp`, `f() { local PATH; mkdir x; }; f`, `f() { declare PATH; mkdir x; }; f`, `unset PATH; mkdir x`, `unset -v PATH`, `unset "$v"`, `printf -v PATH '%s' /tmp`, `printf -v "$v" x`, `read PATH`, `read -r -a PATH`, `getopts a: PATH`, `for PATH in a b; do :; done`, `echo ${PATH:=/tmp}`, `let PATH=1`, `(( PATH=1 ))`, `echo $(( PATH=1 ))` (all refuse), and `export PATH` without assignment, `unset FOO`, `unset -f f`, `printf -v out '%s' "$PATH"`, `read -r line`, `getopts a: opt`, and `MY_PATH=/tmp echo "$PATH"` (pass).
- `fn local_shell_functions_follow_scope_and_definition_order()` — tests `f() { echo hi; }; f` (pass), self-recursion `f() { f; }; f` (pass), `f() { curl x; }; f` (refuse body), `curl x; curl() { echo ok; }` (refuse), `if false; then curl() { echo ok; }; fi; curl x` (refuse), `( f() { echo ok; }; f ); f` (refuse), `f() { echo ok; }; unset -f f; f` (refuse), `f() { echo ok; }; command f` (refuse — `command` bypasses functions).
- `fn dynamic_and_obfuscated_command_words_are_refused()` — tests `$cmd arg`, `foo$bar`, `$(echo mkdir) d`, `$'mkdir' d`, `{echo,curl} hi` (all refuse), and quoted literal `"mkdir" d`, `'echo' hi`, `\echo hi` (pass).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib shell::`
Expected: FAIL to compile (`AllowedPrograms` and `check_allowed` do not exist yet).

- [ ] **Step 3: Implement `AllowedPrograms` and `check_allowed` in `src/shell.rs`**

Define `CORE_UTILITIES`, `ALLOWED_BUILTINS`, `WRAPPER_BUILTINS`, `REFUSED_BUILTINS`, `AllowedPrograms`, and `check_allowed(line, allowed)` using `brush_parser::Parser` and `brush_parser::word`. Key implementation details:
- Parse `line` into `brush_parser::ast::Program` via `parse_program(line)` (shared with `parse(line)`).
- Walk every AST node exhaustively (`match` with no wildcard on `Command`, `CompoundCommand`, `CommandPrefixOrSuffixItem`, `IoRedirect`, `IoFileRedirectTarget`, `AssignmentValue`, `ExtendedTestExpr`, `WordPiece`, `ParameterExpr`).
- For every `Word`, inspect pieces via `brush_parser::word::parse` (and `parse_heredoc` for unquoted heredocs; `parse_double_quoted_text` for `UnexpandedArithmeticExpr` and double-quoted parameter expansion operands), recursing into every `CommandSubstitution` and `BackquotedCommandSubstitution` by re-parsing with `parse_program` (recording a refusal if nested parsing fails).
- Resolve command words to `ResolvedWord::{Literal(String), EnvVar(String), Dynamic}`: `Text`, `SingleQuotedText`, `EscapeSequence` (strip leading `\`), and `DoubleQuotedSequence` of static pieces concatenate into `Literal`; a single unquoted or double-quoted `ParameterExpansion(ParameterExpr::Parameter { parameter: Parameter::Named(name), indirect: false })` resolves to `EnvVar(name)`; everything else (including `AnsiCQuotedText`, tilde, arithmetic, command substitution, indirect expansion) is `Dynamic`.
- Check protected-variable modifications (`name == "PATH" || allowed.env_vars.contains(name)`) on `AssignmentWord`, declaration builtins (`export`/`declare`/`typeset`/`local`/`readonly` assigning a protected var, bare `local`/`declare`/`typeset` naming one, and `-n` nameref flags), `unset` (refusing a protected var or a dynamic operand when not `-f`-only), `printf -v` (refusing a protected var or dynamic `-v` target), `read` (refusing a protected var or dynamic variable/array target including `-a`), `getopts` (refusing a protected var or dynamic variable target), `for`, `${V:=...}`/`${V=...}`, and arithmetic expressions (`let`, `((...))`, `$((...))`, arithmetic `for`) parsed via `brush_parser::arithmetic::parse` (refusing `Assignment`/`BinaryAssignment`/`UnaryAssignment` whose target variable is protected, or unparseable/dynamic arithmetic assignments).
- Track `dir_changed: bool` per shell scope (set by `cd`, `pushd`, `popd`, or calling a local function whose recorded `changes_dir` is true; isolated in subshells `( ... )`, `$(...)`, `<(...)`, `>(...)`, and propagated conservatively out of `if`/`case`/`while`/`until`/`for` if any branch changes directory). Refuse invoking any relative declared `tool: { path: ... }` or any `env:`/`$ARC_TOOL` command word when `dir_changed` is true (absolute declared paths remain allowed).
- Gate the 5 existing binary-spawning unit tests in `src/shell.rs` on `#[cfg(feature = "cli")]` so `cargo test --no-default-features --lib shell::` compiles and runs all parse-only tests cleanly without needing the `cli`-only `arc` binary.
- Unwrap `command` (skipping `-p`, allowing `-v`/`-V` without execution, stopping at `--`, refusing unknown/dynamic flags, disabling function lookup on unwrapped target), `exec` (skipping `-c`/`-l`/`-a <arg>`, allowing bare `exec` with no target, stopping at `--`, disabling function lookup), and `builtin` (allowing bare `builtin`, requiring target to be in `ALLOWED_BUILTINS` or another wrapper).
- For resolved `"arc"`, walk arguments skipping `--verbose`, `--color <v>`/`--color=<v>`, `--author <v>`/`--author=<v>`, and require the subcommand word to resolve to literal `"run"`.
- For non-builtin literal names: allow if in `CORE_UTILITIES`, or if no `/` and in `allowed.names`, or if contains `/` and `normalize_declared_path(&name)` is in `allowed.paths`. For `EnvVar(var)`: allow iff `allowed.env_vars.contains(&var)`.

- [ ] **Step 4: Run unit tests (default and `--no-default-features`) to verify they pass**

Run: `cargo test --lib shell:: && cargo test --no-default-features --lib shell::`
Expected: PASS (all `shell::tests::*` pass in both default and library-only builds).

- [ ] **Step 5: Commit**

```bash
git add src/manifest.rs src/shell.rs
git commit -m "Add parse-time allowed-programs checker for command lines"
```

---

### Task 2: Pre-run command refusal error variant and runner wiring

**Files:**
- Modify: `src/error.rs` (add `Error::CommandNotAllowed { refusals: Vec<String> }`, exit code 2, `Diagnostic`, and unit tests)
- Modify: `src/runner.rs:688-810` (attach per-line `AllowedPrograms` to `command_lines`, add `refuse_disallowed_commands(&manifest)` right after `refuse_unparsed_commands`, and add unit tests)

**Interfaces:**
- Consumes: `crate::shell::{AllowedPrograms, check_allowed}` from Task 1.
- Produces:
  - `Error::CommandNotAllowed { refusals: Vec<String> }` in `src/error.rs` (exit code 2, structured `Diagnostic` with hint pointing to `tool:` preconditions, `sql:`/`op:`, and hook core-only restriction).
  - `refuse_disallowed_commands(manifest: &Manifest) -> Result<()>` called in `src/runner.rs::run_with_options` right after `refuse_unparsed_commands(&manifest)?;`.

- [ ] **Step 1: Write failing tests in `src/error.rs` and `src/runner.rs`**

In `src/error.rs`:
- Add `Error::CommandNotAllowed { refusals: vec!["step 's', command: 'curl' is not allowed".into()] }` to `found_a_problem_errors_exit_2`.
- Add `diagnostic_tests::command_not_allowed_lists_causes_and_tool_hint` verifying singular/plural headlines, indented causes, and hint mentioning `tool:` preconditions.

In `src/runner.rs`:
- Add `refuses_disallowed_commands_across_steps_hooks_and_preconditions_before_anything_runs` — manifest with:
  - step 1 (`echo ok`, valid — proves step 1 never executes when a later step or hook fails),
  - step 2 (`command: "curl https://example.com"`, `preconditions: [{ command: "python3 -c 1" }, { tool: { name: faketool, version: "jq --version" } }]`),
  - `hooks.on_failure` (`command: "curl https://hooks.example.com"`).
  Asserts `Err(Error::CommandNotAllowed { refusals })`, `exit_code() == 2`, every one of the 4 places appears (`step 'second', command`, `step 'second', precondition command`, `step 'second', tool version`, `hook on_failure, command`), and MockEngine recorded zero commands run.
- Add `allows_declared_tool_in_step_command_precondition_and_arc_tool_in_version` — manifest with step declaring `tool: { name: faketool, version: "\"$ARC_TOOL\" --version" }`, `tool: { path: "./bin/localtool", contents: true }`, `tool: { env: CUSTOM_BIN, contents: true }`, a `command:` precondition calling `faketool`, and `command:` calling `faketool`, `bin/localtool`, and `"$CUSTOM_BIN"`. Asserts `refuse_disallowed_commands(&manifest)` returns `Ok(())`.
- Add `tool_version_does_not_inherit_other_tools_on_the_step` — step with `tool: { name: alpha, version: "\"$ARC_TOOL\" --version" }` and `tool: { name: beta, version: "alpha --version" }`. Asserts `refuse_disallowed_commands` refuses `step '...', tool version` calling `alpha`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib error:: && cargo test --lib runner::tests::refuses_disallowed`
Expected: FAIL to compile (`Error::CommandNotAllowed` and `refuse_disallowed_commands` do not exist yet).

- [ ] **Step 3: Implement `Error::CommandNotAllowed` in `src/error.rs` and `refuse_disallowed_commands` in `src/runner.rs`**

In `src/error.rs`:
- Add `CommandNotAllowed { refusals: Vec<String> }` with singular/plural Display text and `tool:` hint.
- Add `| Error::CommandNotAllowed { .. }` to the `=> 2` arm of `exit_code`.
- Add `Error::CommandNotAllowed { refusals }` arm in `diagnostic()` listing each refusal as a cause and hinting at `tool:` preconditions / `sql:` or `op:` steps / hooks restricted to core utilities.

In `src/runner.rs`:
- Extend `command_lines(manifest)` (or add a small struct `CommandLine<'a> { place: String, line: &'a str, allowed: AllowedPrograms }`) so:
  - Step `command:` and step `Precondition::Command` get `AllowedPrograms::from_tools(step_tools)`.
  - Step `Precondition::Tool { tool }` with `tool.version` gets `AllowedPrograms::with_arc_tool()`.
  - Hook `command:` gets `AllowedPrograms::core()`.
- Implement `refuse_disallowed_commands(manifest)` calling `crate::shell::check_allowed(entry.line, &entry.allowed)` and formatting each refusal as `"{place}: {reason}"`, returning `Err(Error::CommandNotAllowed { refusals })` if non-empty.
- Call `refuse_disallowed_commands(&manifest)?;` immediately after `refuse_unparsed_commands(&manifest)?;` in `run_with_options`.

- [ ] **Step 4: Run targeted tests to verify they pass**

Run: `cargo test --lib error:: && cargo test --lib runner::tests::refuses_disallowed && cargo test --lib runner::tests::allows_declared_tool && cargo test --lib runner::tests::tool_version_does_not_inherit`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/error.rs src/runner.rs
git commit -m "Refuse disallowed command programs before step 1 in runner"
```

---

### Task 3: Update `examples/almanac`, existing tests, and add end-to-end integration tests

**Files:**
- Modify: `examples/almanac/arcform.yaml` (add `tool:` preconditions for `awk`, `wc`, `tr` with `contents: true` on `join_report`, preserving all comments and block scalars)
- Modify: existing tests in `src/` and `tests/` that fail under the new rule (switching dummy/incidental commands to core utilities/builtins, or adding `tool:` preconditions where testing an external tool is the point)
- Create: `tests/command_allowed_programs.rs` (end-to-end CLI tests via `arc run`, `arc test`, and `arc shell -c`)

**Interfaces:**
- Consumes: `arc` binary built by Cargo (`env!("CARGO_BIN_EXE_arc")`) with Task 1 + Task 2 wired in.
- Produces: green workspace test suite and end-to-end integration test coverage in `tests/command_allowed_programs.rs`.

- [ ] **Step 1: Run the workspace test suite to inventory every existing test affected**

Run: `cargo test --workspace` (redirect full output to workspace log and inspect every failure).
Expected: Failures only in tests whose `command:` fixtures call non-core programs (e.g. `examples/almanac`, `tests/cli_authoring.rs`, `tests/checks.rs`, `src/runner.rs` mock-engine tests with dummy command names, timeout/sleep tests, etc.).

- [ ] **Step 2: Update `examples/almanac/arcform.yaml` and affected test fixtures**

- In `examples/almanac/arcform.yaml`, add `preconditions:` under `join_report` with `tool: { name: awk, contents: true }`, `tool: { name: wc, contents: true }`, `tool: { name: tr, contents: true }` (leaving all comments, `tide_table`'s interior blank line, and block scalars untouched). Verify `tests/edit_contract.rs`, `tests/cli_authoring.rs`, `tests/record_contract.rs`, and `tests/working_database.rs`. Note `join_report` depends on `moons_csv` from `moon_phases` (which has no preconditions and always runs), so `join_report` continues to re-run on every run.
- For each failing test in `src/` and `tests/`:
  - Where the test uses a dummy command name under `MockEngine` (e.g. `"fetch"`, `"tag"`, `"copy"`) or an incidental non-core utility (e.g. `wc`, `tr`), replace with an equivalent core utility/builtin (e.g. `"echo fetch"`, `"cp ..."`).
  - Where the test specifically tests an external binary (e.g. `sleep` for timeouts, `sh` for signal handling, `duckdb` for a CLI check test, or a fake tool script), declare the corresponding `tool:` precondition on that step; if that test expects the step to re-run on a second run without changing inputs, pair with `- command: "false"` in `preconditions:` so staleness behaviour matches what the test exercises.

- [ ] **Step 3: Write end-to-end integration tests in `tests/command_allowed_programs.rs`**

Cover:
1. `arc_run_refuses_disallowed_program_before_step_1_with_exit_2`: step 1 writes a marker via `touch ran`, step 2 calls `curl https://example.com`, hook `on_exit` calls `python3 --version` -> exit code 2, stderr names both locations and hints at `tool:` preconditions, `ran` marker file does NOT exist.
2. `arc_run_allows_core_utilities_and_declared_tool_and_preserves_staleness`: step 1 uses `mkdir`/`cp`/`cat`, step 2 declares `tool: { path: ./bin/stamp, contents: true }` and invokes `./bin/stamp` -> first run succeeds and writes output, second run skips step 2 as fresh (proving `tool:` staleness behaviour is unchanged).
3. `arc_test_refuses_disallowed_program`: Protocol with `tests.yaml` and a disallowed command in `arcform.yaml` fails `arc test` before running steps.
4. `arc_shell_standalone_stays_unrestricted`: `arc shell -c 'sh -c "echo standalone-ok"'` exits 0 with `standalone-ok\n` (no manifest, no restriction).

- [ ] **Step 4: Run full workspace test suite**

Run: `cargo test --workspace`
Expected: PASS (0 failures across all unit and integration tests).

- [ ] **Step 5: Commit**

```bash
git add examples/almanac/arcform.yaml tests/command_allowed_programs.rs <updated test files>
git commit -m "Update examples and tests for allowed-programs guardrail"
```

---

### Task 4: Fold documentation, remove spec/plan, and run full verification gate

**Files:**
- Modify: `.github/workflows/ci.yml:471-475` (add `cargo test --no-default-features --lib shell::` to the `test (no default features)` CI step)
- Modify: `docs/COMMAND_SHELL.md` (document the allowed-programs guardrail, core set, `tool:` mapping, staleness interaction and `- command: "false"` opt-out for always-run steps, refused constructs, `PATH` rule, relative `path:` after `cd`, and note that no line-length limit is enforced; remove "Still to settle")
- Delete: `docs/superpowers/specs/2026-12-12-command-allowed-programs-design.md`, `docs/superpowers/plans/2026-12-14-command-allowed-programs.md` (folded into `docs/COMMAND_SHELL.md`)

**Interfaces:**
- Consumes: verified implementation from Tasks 1-3.
- Produces: up-to-date `docs/COMMAND_SHELL.md` and a clean full gate pass ready for PR and branch review.

- [ ] **Step 1: Update `docs/COMMAND_SHELL.md` and check `skills/` and `CLAUDE.md`**

Update `docs/COMMAND_SHELL.md` to replace "Still to settle" with an "Allowed programs" section recording:
- Core set (44 allowed `BashMode` builtins, `arc run`, and the 11 POSIX file/path utilities).
- How steps declare external programs via `preconditions: [{ tool: ... }]` (`name:`, `path:`, `env:`) and `$ARC_TOOL` inside `version:`.
- Hook restriction (core set only).
- Refused constructs (the 14 refused builtins, `arc shell` and other/dynamic `arc` subcommands, dynamic command words, `PATH` reassignment, unwrapped `command`/`exec`/`builtin` targets, nested substitutions and unquoted heredocs).
- Explicit note that no line-length or multi-line limit is enforced, and standalone `arc shell -c` stays unrestricted.
Check `skills/` and `CLAUDE.md` for any stale wording mentioning "Still to settle" or suggesting undeclared external commands in `command:`.

- [ ] **Step 2: Delete folded spec and plan files**

```bash
git rm docs/superpowers/specs/2026-12-12-command-allowed-programs-design.md docs/superpowers/plans/2026-12-14-command-allowed-programs.md
```

- [ ] **Step 3: Run the full verification gate**

Run:
```bash
python3 -I scripts/check_wiring.py
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --features mcp,opendal -- -D warnings
cargo test --workspace
cargo test --workspace --features mcp
cargo test --no-default-features --lib operator::
cargo test --no-default-features --lib shell::
cargo test --no-default-features --test transport_free_reading
```
Expected: All commands exit 0 with zero warnings and zero test failures.

- [ ] **Step 4: Commit**

```bash
git add docs/COMMAND_SHELL.md
git commit -m "Document allowed-programs guardrail in COMMAND_SHELL.md and fold spec"
```
