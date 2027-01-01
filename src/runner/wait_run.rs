//! Running a `wait:` step: asking whether a file, an address or a query is ready until it
//! is, or until the wait's own limit or the Protocol's comes.

use super::step_run::{Progress, StepRun};
use super::*;
use crate::block::{JsonMatch, WaitFor};
use crate::manifest::{Step, duckdb_error_is};

/// The seconds between one look and the next when `every_sec` is unset.
const EVERY: Duration = Duration::from_secs(30);

/// The least time between one look and the next, so a tiny `every_sec` doesn't spin.
const SOONEST: Duration = Duration::from_millis(10);

/// The longest one request to an address may take, so an answer that never comes leaves
/// time to ask again.
const ONE_REQUEST: Duration = Duration::from_secs(60);

/// What a look may take when less than this is left before the wait's limit, so the last
/// look can be made. The Protocol's own limit still cuts it short.
const LAST_LOOK: Duration = Duration::from_secs(5);

/// The most of a JSON value a message quotes, in characters.
const SHOWN_CHARS: usize = 200;

/// What one look found.
enum Look {
    Ready,
    /// Not yet: what was seen, in words that follow `;` in a message, and how long an
    /// address asked to be left alone.
    NotYet {
        seen: String,
        retry_after: Option<Duration>,
    },
}

fn not_yet(seen: impl Into<String>) -> Look {
    Look::NotYet {
        seen: seen.into(),
        retry_after: None,
    }
}

/// How a wait ended: how many times it looked, and whether what it waited for came.
pub(super) struct Waited {
    pub(super) asked: u32,
    pub(super) result: Result<()>,
}

/// `sec` seconds, or as long as can be held when that is longer.
fn seconds(sec: f64) -> Duration {
    Duration::try_from_secs_f64(sec).unwrap_or(Duration::MAX)
}

/// `1 second`, `0.3 seconds`.
fn in_words(sec: f64) -> String {
    if sec == 1.0 {
        "1 second".to_string()
    } else {
        format!("{sec} seconds")
    }
}

/// Wait for what `step` waits for, its `{{column}}`s filled in when it is in a list.
/// `notes` takes what the run log notes about the step.
pub(super) fn run_wait(
    run: &mut StepRun,
    step: &Step,
    progress: &Progress,
    notes: &mut Vec<String>,
) -> Waited {
    let mut asked = 0;
    let result = wait_for(run, step, progress, notes, &mut asked);
    Waited {
        asked,
        result: result.map_err(|e| run.scrubber.scrub_error(e)),
    }
}

