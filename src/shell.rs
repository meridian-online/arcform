//! The shell arc runs every `command:` on.
//!
//! A `command:` on a step, a hook or a precondition, and a `tool:` precondition's
//! `version:`, runs on brush, a bash-compatible shell written in Rust, built into arc at
//! the version pinned in `Cargo.toml`. arc does not ask the machine for `sh`, so a line
//! means the same on a laptop and in CI whichever shell each has. The programs the line
//! calls (`curl`, `awk`, `python3`) still come from the machine's `PATH`: the shell pins
//! itself, not them.
//!
//! Each line runs in a process of its own, `arc shell -c <line>`, started from the arc
//! executable that is running the Protocol. That keeps what a separate `sh` process gave:
//! a timeout stops the line by stopping its process, the line's standard output and error
//! are pipes arc reads as before, and a line that changes directory or sets a variable
//! changes nothing in arc.
//!
//! Before a run starts, arc parses every such line with brush's own parser and refuses a
//! line it cannot parse, naming where it sits in `arcform.yaml`, so a syntax error stops
//! the run before its first step rather than partway through.
//!
//! See `docs/COMMAND_SHELL.md` for why brush, and the other shells weighed against it.

use std::path::PathBuf;
use std::process::Command;

/// The brush release arc runs commands on, as `Cargo.toml` pins `brush-core`. Keep the two
/// in step: `the_pinned_brush_is_the_one_cargo_resolved` reads `Cargo.lock` to check.
pub(crate) const BRUSH_VERSION: &str = "0.6.0";

/// The subcommand of `arc` that runs one line on the shell.
pub(crate) const SUBCOMMAND: &str = "shell";

/// How brush reads a line: bash syntax, not POSIX `sh` mode, which is what `arc shell`
/// runs it with (brush's defaults for a shell built without `--posix` or `--sh`).
fn parser_options() -> brush_parser::ParserOptions {
    brush_parser::ParserOptions {
        enable_extended_globbing: true,
        posix_mode: false,
        sh_mode: false,
        tilde_expansion_at_word_start: true,
        tilde_expansion_after_colon: false,
        ..Default::default()
    }
}

/// Parse `line` as the shell will before running it. The error is brush's own message.
pub(crate) fn parse(line: &str) -> std::result::Result<(), String> {
    let mut parser = brush_parser::Parser::new(line.as_bytes(), &parser_options());
    parser
        .parse_program()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The arc executable to start `arc shell` from: the one running now. Under `cargo test`
/// the running executable is a test harness, so a unit test reaches the `arc` binary
/// Cargo builds beside it.
fn arc_executable() -> PathBuf {
    let running = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("arc"));
    if cfg!(test) {
        // target/<profile>/deps/arcform-<hash> -> target/<profile>/arc
        if let Some(profile) = running.parent().and_then(|deps| deps.parent()) {
            return profile.join(format!("arc{}", std::env::consts::EXE_SUFFIX));
        }
    }
    running
}

/// A process that runs `line` on arc's shell, for the caller to give its environment,
/// directory and pipes, as it would have given `sh -c <line>`.
pub(crate) fn command(line: &str) -> Command {
    let mut command = Command::new(arc_executable());
    command.arg(SUBCOMMAND).arg("-c").arg(line);
    command
}

/// Run `line` on brush in this process and return its exit status: the body of
/// `arc shell -c <line>`. No profile or rc file is read, so the machine's shell
/// configuration does not reach the line.
#[cfg(feature = "cli")]
pub(crate) fn run(line: &str) -> i32 {
    use brush_builtins::{BuiltinSet, ShellBuilderExt};

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("arc shell: could not start: {e}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let shell = brush_core::Shell::builder()
            .default_builtins(BuiltinSet::BashMode)
            .profile(brush_core::ProfileLoadBehavior::Skip)
            .rc(brush_core::RcLoadBehavior::Skip)
            .shell_name("arc shell".to_string())
            .shell_product_display_str(format!("brush {BRUSH_VERSION}, built into arc"))
            .build()
            .await;
        let mut shell = match shell {
            Ok(shell) => shell,
            Err(e) => {
                eprintln!("arc shell: could not start: {e}");
                return 1;
            }
        };
        match shell.run_dash_c_command(line.to_string()).await {
            Ok(result) => i32::from(u8::from(result.exit_code)),
            Err(e) => {
                eprintln!("arc shell: {e}");
                // bash exits 2 on a line it cannot parse; brush reports other failures
                // as errors too, and 1 is the general failure.
                if matches!(e.kind(), brush_core::ErrorKind::ParseError(..)) {
                    2
                } else {
                    1
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_brush_reads_parses_and_one_it_cannot_is_refused_with_its_reason() {
        for line in [
            "echo hi | tr a-z A-Z",
            "mkdir -p data\nprintf 'a,b\\n' > data/x.csv",
            "[[ -n \"$X\" ]] && echo set",
            "for f in *.csv; do wc -l \"$f\"; done",
            "awk -F, 'NR > 1 { print $1 }' port=\"$ARC_PARAM_PORT\" \\\n  data/t.csv > out.csv",
        ] {
            assert_eq!(parse(line), Ok(()), "{line}");
        }
        for line in [
            "echo 'unterminated",
            "if true; then echo x",
            "echo $(",
            "| wc -l",
        ] {
            let refusal = parse(line).expect_err(line);
            assert!(!refusal.is_empty(), "{line}");
        }
    }

    #[test]
    fn the_pinned_brush_is_the_one_cargo_resolved() {
        let lock = include_str!("../Cargo.lock");
        let entry = format!("name = \"brush-core\"\nversion = \"{BRUSH_VERSION}\"");
        assert!(lock.contains(&entry), "Cargo.lock has no {entry}");
        let manifest = include_str!("../Cargo.toml");
        assert!(
            manifest.contains(&format!("brush-core = {{ version = \"={BRUSH_VERSION}\"")),
            "Cargo.toml does not pin brush-core to ={BRUSH_VERSION}"
        );
    }

    #[test]
    fn a_line_runs_on_arcs_shell_with_its_exit_status_and_pipes() {
        let out = command("echo out; echo err >&2; exit 3").output().unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
        // Bash syntax a POSIX sh does not have runs the same on every machine.
        let out = command("x=abc; [[ $x == a* ]] && echo ${x^^}")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ABC\n");
        let out = command("no-such-program-anywhere").output().unwrap();
        assert_eq!(out.status.code(), Some(127));
        let out = command("echo 'unterminated").output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
}
