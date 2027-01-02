# The shell a `command:` runs on

arc runs every `command:` line (on a step, a hook or a precondition, and a `tool:` precondition's `version:`) on [brush](https://github.com/reubeno/brush), a bash-compatible shell written in Rust and built into arc at the version `Cargo.toml` pins. Before this, arc ran each line as `sh -c <line>` on the machine's own `sh`, so the same Protocol could behave differently on a Mac (where `sh` is bash in POSIX mode), on Debian (dash) and on Alpine (BusyBox ash).

A `command:` step stays the less preferred way to write a step. An `op:` operator or a `sql:` step declares what it reads and writes, and arc can reason about it; a command line is opaque to arc beyond its parse. Reach for `command:` only where no operator or SQL step does the work, and keep the line short.

## What arc does with a line

- **Before a run.** `arc run` (and `arc test`, which runs the same path) parses every command line in `arcform.yaml` with brush's parser and checks every program it invokes against the line's allowed set before step 1 runs. A line that does not parse, or that invokes a disallowed program or construct, stops the run before its first step, names each offending line's place (`step 'fetch', command`, `hook on_exit, command`, `step 'load', precondition command`, `step 'load', tool version`) and reason, and exits 2. Library callers can run the same parse and allowed-programs check on a single `Step` in memory through `arcform::spec::check_step_commands`, which returns each `CommandFault` with its place and reason without executing anything.
- **When it runs.** Each line runs in a process of its own, `arc shell -c <line>`, started from the arc executable running the Protocol. Standard output and error are pipes as before, and a line that changes directory or sets a variable changes nothing in arc. No profile or rc file is read.
- **Background jobs.** A background job that only runs programs, such as `nohup cmd >log 2>&1 &` or `a | b &`, is left running once its programs have started, as `sh -c` leaves it. Any other background job (a group such as `{ sleep 1; touch x; } &`, a list such as `a && b &`, a function, a timed pipeline such as `time cmd &`, or a job with a command substitution) is waited for before the line exits, and the line's own exit status stands: brush runs such a job inside its own process, so exiting at once would drop it unrun. A step that runs one finishes its work before the next step starts.
- **Timeouts.** A step's `timeout_sec:` asks `arc shell` to stop (SIGTERM). It kills every program the line started that is still running, wherever it sits in the line (the foreground, the background, a pipeline, a subshell or a command substitution), and exits 143; if it has not exited two seconds later, arc kills it. Brush never replaces itself with the line's program, as `sh` often does for a one-program line, so killing the shell alone would leave the program running. As under `sh`, a process one of those programs started itself is not reached. A step with `output:` is held to the same limit: arc reads its standard output while the line runs. If the line exits but a program it left running still holds that output open at the limit, the step is reported as timed out too, since its output may not be whole; that program is left running.
- **Ctrl-C.** Pressing Ctrl-C during `arc run` ends the line as it ended `sh -c`: no later program of the line starts, the program running (which Ctrl-C reaches too) has two seconds to finish its own cleanup, and `arc shell` then kills any of the line's programs still running and exits 130. An `arc run` started with Ctrl-C ignored, such as one in the background of a script, keeps ignoring it, and so do the programs its lines start.
- **Trying a line.** `arc shell -c '<line>'` runs a line as `arc run` will and exits with the line's status. Standalone `arc shell -c` runs outside any manifest and is not restricted by the allowed-programs check:

```sh
arc shell -c 'printf "%s\n" hello'
```

The shell pins itself, not the programs a line calls: external binaries such as `curl`, `awk`, `jq` and `python3` still come from the machine's `PATH`. A `tool:` precondition is how a step declares those external dependencies and records the identity it ran with.

## Allowed programs

To protect local-cloud parity and keep external binary dependencies explicit without making basic file plumbing painful, `arc run` and `arc test` walk each command line's parsed AST and word expansions (including compound commands, function bodies, pipelines, command substitutions, process substitutions, parameter-expansion operands, arithmetic expressions, redirects and unquoted heredocs) before step 1 runs. `command:` remains an unsandboxed escape hatch rather than a security boundary: `arc` does not confine child processes spawned by a declared tool such as `git` or `python3`.

### Core set (allowed without declaration)

- **Brush `BashMode` builtins (44 allowed):** excludes 14 builtins that execute unparsed code strings, alias or remap command lookup, disable builtins, or run interactive callbacks (`eval`, `source`, `.`, `trap`, `alias`, `hash`, `enable`, `fc`, `complete`, `compgen`, `compopt`, `bind`, `mapfile`, `readarray`). The builtin lists live as hard-coded sorted constants in `src/shell.rs` so library-only builds (`--no-default-features`, without `brush-builtins`) compile and run the checker; a `#[cfg(feature = "cli")]` unit test pins their union against `brush_builtins::default_builtins(BuiltinSet::BashMode)` so brush upgrades cannot drift silently.
- **`arc run`:** accepts global flags `--verbose`, `--color` and `--author` before `run`. `arc shell` and any other or dynamic `arc` subcommand are refused inside manifests.
- **11 POSIX file and path utilities:** `basename`, `cat`, `cp`, `dirname`, `head`, `ln`, `mkdir`, `mv`, `rm`, `tail`, `touch`.

### Declaring external programs on steps

A step's `command:` and its `preconditions: [{ command: ... }]` entries additionally allow programs declared in that step's `preconditions: [{ tool: ... }]`:

| Precondition form | What it allows | Notes |
|---|---|---|
| `tool: { name: foo, ... }` | Bare program name `foo` | Does not allow a path such as `./foo` or `/tmp/foo`. |
| `tool: { path: p, ... }` | Path containing `/` whose lexical normalisation matches `p` | `./bin/faketool` matches `bin/faketool`. Relative declared paths are refused after `cd`, `pushd`, `popd` or a directory-changing local function in the same scope (absolute paths and `cd` inside a subshell are unaffected). |
| `tool: { env: VAR, ... }` | Command word expanding solely `"$VAR"` or `${VAR}` (quoted or unquoted) | Subject to the same directory-change rule; unquoted `$VAR` is refused after modifying `IFS`. |
| `version:` command on a `tool:` precondition | `"$ARC_TOOL"` or `${ARC_TOOL}` alongside the core set | Does not inherit other `tool:` preconditions on the step. |

### Hooks

Lifecycle hooks (`on_init`, `on_success`, `on_failure`, `on_exit`) forbid `preconditions:` by design and are restricted to the core set.

### Wrappers, functions, protected variables, and dynamic words

- **Wrappers:** `command` (except read-only `-v`/`-V`), `exec` (except bare redirection-only `exec`) and `builtin` are unwrapped so their target is checked against the allowed set (`builtin <name>` requires an allowed builtin).
- **Shell functions:** functions defined in the same line (`f() { ... }; f`) may be called after their definition in the same scope (or recursively inside their own body), and their bodies are checked against the same allowed set. Conditional, background (`&`) or subshell function definitions do not leak into the outer scope, while function removals (`unset -f` / `unset`) and redefinitions in branches, loops or other functions are propagated conservatively (and calling a function whose outer callee was later unset is refused).
- **Protected variables:** modifying or unsetting `PATH`, prompt variables (`PS0`, `PS1`, `PS2`, `PS4`, `BRUSH_PS_ALT`, which brush evaluates as prompts with command substitution enabled), or any allowed `env:`/`ARC_TOOL` variable is refused across assignments, declaration builtins (`export`/`declare`/`typeset`/`local`/`readonly` assigning a protected variable, bare `local`/`declare`/`typeset` shadowing one, or `-n` namerefs), `unset` (targeting a protected variable or a dynamic non-`-f` operand), `printf -v`, `read` (including `-a`), `getopts`, `for`, `${V:=...}`/`${V=...}` and arithmetic assignments (`let`, `((...))`, `$((...))`). Prompt-expansion parameter transforms (`${var@P}`) are also refused. When `arc run` or `arc test` runs a manifest command line, brush additionally marks `PATH`, the prompt variables and the line's declared `env:`/`ARC_TOOL` variables read-only before execution so runtime indirection such as arithmetic variable dereference (`x='PATH=5'; ((x))`) cannot overwrite them either. Reading those variables, bare `export V`, and standalone `arc shell -c` stay allowed.
- **Dynamic words and external wrappers:** dynamic or unresolvable command words (`$cmd`, `foo$bar`, `$(echo mkdir)`, `$'mkdir'`) are refused outside the allowed `env:`/`$ARC_TOOL` forms. Sub-shells (`sh`, `bash`, `zsh`, `dash`) and wrapper binaries (`env`, `nohup`, `xargs`, `timeout`) are external programs and require `tool:` preconditions if used.

### Staleness and migrating existing Protocols

Any existing `command:` step that invokes an undeclared external binary is refused immediately on upgrade until it either moves to a `sql:` or `op:` step or declares each external binary under `preconditions: [{ tool: ... }]`.

Adding a `tool:` precondition to a `command:` step that previously had no `preconditions:` turns on `arc`'s existing `tool:` staleness check (so the step skips on re-run when its command text, declared outputs and tool identity are unchanged). This is preserved deliberately without adding new manifest syntax. Pair with `- command: "false"` in `preconditions:` (or use `modified_after:`, `fresh:` or an `op:` operator) when a step with a `tool:` precondition must re-run unconditionally (for example an uncached fetch or an in-place stamper without declared `produces:`).

Multi-line `command: |` blocks and long single lines stay allowed as long as every program they call is allowed. Prefer `sql:` and `op:` steps first, and short one-liners when `command:` is needed.

## Why brush

The criteria the shell had to meet, and how each candidate met them (checked 2026-12-04):

| Criterion | brush 0.6.0 | deno_task_shell 0.33.3 | Nushell (nu-parser 0.117.0) |
|---|---|---|---|
| Embeddable in arc: Rust, no runtime of its own | Yes. `brush-parser`, `brush-core`, `brush-builtins` crates, MIT, MSRV 1.88 | Yes. One crate, MIT | Rust, but MSRV 1.97.1 is above arc's CI toolchain (1.94), and running a line needs nu-engine and nu-command, a much larger tree |
| Shipped and pinned at one version | Pinned exact in `Cargo.toml`; a test checks `Cargo.lock` agrees | Could be pinned the same way | Could be pinned, at a large size cost |
| A parser that gives arc the line's structure before it runs | Yes: `brush_parser::Parser::parse_program` returns a full bash AST | Yes: `parser::parse` returns its AST | Yes, but for Nushell's language |
| Familiar shell syntax for short one-liners | bash, a superset of the POSIX `sh` every existing Protocol was written for | A small subset: pipes, `&&`/`\|\|`, `;`, redirects, variables, subshells. No `if`, `for`, `while`, `case` or functions, so some existing lines would stop parsing | Its own language: `curl … \| jq …` is not how a Nushell pipeline is written, so every existing line would need rewriting |
| Maintained | Releases 0.3.3 (2025-07) to 0.6.0 (2026-11-26); its builtins and `-c` mode are what the brush shell itself ships | Maintained by the Deno team since 2022 for `deno task`; the latest release 2026-08 | Very active |

**Choice: brush.** It is the only candidate that runs every line arc's Protocols already hold without a rewrite, gives arc a full parse to check before a run, and builds on arc's pinned toolchain. deno_task_shell is a good fit for strictly short lines but would refuse lines in use today, and its subset is defined by what `deno task` needs rather than by a standard an author already knows. Nushell fails the toolchain criterion and would mean learning a new language for an escape hatch.

**What brush costs.** It is pre-1.0 and its API has broken at each minor release, so a brush upgrade is a deliberate change: move all three crates together, move `BRUSH_VERSION` in `src/shell.rs`, and note it in the CHANGELOG, since a new brush can read or run a line differently. It adds about 95 crates to the build under the `cli` feature (tokio, futures, nix and parts of uucore among them), all under MIT, Apache-2.0 or BSD licences except `terminfo` (WTFPL, a permissive licence that is not OSI-approved). A library build with `default-features = false` gets only `brush-parser`.

**Differences from `sh` an author may meet.** brush's own messages replace `sh`'s (`error: command not found: x`, not `sh: x: not found`), bash syntax such as `[[ … ]]` and `${x^^}` now works on every machine, a line waits for a background group or list (above), and `$!` is empty after `cmd &` in brush 0.6.0, so a line cannot read a background job's process ID. A line that relied on dash or BusyBox behaviour where bash differs (for example `echo` interpreting backslashes) now gets bash's.
