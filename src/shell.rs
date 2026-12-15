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
pub(crate) fn arc_executable() -> PathBuf {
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
///
/// A background job that only runs programs (`nohup cmd >log &`) is left running once
/// they start, as `sh -c` leaves it. Brush runs any other background job, such as the group
/// `{ sleep 1; touch x; } &`, as a task inside this process, so exiting at once would drop
/// it unrun: the line waits for it.
///
/// A step's timeout asks this process to stop with SIGTERM. Brush never replaces itself
/// with the line's program, as `sh` often does, and runs parts of a line (a command
/// substitution, a subshell, a compound pipeline stage) on threads that dropping the shell
/// does not reach. So every program brush starts is recorded as it starts, and on SIGTERM
/// each one still running is killed, and this process exits 143 at once, as a shell killed
/// by SIGTERM does. Ctrl-C (SIGINT) ends it too, exiting 130, so no later program of the
/// line starts; the programs, which the terminal sent Ctrl-C as well, have two seconds to
/// finish their own cleanup before any still running is killed.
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
    let code = runtime.block_on(async move {
        let shell = brush_core::Shell::builder_with_extensions::<Extensions>()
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
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut terminate = match signal(SignalKind::terminate()) {
                Ok(terminate) => terminate,
                Err(e) => {
                    eprintln!("arc shell: could not start: {e}");
                    return 1;
                }
            };
            // brush listens for Ctrl-C while it waits for a program, which stops SIGINT
            // ending this process, so the line would go on to its next program. A process
            // started with SIGINT ignored (in the background of a shell) keeps ignoring it.
            let mut interrupt = if started::ignores_interrupt() {
                None
            } else {
                match signal(SignalKind::interrupt()) {
                    Ok(interrupt) => Some(interrupt),
                    Err(e) => {
                        eprintln!("arc shell: could not start: {e}");
                        return 1;
                    }
                }
            };
            let interrupted = async {
                match interrupt.as_mut() {
                    Some(interrupt) => interrupt.recv().await,
                    None => std::future::pending().await,
                }
            };
            // Exit at once on either signal: dropping the runtime would wait for the
            // threads brush runs parts of a line on.
            tokio::select! {
                result = run_and_wait(&mut shell, line) => exit_status(result),
                _ = terminate.recv() => {
                    started::kill_running(std::time::Duration::ZERO);
                    std::process::exit(128 + libc::SIGTERM)
                }
                _ = interrupted => {
                    // The terminal sent Ctrl-C to the line's programs too: give them time
                    // to finish their own cleanup, as `sh` waits for its program to.
                    started::kill_running(INTERRUPT_GRACE);
                    std::process::exit(128 + libc::SIGINT)
                }
            }
        }
        #[cfg(not(unix))]
        exit_status(run_and_wait(&mut shell, line).await)
    });
    drop(runtime);
    code
}

/// How long the programs a line runs have, after Ctrl-C, to finish their own cleanup.
#[cfg(all(feature = "cli", unix))]
const INTERRUPT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The shell's extensions: brush's own, but for a launcher that records each program it
/// starts, where a timeout can stop them.
#[cfg(all(feature = "cli", unix))]
type Extensions = brush_core::extensions::ShellExtensionsImpl<
    brush_core::extensions::DefaultErrorFormatter,
    started::Launcher,
    brush_core::extensions::DefaultTaskSpawner,
>;
#[cfg(all(feature = "cli", not(unix)))]
type Extensions = brush_core::extensions::DefaultShellExtensions;

/// Elsewhere no program is recorded, and every background job is waited for.
#[cfg(all(feature = "cli", not(unix)))]
mod started {
    pub(super) fn count() -> usize {
        0
    }
}

/// The programs `arc shell` has started, so a timeout can stop them.
#[cfg(all(feature = "cli", unix))]
mod started {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use brush_core::extensions::{DefaultProcessLauncher, ProcessLauncher};
    use brush_core::processes::{ChildProcess, LaunchRequest};

