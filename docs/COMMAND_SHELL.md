# The shell a `command:` runs on

arc runs every `command:` line (on a step, a hook or a precondition, and a `tool:` precondition's `version:`) on [brush](https://github.com/reubeno/brush), a bash-compatible shell written in Rust and built into arc at the version `Cargo.toml` pins. Before this, arc ran each line as `sh -c <line>` on the machine's own `sh`, so the same Protocol could behave differently on a Mac (where `sh` is bash in POSIX mode), on Debian (dash) and on Alpine (BusyBox ash).

A `command:` step stays the less preferred way to write a step. An `op:` operator or a `sql:` step declares what it reads and writes, and arc can reason about it; a command line is opaque to arc beyond its parse. Reach for `command:` only where no operator or SQL step does the work, and keep the line short.

## What arc does with a line

- **Before a run.** `arc run` (and `arc test`, which runs the same path) parses every command line in `arcform.yaml` with brush's parser and refuses the run, before its first step, when any line does not parse. The refusal names each line's place (`step 'fetch', command`, `hook on_exit, command`, `step 'load', tool version`) and the parser's reason, and exits 2.
- **When it runs.** Each line runs in a process of its own, `arc shell -c <line>`, started from the arc executable running the Protocol. Standard output and error are pipes as before, and a line that changes directory or sets a variable changes nothing in arc. No profile or rc file is read.
- **Background jobs.** A background job that only runs programs, such as `nohup cmd >log 2>&1 &` or `a | b &`, is left running once its programs have started, as `sh -c` leaves it. Any other background job (a group such as `{ sleep 1; touch x; } &`, a list such as `a && b &`, a function, a timed pipeline such as `time cmd &`, or a job with a command substitution) is waited for before the line exits, and the line's own exit status stands: brush runs such a job inside its own process, so exiting at once would drop it unrun. A step that runs one finishes its work before the next step starts.
- **Timeouts.** A step's `timeout:` asks `arc shell` to stop (SIGTERM). It kills every program the line started that is still running, wherever it sits in the line (the foreground, the background, a pipeline, a subshell or a command substitution), and exits 143; if it has not exited two seconds later, arc kills it. Brush never replaces itself with the line's program, as `sh` often does for a one-program line, so killing the shell alone would leave the program running. As under `sh`, a process one of those programs started itself is not reached.
- **Ctrl-C.** Pressing Ctrl-C during `arc run` ends the line as it ended `sh -c`: no later program of the line starts, the program running (which Ctrl-C reaches too) has two seconds to finish its own cleanup, and `arc shell` then kills any of the line's programs still running and exits 130. An `arc run` started with Ctrl-C ignored, such as one in the background of a script, keeps ignoring it, and so do the programs its lines start.
- **Trying a line.** `arc shell -c '<line>'` runs a line exactly as `arc run` will, and exits with the line's status.

The shell pins itself, not the programs a line calls: `curl`, `awk`, `jq` and `python3` still come from the machine's `PATH`. A `tool:` precondition is how a step says which of those it depends on and records the identity it ran with.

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

## Still to settle

The issue that asked for this also asked arc to refuse programs outside an allowed set and to hold a line to a short length. Both would refuse Protocols that run today, in this repository and others, so they wait on a ruling on which set, which limit, and whether to warn first.
