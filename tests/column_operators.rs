//! End-to-end integration tests for `convert_charset@1` (`shape.columns.binary`) and
//! `encrypt_column@1` (`shape.columns.hash_mask`) executed through the real `arc` binary.

#![cfg(feature = "cli")]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use arcform::spec::{Manifest, required_secrets};

#[allow(dead_code)]
use crate::common;
use common::strip_ansi;

fn run_arc(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    remove_env: &[&str],
    stdin_payload: Option<&str>,
) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(args);
    for k in remove_env {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn arc");
    if let Some(payload) = stdin_payload {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(payload.as_bytes())
            .expect("write secrets stdin");
    }
    let out = child.wait_with_output().expect("wait arc");
    (
        out.status.code(),
        strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

#[test]
fn convert_charset_decodes_encodes_transcodes_and_preserves_complex_columns() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("steps")).unwrap();

    // Seed raw_notes with Windows-1252 BLOB bytes (café €10), NULL, empty blob,
    // plus complex untouched column types (LIST, STRUCT, DECIMAL, INTEGER).
    std::fs::write(
        root.join("steps/seed.sql"),
        r#"
CREATE OR REPLACE TABLE raw_notes AS
SELECT * FROM (VALUES
  (1, '\x63\x61\x66\xE9\x20\x80\x31\x30'::BLOB, ['a', 'b'], {'k': 10}, 12.34::DECIMAL(10, 2)),
  (2, NULL::BLOB, ['c'], {'k': 20}, 56.78::DECIMAL(10, 2)),
  (3, ''::BLOB, []::VARCHAR[], {'k': 30}, 0.00::DECIMAL(10, 2))
) AS t(id, raw_note, tags, meta, amount);
"#,
    )
    .unwrap();

    // Downstream SQL step verifies decoded text, UTF-16LE round-trip, and untouched columns.
    std::fs::write(
        root.join("steps/verify.sql"),
        r#"
CREATE OR REPLACE TABLE verified AS
SELECT
  id,
  note,
  roundtrip_note,
  octet_length(note_utf16le) AS utf16_bytes,
  tags,
  meta.k AS meta_k,
  amount
FROM decoded_roundtrip
ORDER BY id;
"#,
    )
    .unwrap();

    let manifest = r#"name: charset_demo
engine: duckdb
db: build/demo.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: decode_win1252
    op: convert_charset@1
    with:
      input: raw_notes
      output: decoded_notes
      column: raw_note
      as: note
      from: windows-1252
      to: utf-8
      on_error: fail
  - name: encode_utf16le
    op: convert_charset@1
    with:
      input: decoded_notes
      output: encoded_utf16le
      column: note
      as: note_utf16le
      from: utf-8
      to: utf-16le
  - name: decode_utf16le
    op: convert_charset@1
    with:
      input: encoded_utf16le
      output: decoded_roundtrip
      column: note_utf16le
      as: roundtrip_note
      from: utf-16le
      to: utf-8
      on_error: fail
  - name: verify
    sql: steps/verify.sql
"#;
    std::fs::write(root.join("arcform.yaml"), manifest).unwrap();

    let (code, stdout, stderr) = run_arc(root, &["run"], &[], &[], None);
    assert_eq!(code, Some(0), "arc run failed:\n{stdout}\n{stderr}");

    {
        let conn = duckdb::Connection::open(root.join("build/demo.duckdb")).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, note, roundtrip_note, utf16_bytes, meta_k, CAST(amount AS VARCHAR) \
                 FROM verified ORDER BY id",
            )
            .unwrap();
        type VerifiedRow = (
            i32,
            Option<String>,
            Option<String>,
            Option<i64>,
            i32,
            String,
        );
        let rows: Vec<VerifiedRow> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            (
                1,
                Some("café €10".to_string()),
                Some("café €10".to_string()),
                Some(16), // 8 BMP chars * 2 bytes in UTF-16LE
                10,
                "12.34".to_string()
            )
        );
        assert_eq!(rows[1], (2, None, None, None, 20, "56.78".to_string()));
        assert_eq!(
            rows[2],
            (
                3,
                Some(String::new()),
                Some(String::new()),
                Some(0),
                30,
                "0.00".to_string()
            )
        );
    }

    // Re-running without changes skips all steps cleanly.
    let (code2, stdout2, stderr2) = run_arc(root, &["run"], &[], &[], None);
    assert_eq!(code2, Some(0), "second run failed:\n{stdout2}\n{stderr2}");
    assert!(
        stdout2.contains("Skipped") && stdout2.contains("decode_win1252"),
        "expected cached skip on unchanged rerun:\n{stdout2}"
    );
}

