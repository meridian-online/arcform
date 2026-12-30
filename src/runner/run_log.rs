//! The text of a failure in the run log, and the copy of the run log published beside a
//! snapshot.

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

/// Upload `record`, the run log as [`published_contract`] gives it, to each key in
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

/// How often a published run log is tried before it is left as it is.
#[cfg(feature = "http-fetch")]
const CORRECTION_ATTEMPTS: u32 = 3;

/// `record`, the run log in memory, as it is published: scrubbed as it is written to disk,
/// then passed through [`public_record`].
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

/// Whether any sensitive secret value survives in any string or object key of `value`.
fn holds_secret(value: &serde_json::Value, secrets: &[&str]) -> bool {
    use serde_json::Value;
    match value {
        Value::String(s) => secrets.iter().any(|v| s.contains(v)),
        Value::Array(items) => items.iter().any(|i| holds_secret(i, secrets)),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| secrets.iter().any(|s| k.contains(s)) || holds_secret(v, secrets)),
        _ => false,
    }
}

/// The Protocol directory's path prefixes (raw and canonicalised), trimmed of trailing
/// slashes, longest-first and deduplicated, for rewriting to `.` in published JSON.
fn dir_prefixes(dir: &Path) -> Vec<String> {
    let mut prefixes = vec![dir.display().to_string()];
    if let Ok(canonical) = dir.canonicalize() {
        prefixes.push(canonical.display().to_string());
    }
    // Without a trailing `/`, so `<dir>/…` is found however the directory was given.
    for p in &mut prefixes {
        while p.ends_with('/') {
            p.pop();
        }
    }
    prefixes.retain(|p| p.len() > 1);
    prefixes.sort_by_key(|p| std::cmp::Reverse(p.len()));
    prefixes.dedup();
    prefixes
}

/// The home directory's path prefixes (raw `$HOME` / `%USERPROFILE%` and, when it differs,
/// its canonical path), trimmed of trailing separators and non-empty.
fn home_prefixes() -> Vec<String> {
    home_prefixes_for(super::process_home_dir().as_deref())
}

fn home_prefixes_for(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut homes = vec![raw.to_string()];
    if let Ok(canonical) = Path::new(raw).canonicalize() {
        homes.push(canonical.display().to_string());
    }
    for h in &mut homes {
        while h.ends_with(std::path::is_separator) {
            h.pop();
        }
    }
    homes.retain(|h| !h.is_empty());
    homes.dedup();
    homes
}

fn rewrite_prefixes(s: &str, prefixes: &[String]) -> String {
    let mut out = s.to_string();
    for prefix in prefixes {
        if out == *prefix {
            return ".".to_string();
        }
        out = out.replace(&format!("{prefix}/"), "./");
    }
    out
}

/// Rewrite the Protocol directory's prefixes to `.` in every string and object key of
/// `value`, and set `leaked` if any key or string still names the home directory or a path
/// under it.
fn walk_public_paths(
    value: &mut serde_json::Value,
    prefixes: &[String],
    homes: &[String],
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
        homes.iter().any(|h| {
            s.match_indices(h.as_str()).any(|(at, _)| {
                let mut rest = s[at + h.len()..].chars();
                match rest.next() {
                    None => true,
                    // A run of dots is punctuation unless a name follows it.
                    Some('.') => rest.find(|c| *c != '.').is_none_or(|c| !path_char(c)),
                    // Path separators (`/` and `\`) are not `path_char`, so they match here too.
                    Some(c) => !path_char(c),
                }
            })
        })
    };
    match value {
        Value::String(s) => {
            *s = rewrite_prefixes(s, prefixes);
            *leaked |= under_home(s);
        }
        Value::Array(items) => {
            for item in items {
                walk_public_paths(item, prefixes, homes, leaked);
            }
        }
        Value::Object(map) => {
            let entries = std::mem::take(map);
            for (key, mut item) in entries {
                let key = rewrite_prefixes(&key, prefixes);
                *leaked |= under_home(&key);
                walk_public_paths(&mut item, prefixes, homes, leaked);
                map.insert(key, item);
            }
        }
        _ => {}
    }
}

