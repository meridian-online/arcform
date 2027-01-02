//! Subprocess substrate — the shared spawn/wait/error-map for operators that wrap
//! an external process: a `uv run` Python script (splink)
//! or a CLI (datapackage_describe → finetype). One place for the retry taxonomy so
//! each op doesn't hand-roll a Command block with divergent error handling.
//! (Wired by those operators in later increments — allow(dead_code) until then.)

use std::ffi::OsStr;
use std::time::Duration;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::OpContext;

/// How a subprocess operator handles its child's output.
pub(super) enum OutputMode {
    /// Stream child stdout/stderr live (e.g. `splink`'s refusals), keeping
    /// the end of stderr for a failure's error. Honours the timeout via
    /// `wait_with_timeout`.
    Inherit,
    /// Capture stdout+stderr into `StepOutput` — for ops that parse stdout
    /// (`datapackage_describe`) or surface child stderr. Both pipes are read while the
    /// child runs (no fill-up deadlock). Honours the timeout via `wait_with_timeout`;
    /// output still held open then, by a process the child left running, is a timeout too.
    Capture,
}

/// Spawn `program args…` in `ctx.dir` with `ctx.env`, mapping failures to the engine's
/// retry taxonomy: a **spawn** failure (missing binary — deterministic) is a
/// NON-retryable [`Error::StepExecution`] so a bad binary never burns 3 attempts of a
/// 4 h job; a **non-zero exit** is a retryable [`Error::StepFailed`]; a **deadline** is
/// [`Error::StepTimeout`] (retryable). `name` labels them, and the runner puts
/// the step's own name on a failure and a timeout.
pub(super) fn run_process(
    program: &str,
    args: &[String],
    ctx: &OpContext,
    mode: OutputMode,
    name: &str,
) -> Result<StepOutput> {
    run_process_within(program, args, ctx, ctx.timeout, mode, name)
}

/// [`run_process`] with a timeout of its own, for an operator that starts more than one
/// program within the step's.
pub(super) fn run_process_within(
    program: &str,
    args: &[String],
    ctx: &OpContext,
    timeout: Option<Duration>,
    mode: OutputMode,
    name: &str,
) -> Result<StepOutput> {
    run_process_with::<&str, &str>(program, args, ctx, &[], timeout, mode, name)
}

/// [`run_process`] with operator-supplied environment variables applied on top of
/// `ctx.env` (and any inherited environment).
pub(super) fn run_process_with_env<K, V>(
    program: &str,
    args: &[String],
    ctx: &OpContext,
    extra_env: &[(K, V)],
    mode: OutputMode,
    name: &str,
) -> Result<StepOutput>
where
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    run_process_with(program, args, ctx, extra_env, ctx.timeout, mode, name)
}

/// Outcome of [`run_process_capture_preserving`], retaining whatever stdout/stderr the
/// child already wrote before a non-zero exit or timeout so callers (such as
/// `database_write@1` for Snowflake) can inspect progress milestones before deciding
/// whether a write was undone or left ambiguous.
pub(super) enum CapturedProcessError {
    Spawn(std::io::Error),
    Failed {
        stdout: String,
        stderr: String,
    },
    TimedOut {
        stdout: String,
    },
    /// The child exited with status 0, but an output pipe stayed open past the step
    /// deadline so the final report could not be read. Carries any raw stdout bytes
    /// already captured so callers can still record committed DDL milestones before
    /// treating the write as unconfirmed rather than a clean retryable timeout.
    ExitedWithOpenPipe {
        stdout: String,
    },
}

/// Like [`run_process_within`] in [`OutputMode::Capture`], but sets `PYTHONUNBUFFERED=1`
/// (unless overridden), terminates the full descendant tree on timeout via
/// [`crate::engine::wait_with_timeout_on_all`], and returns any captured stdout/stderr on
/// failure or timeout.
pub(super) fn run_process_capture_preserving(
    program: &str,
    args: &[String],
    ctx: &OpContext,
    timeout: Option<Duration>,
    name: &str,
) -> std::result::Result<StepOutput, CapturedProcessError> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(program);
    crate::secrets::strip_secret_vars(&mut cmd, ctx.strip_env);
    cmd.args(args).current_dir(ctx.dir).envs(ctx.env);
    if !ctx.env.contains_key("PYTHONUNBUFFERED") && std::env::var_os("PYTHONUNBUFFERED").is_none() {
        cmd.env("PYTHONUNBUFFERED", "1");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(CapturedProcessError::Spawn)?;
    let started = std::time::Instant::now();
    let stdout = crate::engine::CapturedPipe::start(child.stdout.take());
    let stderr = crate::engine::CapturedPipe::start(child.stderr.take());
    let status = match crate::engine::wait_with_timeout_on_all(&mut child, timeout, name) {
        Ok(status) => status,
        Err(Error::StepTimeout { .. }) => {
            let out_bytes = stdout.finish_failed();
            let _ = stderr.finish_failed();
            return Err(CapturedProcessError::TimedOut {
                stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
            });
        }
        Err(other) => {
            let out_bytes = stdout.finish_failed();
            let err_bytes = stderr.finish_failed();
            let err_text = String::from_utf8_lossy(&err_bytes);
            let combined = if err_text.trim().is_empty() {
                other.to_string()
            } else {
                err_text.into_owned()
            };
            return Err(CapturedProcessError::Failed {
                stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
                stderr: ctx.scrubber.scrub(&combined),
            });
        }
    };
    if !status.success() {
        let out_bytes = stdout.finish_failed();
        let err_bytes = stderr.finish_failed();
        return Err(CapturedProcessError::Failed {
            stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
            stderr: ctx.scrubber.scrub(&String::from_utf8_lossy(&err_bytes)),
        });
    }
    let left_out = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
    let out_bytes = match stdout.finish_or_partial(left_out) {
        Ok(bytes) => bytes,
        Err(partial) => {
            let _ = stderr.finish_failed();
            return Err(CapturedProcessError::ExitedWithOpenPipe {
                stdout: String::from_utf8_lossy(&partial).into_owned(),
            });
        }
    };
    let left_err = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
    let Some(err_bytes) = stderr.finish(left_err) else {
        return Err(CapturedProcessError::ExitedWithOpenPipe {
            stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
        });
    };
    Ok(StepOutput {
        stderr: ctx.scrubber.scrub(&String::from_utf8_lossy(&err_bytes)),
        stdout: Some(String::from_utf8_lossy(&out_bytes).to_string()),
        report: None,
        child_run: None,
    })
}

