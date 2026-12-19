//! End-to-end Protocol tests for `archive_extract@1`'s `dates:` option.
//!
//! Runs the real `arc` binary on Protocols with no script step: an `archive_extract@1`
//! step extracts the member and writes its zip-recorded local date, and a `sql:` step
//! reads both the extracted file and the dates JSON directly through DuckDB.

use std::io::{Cursor, Write};
use std::path::Path;
use std::process::{Command, Output};

const PROTOCOL_MANIFEST: &str = "\
name: zip_date_demo
engine: duckdb
steps:
  - name: extract
    op: archive_extract@1
    with:
      archive: raw/release.zip
      members: [econcord.txt]
      dest: build/unpacked
      dates: build/member_dates.json
  - name: load
    sql: models/load.sql
";

const PROTOCOL_MODEL: &str = "\
CREATE OR REPLACE TABLE release_data AS
SELECT
  c.code,
  d.date AS release_date
FROM read_csv('build/unpacked/econcord.txt', header = true) c
CROSS JOIN (
  SELECT date
  FROM read_json('build/member_dates.json', columns = {member: 'VARCHAR', date: 'VARCHAR'})
  WHERE member = 'econcord.txt'
) d;
COPY release_data TO 'build/out.csv' (HEADER, FORMAT csv);
";

type DosStamp = (u16, u8, u8, u8, u8, u8);

struct DatedZipEntry<'a> {
    name: &'a str,
    bytes: &'a [u8],
    dos_time: DosStamp,
    utc_mtime: Option<u32>,
}

fn build_dated_zip(entries: &[DatedZipEntry<'_>]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
        for entry in entries {
            let (y, m, d, hh, mm, ss) = entry.dos_time;
            let dt = zip::DateTime::from_date_and_time(y, m, d, hh, mm, ss).unwrap();
            let mut opts = zip::write::FullFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .last_modified_time(dt);
            if let Some(utc) = entry.utc_mtime {
                let mut payload = [0u8; 5];
                payload[0] = 1; // modification time present
                payload[1..5].copy_from_slice(&utc.to_le_bytes());
                opts.add_extra_field(0x5455, payload, false).unwrap();
            }
            zw.start_file(entry.name, opts).unwrap();
            zw.write_all(entry.bytes).unwrap();
        }
        zw.finish().unwrap();
    }
    buf
}

fn build_duplicate_member_zip(
    duplicate_name: &str,
    first: (&[u8], DosStamp),
    second: (&[u8], DosStamp),
) -> Vec<u8> {
    let mut alt = duplicate_name.as_bytes().to_vec();
    alt[0] = if alt[0] == b'X' { b'Y' } else { b'X' };
    let alt_name = String::from_utf8(alt).unwrap();

    let mut bytes = build_dated_zip(&[
        DatedZipEntry {
            name: duplicate_name,
            bytes: first.0,
            dos_time: first.1,
            utc_mtime: None,
        },
        DatedZipEntry {
            name: alt_name.as_str(),
            bytes: second.0,
            dos_time: second.1,
            utc_mtime: None,
        },
    ]);
    let needle = alt_name.as_bytes();
    let replacement = duplicate_name.as_bytes();
    let mut hits = 0;
    for i in 0..=bytes.len().saturating_sub(needle.len()) {
        if &bytes[i..i + needle.len()] == needle {
            bytes[i..i + needle.len()].copy_from_slice(replacement);
            hits += 1;
        }
    }
    assert!(
        hits >= 2,
        "expected local + central header hits, got {hits}"
    );
    bytes
}

fn make_protocol(zip_bytes: &[u8]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("raw")).unwrap();
    std::fs::create_dir_all(dir.path().join("models")).unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), PROTOCOL_MANIFEST).unwrap();
    std::fs::write(dir.path().join("models/load.sql"), PROTOCOL_MODEL).unwrap();
    std::fs::write(dir.path().join("raw/release.zip"), zip_bytes).unwrap();
    dir
}

fn run_arc(project: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(project)
        .env("ARCFORM_DB_DIR", project.join(".arc-db"))
        // Run under UTC+10 to prove the DOS local date is written as recorded rather
        // than converted from the 0x5455 UTC extended timestamp into local time.
        .env("TZ", "Australia/Sydney")
        .arg("run")
        .output()
        .expect("spawn arc run")
}

