//! The text of a failure in the run log, and the copy of the run log published beside a
//! snapshot.

#[cfg(feature = "http-fetch")]
use std::path::Path;
#[cfg(feature = "http-fetch")]
use std::time::Duration;

use super::strip_ansi;
#[cfg(feature = "http-fetch")]
use crate::contract;
use crate::error::Error;
#[cfg(feature = "http-fetch")]
use crate::error::Result;
#[cfg(feature = "http-fetch")]
use crate::terminal;

/// Format a failing step or run error for the run contract: ANSI escapes stripped,
/// known secret values scrubbed, and trailing whitespace trimmed.
pub(super) fn step_error_text(err: &Error, scrubber: &crate::secrets::SecretScrubber) -> String {
    let raw = match err {
        Error::StepFailed { step, code, stderr } if stderr.trim().is_empty() => {
            format!("step '{step}' failed (exit code {code})")
        }
        _ => err.to_string(),
    };
    strip_ansi(&scrubber.scrub(&raw)).trim_end().to_string()
}

/// Upload `record`, the run log as [`published_run_log`] gives it, to each key in
/// `uploads`, only where no object is there yet, or where the object already holds
/// these bytes (two publish steps in one run queue the same key). Every upload is
/// tried; the first failure is returned, and any other printed.
#[cfg(feature = "http-fetch")]
pub(super) fn upload_run_logs(
    record: &std::result::Result<Vec<u8>, String>,
    uploads: Vec<crate::lake::RunLogUpload>,
) -> Result<()> {
    use crate::lake::store::{PutCondition, StoreError};

    let mut first = None;
    for upload in uploads {
        let result = record.clone().and_then(|bytes| {
            match upload
                .store
                .put(&upload.key, &bytes, PutCondition::IfAbsent, None)
            {
                Ok(_) => Ok(()),
                Err(StoreError::PreconditionFailed) => match upload.store.get(&upload.key) {
                    Ok(Some((there, _))) if there == bytes => Ok(()),
                    Ok(_) => Err("a different record is already there".to_string()),
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e.to_string()),
            }
        });
        if let Err(reason) = result {
            let e = Error::RunLogUpload {
                key: upload.key,
                snapshot_id: upload.snapshot_id,
                reason,
            };
            if first.is_some() {
                terminal::eprintln_error(&e);
            } else {
                first = Some(e);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

/// `<runs_dir>/<run_id>.json` as it is published: read, then given by [`public_record`].
#[cfg(feature = "http-fetch")]
pub(super) fn published_run_log(
    dir: &Path,
    runs_dir: &Path,
    run_id: &str,
    secrets: &[String],
    check_samples: bool,
) -> std::result::Result<Vec<u8>, String> {
    let path = runs_dir.join(format!("{run_id}.json"));
    std::fs::read(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))
        .and_then(|bytes| public_record(&bytes, dir, secrets, check_samples))
}

/// How often a published run log is tried before it is left as it is.
#[cfg(feature = "http-fetch")]
const CORRECTION_ATTEMPTS: u32 = 3;

/// `record`, the run log in memory, as it is published: the bytes [`published_run_log`] would
/// give once it is on disk.
#[cfg(feature = "http-fetch")]
pub(super) fn published_contract(
    record: &contract::Contract,
    dir: &Path,
    scrubber: &crate::secrets::SecretScrubber,
    check_samples: bool,
) -> std::result::Result<Vec<u8>, String> {
    contract::contract_json_scrubbed(record, scrubber)
        .map_err(|e| e.to_string())
        .and_then(|json| public_record(json.as_bytes(), dir, scrubber.values(), check_samples))
}

/// After an upload failed: put `now`, the run log as it now stands, wherever `before`, this
/// run's earlier copy, landed, so no destination records another outcome than the run's. A
/// destination holding nothing, or a record that is not this run's, is left alone. Every
/// destination is tried, the one whose upload failed too, since its copy may have landed
/// with only the reply lost. A run that had failed before its uploads has nothing to
/// correct, so its destinations are only read, once each. Returns the address of the first
/// destination holding `now`, and an error for each that could not be corrected.
#[cfg(feature = "http-fetch")]
pub(super) fn correct_published_run_logs(
    uploads: &[crate::lake::RunLogUpload],
    before: &[u8],
    now: &std::result::Result<Vec<u8>, String>,
) -> (Option<String>, Vec<Error>) {
    if now.as_deref() == Ok(before) {
        let holds = |upload: &&crate::lake::RunLogUpload| {
            let there = upload.store.get(&upload.key).ok().flatten();
            there.is_some_and(|(bytes, _)| bytes == before)
        };
        let found = uploads.iter().find(holds);
        return (found.map(|upload| upload.url.clone()), Vec::new());
    }
    let mut address = None;
    let mut uncorrected = Vec::new();
    for upload in uploads {
        let corrected = match now {
            Ok(now) => correct_published_run_log(upload, before, now),
            Err(reason) => Err(reason.clone()),
        };
        match corrected {
            Ok(true) => {
                address.get_or_insert_with(|| upload.url.clone());
            }
            Ok(false) => {}
            Err(reason) => uncorrected.push(Error::RunLogUpload {
                key: upload.key.clone(),
                snapshot_id: upload.snapshot_id,
                reason: format!(
                    "a copy written before the run failed may still be there, and could not be \
                     replaced: {reason}"
                ),
            }),
        }
    }
    (address, uncorrected)
}

/// Replace `before` with `now` at `upload`'s key, and say whether the key holds `now`. Each
/// attempt reads the object again, so the write is conditional on the bytes it just saw.
#[cfg(feature = "http-fetch")]
pub(super) fn correct_published_run_log(
    upload: &crate::lake::RunLogUpload,
    before: &[u8],
    now: &[u8],
) -> std::result::Result<bool, String> {
    use crate::lake::store::PutCondition;

    let mut attempt = 1;
    loop {
        let written = match upload.store.get(&upload.key) {
            Ok(Some((there, _))) if there == now => return Ok(true),
            Ok(Some((there, etag))) if there == before => upload
                .store
                .put(&upload.key, now, PutCondition::IfMatch(etag), None)
                .map(|_| ()),
            Ok(_) => return Ok(false),
            Err(e) => Err(e),
        };
        match written {
            Ok(()) => return Ok(true),
            Err(e) if attempt == CORRECTION_ATTEMPTS => return Err(e.to_string()),
            Err(_) => std::thread::sleep(Duration::from_millis(250 * u64::from(attempt))),
        }
        attempt += 1;
    }
}

/// The run log as it is published beside a snapshot, in a public bucket: the
/// Protocol directory, which the record names absolutely, rewritten to `.` in every
/// key and string, and refused outright if any key or string still names the home
/// directory or a path under it, anywhere in it. The record on disk keeps its paths.
#[cfg(feature = "http-fetch")]
pub(super) fn public_record(
    bytes: &[u8],
    dir: &Path,
    secrets: &[String],
    check_samples: bool,
) -> std::result::Result<Vec<u8>, String> {
    use crate::engine::MIN_HEURISTIC_SECRET_LEN as MIN_SECRET_LEN;
    /// What the published copy says in place of a check's error.
    const PUBLISHED_CHECK_ERROR: &str =
        "the check's query did not run; the local run log holds DuckDB's message";
    /// What the published copy says in place of a failed run's error.
    const PUBLISHED_RUN_ERROR: &str = "the run failed; the local run log holds the error message";
    /// What the published copy says in place of a failed step's error.
    const PUBLISHED_STEP_ERROR: &str = "the step failed; the local run log holds the error message";

    /// SQL text and command lines give way to their SHA-256, and a parameter that
    /// came from a dotenv file gives up its value: none of them belongs in a public
    /// bucket, and a secret written inline would go with them.
    fn scrub(value: &mut serde_json::Value) {
        use serde_json::Value;
        use sha2::Digest;
        match value {
            Value::Array(items) => items.iter_mut().for_each(scrub),
            Value::Object(map) => {
                for key in ["sql_text", "command"] {
                    if let Some(Value::String(text)) = map.get(key) {
                        let digest = sha2::Sha256::digest(text.as_bytes());
                        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                        map.insert(key.to_string(), serde_json::json!({ "sha256": hex }));
                    }
                }
                if map.get("source").and_then(Value::as_str) == Some("env")
                    && map.get("value").is_some_and(Value::is_string)
                {
                    map.insert(
                        "value".to_string(),
                        Value::String(contract::PUBLISHED_REDACTED.into()),
                    );
                }
                map.values_mut().for_each(scrub);
            }
            _ => {}
        }
    }
    fn holds(value: &serde_json::Value, secrets: &[&str]) -> bool {
        use serde_json::Value;
        match value {
            Value::String(s) => secrets.iter().any(|v| s.contains(v)),
            Value::Array(items) => items.iter().any(|i| holds(i, secrets)),
            Value::Object(map) => map
                .iter()
                .any(|(k, v)| secrets.iter().any(|s| k.contains(s)) || holds(v, secrets)),
            _ => false,
        }
    }

    fn rewrite(s: &str, prefixes: &[String]) -> String {
        let mut out = s.to_string();
        for prefix in prefixes {
            if out == *prefix {
                return ".".to_string();
            }
            out = out.replace(&format!("{prefix}/"), "./");
        }
        out
    }
    fn walk(
        value: &mut serde_json::Value,
        prefixes: &[String],
        home: Option<&str>,
        leaked: &mut bool,
    ) {
        use serde_json::Value;
        // Anywhere in the string, a home path inside SQL text, an argument or an
        // error message is published as surely as one standing alone. A match must
        // end the path component: `/home/alices` is not under `/home/alice`, and
        // nor is `/home/alice.config` or `/home/alice..x`, but `/home/alice.` or
        // `/home/alice...` ending a sentence is.
        let path_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        let under_home = |s: &str| {
            home.is_some_and(|h| {
                s.match_indices(h).any(|(at, _)| {
                    let mut rest = s[at + h.len()..].chars();
                    match rest.next() {
                        None | Some('/') => true,
                        // A run of dots is punctuation unless a name follows it.
                        Some('.') => rest.find(|c| *c != '.').is_none_or(|c| !path_char(c)),
                        Some(c) => !path_char(c),
                    }
                })
            })
        };
        match value {
            Value::String(s) => {
                *s = rewrite(s, prefixes);
                *leaked |= under_home(s);
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, prefixes, home, leaked);
                }
            }
            Value::Object(map) => {
                let entries = std::mem::take(map);
                for (key, mut item) in entries {
                    let key = rewrite(&key, prefixes);
                    *leaked |= under_home(&key);
                    walk(&mut item, prefixes, home, leaked);
                    map.insert(key, item);
                }
            }
            _ => {}
        }
    }

    let mut record: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("the record is not JSON: {e}"))?;
    let mut prefixes = vec![dir.display().to_string()];
    if let Ok(canonical) = dir.canonicalize() {
        prefixes.push(canonical.display().to_string());
    }
    // Without a trailing `/`, so `<dir>/…` is found however the directory was given.
    for p in &mut prefixes {
        while p.len() > 1 && p.ends_with('/') {
            p.pop();
        }
    }
    prefixes.retain(|p| p.len() > 1);
    prefixes.sort_by_key(|p| std::cmp::Reverse(p.len()));
    prefixes.dedup();
    let home = std::env::var("HOME")
        .ok()
        .map(|h| h.trim_end_matches('/').to_string())
        .filter(|h| !h.is_empty());
    scrub(&mut record);
    // With `check_samples: false` no sample row leaves the machine; the column
    // names stay, so a reader still sees what the check selected. A check's error is
    // DuckDB's own message, which can quote the data it failed on (`Could not convert
    // string '…'`), so it never leaves the machine either: the local record keeps it.
    let scrub_check = |check: &mut serde_json::Map<String, serde_json::Value>| {
        if !check_samples {
            check.insert("sample".to_string(), serde_json::json!([]));
        }
        if check.get("error").is_some_and(|e| !e.is_null()) {
            check.insert(
                "error".to_string(),
                serde_json::Value::String(PUBLISHED_CHECK_ERROR.to_string()),
            );
        }
    };
    if let Some(run) = record.get_mut("run").and_then(|r| r.as_object_mut())
        && run.get("error").is_some_and(|e| !e.is_null())
    {
        run.insert(
            "error".to_string(),
            serde_json::Value::String(PUBLISHED_RUN_ERROR.to_string()),
        );
    }
    if let Some(steps) = record.get_mut("steps").and_then(|s| s.as_array_mut()) {
        for step in steps {
            if let Some(status) = step.get_mut("status").and_then(|s| s.as_object_mut())
                && status.get("error").is_some_and(|e| !e.is_null())
            {
                status.insert(
                    "error".to_string(),
                    serde_json::Value::String(PUBLISHED_STEP_ERROR.to_string()),
                );
            }
            if let Some(check) = step.get_mut("check").and_then(|c| c.as_object_mut()) {
                scrub_check(check);
            }
            if let Some(flagged) = step
                .get_mut("child_run")
                .and_then(|cr| cr.get_mut("flagged_checks"))
                .and_then(|fc| fc.as_array_mut())
            {
                for check in flagged {
                    if let Some(check) = check.as_object_mut() {
                        scrub_check(check);
                    }
                }
            }
        }
    }
    let secrets: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|v| v.len() >= MIN_SECRET_LEN)
        .collect();
    if holds(&record, &secrets) {
        return Err(
            "a credential value appears in the record, and the bucket is public; \
             not uploading it"
                .to_string(),
        );
    }
    // A connection's path (a SQLite or DuckDB file) is named apart, so the refusal can
    // point at the setting to change.
    let mut connection_leaked = false;
    if let Some(connections) = record.pointer_mut("/run/engine/connections") {
        walk(
            connections,
            &prefixes,
            home.as_deref(),
            &mut connection_leaked,
        );
    }
    if connection_leaked {
        return Err(
            "a connection's path (run.engine.connections) is under the home directory, and \
             the bucket is public; not uploading it. Put the connection's file in the \
             Protocol's folder, or publish from a Protocol whose connections name no home path"
                .to_string(),
        );
    }
    let mut leaked = false;
    walk(&mut record, &prefixes, home.as_deref(), &mut leaked);
    if leaked {
        return Err(
            "the record names a path under the home directory, and the bucket is public; \
             not uploading it"
                .to_string(),
        );
    }
    serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())
}