fn run_process_with<K, V>(
    program: &str,
    args: &[String],
    ctx: &OpContext,
    extra_env: &[(K, V)],
    timeout: Option<Duration>,
    mode: OutputMode,
    name: &str,
) -> Result<StepOutput>
where
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(program);
    crate::secrets::strip_secret_vars(&mut cmd, ctx.strip_env);
    cmd.args(args).current_dir(ctx.dir).envs(ctx.env);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    match mode {
        OutputMode::Inherit => {
            // Stderr streams to the terminal through arc, which scrubs any sensitive values
            // and keeps its last lines for the error of a process that fails, as a `command:`
            // step's are. Whenever the run carries sensitive secrets, stdout also streams
            // through a line-buffered scrubbing pipe.
            let active_scrubber = (!ctx.scrubber.is_empty()).then_some(ctx.scrubber);
            let pipe_scrubbed_stdout = active_scrubber.is_some();
            if pipe_scrubbed_stdout
                && !ctx.env.contains_key("PYTHONUNBUFFERED")
                && std::env::var_os("PYTHONUNBUFFERED").is_none()
            {
                cmd.env("PYTHONUNBUFFERED", "1");
            }
            cmd.stdout(if pipe_scrubbed_stdout {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stderr(Stdio::piped());
            let mut child = cmd.spawn().map_err(|e| Error::StepExecution {
                step: name.to_string(),
                source: e,
            })?;
            let scrubbed_stdout = active_scrubber
                .map(|s| crate::secrets::ScrubbedStdout::start(&mut child, s.clone()));
            let stderr = crate::engine::StderrTail::start_scrubbed(&mut child, active_scrubber);
            // uvr runs R as a child and does not pass a signal on to it.
            let wait = if program == "uvr" {
                crate::engine::wait_with_timeout_on_all
            } else {
                crate::engine::wait_with_timeout
            };
            let status = wait(&mut child, timeout, name)?;
            if !status.success() {
                if let Some(out) = scrubbed_stdout {
                    out.wait(crate::engine::STDERR_GRACE);
                }
                return Err(Error::StepFailed {
                    step: String::new(), // runner rewrites with the step name
                    code: status.code().unwrap_or(1),
                    stderr: stderr.finish(),
                });
            }
            if let Some(out) = scrubbed_stdout {
                out.wait(crate::engine::STDERR_SETTLE);
            }
            stderr.settle();
            Ok(StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: None,
            })
        }
        OutputMode::Capture => {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().map_err(|e| Error::StepExecution {
                step: name.to_string(),
                source: e,
            })?;
            let started = std::time::Instant::now();
            let stdout = crate::engine::CapturedPipe::start(child.stdout.take());
            let stderr = crate::engine::CapturedPipe::start(child.stderr.take());
            let status = crate::engine::wait_with_timeout(&mut child, timeout, name)?;
            if !status.success() {
                let stderr = stderr.finish_failed();
                return Err(Error::StepFailed {
                    step: String::new(),
                    code: status.code().unwrap_or(1),
                    stderr: ctx.scrubber.scrub(&String::from_utf8_lossy(&stderr)),
                });
            }
            let whole = |pipe: crate::engine::CapturedPipe| {
                let left = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
                pipe.finish(left).ok_or_else(|| Error::StepTimeout {
                    step: name.to_string(),
                })
            };
            let stdout = whole(stdout)?;
            let stderr = whole(stderr)?;
            Ok(StepOutput {
                stderr: ctx.scrubber.scrub(&String::from_utf8_lossy(&stderr)),
                stdout: Some(String::from_utf8_lossy(&stdout).to_string()),
                report: None,
                child_run: None,
            })
        }
    }
}
