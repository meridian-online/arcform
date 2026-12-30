use super::run_log::{correct_published_run_log, public_record};
use super::*;
use crate::lake::RunLogUpload;
use crate::lake::store::{DirStore, ObjectStore, PutCondition, StoreError};
use crate::state;
use std::sync::Arc;

fn upload(store: &Arc<DirStore>, key: &str) -> RunLogUpload {
    RunLogUpload {
        store: Arc::clone(store) as Arc<dyn ObjectStore>,
        key: key.to_string(),
        url: format!("https://lake.example/{key}"),
        snapshot_id: 7,
    }
}

/// Publish a fixture run log on disk to `uploads`, through [`public_record`].
fn upload_run_logs(
    dir: &Path,
    runs_dir: &Path,
    run_id: &str,
    uploads: Vec<RunLogUpload>,
    secrets: &[String],
    check_samples: bool,
) -> Result<()> {
    let path = runs_dir.join(format!("{run_id}.json"));
    let record = std::fs::read(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))
        .and_then(|bytes| public_record(&bytes, dir, secrets, check_samples));
    super::upload_run_logs(&record, uploads)
}

#[test]
fn the_run_log_is_uploaded_once_and_a_refusal_names_the_key_and_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(runs.join("r1.json"), b"{\"run\":1}").unwrap();
    let store = Arc::new(DirStore::new(dir.path().join("store")));

    upload_run_logs(
        dir.path(),
        &runs,
        "r1",
        vec![upload(&store, "runs/r1.json")],
        &[],
        true,
    )
    .unwrap();
    let uploaded: serde_json::Value =
        serde_json::from_slice(&store.get("runs/r1.json").unwrap().unwrap().0).unwrap();
    assert_eq!(uploaded, serde_json::json!({"run": 1}));

    // A different record is never overwritten: the run is told which key and
    // which committed snapshot.
    store
        .put("runs/r2.json", b"other", PutCondition::Any, None)
        .unwrap();
    std::fs::write(runs.join("r2.json"), b"{}").unwrap();
    let e = upload_run_logs(
        dir.path(),
        &runs,
        "r2",
        vec![upload(&store, "runs/r2.json")],
        &[],
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(
        e.contains("`runs/r2.json`") && e.contains("snapshot 7"),
        "{e}"
    );
    assert_eq!(store.get("runs/r2.json").unwrap().unwrap().0, b"other");

    // Nothing queued: nothing to do.
    upload_run_logs(dir.path(), &runs, "r3", Vec::new(), &[], true).unwrap();
}

/// Two publish steps in one run queue the same record: the second finds this
/// run's bytes already there, and the run succeeds.
#[test]
fn two_publishes_in_one_run_upload_its_record_once() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(runs.join("r1.json"), b"{\"run\":1}").unwrap();
    let store = Arc::new(DirStore::new(dir.path().join("store")));
    upload_run_logs(
        dir.path(),
        &runs,
        "r1",
        vec![
            upload(&store, "runs/r1.json"),
            upload(&store, "runs/r1.json"),
        ],
        &[],
        true,
    )
    .unwrap();
    // A later run of the same id (a retry) also finds it in place.
    upload_run_logs(
        dir.path(),
        &runs,
        "r1",
        vec![upload(&store, "runs/r1.json")],
        &[],
        true,
    )
    .unwrap();
}

fn record_with_samples() -> Vec<u8> {
    serde_json::json!({"steps": [
        {"name": "a", "check": {"name": "c", "risk": "r", "severity": "warn",
            "success": false, "rows_returned": 2,
            "sample": [["1", "x"], ["2", null]], "sample_columns": ["id", "v"]}},
        {"name": "b", "sql": {"sql_hash": "h"}}
    ]})
    .to_string()
    .into_bytes()
}

#[test]
fn check_samples_false_empties_every_sample_in_the_published_copy() {
    let dir = tempfile::tempdir().unwrap();
    let out = public_record(&record_with_samples(), dir.path(), &[], false).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["steps"][0]["check"]["sample"], serde_json::json!([]));
    assert_eq!(
        v["steps"][0]["check"]["sample_columns"],
        serde_json::json!(["id", "v"])
    );
    assert_eq!(v["steps"][0]["check"]["rows_returned"], 2);
}

#[test]
fn a_checks_error_is_replaced_in_the_published_copy_whatever_check_samples_says() {
    let dir = tempfile::tempdir().unwrap();
    let record = serde_json::json!({"steps": [
        {"check": {"error": "Conversion Error: Could not convert string \
                'jane.doe@example.com' to INT32", "sample": [], "sample_columns": []}},
        {"check": {"error": null, "sample": [], "sample_columns": []}}
    ]})
    .to_string();
    for check_samples in [true, false] {
        let out = public_record(record.as_bytes(), dir.path(), &[], check_samples).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("jane.doe"), "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v["steps"][0]["check"]["error"],
            "the check's query did not run; the local run log holds DuckDB's message"
        );
        assert_eq!(v["steps"][1]["check"]["error"], serde_json::Value::Null);
    }
}

#[test]
fn a_failed_run_or_step_error_is_replaced_in_the_published_copy() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/testuser".to_string());
    let record = serde_json::json!({
        "run": {
            "outcome": "partial",
            "error": format!("step 'load' failed: cannot read {home}/private.csv (jane.doe@example.com)")
        },
        "steps": [
            {
                "name": "ok",
                "status": { "state": "success", "skip_reason": null }
            },
            {
                "name": "load",
                "status": {
                    "state": "failed",
                    "skip_reason": null,
                    "error": format!("step 'load' failed: cannot read {home}/private.csv (jane.doe@example.com)")
                }
            }
        ]
    })
    .to_string();
    let out = public_record(record.as_bytes(), dir.path(), &[], true).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("jane.doe"), "{text}");
    assert!(!text.contains(&home), "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["run"]["error"],
        "the run failed; the local run log holds the error message"
    );
    assert!(v["steps"][0]["status"].get("error").is_none());
    assert_eq!(
        v["steps"][1]["status"]["error"],
        "the step failed; the local run log holds the error message"
    );

    // Explicit JSON null error fields stay null rather than becoming the placeholder.
    let with_nulls = serde_json::json!({
        "run": { "outcome": "success", "error": null },
        "steps": [{ "name": "ok", "status": { "state": "success", "error": null } }]
    })
    .to_string();
    let out_nulls = public_record(with_nulls.as_bytes(), dir.path(), &[], true).unwrap();
    let v_nulls: serde_json::Value = serde_json::from_slice(&out_nulls).unwrap();
    assert_eq!(v_nulls["run"]["error"], serde_json::Value::Null);
    assert_eq!(
        v_nulls["steps"][0]["status"]["error"],
        serde_json::Value::Null
    );
}

#[test]
fn step_error_text_formats_empty_stderr_strips_ansi_and_scrubs_secrets() {
    let scrubber =
        crate::secrets::SecretScrubber::new(vec!["super-secret-token-value".to_string()]);

    let empty_stderr = Error::StepFailed {
        step: "load".into(),
        code: 2,
        stderr: "   \n".into(),
    };
    assert_eq!(
        step_error_text(&empty_stderr, &scrubber),
        "step 'load' failed (exit code 2)"
    );

    let noisy = Error::StepFailed {
        step: "load".into(),
        code: 1,
        stderr: "\x1b[31mfailed with super-secret-token-value\x1b[0m\n\n".into(),
    };
    let formatted = step_error_text(&noisy, &scrubber);
    assert_eq!(
        formatted,
        "step 'load' failed (exit code 1):\nfailed with ***REDACTED***"
    );

    let other = Error::StepTimeout {
        step: "slow".into(),
    };
    assert_eq!(step_error_text(&other, &scrubber), "step 'slow' timed out");
}