#[test]
fn convert_charset_in_place_replacement_empty_table_and_on_error_fail_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("steps")).unwrap();

    std::fs::write(
        root.join("steps/seed.sql"),
        r#"
CREATE OR REPLACE TABLE empty_src (id INTEGER, payload BLOB);
CREATE OR REPLACE TABLE bad_utf8 AS
SELECT * FROM (VALUES (1, '\x6F\x6B'::BLOB), (2, '\xFF\xFE'::BLOB)) AS t(id, payload);
CREATE OR REPLACE TABLE prior_out AS SELECT 999 AS sentinel;
"#,
    )
    .unwrap();

    let manifest = r#"name: charset_edges
engine: duckdb
db: build/edges.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: empty_convert
    op: convert_charset@1
    with:
      input: empty_src
      output: analytics.empty_out
      column: payload
      from: shift_jis
      to: utf-8
  - name: replace_bad
    op: convert_charset@1
    with:
      input: bad_utf8
      output: replaced_out
      column: payload
      from: utf-8
      to: utf-8
      on_error: replace
  - name: fail_bad
    op: convert_charset@1
    with:
      input: bad_utf8
      output: prior_out
      column: payload
      from: utf-8
      to: utf-8
      on_error: fail
"#;
    std::fs::write(root.join("arcform.yaml"), manifest).unwrap();

    let (code, stdout, stderr) = run_arc(root, &["run"], &[], &[], None);
    assert_ne!(
        code,
        Some(0),
        "expected fail_bad to fail on invalid UTF-8:\n{stdout}\n{stderr}"
    );
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("row 2") && combined.contains("UTF-8"),
        "error should name failing row and encoding:\n{combined}"
    );

    let conn = duckdb::Connection::open(root.join("build/edges.duckdb")).unwrap();

    // Empty schema-qualified output exists with VARCHAR column type and 0 rows.
    let col_type: String = conn
        .query_row(
            "SELECT column_type FROM (DESCRIBE analytics.empty_out) WHERE column_name = 'payload'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(col_type, "VARCHAR");
    let count: i64 = conn
        .query_row("SELECT count(*) FROM analytics.empty_out", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);

    // Replace mode preserved column position and replaced invalid bytes with U+FFFD.
    let row2: String = conn
        .query_row("SELECT payload FROM replaced_out WHERE id = 2", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(row2.contains('\u{FFFD}'), "got {row2:?}");

    // Failed step rolled back and left prior_out intact.
    let sentinel: i32 = conn
        .query_row("SELECT sentinel FROM prior_out", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sentinel, 999);
}

#[test]
fn encrypt_column_end_to_end_secrets_determinism_rotation_and_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("steps")).unwrap();

    std::fs::write(
        root.join("steps/seed.sql"),
        r#"
CREATE OR REPLACE TABLE customers AS
SELECT * FROM (VALUES
  (1, 'alice@example.com', '\x00\x01\xFF'::BLOB),
  (2, NULL::VARCHAR, NULL::BLOB),
  (3, '', ''::BLOB)
) AS t(id, email, raw_token);
"#,
    )
    .unwrap();

    let manifest_yaml = r#"name: encrypt_demo