/// The `notify:` webhook's payload as it is posted off the machine: refused if any secret
/// value survives in it, with the Protocol directory rewritten to `.` and refused outright
/// if any key or string still names the home directory or a path under it. The local run
/// log keeps its paths.
pub(super) fn public_notify_payload(
    mut payload: serde_json::Value,
    dir: &Path,
    secrets: &[String],
) -> std::result::Result<Vec<u8>, String> {
    use crate::engine::MIN_HEURISTIC_SECRET_LEN as MIN_SECRET_LEN;

    let secrets: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|v| v.len() >= MIN_SECRET_LEN)
        .collect();
    if holds_secret(&payload, &secrets) {
        return Err(
            "a credential value appears in the payload, so the webhook was not sent".into(),
        );
    }
    let prefixes = dir_prefixes(dir);
    let homes = home_prefixes();
    let mut leaked = false;
    walk_public_paths(&mut payload, &prefixes, &homes, &mut leaked);
    if leaked {
        return Err(
            "the payload names a path under the home directory, so the webhook was not sent".into(),
        );
    }
    serde_json::to_vec(&payload).map_err(|e| format!("the payload could not be written: {e}"))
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
    /// What the published copy says in place of a failed BigQuery view-lookup note so
    /// raw error text or local paths under `$HOME` never leak into a public run log.
    const PUBLISHED_BQ_VIEW_LOOKUP_NOTE: &str = "could not check whether BigQuery tables are views or external tables; \
         the local run log holds the error message";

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

    let mut record: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("the record is not JSON: {e}"))?;
    let prefixes = dir_prefixes(dir);
    let homes = home_prefixes();
    scrub(&mut record);
    // With `check_samples: false` no sample row leaves the machine; the column
    // names stay, so a reader still sees what the check selected. A check's error is
    // DuckDB's own message, which can quote the data it failed on (`Could not convert
    // string '…'`), so it never leaves the machine either: the local record keeps it.
    let scrub_check = |check: &mut serde_json::Map<String, serde_json::Value>| {
        if !check_samples {
            check.insert("sample".to_string(), serde_json::json!([]));
            check.remove("item");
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
            if let Some(notes) = step.get_mut("notes").and_then(|n| n.as_array_mut()) {
                for note in notes {
                    if note
                        .as_str()
                        .is_some_and(|s| s.starts_with("could not check whether BigQuery tables"))
                    {
                        *note =
                            serde_json::Value::String(PUBLISHED_BQ_VIEW_LOOKUP_NOTE.to_string());
                    }
                }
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
            if let Some(block_info) = step.get_mut("block_info").and_then(|b| b.as_object_mut()) {
                if !check_samples {
                    block_info.remove("items");
                } else if let Some(items) =
                    block_info.get_mut("items").and_then(|i| i.as_array_mut())
                {
                    for item in items {
                        if let Some(item) = item.as_object_mut() {
                            item.remove("values");
                            item.remove("message");
                            if let Some(item_steps) =
                                item.get_mut("steps").and_then(|s| s.as_array_mut())
                            {
                                for item_step in item_steps {
                                    if let Some(check) =
                                        item_step.get_mut("check").and_then(|c| c.as_object_mut())
                                    {
                                        scrub_check(check);
                                    }
                                    if let Some(flagged) = item_step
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
                        }
                    }
                }
                if let Some(tries) = block_info.get_mut("tries").and_then(|t| t.as_array_mut()) {
                    for try_entry in tries {
                        if let Some(check) =
                            try_entry.get_mut("check").and_then(|c| c.as_object_mut())
                        {
                            scrub_check(check);
                        }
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
    if holds_secret(&record, &secrets) {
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
        walk_public_paths(connections, &prefixes, &homes, &mut connection_leaked);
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
    walk_public_paths(&mut record, &prefixes, &homes, &mut leaked);
    if leaked {
        return Err(
            "the record names a path under the home directory, and the bucket is public; \
             not uploading it"
                .to_string(),
        );
    }
    serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload(risk: &str) -> serde_json::Value {
        serde_json::json!({
            "version": "v1",
            "run_id": "20261226-080000-abcdef01",
            "protocol": "hierarchy",
            "outcome": "partial",
            "checks": { "passed": 0, "warned": 0, "failed": 1 },
            "failed_checks": [
                {
                    "name": "parents",
                    "severity": "error",
                    "risk": risk,
                    "rows_returned": 1
                }
            ],
            "log": null
        })
    }

    #[test]
    fn home_prefixes_for_handles_none_root_trailing_separators_and_symlinks() {
        assert!(home_prefixes_for(None).is_empty());
        assert!(home_prefixes_for(Some("")).is_empty());
        assert!(home_prefixes_for(Some("/")).is_empty());
        assert_eq!(
            home_prefixes_for(Some("/nonexistent/arc-home///")),
            vec!["/nonexistent/arc-home".to_string()]
        );

        #[cfg(unix)]
        {
            let root = tempfile::tempdir().unwrap();
            let real = root.path().join("real-home-dir");
            std::fs::create_dir_all(&real).unwrap();
            let link = root.path().join("h");
            std::os::unix::fs::symlink(&real, &link).unwrap();

            let raw_with_slash = format!("{}/", link.display());
            let got = home_prefixes_for(Some(&raw_with_slash));
            let expected_raw = link.display().to_string();
            let expected_canonical = real.canonicalize().unwrap().display().to_string();
            assert!(
                got.contains(&expected_raw),
                "missing raw {expected_raw} in {got:?}"
            );
            assert!(
                got.contains(&expected_canonical),
                "missing canonical {expected_canonical} in {got:?}"
            );
            assert!(got.iter().all(|h| !h.ends_with('/')), "{got:?}");

            // A canonical path deduplicates to one entry.
            assert_eq!(
                home_prefixes_for(Some(&expected_canonical)),
                vec![expected_canonical.clone()]
            );

            // dir_prefixes sorts longest-first so a longer canonical path precedes a shorter
            // symlink prefix.
            let dirs = dir_prefixes(&link);
            assert_eq!(dirs[0], expected_canonical);
            assert_eq!(dirs[1], expected_raw);
        }
    }

    #[test]
    fn public_notify_payload_refuses_home_path_and_keeps_sibling_names() {
        let dir = tempfile::tempdir().unwrap();
        let home = super::super::process_home_dir()
            .unwrap()
            .trim_end_matches(std::path::is_separator)
            .to_string();

        // Path under home directory, bare home, and sentence-ending home are refused
        // without repeating the home path in the error.
        for bad in [
            format!("missing file {home}/elsewhere/source.csv"),
            format!("ran in {home}"),
            format!("ran in {home}."),
            format!("ran in {home}..."),
        ] {
            let err = public_notify_payload(sample_payload(&bad), dir.path(), &[]).unwrap_err();
            assert!(err.contains("home directory"), "{bad}: {err}");
            assert!(!err.contains(&home), "{bad}: {err}");
        }

        // Sibling names that only share the home path as a string prefix are allowed.
        for ok in [
            format!("see {home}es/source.csv"),
            format!("see {home}_backup/source.csv"),
            format!("see {home}-archive/source.csv"),
            format!("see {home}.config/x"),
            format!("see {home}..x"),
        ] {
            let bytes = public_notify_payload(sample_payload(&ok), dir.path(), &[]).unwrap();
            let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(parsed["failed_checks"][0]["risk"], ok);
        }
    }

    #[test]
    fn public_notify_payload_rewrites_protocol_dir_to_dot() {
        let dir = tempfile::tempdir().unwrap();
        let shown = dir.path().display().to_string();
        let canonical = dir.path().canonicalize().unwrap().display().to_string();

        assert!(dir_prefixes(Path::new("/")).is_empty());
        assert!(dir_prefixes(Path::new("a")).is_empty());

        let bytes = public_notify_payload(
            sample_payload(&format!("broken rows in {shown}/data/codes.csv")),
            dir.path(),
            &[],
        )
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains(&shown), "{text}");
        assert!(!text.contains(&canonical), "{text}");
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            parsed["failed_checks"][0]["risk"],
            "broken rows in ./data/codes.csv"
        );

        let exact_bytes = public_notify_payload(sample_payload(&shown), dir.path(), &[]).unwrap();
        let exact: serde_json::Value = serde_json::from_slice(&exact_bytes).unwrap();
        assert_eq!(exact["failed_checks"][0]["risk"], ".");
    }

    #[test]
    fn public_notify_payload_refuses_surviving_secret_and_ignores_short_values() {
        use crate::engine::MIN_HEURISTIC_SECRET_LEN as MIN_LEN;

        let dir = tempfile::tempdir().unwrap();
        let exact_min = "s".repeat(MIN_LEN);
        let below_min = "z".repeat(MIN_LEN - 1);

        // A surviving secret of length >= MIN_HEURISTIC_SECRET_LEN in any field (object
        // value, array element, or object key) refuses delivery without echoing the secret.
        let mut with_secret_protocol = sample_payload("an orphaned code");
        with_secret_protocol["protocol"] = serde_json::json!(format!("proto-{exact_min}"));
        let err = public_notify_payload(
            with_secret_protocol,
            dir.path(),
            std::slice::from_ref(&exact_min),
        )
        .unwrap_err();
        assert!(err.contains("credential"), "{err}");
        assert!(!err.contains(&exact_min), "{err}");

        let err = public_notify_payload(
            sample_payload(&format!("risk mentions {exact_min}")),
            dir.path(),
            std::slice::from_ref(&exact_min),
        )
        .unwrap_err();
        assert!(err.contains("credential"), "{err}");
        assert!(!err.contains(&exact_min), "{err}");

        let with_secret_key = serde_json::json!({ format!("k-{exact_min}"): "ok" });
        let err = public_notify_payload(
            with_secret_key,
            dir.path(),
            std::slice::from_ref(&exact_min),
        )
        .unwrap_err();
        assert!(err.contains("credential"), "{err}");
        assert!(!err.contains(&exact_min), "{err}");

        // Values shorter than MIN_HEURISTIC_SECRET_LEN do not falsely trip the guard.
        public_notify_payload(
            sample_payload(&format!("prefix {below_min} suffix")),
            dir.path(),
            std::slice::from_ref(&below_min),
        )
        .unwrap();
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn public_record_redacts_failed_bigquery_view_lookup_notes_and_keeps_static_notes() {
        let dir = tempfile::tempdir().unwrap();
        let home = home_prefixes()
            .into_iter()
            .next()
            .unwrap_or_else(|| "/Users/example".to_string());
        let secret = "super_secret_token_value";
        let static_note = "BigQuery view 'bq.sales.v' was read whole through bigquery_query(); \
                           filters in this step were not applied in BigQuery";
        let probe_err_note = format!(
            "could not check whether BigQuery tables on 'bq' are views or external tables \
             (running SQL as written): failed reading {home}/.duckdb/ext with {secret}"
        );
        let raw = serde_json::to_vec(&serde_json::json!({
            "run": { "outcome": "success" },
            "steps": [{
                "name": "s",
                "status": { "state": "success" },
                "notes": [static_note, probe_err_note]
            }]
        }))
        .unwrap();

        let published = public_record(&raw, dir.path(), &[secret.to_string()], false)
            .expect("redacted cleanly");
        let text = String::from_utf8(published).unwrap();
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains(&home), "{text}");
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["steps"][0]["notes"][0], static_note);
        assert_eq!(
            parsed["steps"][0]["notes"][1],
            "could not check whether BigQuery tables are views or external tables; \
             the local run log holds the error message"
        );
    }
}