/// With samples off, a sample cell holding a dotenv secret is emptied before the secret
/// check looks, so the upload goes ahead.
#[test]
fn check_samples_false_empties_a_sample_holding_a_secret_and_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let record = serde_json::json!({"steps": [{"check": {"sample":
        [["token s3cr3t-value-123"]], "sample_columns": ["t"]}}]})
    .to_string();
    let secrets = vec!["s3cr3t-value-123".to_string()];
    let out = public_record(record.as_bytes(), dir.path(), &secrets, false).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("s3cr3t"), "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["steps"][0]["check"]["sample"], serde_json::json!([]));
}

#[test]
fn check_samples_true_keeps_samples() {
    let dir = tempfile::tempdir().unwrap();
    let out = public_record(&record_with_samples(), dir.path(), &[], true).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        v["steps"][0]["check"]["sample"],
        serde_json::json!([["1", "x"], ["2", null]])
    );
}

#[test]
fn a_sample_holding_a_secret_is_refused_as_any_other_string_is() {
    let dir = tempfile::tempdir().unwrap();
    let record = serde_json::json!({"steps": [{"check": {"sample":
        [["token s3cr3t-value-123"]], "sample_columns": ["t"]}}]})
    .to_string();
    let secrets = vec!["s3cr3t-value-123".to_string()];
    let e = public_record(record.as_bytes(), dir.path(), &secrets, true).unwrap_err();
    assert!(e.contains("credential"), "{e}");
    assert!(!e.contains("s3cr3t"), "{e}");
}

/// SQL text goes as its hash, a value a dotenv variable holds refuses the upload
/// wherever else it appears, and an ordinary record still uploads.
#[test]
fn the_public_record_drops_source_text_and_refuses_a_known_secret() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    let store = Arc::new(DirStore::new(dir.path().join("store")));
    let secrets = vec!["s3cr3t-value-123".to_string(), "short".to_string()];
    let run = |id: &str, record: serde_json::Value| {
        std::fs::write(runs.join(format!("{id}.json")), record.to_string()).unwrap();
        upload_run_logs(
            dir.path(),
            &runs,
            id,
            vec![upload(&store, &format!("runs/{id}.json"))],
            &secrets,
            true,
        )
    };

    // The secret sits in SQL text only: the text is replaced by its hash.
    run(
        "sql",
        serde_json::json!({"steps": [{"sql": {"sql_text":
            "CREATE SECRET (KEY_ID 's3cr3t-value-123')", "sql_hash": "h"}}]}),
    )
    .unwrap();
    let sql = String::from_utf8(store.get("runs/sql.json").unwrap().unwrap().0).unwrap();
    assert!(
        !sql.contains("CREATE SECRET") && !sql.contains("s3cr3t"),
        "{sql}"
    );
    assert!(sql.contains("sha256"), "{sql}");

    // The secret sits in an op's `with:`: refused, nothing uploaded, no quote.
    let e = run(
        "with",
        serde_json::json!({"steps": [{"resolved_with": {"url": "https://x/?k=s3cr3t-value-123"}}]}),
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("credential value"), "{e}");
    assert!(!e.contains("s3cr3t"), "{e}");
    assert!(store.get("runs/with.json").unwrap().is_none());

    // A short value never counts, and an ordinary record uploads.
    run(
        "ok",
        serde_json::json!({"steps": [{"resolved_with": {"note": "a short one"}}]}),
    )
    .unwrap();
    assert!(store.get("runs/ok.json").unwrap().is_some());
}