    static STARTED: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());
    static IGNORES_INTERRUPT: AtomicBool = AtomicBool::new(false);

    /// brush's own launcher, recording the process ID of each program it starts.
    #[derive(Clone, Default)]
    pub(super) struct Launcher;

    impl ProcessLauncher for Launcher {
        fn spawn(&self, request: LaunchRequest) -> Result<ChildProcess, std::io::Error> {
            // Held while the program starts, so it is either started and recorded before
            // `kill_running` looks, or not started at all.
            let mut started = STARTED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let child = if IGNORES_INTERRUPT.load(Ordering::Relaxed) {
                // brush's wait for a program replaces an inherited ignore of Ctrl-C with
                // a handler, which a program does not inherit; ignore it again while the
                // program starts, so it inherits the ignore as under `sh`. The lock keeps
                // any other program from starting meanwhile.
                // SAFETY: each `sigaction` reads and writes only live locals.
                unsafe {
                    let mut ignore: libc::sigaction = std::mem::zeroed();
                    ignore.sa_sigaction = libc::SIG_IGN;
                    let mut handler: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(libc::SIGINT, &ignore, &mut handler);
                    let child = DefaultProcessLauncher.spawn(request);
                    libc::sigaction(libc::SIGINT, &handler, std::ptr::null_mut());
                    child?
                }
            } else {
                DefaultProcessLauncher.spawn(request)?
            };
            if let Some(pid) = child.pid() {
                started.push(pid);
            }
            Ok(child)
        }

        fn exec(&self, request: LaunchRequest) -> std::io::Error {
            if !IGNORES_INTERRUPT.load(Ordering::Relaxed) {
                return DefaultProcessLauncher.exec(request);
            }
            // As in `spawn`: the program replacing this process inherits the ignore, and
            // the lock keeps a `spawn` elsewhere from restoring the handler meanwhile.
            let _started = STARTED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: each `sigaction` reads and writes only live locals.
            unsafe {
                let mut ignore: libc::sigaction = std::mem::zeroed();
                ignore.sa_sigaction = libc::SIG_IGN;
                let mut handler: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGINT, &ignore, &mut handler);
                let error = DefaultProcessLauncher.exec(request);
                libc::sigaction(libc::SIGINT, &handler, std::ptr::null_mut());
                error
            }
        }
    }

    /// How many programs have been started.
    pub(super) fn count() -> usize {
        STARTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Whether this process was started with SIGINT ignored, so the programs it starts
    /// ignore it too. Read once, before any handler replaces the ignore.
    pub(super) fn ignores_interrupt() -> bool {
        // SAFETY: a null new action only reads the current one into `old`, a live local.
        let ignored = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGINT, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
        };
        IGNORES_INTERRUPT.store(ignored, Ordering::Relaxed);
        ignored
    }

    /// Kill each recorded program that is still a running child of this process, once
    /// `grace` has passed or as soon as none is left running. One that has exited is reaped
    /// instead, and an ID that is no longer this process's child (it was reaped, and may
    /// since name another process) is left alone. The record stays locked afterwards, so
    /// no program starts between this and the process's exit.
    pub(super) fn kill_running(grace: std::time::Duration) {
        let started = STARTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = std::time::Instant::now() + grace;
        let mut running: Vec<libc::pid_t> = started.clone();
        loop {
            running.retain(|&pid| {
                let mut status = 0;
                // SAFETY: `waitpid` writes only to `status`, a live local.
                unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) == 0 }
            });
            if running.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        for &pid in &running {
            // SAFETY: `kill` takes no pointers.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        std::mem::forget(started);
    }
}

/// Run `line`, then finish the jobs it left in the background. The line's own result
/// stands, whatever the jobs exit with.
///
/// A job that only runs programs (`cmd &`, `nohup cmd >log &`, `a | b &`) is left running
/// once its programs have started, as `sh -c` leaves it. Any other job (a group, a list, a
/// function, a timed pipeline such as `time cmd &`) runs inside this process, so it is
/// waited for, or it would be dropped unrun.
#[cfg(feature = "cli")]
async fn run_and_wait(
    shell: &mut brush_core::Shell<Extensions>,
    line: &str,
) -> std::result::Result<brush_core::ExecutionResult, brush_core::Error> {
    let result = shell.run_dash_c_command(line.to_string()).await;
    let jobs = std::mem::take(&mut shell.jobs_mut().jobs);
    let (mut finish, leave): (Vec<_>, Vec<_>) = jobs
        .into_iter()
        .partition(|job| !runs_programs_alone(shell, &job.command_line));
    if !leave.is_empty() {
        programs_started().await;
    }
    for job in &mut finish {
        let _ = job.wait().await;
    }
    result
}

/// Whether a background job's command line only runs programs: one untimed pipeline (or
/// one command) whose every stage is a simple command naming, in plain characters, neither a
/// function nor a builtin. Under `sh` such a job is the programs themselves.
#[cfg(feature = "cli")]
fn runs_programs_alone(shell: &brush_core::Shell<Extensions>, job: &str) -> bool {
    use brush_parser::ast::Command;
    // A substitution runs on a thread of brush's own before the program starts, where
    // `programs_started` cannot see it finish; such a job is waited for.
    if !cfg!(unix) || ["$(", "`", "<(", ">("].iter().any(|s| job.contains(s)) {
        return false;
    }
    let Ok(program) = brush_parser::Parser::new(job.as_bytes(), &parser_options()).parse_program()
    else {
        return false;
    };
    let [complete] = program.complete_commands.as_slice() else {
        return false;
    };
    let [item] = complete.0.as_slice() else {
        return false;
    };
    let pipeline = &item.0.first;
    item.0.additional.is_empty()
        && pipeline.timed.is_none()
        && !pipeline.seq.is_empty()
        && pipeline.seq.iter().all(|stage| {
            let Command::Simple(simple) = stage else {
                return false;
            };
            simple.word_or_name.as_ref().is_some_and(|name| {
                let name = name.value.as_str();
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_./+:@".contains(c))
                    && shell.funcs().get(name).is_none()
                    && shell.builtins().get(name).is_none()
            })
        })
}