engine: duckdb
db: build/enc.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: check_isolation
    command: "test -z \"${PII_KEY:-}\""
  - name: encrypt_email
    op: encrypt_column@1
    with:
      input: customers
      output: customers_enc
      column: email
      as: email_enc
      key_env: PII_KEY
      mode: encrypt
      encoding: base64
  - name: decrypt_email
    op: encrypt_column@1
    with:
      input: customers_enc
      output: customers_dec
      column: email_enc
      as: email_back
      key_env: PII_KEY
      mode: decrypt
      encoding: base64
  - name: encrypt_blob
    op: encrypt_column@1
    with:
      input: customers
      output: tokens_enc
      column: raw_token
      key_env: PII_KEY
      mode: encrypt
      encoding: blob
  - name: decrypt_blob
    op: encrypt_column@1
    with:
      input: tokens_enc
      output: tokens_dec
      column: raw_token
      key_env: PII_KEY
      mode: decrypt
      encoding: blob
      plaintext_type: blob
"#;
    std::fs::write(root.join("arcform.yaml"), manifest_yaml).unwrap();

    // 1. arcform::spec::required_secrets discovers PII_KEY with required=true, sensitive=true.
    let manifest = Manifest::load(root).unwrap();
    let declared = required_secrets(&manifest).unwrap();
    assert_eq!(declared.len(), 1);
    assert_eq!(declared[0].env_var, "PII_KEY");
    assert!(declared[0].required);
    assert!(declared[0].sensitive);
    assert_eq!(declared[0].consumers.len(), 4);
    assert!(
        declared[0]
            .consumers
            .iter()
            .all(|c| c.slot == "encryption_key" && c.kind == "operator")
    );

    // 2. `arc secrets check --json` reports missing PII_KEY when unset.
    let (check_code, check_stdout, check_stderr) = run_arc(
        root,
        &["secrets", "check", "--json"],
        &[],
        &["PII_KEY"],
        None,
    );
    assert_eq!(
        check_code,
        Some(1),
        "expected missing secret exit 1:\n{check_stdout}\n{check_stderr}"
    );
    let check_json: serde_json::Value = serde_json::from_str(&check_stdout).unwrap();
    assert_eq!(
        check_json["missing_required"],
        serde_json::json!(["PII_KEY"])
    );

    // 3. `arc run` without PII_KEY refuses cleanly before step 1.
    let (miss_code, miss_stdout, miss_stderr) = run_arc(root, &["run"], &[], &["PII_KEY"], None);
    assert_eq!(miss_code, Some(1));
    assert!(
        format!("{miss_stdout}\n{miss_stderr}").contains("PII_KEY"),
        "missing secret error should name PII_KEY:\n{miss_stdout}\n{miss_stderr}"
    );

    // 4. `arc run --secrets-stdin` runs end-to-end; sibling command step sees PII_KEY stripped.
    let key1 = "super-secret-pii-key-v1-0123456789";
    let stdin1 = format!(r#"{{"PII_KEY":"{key1}"}}"#);
    let (code, stdout, stderr) = run_arc(
        root,
        &["run", "--secrets-stdin"],
        &[],
        &["PII_KEY"],
        Some(&stdin1),
    );
    assert_eq!(code, Some(0), "arc run failed:\n{stdout}\n{stderr}");
    assert!(!stdout.contains(key1) && !stderr.contains(key1));

    // Verify encrypted != plaintext, round-trip matches exactly, and binary BLOB round-trips.
    let first_ct: String = {
        let conn = duckdb::Connection::open(root.join("build/enc.duckdb")).unwrap();
        let (enc, back): (String, String) = conn
            .query_row(
                "SELECT email_enc, email_back FROM customers_dec WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_ne!(enc, "alice@example.com");
        assert_eq!(back, "alice@example.com");

        let (null_enc, null_back): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT email_enc, email_back FROM customers_dec WHERE id = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((null_enc, null_back), (None, None));

        let (empty_enc, empty_back): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT email_enc, email_back FROM customers_dec WHERE id = 3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(empty_enc.as_deref().is_some_and(|s| !s.is_empty()));
        assert_eq!(empty_back.as_deref(), Some(""));

        let blob_back: Vec<u8> = conn
            .query_row("SELECT raw_token FROM tokens_dec WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(blob_back, vec![0x00, 0x01, 0xFF]);

        // Verify raw key value never landed in _arcform_state or run logs.
        let runs_dir = root.join("build/.arcform/runs");
        for entry in std::fs::read_dir(&runs_dir).unwrap() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            assert!(!text.contains(key1), "run log leaked secret key");
        }
        enc
    };

    // 5. Force re-run with the SAME key yields byte-identical ciphertext (deterministic AES-SIV).
    let (code_det, stdout_det, stderr_det) = run_arc(
        root,
        &["run", "--force", "--secrets-stdin"],
        &[],
        &["PII_KEY"],
        Some(&stdin1),
    );
    assert_eq!(
        code_det,
        Some(0),
        "deterministic rerun failed:\n{stdout_det}\n{stderr_det}"
    );
    let second_ct: String = {
        let conn = duckdb::Connection::open(root.join("build/enc.duckdb")).unwrap();
        conn.query_row(
            "SELECT email_enc FROM customers_enc WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        first_ct, second_ct,
        "AES-256-SIV ciphertext must be deterministic"
    );

    // 6. Force re-run with a ROTATED key produces different ciphertext and still round-trips.
    let key2 = "rotated-secret-pii-key-v2-9876543210";
    let stdin2 = format!(r#"{{"PII_KEY":"{key2}"}}"#);
    let (code_rot, stdout_rot, stderr_rot) = run_arc(
        root,
        &["run", "--force", "--secrets-stdin"],
        &[],
        &["PII_KEY"],
        Some(&stdin2),
    );
    assert_eq!(
        code_rot,
        Some(0),
        "rotated rerun failed:\n{stdout_rot}\n{stderr_rot}"
    );
    let rotated_ct: String = {
        let conn = duckdb::Connection::open(root.join("build/enc.duckdb")).unwrap();
        let (enc, back): (String, String) = conn
            .query_row(
                "SELECT email_enc, email_back FROM customers_dec WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(back, "alice@example.com");
        enc
    };
    assert_ne!(first_ct, rotated_ct, "rotated key must change ciphertext");
}

#[test]
fn encrypt_column_rejects_short_key_wrong_key_and_step_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("steps")).unwrap();

    // 1. step-level `secrets:` is refused on typed `op: encrypt_column@1` (only `with.key_env`).
    let bad_step_secrets = r#"name: bad_secrets
engine: duckdb
db: build/bad.duckdb
steps:
  - name: enc
    op: encrypt_column@1
    secrets: [PII_KEY]
    with:
      input: a
      output: b
      column: email
      key_env: PII_KEY
"#;
    std::fs::write(root.join("arcform.yaml"), bad_step_secrets).unwrap();
    let (code, stdout, stderr) = run_arc(root, &["validate"], &[], &[], None);
    assert_ne!(
        code,
        Some(0),
        "step.secrets on encrypt_column must be refused:\n{stdout}\n{stderr}"
    );

    // 2. Short key (< 16 bytes) fails cleanly without echoing the key value.
    std::fs::write(
        root.join("steps/seed.sql"),
        "CREATE OR REPLACE TABLE raw_t AS SELECT 'secret@example.com' AS email;\n",
    )
    .unwrap();
    let short_manifest = r#"name: short_key
engine: duckdb
db: build/short.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: enc
    op: encrypt_column@1
    with:
      input: raw_t
      output: enc_t
      column: email
      key_env: SHORT_KEY
"#;
    std::fs::write(root.join("arcform.yaml"), short_manifest).unwrap();
    let short_val = "too-short-123";
    let stdin = format!(r#"{{"SHORT_KEY":"{short_val}"}}"#);
    let (code, stdout, stderr) = run_arc(
        root,
        &["run", "--secrets-stdin"],
        &[],
        &["SHORT_KEY"],
        Some(&stdin),
    );
    assert_ne!(code, Some(0));
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("SHORT_KEY") && combined.contains("16 bytes"),
        "{combined}"
    );
    assert!(
        !combined.contains(short_val),
        "short key value leaked:\n{combined}"
    );

    // 3. Decrypting with a different key fails cleanly without echoing either key.
    let wrong_key_manifest = r#"name: wrong_key
engine: duckdb
db: build/wrong.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: enc
    op: encrypt_column@1
    with:
      input: raw_t
      output: enc_t
      column: email
      key_env: ENC_KEY
      mode: encrypt
      encoding: hex
  - name: dec
    op: encrypt_column@1
    with:
      input: enc_t
      output: dec_t
      column: email
      key_env: DEC_KEY
      mode: decrypt
      encoding: hex
"#;
    std::fs::write(root.join("arcform.yaml"), wrong_key_manifest).unwrap();
    let enc_key = "encryption-key-alpha-0123456789";
    let dec_key = "decryption-key-omega-9876543210";
    let stdin = format!(r#"{{"ENC_KEY":"{enc_key}","DEC_KEY":"{dec_key}"}}"#);
    let (code, stdout, stderr) = run_arc(
        root,
        &["run", "--secrets-stdin"],
        &[],
        &["ENC_KEY", "DEC_KEY"],
        Some(&stdin),
    );
    assert_ne!(code, Some(0));
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("wrong key") && combined.contains("row 1"),
        "{combined}"
    );
    assert!(!combined.contains(enc_key), "enc_key leaked:\n{combined}");
    assert!(!combined.contains(dec_key), "dec_key leaked:\n{combined}");
    assert!(
        !combined.contains("secret@example.com"),
        "plaintext leaked:\n{combined}"
    );
}

#[test]
fn operator_record_and_describe_work_for_both_column_operators() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let history = root.join("history");
    let proto = root.join("demo");

    let (c, out, err) = run_arc(
        root,
        &["create-protocol", "demo"],
        &[("ARCFORM_HISTORY_DIR", history.to_str().unwrap())],
        &[],
        None,
    );
    assert_eq!(c, Some(0), "create-protocol failed:\n{out}\n{err}");

    let (c1, out1, err1) = run_arc(
        &proto,
        &[
            "operator",
            "record",
            "convert_charset",
            "--name",
            "decode_notes",
            "--with",
            r#"{"input":"raw","output":"decoded","column":"note","from":"windows-1252","to":"utf-8"}"#,
        ],
        &[("ARCFORM_HISTORY_DIR", history.to_str().unwrap())],
        &[],
        None,
    );
    assert_eq!(
        c1,
        Some(0),
        "record convert_charset failed:\n{out1}\n{err1}"
    );

    let (c2, out2, err2) = run_arc(
        &proto,
        &[
            "operator",
            "record",
            "encrypt_column",
            "--name",
            "encrypt_emails",
            "--with",
            r#"{"input":"decoded","output":"secured","column":"email","key_env":"PII_KEY","mode":"encrypt","encoding":"base64"}"#,
        ],
        &[("ARCFORM_HISTORY_DIR", history.to_str().unwrap())],
        &[],
        None,
    );
    assert_eq!(c2, Some(0), "record encrypt_column failed:\n{out2}\n{err2}");

    // `arc operation describe` returns roles and parameters for both operators.
    for op in ["convert_charset", "encrypt_column"] {
        let (cd, outd, errd) = run_arc(
            &proto,
            &["operation", "describe", op],
            &[("ARCFORM_HISTORY_DIR", history.to_str().unwrap())],
            &[],
            None,
        );
        assert_eq!(cd, Some(0), "describe {op} failed:\n{outd}\n{errd}");
        let desc: serde_json::Value = serde_json::from_str(&outd).unwrap();
        assert_eq!(desc["long_name"], op);
        assert_eq!(desc["reads"].as_array().unwrap().len(), 2);
        assert_eq!(desc["writes"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn column_operators_handle_rowid_collision_and_type_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("steps")).unwrap();

    // Table intentionally carries a column named `__arc_rowid` to prove the internal
    // staging row-number column chooses a collision-free identifier.
    std::fs::write(
        root.join("steps/seed.sql"),
        r#"
CREATE OR REPLACE TABLE tricky AS
SELECT * FROM (VALUES
  (100, '\x63\x61\x66\xE9'::BLOB, 42),
  (200, '\x80'::BLOB, 99)
) AS t(__arc_rowid, raw_text, count_val);
"#,
    )
    .unwrap();

    let manifest = r#"name: tricky_cols
engine: duckdb
db: build/tricky.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: transcode
    op: convert_charset@1
    with:
      input: tricky
      output: transcoded
      column: raw_text
      from: windows-1252
      to: utf-16be
      on_error: fail
  - name: decode_be
    op: convert_charset@1
    with:
      input: transcoded
      output: decoded
      column: raw_text
      from: utf-16be
      to: utf-8
      on_error: fail
"#;
    std::fs::write(root.join("arcform.yaml"), manifest).unwrap();
    let (code, stdout, stderr) = run_arc(root, &["run"], &[], &[], None);
    assert_eq!(code, Some(0), "tricky run failed:\n{stdout}\n{stderr}");

    {
        let conn = duckdb::Connection::open(root.join("build/tricky.duckdb")).unwrap();
        let rows: Vec<(i32, String, i32)> = conn
            .prepare("SELECT __arc_rowid, raw_text, count_val FROM decoded ORDER BY __arc_rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(100, "café".to_string(), 42), (200, "€".to_string(), 99),]
        );
    }

    // Decoding a non-UTF-8 encoding from a VARCHAR column is refused cleanly.
    let bad_varchar = r#"name: bad_varchar
engine: duckdb
db: build/tricky.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: bad_decode
    op: convert_charset@1
    with:
      input: decoded
      output: bad_out
      column: raw_text
      from: windows-1252
      to: utf-8
"#;
    std::fs::write(root.join("arcform.yaml"), bad_varchar).unwrap();
    let (c_bad, out_bad, err_bad) = run_arc(root, &["run", "--force"], &[], &[], None);
    assert_ne!(c_bad, Some(0));
    assert!(
        format!("{out_bad}\n{err_bad}")
            .contains("convert_charset: column 'raw_text' has type 'VARCHAR', expected BLOB"),
        "{out_bad}\n{err_bad}"
    );

    // Encrypting an INTEGER column is refused cleanly.
    let bad_int = r#"name: bad_int
engine: duckdb
db: build/tricky.duckdb
steps:
  - name: seed
    sql: steps/seed.sql
  - name: bad_enc
    op: encrypt_column@1
    with:
      input: tricky
      output: bad_enc_out
      column: count_val
      key_env: TEST_KEY
"#;
    std::fs::write(root.join("arcform.yaml"), bad_int).unwrap();
    let (c_int, out_int, err_int) = run_arc(
        root,
        &["run", "--force", "--secrets-stdin"],
        &[],
        &["TEST_KEY"],
        Some(r#"{"TEST_KEY":"valid-encryption-key-0123456789"}"#),
    );
    assert_ne!(c_int, Some(0));
    assert!(
        format!("{out_int}\n{err_int}").contains(
            "encrypt_column: column 'count_val' has type 'INTEGER', expected VARCHAR or BLOB"
        ),
        "{out_int}\n{err_int}"
    );
}