/// Only a credential's key id and secret count against the record: its endpoint
/// appears in the record's public base and must not refuse it.
#[test]
fn only_a_real_secret_refuses_the_record() {
    let manifest: Manifest = serde_yaml::from_str(
        "name: t\ndotenv: []\nsteps:\n  - name: w\n    op: ducklake_write\n    with:\n      public_base: https://lake.example/\n      catalog: catalog/test.ducklake\n      data_path: lake/\n      local_catalog: build/lake/test.ducklake\n      tables:\n        - table: demo.t\n          from: build/t.parquet\n          descriptor: t.datapackage.json\n      credential:\n        type: s3\n        bucket: b\n        env: { key_id: KID, secret: SEC, endpoint: EP, region: REG }\n",
    )
    .unwrap();
    let dotenv: HashMap<String, String> = [
        ("KID", "AKIAEXAMPLEKEY1"),
        ("SEC", "wJalrXUtnFEMI-secret"),
        ("EP", "https://ep.example.com"),
        ("REG", "region-east-1"),
        ("ORDINARY", "ordinary-value"),
        ("API_TOKEN", "token-value-123"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let resolver = crate::secrets::SecretResolver::new(None, dotenv.clone());
    let scrubber = crate::secrets::SecretScrubber::from_run(&manifest, &dotenv, &resolver)
        .unwrap()
        .merged_with(&["fwd-secret-val".to_string()]);
    let secrets = scrubber.values();
    assert!(secrets.iter().any(|s| s == "fwd-secret-val"));
    assert!(secrets.iter().any(|s| s == "AKIAEXAMPLEKEY1"));
    assert!(secrets.iter().any(|s| s == "wJalrXUtnFEMI-secret"));
    assert!(secrets.iter().any(|s| s == "token-value-123"));
    for not in ["https://ep.example.com", "region-east-1", "ordinary-value"] {
        assert!(!secrets.iter().any(|s| s == not), "{not}");
    }

    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    let store = Arc::new(DirStore::new(dir.path().join("store")));
    let run = |id: &str, record: serde_json::Value| {
        std::fs::write(runs.join(format!("{id}.json")), record.to_string()).unwrap();
        upload_run_logs(
            dir.path(),
            &runs,
            id,
            vec![upload(&store, &format!("runs/{id}.json"))],
            secrets,
            true,
        )
    };
    run(
        "ok",
        serde_json::json!({"steps": [{"report": {"url": "https://ep.example.com/lake/"}}]}),
    )
    .unwrap();
    assert!(
        run(
            "bad",
            serde_json::json!({"steps": [{"report": {"k": "wJalrXUtnFEMI-secret"}}]}),
        )
        .is_err()
    );
    assert!(store.get("runs/bad.json").unwrap().is_none());
}

/// The bucket is public: the uploaded record names neither the Protocol's
/// directory nor the home directory, and the record on disk is left as it was.
#[test]
fn the_uploaded_record_names_no_local_path() {
    let dir = tempfile::tempdir().unwrap();
    let protocol = dir.path().join("protocol");
    let runs = protocol.join("build/.arcform/runs");
    std::fs::create_dir_all(&runs).unwrap();
    let shown = protocol.display().to_string();
    let record = serde_json::json!({
        "protocol": { "dir": shown },
        "steps": [{ "report": { "local": format!("{shown}/build/lake/x.ducklake") } }],
        "assets": { format!("{shown}/data/x.parquet"): 1 },
    });
    let bytes = serde_json::to_vec(&record).unwrap();
    std::fs::write(runs.join("r1.json"), &bytes).unwrap();
    let store = Arc::new(DirStore::new(dir.path().join("store")));
    upload_run_logs(
        &protocol,
        &runs,
        "r1",
        vec![upload(&store, "runs/r1.json")],
        &[],
        true,
    )
    .unwrap();

    let uploaded = String::from_utf8(store.get("runs/r1.json").unwrap().unwrap().0).unwrap();
    let canonical = protocol.canonicalize().unwrap().display().to_string();
    assert!(!uploaded.contains(&shown), "{uploaded}");
    assert!(!uploaded.contains(&canonical), "{uploaded}");
    let home = std::env::var("HOME").unwrap();
    assert!(!uploaded.contains(&home), "{uploaded}");
    let uploaded: serde_json::Value = serde_json::from_str(&uploaded).unwrap();
    assert_eq!(uploaded["protocol"]["dir"], ".");
    assert_eq!(
        uploaded["steps"][0]["report"]["local"],
        "./build/lake/x.ducklake"
    );
    assert!(uploaded["assets"].get("./data/x.parquet").is_some());
    assert_eq!(std::fs::read(runs.join("r1.json")).unwrap(), bytes);

    // A path under the home directory anywhere in a string, such as inside a
    // step's SQL, refuses the upload too.
    let leak = serde_json::json!({
        "sql": { "text": format!("SELECT * FROM read_csv('{home}/elsewhere/x.csv')") }
    });
    std::fs::write(runs.join("r3.json"), serde_json::to_vec(&leak).unwrap()).unwrap();
    let e = upload_run_logs(
        &protocol,
        &runs,
        "r3",
        vec![upload(&store, "runs/r3.json")],
        &[],
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("home directory"), "{e}");
    assert!(store.get("runs/r3.json").unwrap().is_none());

    // The directory given with a trailing `/` is rewritten all the same.
    let slashed = std::path::PathBuf::from(format!("{shown}/"));
    std::fs::write(runs.join("r4.json"), &bytes).unwrap();
    upload_run_logs(
        &slashed,
        &runs,
        "r4",
        vec![upload(&store, "runs/r4.json")],
        &[],
        true,
    )
    .unwrap();
    let uploaded = String::from_utf8(store.get("runs/r4.json").unwrap().unwrap().0).unwrap();
    assert!(!uploaded.contains(&shown), "{uploaded}");

    // The bare home directory partway through a string refuses it too; a longer
    // name that merely starts with it does not.
    let bare = serde_json::json!({
        "sql": { "text": format!("SET home_directory='{home}'") }
    });
    std::fs::write(runs.join("r5.json"), serde_json::to_vec(&bare).unwrap()).unwrap();
    let e = upload_run_logs(
        &protocol,
        &runs,
        "r5",
        vec![upload(&store, "runs/r5.json")],
        &[],
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("home directory"), "{e}");
    assert!(store.get("runs/r5.json").unwrap().is_none());
    // The home directory ending a sentence is still the home directory; a
    // longer name with a dot in it is not.
    for (n, text) in [
        format!("Ran in {home}."),
        format!("Ran in {home}. Then stopped"),
        format!("Ran in {home}..."),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("r7{n}");
        let sentence = serde_json::json!({ "note": text });
        std::fs::write(
            runs.join(format!("{id}.json")),
            serde_json::to_vec(&sentence).unwrap(),
        )
        .unwrap();
        let key = format!("runs/{id}.json");
        let e = upload_run_logs(&protocol, &runs, &id, vec![upload(&store, &key)], &[], true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("home directory"), "{text}: {e}");
        assert!(store.get(&key).unwrap().is_none());
    }
    for (n, name) in [format!("{home}.config/x"), format!("{home}..x")]
        .into_iter()
        .enumerate()
    {
        let id = format!("r8{n}");
        let key = format!("runs/{id}.json");
        let dotted = serde_json::json!({ "note": name });
        std::fs::write(
            runs.join(format!("{id}.json")),
            serde_json::to_vec(&dotted).unwrap(),
        )
        .unwrap();
        upload_run_logs(&protocol, &runs, &id, vec![upload(&store, &key)], &[], true).unwrap();
    }
    let longer = serde_json::json!({ "note": format!("{home}es/x") });
    std::fs::write(runs.join("r6.json"), serde_json::to_vec(&longer).unwrap()).unwrap();
    upload_run_logs(
        &protocol,
        &runs,
        "r6",
        vec![upload(&store, "runs/r6.json")],
        &[],
        true,
    )
    .unwrap();

    // A path under the home directory that is not the Protocol's refuses the
    // upload rather than publishing it.
    let leak = serde_json::json!({ "db": format!("{home}/elsewhere/pipeline.db") });
    std::fs::write(runs.join("r2.json"), serde_json::to_vec(&leak).unwrap()).unwrap();
    let e = upload_run_logs(
        &protocol,
        &runs,
        "r2",
        vec![upload(&store, "runs/r2.json")],
        &[],
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("home directory"), "{e}");
    assert!(store.get("runs/r2.json").unwrap().is_none());
}

#[test]
fn public_record_scrubs_child_flagged_checks_and_forwarded_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::env::var("HOME").unwrap();
    let forwarded_secret = "fwd-secret-value-9876".to_string();

    // 1. check_samples=false empties child_run.flagged_checks[*].sample while keeping
    //    sample_columns, replaces non-null error with PUBLISHED_CHECK_ERROR, and lets
    //    relative log_path pass.
    let record_with_child = serde_json::json!({
        "steps": [{
            "name": "run_child",
            "child_run": {
                "protocol": "../child",
                "protocol_name": "child",
                "revision": null,
                "source_hash": "abc",
                "run_id": "r1",
                "log_path": "build/.arcform/subflows/run_child-123/work/build/.arcform/runs/r1.json",
                "outcome": "error",
                "checks": {"passed": 1, "warned": 1, "failed": 1},
                "flagged_checks": [
                    {
                        "name": "bad_rows",
                        "risk": "secret rows",
                        "severity": "warn",
                        "success": false,
                        "rows_returned": 1,
                        "sample": [[forwarded_secret]],
                        "sample_columns": ["secret_col"],
                        "error": null,
                        "item": "customer-42"
                    },
                    {
                        "name": "broken_query",
                        "risk": "query broke",
                        "severity": "error",
                        "success": false,
                        "rows_returned": 0,
                        "sample": [],
                        "sample_columns": [],
                        "error": format!("Conversion Error: reading {home}/private.csv")
                    }
                ],
                "failed_step": "broken_query"
            }
        }]
    })
    .to_string();

    let scrubbed = public_record(
        record_with_child.as_bytes(),
        dir.path(),
        std::slice::from_ref(&forwarded_secret),
        false,
    )
    .unwrap();
    let scrubbed_text = String::from_utf8(scrubbed.clone()).unwrap();
    assert!(
        !scrubbed_text.contains(&forwarded_secret),
        "{scrubbed_text}"
    );
    assert!(!scrubbed_text.contains(&home), "{scrubbed_text}");
    assert!(
        !scrubbed_text.contains("customer-42"),
        "check_samples=false must strip CheckSection.item: {scrubbed_text}"
    );
    let v: serde_json::Value = serde_json::from_slice(&scrubbed).unwrap();
    let flagged = v["steps"][0]["child_run"]["flagged_checks"]
        .as_array()
        .unwrap();
    assert!(flagged[0].get("item").is_none());
    assert_eq!(flagged[0]["sample"], serde_json::json!([]));
    assert_eq!(
        flagged[0]["sample_columns"],
        serde_json::json!(["secret_col"])
    );
    assert_eq!(
        flagged[1]["error"],
        "the check's query did not run; the local run log holds DuckDB's message"
    );
    assert_eq!(
        v["steps"][0]["child_run"]["log_path"],
        "build/.arcform/subflows/run_child-123/work/build/.arcform/runs/r1.json"
    );

    // 2. When check_samples=true, a forwarded secret remaining in child_run.flagged_checks[*].sample
    //    is caught and refused without leaking the secret.
    let err = public_record(
        record_with_child.as_bytes(),
        dir.path(),
        std::slice::from_ref(&forwarded_secret),
        true,
    )
    .unwrap_err();
    assert!(err.contains("credential"), "{err}");
    assert!(!err.contains(&forwarded_secret), "{err}");

    // 3. A $HOME path inside child_run.log_path is caught and refused.
    let home_log = serde_json::json!({
        "steps": [{
            "name": "run_child",
            "child_run": {
                "protocol": "../child",
                "protocol_name": "child",
                "revision": null,
                "source_hash": "abc",
                "run_id": "r1",
                "log_path": format!("{home}/elsewhere/run.json"),
                "outcome": "success",
                "checks": {"passed": 0, "warned": 0, "failed": 0},
                "flagged_checks": []
            }
        }]
    })
    .to_string();
    let home_err = public_record(home_log.as_bytes(), dir.path(), &[], false).unwrap_err();
    assert!(home_err.contains("home directory"), "{home_err}");
}

#[test]
fn nothing_in_a_block_escapes_scrubbing() {
    use crate::contract::{
        BLOCK_CONTRACT_VERSION, BlockInfo, CheckSection, ChecksSummary, ConditionInfo, Contract,
        EngineInfo, IoInfo, ItemCounts, ItemEntry, ItemStep, ListInfo, Narrative, ProtocolInfo,
        RunInfo, StatusInfo, StepEntry, StepKind, TryEntry,
    };
    use crate::secrets::SecretScrubber;

    let dir = tempfile::tempdir().unwrap();
    let secret = "block-secret-value-98765";
    let scrubber = SecretScrubber::new(vec![secret.to_string()]);

    let make_check = |name: &str| CheckSection {
        name: name.to_string(),
        risk: format!("risk naming {secret}"),
        severity: "error".to_string(),
        success: false,
        rows_returned: 1,
        sample: vec![vec![Some(format!("sample-{secret}"))]],
        sample_columns: vec!["col".to_string()],
        error: Some(format!("duckdb error naming {secret}")),
        item: None,
    };

    let mut values = serde_json::Map::new();
    values.insert(
        "ticker".to_string(),
        serde_json::json!(format!("val-{secret}")),
    );
    values.insert(
        "nested".to_string(),
        serde_json::json!({"note": format!("inner-{secret}")}),
    );

    let contract = Contract {
        contract_version: BLOCK_CONTRACT_VERSION.to_string(),
        run: RunInfo {
            run_id: "20261228-010203-block".to_string(),
            attempt_id: "20261228-010203-block".to_string(),
            protocol: ProtocolInfo {
                name: "block_proto".to_string(),
                manifest_sha256: Some("a".repeat(64)),
                dir: dir.path().display().to_string(),
                possible_copies: Vec::new(),
                git: None,
                reference: None,
            },
            engine: EngineInfo {
                arc: "0.3.0".to_string(),
                arc_git: None,
                duckdb: Some("v2.0.1".to_string()),
                duckdb_cli: Some("v2.0.1".to_string()),
                platform: Some("osx_arm64".to_string()),
                extensions: Some(Vec::new()),
                skipped_installs: Vec::new(),
                extensions_unreported: Vec::new(),
                connections: Vec::new(),
            },
            params: Vec::new(),
            target: None,
            started_at: Some("2026-12-28T01:02:03Z".to_string()),
            finished_at: Some("2026-12-28T01:02:04Z".to_string()),
            outcome: "success".to_string(),
            error: None,
            checks: ChecksSummary::default(),
            notify: None,
        },
        assets: Vec::new(),
        steps: vec![StepEntry {
            name: "company_files".to_string(),
            kind: StepKind::Block,
            op_ref: None,
            resolved_with: None,
            sql: None,
            status: StatusInfo {
                state: "success".to_string(),
                skip_reason: None,
                error: None,
            },
            attempts: 1,
            start_sec: Some(0.0),
            duration_sec: Some(0.1),
            retry: None,
            timeout_sec: None,
            io: IoInfo::default(),
            ingress_meta: None,
            report: None,
            narrative: Narrative::default(),
            check: None,
            measure: None,
            packs: Vec::new(),
            child_run: None,
            connection: None,
            block: None,
            block_info: Some(BlockInfo {
                condition: Some(ConditionInfo {
                    sql_text: format!("SELECT '{secret}' = '{secret}'"),
                    answer: Some(true),
                }),
                list: Some(ListInfo {
                    source: format!("table:{secret}"),
                    key: format!("key_{secret}"),
                    items: 1,
                }),
                counts: Some(ItemCounts {
                    done: 1,
                    not_found: 0,
                    failed: 0,
                    not_run: 0,
                }),
                items: vec![ItemEntry {
                    key: format!("ACME-{secret}"),
                    values,
                    outcome: "done".to_string(),
                    message: Some(format!("message carrying {secret}")),
                    steps: vec![ItemStep {
                        step: "item_check".to_string(),
                        state: "failed".to_string(),
                        attempts: 1,
                        start_sec: Some(0.01),
                        duration_sec: Some(0.02),
                        check: Some(make_check("item_check")),
                        child_run: None,
                    }],
                }],
                tries: vec![TryEntry {
                    number: 1,
                    item: Some(format!("ACME-{secret}")),
                    check: make_check("retry_check"),
                }],
            }),
            notes: Vec::new(),
        }],
        outputs: Vec::new(),
    };

    // 1. Local scrub_contract removes the secret from every field of BlockInfo.
    let mut local = contract.clone();
    scrubber.scrub_contract(&mut local);
    let local_json = serde_json::to_string_pretty(&local).unwrap();
    assert!(
        !local_json.contains(secret),
        "secret escaped scrub_contract:\n{local_json}"
    );
    let _: Contract = serde_json::from_str(&local_json).expect("scrubbed Contract deserialises");

    // 2. public_record with check_samples=true hashes condition.sql_text, keeps item key
    //    and outcome, drops item values and message, and scrubs item & try checks.
    let pub_samples = public_record(
        local_json.as_bytes(),
        dir.path(),
        &[secret.to_string()],
        true,
    )
    .unwrap();
    let pub_samples_text = String::from_utf8(pub_samples).unwrap();
    assert!(!pub_samples_text.contains(secret), "{pub_samples_text}");
    let v: serde_json::Value = serde_json::from_str(&pub_samples_text).unwrap();
    let bi = &v["steps"][0]["block_info"];
    assert!(
        bi["condition"]["sql_text"]["sha256"].is_string(),
        "condition.sql_text must be hashed in public_record: {bi}"
    );
    assert_eq!(bi["items"].as_array().unwrap().len(), 1);
    let item = &bi["items"][0];
    assert!(item["key"].is_string());
    assert_eq!(item["outcome"], "done");
    assert!(
        item.get("values").is_none(),
        "published log drops item values"
    );
    assert!(
        item.get("message").is_none(),
        "published log drops item message"
    );
    assert_eq!(
        item["steps"][0]["check"]["error"],
        "the check's query did not run; the local run log holds DuckDB's message"
    );
    assert_eq!(
        bi["tries"][0]["check"]["error"],
        "the check's query did not run; the local run log holds DuckDB's message"
    );

    // 3. public_record with check_samples=false drops items completely (keeping counts) and
    //    empties try check samples.
    let pub_no_samples = public_record(
        local_json.as_bytes(),
        dir.path(),
        &[secret.to_string()],
        false,
    )
    .unwrap();
    let pub_no_samples_text = String::from_utf8(pub_no_samples).unwrap();
    assert!(
        !pub_no_samples_text.contains(secret),
        "{pub_no_samples_text}"
    );
    let v2: serde_json::Value = serde_json::from_str(&pub_no_samples_text).unwrap();
    let bi2 = &v2["steps"][0]["block_info"];
    assert!(
        bi2.get("items").is_none(),
        "published log drops items when check_samples=false: {bi2}"
    );
    assert_eq!(bi2["counts"]["done"], 1);
    assert_eq!(bi2["tries"][0]["check"]["sample"], serde_json::json!([]));

    // 4. Unscrubbed secret in raw JSON (before scrub_contract): public_record strips item
    //    values and message, hashes condition.sql_text, and refuses a secret surviving in
    //    item.key.
    let raw_json = serde_json::to_string(&contract).unwrap();
    let err =
        public_record(raw_json.as_bytes(), dir.path(), &[secret.to_string()], true).unwrap_err();
    assert!(err.contains("credential"), "{err}");
    assert!(!err.contains(secret), "{err}");
}

// ---- One outcome in every record of a run whose upload fails ----

/// A directory store that can lose the reply to its first write, or refuse every
/// conditional replacement.
struct FaultyStore {
    inner: DirStore,
    lose_first_reply: std::sync::atomic::AtomicBool,
    refuse_replacing: bool,
    refuse_reading: bool,
    replacements: std::sync::atomic::AtomicUsize,
    reads: std::sync::atomic::AtomicUsize,
}

impl FaultyStore {
    fn new(root: PathBuf) -> Self {
        FaultyStore {
            inner: DirStore::new(root),
            lose_first_reply: false.into(),
            refuse_replacing: false,
            refuse_reading: false,
            replacements: 0.into(),
            reads: 0.into(),
        }
    }
}

impl ObjectStore for FaultyStore {
    fn get(
        &self,
        key: &str,
    ) -> std::result::Result<Option<(Vec<u8>, crate::lake::store::ETag)>, StoreError> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.refuse_reading {
            return Err(StoreError::Throttled);
        }
        self.inner.get(key)
    }
    fn head(
        &self,
        key: &str,
    ) -> std::result::Result<Option<crate::lake::store::ObjectHead>, StoreError> {
        self.inner.head(key)
    }
    fn put(
        &self,
        key: &str,
        bytes: &[u8],
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> std::result::Result<crate::lake::store::ETag, StoreError> {
        use std::sync::atomic::Ordering::SeqCst;
        if matches!(cond, PutCondition::IfMatch(_)) {
            self.replacements.fetch_add(1, SeqCst);
            if self.refuse_replacing {
                return Err(StoreError::Throttled);
            }
        }
        let written = self.inner.put(key, bytes, cond, cache_control)?;
        if self.lose_first_reply.swap(false, SeqCst) {
            return Err(StoreError::Other("connection reset".to_string()));
        }
        Ok(written)
    }
    fn put_file(
        &self,
        key: &str,
        path: &Path,
        cond: PutCondition,
        cache_control: Option<&str>,
    ) -> std::result::Result<crate::lake::store::ETag, StoreError> {
        self.inner.put_file(key, path, cond, cache_control)
    }
}

/// A store whose every write fails, after putting a folder where the run's record was.
struct LocksTheRecord {
    runs: PathBuf,
    refuses: Arc<dyn ObjectStore>,
}

impl ObjectStore for LocksTheRecord {
    fn get(
        &self,
        key: &str,
    ) -> std::result::Result<Option<(Vec<u8>, crate::lake::store::ETag)>, StoreError> {
        self.refuses.get(key)
    }
    fn head(
        &self,
        key: &str,
    ) -> std::result::Result<Option<crate::lake::store::ObjectHead>, StoreError> {
        self.refuses.head(key)
    }
    fn put(
        &self,
        _: &str,
        _: &[u8],
        _: PutCondition,
        _: Option<&str>,
    ) -> std::result::Result<crate::lake::store::ETag, StoreError> {
        // A folder in the record's place: no rewrite can succeed, whoever runs the test.
        let record = self.runs.join(format!("{}.json", only_run_id(&self.runs)));
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        Err(StoreError::Other("refused".to_string()))
    }
    fn put_file(
        &self,
        _: &str,
        _: &Path,
        _: PutCondition,
        _: Option<&str>,
    ) -> std::result::Result<crate::lake::store::ETag, StoreError> {
        unreachable!("a run log is put from memory")
    }
}

/// What a run left behind: its result, its id, the outcomes on its stream's `run_complete`
/// lines, its record on disk (null when it cannot be read) and the outcome in its DuckDB state.
struct Left {
    result: Result<()>,
    run_id: String,
    stream: Vec<String>,
    record: serde_json::Value,
    state: String,
}

/// Run a Protocol of one step per entry of `stores`, each queueing the run log for
/// `lake<n>/<run_id>.json` in its store as a live publish does.
fn run_publishing(dir: &Path, stores: Vec<Arc<dyn ObjectStore>>) -> Left {
    let mut yaml =
        "name: p\ndb: p.duckdb\nsteps:\n  - name: build\n    command: echo build\n".to_string();
    for n in 0..stores.len() {
        yaml.push_str(&format!(
            "  - name: publish{n}\n    command: echo publish {n}\n"
        ));
    }
    std::fs::write(dir.join("arcform.yaml"), yaml).unwrap();
    let runs = contract::runs_dir(dir);
    let engine = crate::engine::mock::MockEngine::new();
    let during = runs.clone();
    *engine.on_command.borrow_mut() = Some(Box::new(move |command| {
        let Some(n) = command.strip_prefix("echo publish ") else {
            return;
        };
        let n: usize = n.parse().unwrap();
        let key = format!("lake{n}/{}.json", only_run_id(&during));
        let url = format!("https://lake.example/{key}");
        crate::lake::queue_run_log_upload(Arc::clone(&stores[n]), key, url, 7);
    }));
    let db = dir.join("p.duckdb");
    let result = run(dir, &engine, &state::DuckDbStateBackend::new(&db), false);

    let run_id = only_run_id(&runs);
    let stream = std::fs::read_to_string(runs.join(format!("{run_id}.jsonl")))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|l| l["event"] == "run_complete")
        .map(|l| l["outcome"].as_str().unwrap().to_string())
        .collect();
    let record = std::fs::read(runs.join(format!("{run_id}.json")))
        .map_or(serde_json::Value::Null, |b| {
            serde_json::from_slice(&b).unwrap()
        });
    let state = duckdb::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT outcome FROM _arcform_runs WHERE run_id = ?1",
            [&run_id],
            |row| row.get(0),
        )
        .unwrap();
    Left {
        result,
        run_id,
        stream,
        record,
        state,
    }
}