/// Let each background job run until it waits on the programs it started. Brush runs a
/// job as a task on this thread, so a line that ends at once has not yet started it; a
/// job's task starts its programs and then waits, so the count of programs started stops
/// rising once every job has reached its programs.
#[cfg(feature = "cli")]
async fn programs_started() {
    let mut before = started::count();
    for _ in 0..1000 {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let now = started::count();
        if now == before {
            return;
        }
        before = now;
    }
}

/// The exit status of a finished line.
#[cfg(feature = "cli")]
fn exit_status(result: std::result::Result<brush_core::ExecutionResult, brush_core::Error>) -> i32 {
    match result {
        Ok(result) => i32::from(u8::from(result.exit_code)),
        Err(e) => {
            eprintln!("arc shell: {e}");
            // bash exits 2 on a line it cannot parse; brush reports other failures as
            // errors too, and 1 is the general failure.
            if matches!(e.kind(), brush_core::ErrorKind::ParseError(..)) {
                2
            } else {
                1
            }
        }
    }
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

    // Brush runs a backgrounded group inside its own process: the line waits for it, so
    // its work is done when the line is, and the line's own status stands.
    #[test]
    fn a_line_waits_for_its_background_groups_and_keeps_its_own_status() {
        let dir = tempfile::tempdir().unwrap();
        let out = command("{ sleep 0.2; touch a; } & true && touch b & echo done; exit 3")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert!(dir.path().join("a").exists() && dir.path().join("b").exists());
    }

    // Ctrl-C ends the line as it ends `sh -c`: the program running has time for its own
    // cleanup, and no later program of the line starts.
    #[cfg(unix)]
    #[test]
    fn an_interrupt_lets_the_program_clean_up_and_ends_the_line() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let mut child = command(
            "sh -c 'trap \"sleep 0.5; touch cleaned; exit 130\" INT; touch started; sleep 3 & wait'; touch after",
        )
        .current_dir(dir.path())
        .process_group(0)
        .spawn()
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !dir.path().join("started").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the line never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        // As a terminal sends Ctrl-C: to the whole process group.
        let interrupted = std::time::Instant::now();
        // SAFETY: `kill` takes no pointers.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(128 + libc::SIGINT));
        assert!(interrupted.elapsed() < std::time::Duration::from_secs(2));
        assert!(
            dir.path().join("cleaned").exists(),
            "the program's cleanup was cut off"
        );
        assert!(!dir.path().join("after").exists());
    }

    // A line started with Ctrl-C ignored, as in the background of a script, keeps
    // ignoring it, and so does every program it starts or `exec`s, as under `sh`.
    #[cfg(unix)]
    #[test]
    fn a_line_started_with_an_interrupt_ignored_keeps_ignoring_it() {
        use std::os::unix::process::CommandExt;
        for (name, line) in [
            ("spawned", "touch started; sleep 0.3; sleep 1 && touch done"),
            (
                "execed",
                "touch started; sleep 0.3; exec sh -c 'sleep 1; touch done'",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            // Ignore SIGINT in a small `sh` wrapper before `exec`ing brush so
            // `Command::spawn` stays on `posix_spawn` instead of `fork()`ing the
            // full unit-test process (which can hit Linux ENOMEM after DuckDB tests).
            let inner = command(line);
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg("trap '' INT; exec \"$@\"")
                .arg("sh")
                .arg(inner.get_program())
                .args(inner.get_args())
                .current_dir(dir.path())
                .process_group(0);
            for (k, v) in inner.get_envs() {
                match v {
                    Some(v) => {
                        cmd.env(k, v);
                    }
                    None => {
                        cmd.env_remove(k);
                    }
                }
            }
            let mut child = cmd.spawn().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !dir.path().join("started").exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{name}: never started"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            // During the second program, after brush has waited for the first.
            std::thread::sleep(std::time::Duration::from_millis(700));
            // SAFETY: `kill` takes no pointers.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
            let status = child.wait().unwrap();
            assert_eq!(status.code(), Some(0), "{name}");
            assert!(dir.path().join("done").exists(), "{name}");
        }
    }

    // A background job that only runs programs is left running, as `sh -c` leaves it: a
    // line that detaches a long-running program does not wait for it to end.
    #[test]
    fn a_background_program_on_its_own_outlives_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let out = command("nohup sh -c 'sleep 3; touch late' >/dev/null 2>&1 & echo done")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_millis(2500));
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert!(!dir.path().join("late").exists());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !dir.path().join("late").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the program never ran"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}