fn wait_for(
    run: &mut StepRun,
    step: &Step,
    progress: &Progress,
    notes: &mut Vec<String>,
    asked: &mut u32,
) -> Result<()> {
    let wait = step.wait.as_ref().expect("the caller runs a wait");
    let what = &wait.r#for;
    let failed = |why: String| {
        Err(Error::BlockFailed {
            step: step.name.clone(),
            reason: format!("step '{}': {why}", step.name),
        })
    };
    let protocol_limit = run.manifest.timeout_sec.unwrap_or_default();

    if let Some(sec) = what.sec {
        refuse_past_the_deadline(run, step)?;
        let pause = seconds(sec);
        if run
            .pipeline_timeout
            .is_some_and(|limit| outlasts(run.pipeline_start.elapsed(), pause, limit))
        {
            return failed(format!(
                "a pause of {} goes past the Protocol's own limit, timeout_sec: {protocol_limit}",
                in_words(sec)
            ));
        }
        *asked = 1;
        announce(run, step, &in_words(sec));
        std::thread::sleep(pause);
        return Ok(());
    }

    let at_most = wait.at_most_sec.unwrap_or_default();
    let limit = seconds(at_most);
    let every = wait.every_sec.map_or(EVERY, seconds).max(SOONEST);
    let goal = goal(what, run.scrubber);
    let started = Instant::now();
    loop {
        refuse_past_the_deadline(run, step)?;
        let mut look_limit = limit.saturating_sub(started.elapsed()).max(LAST_LOOK);
        if let Some(pipeline) = run.pipeline_timeout {
            look_limit = look_limit.min(pipeline.saturating_sub(run.pipeline_start.elapsed()));
        }
        *asked += 1;
        let (seen, retry_after) = match look(run, step, what, look_limit, progress, notes)? {
            Look::Ready => return Ok(()),
            Look::NotYet { seen, retry_after } => (seen, retry_after),
        };
        refuse_past_the_deadline(run, step)?;

        let waited = started.elapsed();
        if waited >= limit {
            return failed(format!("waited {} for {goal}; {seen}", in_words(at_most)));
        }
        let left = limit - waited;
        let mut pause = every;
        if let Some(asks) = retry_after.filter(|asks| *asks > every) {
            if asks > left {
                return failed(format!(
                    "gave up waiting for {goal}; {seen}, and it asked not to be asked again for \
                     {}, past the {} the wait may take",
                    in_words(asks.as_secs_f64()),
                    in_words(at_most)
                ));
            }
            pause = asks;
        }
        // The last look is at the limit, not after it.
        let pause = pause.min(left);
        if run
            .pipeline_timeout
            .is_some_and(|limit| outlasts(run.pipeline_start.elapsed(), pause, limit))
        {
            return failed(format!(
                "the Protocol's own limit, timeout_sec: {protocol_limit}, comes before the next \
                 look for {goal}; {seen}"
            ));
        }
        if *asked == 1 {
            let detail = format!("{goal}, up to {}", in_words(at_most));
            announce(run, step, &detail);
        }
        std::thread::sleep(pause);
    }
}

/// Stop with the run's own timeout once its `timeout_sec` has passed.
fn refuse_past_the_deadline(run: &StepRun, step: &Step) -> Result<()> {
    let elapsed = run.pipeline_start.elapsed();
    match run.pipeline_timeout {
        Some(limit) if elapsed >= limit => Err(Error::PipelineTimeout {
            step: step.name.clone(),
            elapsed_sec: elapsed.as_secs_f64(),
        }),
        _ => Ok(()),
    }
}

/// Say on stderr that the run is waiting, once, so a run that stands still says why.
fn announce(run: &StepRun, step: &Step, what_for: &str) {
    let style = terminal::Style::stderr();
    let detail = style.dimmed(format!("(for {})", run.scrubber.scrub(what_for)));
    eprintln!(
        "{}",
        terminal::format_verb_line(
            style,
            VerbTone::Warn,
            "Waiting",
            &step.name,
            Some(&detail),
            None,
        )
    );
}

/// What the wait is for, in words that follow "waited 1 second for".
fn goal(what: &WaitFor, scrubber: &crate::secrets::SecretScrubber) -> String {
    if let Some(file) = &what.file {
        format!("the file {file}")
    } else if let Some(url) = &what.url {
        match &what.json {
            Some(json) => format!(
                "{url} to have {} = {}",
                json.path,
                shown_yaml(&json.equals, scrubber)
            ),
            None => format!("{url} to answer 200"),
        }
    } else {
        "its query to answer yes".to_string()
    }
}

fn look(
    run: &mut StepRun,
    step: &Step,
    what: &WaitFor,
    limit: Duration,
    progress: &Progress,
    notes: &mut Vec<String>,
) -> Result<Look> {
    if let Some(file) = &what.file {
        look_for_file(run, step, file)
    } else if let Some(url) = &what.url {
        look_at_address(run, step, url, what, limit)
    } else {
        look_by_query(run, step, limit, progress, notes)
    }
}