/// The id of the one run with a status stream under `runs`.
fn only_run_id(runs: &Path) -> String {
    let ids: Vec<String> = std::fs::read_dir(runs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids[0].clone()
}

fn published_outcome(store: &dyn ObjectStore, key: &str) -> Option<String> {
    let (bytes, _) = store.get(key).unwrap()?;
    let record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    Some(record["run"]["outcome"].as_str().unwrap().to_string())
}

/// A store whose every write fails: its root is a file.
fn unwritable(dir: &Path) -> Arc<dyn ObjectStore> {
    let root = dir.join("not-a-folder");
    std::fs::write(&root, b"").unwrap();
    Arc::new(DirStore::new(root))
}

fn assert_failed_everywhere(left: &Left) {
    assert!(
        matches!(left.result, Err(Error::RunLogUpload { .. })),
        "{:?}",
        left.result
    );
    assert_eq!(left.stream, ["error"], "one run_complete line");
    assert_eq!(left.record["run"]["outcome"], "error");
    assert_eq!(left.state, "error");
}

#[test]
fn a_failed_upload_leaves_one_outcome_in_every_record_whichever_destination_fails() {
    for failing in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let good: Arc<dyn ObjectStore> = Arc::new(DirStore::new(dir.path().join("good")));
        let mut stores = vec![Arc::clone(&good)];
        stores.insert(failing, unwritable(dir.path()));
        let left = run_publishing(dir.path(), stores);
        assert_failed_everywhere(&left);
        let key = format!("lake{}/{}.json", 1 - failing, left.run_id);
        assert_eq!(
            published_outcome(good.as_ref(), &key).as_deref(),
            Some("error"),
            "destination {failing} failing"
        );
    }
}