#[test]
fn protocol_reads_recorded_zip_member_date_without_a_script_step() {
    // DOS local date/time 2026-07-27 12:38:06 with extended UTC timestamp 16:38:06Z
    // (which would format as 2026-07-28 02:38:06 in Australia/Sydney).
    let utc_2026_07_27_16_38_06: u32 = 1_785_170_286;
    let zip_bytes = build_dated_zip(&[
        DatedZipEntry {
            name: "iconcord.txt",
            bytes: b"code\n9999\n",
            dos_time: (2026, 10, 22, 0, 54, 0),
            utc_mtime: None,
        },
        DatedZipEntry {
            name: "econcord.txt",
            bytes: b"code\n0101\n",
            dos_time: (2026, 7, 27, 12, 38, 6),
            utc_mtime: Some(utc_2026_07_27_16_38_06),
        },
    ]);
    let dir = make_protocol(&zip_bytes);

    let first = run_arc(dir.path());
    assert!(
        first.status.success(),
        "first arc run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    let out_csv = std::fs::read_to_string(dir.path().join("build/out.csv")).unwrap();
    assert_eq!(out_csv.trim(), "code,release_date\n0101,2026-07-27");

    // Second run with the same zip skips both steps cleanly.
    let second = run_arc(dir.path());
    assert!(
        second.status.success(),
        "second arc run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let second_stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        second_stdout.contains("skipped"),
        "unchanged Protocol should skip:\n{second_stdout}"
    );

    // Replacing the zip with identical member bytes but a newer recorded date changes
    // `dates:` and invalidates the downstream SQL step.
    let updated_zip = build_dated_zip(&[DatedZipEntry {
        name: "econcord.txt",
        bytes: b"code\n0101\n",
        dos_time: (2026, 9, 14, 8, 15, 0),
        utc_mtime: None,
    }]);
    std::fs::write(dir.path().join("raw/release.zip"), &updated_zip).unwrap();

    let third = run_arc(dir.path());
    assert!(
        third.status.success(),
        "third arc run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&third.stdout),
        String::from_utf8_lossy(&third.stderr)
    );
    let updated_csv = std::fs::read_to_string(dir.path().join("build/out.csv")).unwrap();
    assert_eq!(updated_csv.trim(), "code,release_date\n0101,2026-09-14");
}

#[test]
fn protocol_fails_when_named_member_is_absent_and_writes_nothing() {
    let zip_bytes = build_dated_zip(&[
        DatedZipEntry {
            name: "iconcord.txt",
            bytes: b"code\n9999\n",
            dos_time: (2026, 10, 22, 0, 54, 0),
            utc_mtime: None,
        },
        DatedZipEntry {
            name: "old/econcord.txt",
            bytes: b"code\n0101\n",
            dos_time: (2025, 7, 1, 0, 0, 0),
            utc_mtime: None,
        },
    ]);
    let dir = make_protocol(&zip_bytes);

    let out = run_arc(dir.path());
    assert!(
        !out.status.success(),
        "run must fail when named member is absent"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("0 members named 'econcord.txt'"),
        "expected missing-member message, got:\n{combined}"
    );
    assert!(!dir.path().join("build/unpacked").exists());
    assert!(!dir.path().join("build/member_dates.json").exists());
    assert!(!dir.path().join("build/out.csv").exists());
}

#[test]
fn protocol_fails_when_named_member_is_present_twice_and_writes_nothing() {
    let zip_bytes = build_duplicate_member_zip(
        "econcord.txt",
        (b"code\n0101\n", (2026, 7, 27, 12, 0, 0)),
        (b"code\n0101\n", (2026, 8, 1, 12, 0, 0)),
    );
    let dir = make_protocol(&zip_bytes);

    let out = run_arc(dir.path());
    assert!(
        !out.status.success(),
        "run must fail when named member is present twice"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("2 members named 'econcord.txt'"),
        "expected duplicate-member message, got:\n{combined}"
    );
    assert!(!dir.path().join("build/unpacked").exists());
    assert!(!dir.path().join("build/member_dates.json").exists());
    assert!(!dir.path().join("build/out.csv").exists());
}