fn look_for_file(run: &StepRun, step: &Step, file: &str) -> Result<Look> {
    let norm = crate::manifest::normalize_declared_path(file);
    // A given input is a link arc made itself, out of the folder on purpose, and a file in
    // a given folder may not be there yet.
    let given = matches!(
        crate::subflow::staged_place(run.dir, &run.manifest.inputs, &norm),
        Ok(Some(_))
    );
    let unreadable = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound {
            not_yet("at the last look it was not there")
        } else {
            not_yet(format!("at the last look it could not be read: {e}"))
        }
    };
    if !given {
        match super::block_run::escapes_root_via_symlink(run.dir, file, false) {
            Ok(false) => {}
            Ok(true) => {
                return Err(Error::BlockFailed {
                    step: step.name.clone(),
                    reason: format!(
                        "step '{}': {file} is a link that leads outside the Protocol's folder",
                        step.name
                    ),
                });
            }
            Err(e) => return Ok(unreadable(e)),
        }
    }
    Ok(match std::fs::metadata(run.dir.join(&norm)) {
        Ok(found) if found.is_file() => Look::Ready,
        Ok(_) => not_yet("at the last look a folder was there"),
        Err(e) => unreadable(e),
    })
}

fn look_at_address(
    run: &StepRun,
    step: &Step,
    url: &str,
    what: &WaitFor,
    limit: Duration,
) -> Result<Look> {
    let answer = crate::operator::ask_address(
        &step.name,
        url,
        &what.headers_env,
        |var| run.secret_resolver.resolve_value(var),
        limit.min(ONE_REQUEST),
        what.json.is_some(),
    )?;
    let answer = match answer {
        Ok(answer) => answer,
        Err(why) => return Ok(not_yet(format!("the last request failed: {why}"))),
    };
    let seen = match (&what.json, answer.status) {
        (None, 200) => return Ok(Look::Ready),
        (Some(json), 200) => match read_json(json, &answer.body, run.scrubber) {
            Ok(()) => return Ok(Look::Ready),
            Err(found) => format!("the last answer was 200 {found}"),
        },
        (_, status) => format!("the last answer was {status}"),
    };
    Ok(Look::NotYet {
        seen,
        retry_after: answer.retry_after,
    })
}

/// Whether the JSON answer `body` holds `json`'s value at its path, or what it holds.
fn read_json(
    json: &JsonMatch,
    body: &[u8],
    scrubber: &crate::secrets::SecretScrubber,
) -> std::result::Result<(), String> {
    let Ok(answer) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Err("but not JSON".to_string());
    };
    let found = json.path.split('.').try_fold(&answer, |at, key| match at {
        serde_json::Value::Object(fields) => fields.get(key),
        serde_json::Value::Array(places) => places.get(key.parse::<usize>().ok()?),
        _ => None,
    });
    match found {
        None => Err(format!("with no {}", json.path)),
        Some(found) if same_value(found, &json.equals) => Ok(()),
        Some(found) => Err(format!("with {} = {}", json.path, shown(found, scrubber))),
    }
}

/// Whether an answer's value is the one waited for. Numbers are the same when they are
/// equal, and text that spells a number or a true or false is the same as one, since an
/// item's value may have come from a file that holds only text.
fn same_value(found: &serde_json::Value, wanted: &serde_yaml::Value) -> bool {
    use serde_json::Value;
    let Ok(wanted) = serde_json::to_value(wanted) else {
        return false;
    };
    if *found == wanted {
        return true;
    }
    let plain = |value: &Value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(said) => Some(said.to_string()),
        _ => None,
    };
    match (found, &wanted) {
        // Whole numbers were compared exactly above; a float can't tell large ones apart.
        (Value::Number(a), Value::Number(b)) => {
            (a.is_f64() || b.is_f64()) && a.as_f64() == b.as_f64()
        }
        _ => plain(found).is_some_and(|a| plain(&wanted).is_some_and(|b| a == b)),
    }
}

/// A JSON value as a message quotes it: text without its quotes, and cut when it is long.
/// Secrets are taken out first, since one that is cut in two is no longer found.
fn shown(value: &serde_json::Value, scrubber: &crate::secrets::SecretScrubber) -> String {
    let text = match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let text = scrubber.scrub(&text);
    if text.chars().count() <= SHOWN_CHARS {
        return text;
    }
    let cut: String = text.chars().take(SHOWN_CHARS).collect();
    format!("{cut}...")
}