#[test]
fn uploads_that_all_land_leave_one_success_and_replace_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FaultyStore::new(dir.path().join("store")));
    let left = run_publishing(dir.path(), vec![store.clone(), store.clone()]);
    left.result.as_ref().unwrap();
    assert_eq!(left.stream, ["success"]);
    assert_eq!(left.record["run"]["outcome"], "success");
    assert_eq!(left.state, "success");
    for n in 0..2 {
        let key = format!("lake{n}/{}.json", left.run_id);
        assert_eq!(
            published_outcome(store.as_ref(), &key).as_deref(),
            Some("success")
        );
    }
    assert_eq!(
        store.replacements.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// The write landed and its reply was lost, so the run fails with its record, saying
/// `success`, already published.
#[test]
fn an_upload_that_landed_without_its_reply_is_corrected_too() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FaultyStore {
        lose_first_reply: true.into(),
        ..FaultyStore::new(dir.path().join("store"))
    });
    let left = run_publishing(dir.path(), vec![store.clone()]);
    assert_failed_everywhere(&left);
    let key = format!("lake0/{}.json", left.run_id);
    assert_eq!(
        published_outcome(store.as_ref(), &key).as_deref(),
        Some("error")
    );
}

#[test]
fn a_correction_touches_only_this_runs_copy_and_gives_up_after_three_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let to = |store: Arc<FaultyStore>| RunLogUpload {
        store,
        key: "runs/r1.json".to_string(),
        url: "https://lake.example/runs/r1.json".to_string(),
        snapshot_id: 7,
    };
    let store = Arc::new(FaultyStore::new(dir.path().join("store")));
    let upload = to(store.clone());

    // Nothing there: nothing is written.
    assert_eq!(
        correct_published_run_log(&upload, b"old", b"new"),
        Ok(false)
    );
    assert!(store.get("runs/r1.json").unwrap().is_none());

    // Another run's record stays.
    let put = |bytes: &[u8]| {
        store
            .inner
            .put("runs/r1.json", bytes, PutCondition::Any, None)
            .unwrap()
    };
    put(b"other");
    assert_eq!(
        correct_published_run_log(&upload, b"old", b"new"),
        Ok(false)
    );
    assert_eq!(store.get("runs/r1.json").unwrap().unwrap().0, b"other");

    // This run's copy is replaced once, and found in place after that.
    put(b"old");
    for _ in 0..2 {
        assert_eq!(correct_published_run_log(&upload, b"old", b"new"), Ok(true));
        assert_eq!(store.get("runs/r1.json").unwrap().unwrap().0, b"new");
    }
    let replacements =
        |store: &FaultyStore| store.replacements.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(replacements(&store), 1);

    // A store that keeps refusing is reported, not retried for ever.
    let refusing = Arc::new(FaultyStore {
        refuse_replacing: true,
        ..FaultyStore::new(dir.path().join("refusing"))
    });
    refusing
        .inner
        .put("runs/r1.json", b"old", PutCondition::Any, None)
        .unwrap();
    let started = Instant::now();
    let e = correct_published_run_log(&to(refusing.clone()), b"old", b"new").unwrap_err();
    assert!(e.contains("throttling"), "{e}");
    assert!(
        started.elapsed() >= Duration::from_millis(750),
        "it waits 250 ms and then 500 ms between attempts"
    );
    assert_eq!(replacements(&refusing), 3);
}

/// A run that had failed before its uploads published the outcome it still has: nothing is
/// replaced or tried again, and the destination holding the record is still named.
#[test]
fn an_unchanged_record_is_looked_up_once_and_not_replaced() {
    use std::sync::atomic::Ordering::SeqCst;

    let dir = tempfile::tempdir().unwrap();
    let before = b"record".to_vec();
    let unreadable = Arc::new(FaultyStore {
        refuse_reading: true,
        ..FaultyStore::new(dir.path().join("unreadable"))
    });
    let good = Arc::new(FaultyStore::new(dir.path().join("good")));
    good.put("good/r1.json", &before, PutCondition::IfAbsent, None)
        .unwrap();
    let to = |store: &Arc<FaultyStore>, key: &str| RunLogUpload {
        store: store.clone(),
        key: key.to_string(),
        url: format!("https://lake.example/{key}"),
        snapshot_id: 7,
    };
    let (address, uncorrected) = correct_published_run_logs(
        &[to(&unreadable, "bad/r1.json"), to(&good, "good/r1.json")],
        &before,
        &Ok(before.clone()),
    );
    assert!(uncorrected.is_empty(), "{uncorrected:?}");
    assert_eq!(
        address.as_deref(),
        Some("https://lake.example/good/r1.json")
    );
    assert_eq!(unreadable.reads.load(SeqCst), 1);
    assert_eq!(good.reads.load(SeqCst), 1);
    assert_eq!(good.replacements.load(SeqCst), 0);
}

/// The published copy is corrected from the record in memory, so it does not depend on the
/// record on disk having been rewritten.
#[test]
fn a_copy_is_corrected_when_the_record_on_disk_cannot_be_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let good: Arc<dyn ObjectStore> = Arc::new(DirStore::new(dir.path().join("good")));
    let locks: Arc<dyn ObjectStore> = Arc::new(LocksTheRecord {
        runs: contract::runs_dir(dir.path()),
        refuses: Arc::new(DirStore::new(dir.path().join("refuses"))),
    });
    let left = run_publishing(dir.path(), vec![Arc::clone(&good), locks]);
    assert!(left.record.is_null(), "the record was not rewritten");
    assert_eq!(left.stream, ["error"]);
    assert_eq!(left.state, "error");
    let key = format!("lake0/{}.json", left.run_id);
    assert_eq!(
        published_outcome(good.as_ref(), &key).as_deref(),
        Some("error")
    );
}

#[test]
fn a_correction_names_the_first_corrected_destination_and_each_it_could_not_correct() {
    use std::sync::atomic::Ordering::SeqCst;

    let dir = tempfile::tempdir().unwrap();
    let store = |name: &str, holds: Option<&[u8]>, refuse_reading: bool| {
        let store = Arc::new(FaultyStore {
            refuse_reading,
            ..FaultyStore::new(dir.path().join(name))
        });
        if let Some(bytes) = holds {
            store
                .inner
                .put("r1.json", bytes, PutCondition::Any, None)
                .unwrap();
        }
        store
    };
    let unreadable = store("unreadable", Some(b"old"), true);
    let stores = [
        store("empty", None, false),
        unreadable.clone(),
        store("first", Some(b"old"), false),
        store("second", Some(b"old"), false),
    ];
    let uploads: Vec<RunLogUpload> = (0i64..)
        .zip(&stores)
        .map(|(n, store)| RunLogUpload {
            store: store.clone(),
            key: "r1.json".to_string(),
            url: format!("https://lake.example/{n}"),
            snapshot_id: 40 + n,
        })
        .collect();

    let (address, uncorrected) = correct_published_run_logs(&uploads, b"old", &Ok(b"new".to_vec()));
    assert_eq!(address.as_deref(), Some("https://lake.example/2"));
    assert_eq!(unreadable.reads.load(SeqCst), 3);
    let [
        Error::RunLogUpload {
            key,
            snapshot_id: 41,
            reason,
        },
    ] = uncorrected.as_slice()
    else {
        panic!("{uncorrected:?}");
    };
    assert_eq!(key, "r1.json");
    assert!(reason.contains("throttling"), "{reason}");
    for store in &stores[2..] {
        assert_eq!(store.inner.get("r1.json").unwrap().unwrap().0, b"new");
    }

    // A record that may not be published corrects nothing, and says so for each destination.
    let (address, uncorrected) =
        correct_published_run_logs(&uploads, b"new", &Err("holds a secret".to_string()));
    assert_eq!(address, None);
    assert_eq!(uncorrected.len(), uploads.len());
}

/// The corrected copy passes the same refusals and scrubbing as the first.
#[test]
fn a_corrected_record_is_scrubbed_and_refused_as_the_first_upload_is() {
    use crate::secrets::SecretScrubber;

    let dir = tempfile::tempdir().unwrap();
    let left = run_publishing(dir.path(), vec![unwritable(dir.path())]);
    let mut record: contract::Contract = serde_json::from_value(left.record).unwrap();
    record.run.protocol.name = "zq-token-4471-protocol".to_string();
    record.steps[0].check = Some(contract::CheckSection {
        name: "c".to_string(),
        risk: "r".to_string(),
        severity: "warn".to_string(),
        success: false,
        rows_returned: 1,
        sample: vec![vec![Some("cell".to_string())]],
        sample_columns: vec!["v".to_string()],
        error: None,
        item: None,
    });
    let secret = SecretScrubber::new(vec!["zq-token-4471".to_string()]);
    let none = SecretScrubber::new(Vec::new());

    assert!(published_contract(&record, dir.path(), &secret, true).is_err());
    for check_samples in [true, false] {
        let bytes = published_contract(&record, dir.path(), &none, check_samples).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["run"]["outcome"], "error");
        assert!(!v["run"]["error"].as_str().unwrap().contains("lake0"));
        let sample = v["steps"][0]["check"]["sample"].as_array().unwrap();
        assert_eq!(sample.len(), usize::from(check_samples));
    }
}

#[cfg(unix)]
struct RestoreModes(Vec<(PathBuf, u32)>);

#[cfg(unix)]
impl Drop for RestoreModes {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        for (path, mode) in self.0.iter().rev() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode));
        }
    }
}