fn shown_yaml(value: &serde_yaml::Value, scrubber: &crate::secrets::SecretScrubber) -> String {
    serde_json::to_value(value)
        .map_or_else(|_| "the value given".to_string(), |v| shown(&v, scrubber))
}

fn look_by_query(
    run: &mut StepRun,
    step: &Step,
    limit: Duration,
    progress: &Progress,
    notes: &mut Vec<String>,
) -> Result<Look> {
    // Each look notes the same things, so only the last one's are kept.
    notes.clear();
    match super::block_run::ask_yes_or_no(run, step, Some(limit), progress, notes) {
        Ok(true) => Ok(Look::Ready),
        Ok(false) => Ok(not_yet("the last answer was no")),
        Err(Error::StepTimeout { .. }) => Ok(not_yet(
            "the last time it was asked, no answer came in time",
        )),
        // A file that isn't there, a lock another program holds or a database that can't be
        // reached may all pass. Any other error is in the query, and asking again won't
        // mend it.
        Err(Error::StepFailed { stderr, .. })
            if ["IO", "HTTP", "Network", "Connection"]
                .iter()
                .any(|kind| duckdb_error_is(&stderr, kind)) =>
        {
            let said = stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default()
                .to_string();
            Ok(not_yet(format!(
                "the last time it was asked, it failed: {said}"
            )))
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(path: &str, equals: &str, body: &str) -> std::result::Result<(), String> {
        let json = JsonMatch {
            path: path.to_string(),
            equals: serde_yaml::from_str(equals).unwrap(),
        };
        read_json(&json, body.as_bytes(), &Default::default())
    }

    #[test]
    fn a_json_answer_is_read_at_its_path() {
        let body = r#"{"job":{"status":"done","parts":[{"n":1},{"n":2.0}],"ok":true}}"#;
        // Two whole numbers too close for a float to tell apart are still two numbers.
        let id = r#"{"id":1234567890123456788}"#;
        assert_eq!(found("id", "1234567890123456788", id), Ok(()));
        assert_eq!(
            found("id", "1234567890123456789", id),
            Err("with id = 1234567890123456788".to_string())
        );
        for (path, equals) in [
            ("job.status", "done"),
            ("job.parts.1.n", "2"),
            ("job.parts.0.n", "'1'"),
            ("job.ok", "true"),
            ("job.ok", "'true'"),
        ] {
            assert_eq!(found(path, equals, body), Ok(()), "{path} = {equals}");
        }
        for (path, equals, said) in [
            ("job.status", "failed", "with job.status = done"),
            ("job.state", "done", "with no job.state"),
            ("job.parts.9.n", "1", "with no job.parts.9.n"),
            ("job.status.x", "done", "with no job.status.x"),
            ("job.parts.0", "1", r#"with job.parts.0 = {"n":1}"#),
        ] {
            assert_eq!(found(path, equals, body), Err(said.to_string()));
        }
        assert_eq!(found("a", "1", "<html>"), Err("but not JSON".to_string()));
        assert_eq!(
            found("a", "1", r#"{"a":null}"#),
            Err("with a = null".to_string())
        );
    }

    #[test]
    fn a_long_value_is_cut_in_a_message() {
        let long = "é".repeat(SHOWN_CHARS + 1);
        let said = shown(&serde_json::Value::String(long), &Default::default());
        assert_eq!(said, format!("{}...", "é".repeat(SHOWN_CHARS)));
    }

    #[test]
    fn seconds_are_written_as_given() {
        assert_eq!(in_words(1.0), "1 second");
        assert_eq!(in_words(0.3), "0.3 seconds");
        assert_eq!(in_words(900.0), "900 seconds");
        assert_eq!(seconds(f64::MAX), Duration::MAX);
    }
}