#[cfg(unix)]
fn run_with_on_exit_locking_run_log(
    dir: &Path,
    store: Arc<dyn ObjectStore>,
    lock_runs_dir: bool,
) -> (Left, serde_json::Value, RestoreModes) {
    use std::os::unix::fs::PermissionsExt;

    let yaml = "\
name: p
db: p.duckdb
outputs:
  - build/out.txt
steps:
  - name: build
    command: echo build
  - name: publish0
    command: echo publish 0
hooks:
  on_exit:
    name: cleanup
    command: echo cleanup
";
    std::fs::write(dir.join("arcform.yaml"), yaml).unwrap();
    let runs = contract::runs_dir(dir);
    let out_file = dir.join("build/out.txt");
    let engine = crate::engine::mock::MockEngine::new();
    let during_runs = runs.clone();
    let during_out = out_file.clone();
    let during_store = Arc::clone(&store);
    let restore = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(PathBuf, u32)>::new()));
    let during_restore = std::rc::Rc::clone(&restore);
    *engine.on_command.borrow_mut() = Some(Box::new(move |command| match command {
        "echo build" => {
            std::fs::create_dir_all(during_out.parent().unwrap()).unwrap();
            std::fs::write(&during_out, b"data\n").unwrap();
        }
        "echo publish 0" => {
            let key = format!("lake0/{}.json", only_run_id(&during_runs));
            let url = format!("https://lake.example/{key}");
            crate::lake::queue_run_log_upload(Arc::clone(&during_store), key, url, 7);
        }
        "echo cleanup" => {
            let run_id = only_run_id(&during_runs);
            let record_path = during_runs.join(format!("{run_id}.json"));
            let before: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
            assert_eq!(
                before["run"]["outcome"], "success",
                "pre-on_exit run log should report success"
            );
            std::fs::remove_file(&during_out).unwrap();
            std::fs::set_permissions(&record_path, std::fs::Permissions::from_mode(0o444)).unwrap();
            during_restore.borrow_mut().push((record_path, 0o644));
            if lock_runs_dir {
                std::fs::set_permissions(&during_runs, std::fs::Permissions::from_mode(0o555))
                    .unwrap();
                during_restore
                    .borrow_mut()
                    .push((during_runs.clone(), 0o755));
            }
        }
        _ => {}
    }));

    let db = dir.join("p.duckdb");
    let result = run(dir, &engine, &state::DuckDbStateBackend::new(&db), false);
    let guard = RestoreModes(std::mem::take(&mut *restore.borrow_mut()));

    let run_id = only_run_id(&runs);
    let stream = std::fs::read_to_string(runs.join(format!("{run_id}.jsonl")))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|l| l["event"] == "run_complete")
        .map(|l| l["outcome"].as_str().unwrap().to_string())
        .collect();
    let record =
        serde_json::from_slice(&std::fs::read(runs.join(format!("{run_id}.json"))).unwrap())
            .unwrap();
    let state = duckdb::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT outcome FROM _arcform_runs WHERE run_id = ?1",
            [&run_id],
            |row| row.get(0),
        )
        .unwrap();
    let key = format!("lake0/{run_id}.json");
    let (published_bytes, _) = store
        .get(&key)
        .unwrap()
        .expect("published run log should be uploaded");
    let published: serde_json::Value = serde_json::from_slice(&published_bytes).unwrap();
    let left = Left {
        result,
        run_id,
        stream,
        record,
        state,
    };
    (left, published, guard)
}

/// When `on_exit` removes a declared output and leaves the run log read-only, the published
/// copy, the local record, the DuckDB state, the status stream and the exit code all agree
/// that the run failed.
#[cfg(unix)]
#[test]
fn on_exit_removing_an_output_and_leaving_the_run_log_read_only_fails_every_record() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(dir.path().join("store")));
    let (left, published, _guard) = run_with_on_exit_locking_run_log(dir.path(), store, false);

    let err = left.result.expect_err("missing output must fail the run");
    assert!(matches!(err, Error::OutputMissing { .. }), "{err:?}");
    assert_eq!(err.exit_code(), 2);
    assert_eq!(left.state, "partial");
    assert_eq!(left.stream, ["partial"]);

    assert_eq!(published["run"]["run_id"], left.run_id);
    assert_eq!(published["run"]["outcome"], "partial");
    assert_eq!(
        published["run"]["error"],
        "the run failed; the local run log holds the error message"
    );
    assert!(
        published
            .get("outputs")
            .and_then(|v| v.as_array())
            .is_none_or(Vec::is_empty),
        "published copy must not list removed outputs: {published}"
    );

    assert_eq!(left.record["run"]["run_id"], left.run_id);
    assert_eq!(left.record["run"]["outcome"], "partial");
    assert!(
        left.record["run"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("build/out.txt")),
        "local record should name the missing output: {}",
        left.record
    );
    assert!(
        left.record
            .get("outputs")
            .and_then(|v| v.as_array())
            .is_none_or(Vec::is_empty),
        "local record must not list removed outputs: {}",
        left.record
    );
}

/// Even when the runs directory itself is unwritable after `on_exit` so the local file
/// genuinely cannot be rewritten, the published copy comes from the final record in memory
/// rather than the stale pre-`on_exit` file on disk.
#[cfg(unix)]
#[test]
fn a_run_log_that_cannot_be_rewritten_after_on_exit_is_not_published_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(dir.path().join("store")));
    let (left, published, _guard) = run_with_on_exit_locking_run_log(dir.path(), store, true);

    let err = left.result.expect_err("missing output must fail the run");
    assert!(matches!(err, Error::OutputMissing { .. }), "{err:?}");
    assert_eq!(err.exit_code(), 2);
    assert_eq!(left.state, "partial");
    assert_eq!(left.stream, ["partial"]);

    assert_eq!(published["run"]["run_id"], left.run_id);
    assert_eq!(published["run"]["outcome"], "partial");
    assert_eq!(
        published["run"]["error"],
        "the run failed; the local run log holds the error message"
    );
    assert!(
        published
            .get("outputs")
            .and_then(|v| v.as_array())
            .is_none_or(Vec::is_empty),
        "published copy must not list removed outputs: {published}"
    );

    // Under a non-root user, locking the runs directory keeps the stale pre-on_exit file
    // on disk; the assertion above proves the published copy did not read it back.
    let probe = contract::runs_dir(dir.path()).join(".write-probe");
    if std::fs::write(&probe, b"").is_err() {
        assert_eq!(
            left.record["run"]["outcome"], "success",
            "local file remained unwritable in the locked runs dir"
        );
    } else {
        let _ = std::fs::remove_file(&probe);
        assert_eq!(
            left.record["run"]["outcome"], "partial",
            "when the runs dir remained writable, the local file was rewritten"
        );
    }
}

/// An unchanged re-run that skips its steps commits nothing, leaves the earlier published
/// run log untouched, and agrees across the new local record, state, stream and exit code.
#[test]
fn an_unchanged_rerun_publishes_nothing_and_agrees_across_all_records() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = "\
name: p
db: p.duckdb
outputs:
  - build/out.txt
steps:
  - name: build
    command: echo build
    preconditions:
      - modified_after: { path: build/out.txt, period: 24h }
  - name: publish0
    command: echo publish 0
    preconditions:
      - modified_after: { path: build/out.txt, period: 24h }
hooks:
  on_exit:
    name: cleanup
    command: echo cleanup
";
    std::fs::write(dir.path().join("arcform.yaml"), yaml).unwrap();
    let runs = contract::runs_dir(dir.path());
    let out_file = dir.path().join("build/out.txt");
    let store = Arc::new(DirStore::new(dir.path().join("store")));
    let db = dir.path().join("p.duckdb");

    let run_once = |known_ids: &[String]| {
        let engine = crate::engine::mock::MockEngine::new();
        let during_runs = runs.clone();
        let during_out = out_file.clone();
        let during_store = Arc::clone(&store) as Arc<dyn ObjectStore>;
        let known = known_ids.to_vec();
        *engine.on_command.borrow_mut() = Some(Box::new(move |command| match command {
            "echo build" => {
                std::fs::create_dir_all(during_out.parent().unwrap()).unwrap();
                std::fs::write(&during_out, b"data\n").unwrap();
            }
            "echo publish 0" => {
                let ids: Vec<String> = std::fs::read_dir(&during_runs)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                    .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
                    .filter(|id| !known.contains(id))
                    .collect();
                assert_eq!(ids.len(), 1, "{ids:?}");
                let key = format!("lake0/{}.json", ids[0]);
                let url = format!("https://lake.example/{key}");
                crate::lake::queue_run_log_upload(Arc::clone(&during_store), key, url, 7);
            }
            _ => {}
        }));
        run(
            dir.path(),
            &engine,
            &state::DuckDbStateBackend::new(&db),
            false,
        )
    };

    run_once(&[]).expect("first run succeeds");
    let first_id = only_run_id(&runs);
    let first_key = format!("lake0/{first_id}.json");
    let (first_published, _) = store
        .get(&first_key)
        .unwrap()
        .expect("first run publishes its run log");
    let first_pub_json: serde_json::Value = serde_json::from_slice(&first_published).unwrap();
    assert_eq!(first_pub_json["run"]["outcome"], "success");

    run_once(std::slice::from_ref(&first_id)).expect("unchanged re-run succeeds");
    let second_ids: Vec<String> = std::fs::read_dir(&runs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .filter(|id| id != &first_id)
        .collect();
    assert_eq!(second_ids.len(), 1, "{second_ids:?}");
    let second_id = &second_ids[0];

    // Nothing was published for the second run, and the first run's copy is unchanged.
    assert!(
        store
            .get(&format!("lake0/{second_id}.json"))
            .unwrap()
            .is_none(),
        "unchanged re-run must not publish a new run log"
    );
    assert_eq!(
        store.get(&first_key).unwrap().unwrap().0,
        first_published,
        "earlier published run log must stay intact"
    );

    let second_record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(runs.join(format!("{second_id}.json"))).unwrap())
            .unwrap();
    assert_eq!(second_record["run"]["run_id"], second_id.as_str());
    assert_eq!(second_record["run"]["outcome"], "success");
    for step_name in ["build", "publish0"] {
        let step = second_record["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == step_name)
            .expect("step present in run log");
        assert_eq!(
            step["status"]["state"], "skipped",
            "step '{step_name}' should be skipped on an unchanged re-run"
        );
    }
    let second_stream: Vec<String> =
        std::fs::read_to_string(runs.join(format!("{second_id}.jsonl")))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .filter(|l| l["event"] == "run_complete")
            .map(|l| l["outcome"].as_str().unwrap().to_string())
            .collect();
    assert_eq!(second_stream, ["success"]);
    let second_state: String = duckdb::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT outcome FROM _arcform_runs WHERE run_id = ?1",
            [second_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(second_state, "success");
}

/// A state backend wrapper whose `finish_run` fails from `fail_from` (1-based) onwards.
struct FailingFinishState {
    inner: state::DuckDbStateBackend,
    fail_from: usize,
    calls: std::cell::Cell<usize>,
}

impl StateBackend for FailingFinishState {
    fn init(&self) -> Result<()> {
        self.inner.init()
    }

    fn get_step_state(&self, step_name: &str) -> Result<Option<state::StepState>> {
        self.inner.get_step_state(step_name)
    }

    fn record_step(
        &self,
        step_name: &str,
        ran_with: state::RanWith<'_>,
        status: state::StepStatus,
    ) -> Result<()> {
        self.inner.record_step(step_name, ran_with, status)
    }

    fn start_run(&self) -> Result<String> {
        self.inner.start_run()
    }

    fn finish_run(
        &self,
        run_id: &str,
        steps_executed: usize,
        outcome: &str,
        total_retries: usize,
    ) -> Result<()> {
        let call = self.calls.get() + 1;
        self.calls.set(call);
        if call >= self.fail_from {
            return Err(Error::StateBackend("finish_run locked".to_string()));
        }
        self.inner
            .finish_run(run_id, steps_executed, outcome, total_retries)
    }
}

/// Failure after a publish commit has landed:
/// - If `finish_run` fails after the steps succeeded, the run fails and the local run log,
///   published run log and status stream all agree on `partial`.
/// - If the run-log upload fails and the subsequent `finish_run` update also fails, the
///   upload error is preserved and the local run log, corrected published run log and status
///   stream all agree on `error`.
#[test]
fn a_failed_finish_run_after_a_publish_commit_keeps_published_and_local_records_aligned() {
    let run_with_state =
        |dir: &Path, stores: Vec<Arc<dyn ObjectStore>>, fail_from: usize| -> (Result<()>, String) {
            let mut yaml =
                "name: p\ndb: p.duckdb\nsteps:\n  - name: build\n    command: echo build\n"
                    .to_string();
            for n in 0..stores.len() {
                yaml.push_str(&format!(
                    "  - name: publish{n}\n    command: echo publish {n}\n"
                ));
            }
            std::fs::write(dir.join("arcform.yaml"), yaml).unwrap();
            let runs = contract::runs_dir(dir);
            let engine = crate::engine::mock::MockEngine::new();
            let during = runs.clone();
            *engine.on_command.borrow_mut() = Some(Box::new(move |command| {
                let Some(n) = command.strip_prefix("echo publish ") else {
                    return;
                };
                let n: usize = n.parse().unwrap();
                let key = format!("lake{n}/{}.json", only_run_id(&during));
                let url = format!("https://lake.example/{key}");
                crate::lake::queue_run_log_upload(Arc::clone(&stores[n]), key, url, 7);
            }));
            let db = dir.join("p.duckdb");
            let state = FailingFinishState {
                inner: state::DuckDbStateBackend::new(&db),
                fail_from,
                calls: std::cell::Cell::new(0),
            };
            let result = run(dir, &engine, &state, false);
            let run_id = only_run_id(&runs);
            (result, run_id)
        };

    // 1. Steps succeeded and queued a publish run log, then `finish_run` fails on call 1.
    let dir1 = tempfile::tempdir().unwrap();
    let good1: Arc<dyn ObjectStore> = Arc::new(DirStore::new(dir1.path().join("good")));
    let (res1, run_id1) = run_with_state(dir1.path(), vec![Arc::clone(&good1)], 1);
    assert!(
        matches!(&res1, Err(Error::StateBackend(m)) if m.contains("finish_run locked")),
        "{res1:?}"
    );
    let runs1 = contract::runs_dir(dir1.path());
    let local1: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(runs1.join(format!("{run_id1}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(local1["run"]["outcome"], "partial");
    assert_eq!(
        published_outcome(good1.as_ref(), &format!("lake0/{run_id1}.json")).as_deref(),
        Some("partial")
    );
    let stream1: Vec<String> = std::fs::read_to_string(runs1.join(format!("{run_id1}.jsonl")))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|l| l["event"] == "run_complete")
        .map(|l| l["outcome"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(stream1, ["partial"]);

    // 2. Steps succeeded (`finish_run` call 1 succeeded), upload 1 fails, and `finish_run`
    //    call 2 (updating to `error`) fails -> upload error is preserved and records agree.
    let dir2 = tempfile::tempdir().unwrap();
    let good2: Arc<dyn ObjectStore> = Arc::new(DirStore::new(dir2.path().join("good")));
    let (res2, run_id2) = run_with_state(
        dir2.path(),
        vec![Arc::clone(&good2), unwritable(dir2.path())],
        2,
    );
    assert!(matches!(res2, Err(Error::RunLogUpload { .. })), "{res2:?}");
    let runs2 = contract::runs_dir(dir2.path());
    let local2: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(runs2.join(format!("{run_id2}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(local2["run"]["outcome"], "error");
    assert_eq!(
        published_outcome(good2.as_ref(), &format!("lake0/{run_id2}.json")).as_deref(),
        Some("error")
    );
    let stream2: Vec<String> = std::fs::read_to_string(runs2.join(format!("{run_id2}.jsonl")))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|l| l["event"] == "run_complete")
        .map(|l| l["outcome"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(stream2, ["error"]);
}
