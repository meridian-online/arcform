//! End-to-end Protocol tests for `archive_extract@1`'s `dates:` option.
//!
//! Runs the real `arc` binary on Protocols with no script step: an `archive_extract@1`
//! step extracts the member and writes its zip-recorded local date, and a `sql:` step
//! reads both the extracted file and the dates JSON directly through DuckDB. The last
//! section extracts tar and gzip archives.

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

/// A Protocol of one `archive_extract@1` step taking every CSV, with `remove_stale` on and
/// `extra` appended to its `with:`.
fn make_clearing_protocol(dest: &str, extra: &str, members: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("raw")).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        format!(
            "name: daily\nengine: duckdb\nsteps:\n  - name: extract\n    op: archive_extract@1\n    \
             with:\n      archive: raw/daily.zip\n      pattern: '(?i)\\.csv$'\n      \
             dest: {dest}\n      remove_stale: true\n{extra}"
        ),
    )
    .unwrap();
    publish(dir.path(), members);
    dir
}

/// Replace the Protocol's archive with one holding `members`, each file's text its name.
fn publish(project: &Path, members: &[&str]) {
    let entries: Vec<_> = members
        .iter()
        .map(|name| DatedZipEntry {
            name,
            bytes: name.as_bytes(),
            dos_time: (2026, 12, 4, 0, 0, 0),
            utc_mtime: None,
        })
        .collect();
    std::fs::write(project.join("raw/daily.zip"), build_dated_zip(&entries)).unwrap();
}

/// Every file and directory under `dir`, relative to it and sorted.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            out.push(path.strip_prefix(root).unwrap().display().to_string());
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn run_ok(project: &Path) -> String {
    let out = run_arc(project);
    let text = said(&out);
    assert!(out.status.success(), "arc run failed:\n{text}");
    text
}

fn run_refused(project: &Path) -> String {
    let out = run_arc(project);
    let text = said(&out);
    assert!(!out.status.success(), "arc run should fail:\n{text}");
    text
}

fn said(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn remove_stale_leaves_only_the_current_archives_files() {
    let dir = make_clearing_protocol(
        "build/daily",
        "      dates: build/daily/dates.json\n",
        &["20261203-daily.csv", "20261203/part.csv"],
    );
    let dest = dir.path().join("build/daily");
    run_ok(dir.path());
    assert_eq!(
        tree(&dest),
        [
            "20261203",
            "20261203-daily.csv",
            "20261203/part.csv",
            "dates.json"
        ]
    );

    // Held by the next archive though not selected from it, so it stays.
    std::fs::write(dest.join("readme.txt"), "kept").unwrap();
    // Left by an interrupted run.
    std::fs::write(dest.join("20261202-daily.csv.part"), "half").unwrap();
    publish(
        dir.path(),
        &["20261204-daily.csv", "20261204/part.csv", "readme.txt"],
    );
    let text = run_ok(dir.path());
    assert_eq!(
        tree(&dest),
        [
            "20261204",
            "20261204-daily.csv",
            "20261204/part.csv",
            "dates.json",
            "readme.txt"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("readme.txt")).unwrap(),
        "kept"
    );
    assert!(text.contains("removed 3 file(s)"), "{text}");

    // Clearing settles: an unchanged archive is skipped.
    assert!(run_ok(dir.path()).contains("skipped"));
}

#[test]
fn without_remove_stale_an_earlier_member_stays() {
    let dir = make_clearing_protocol("build/daily", "", &["a.csv"]);
    let manifest = dir.path().join("arcform.yaml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, text.replace("      remove_stale: true\n", "")).unwrap();
    run_ok(dir.path());
    publish(dir.path(), &["b.csv"]);
    run_ok(dir.path());
    assert_eq!(tree(&dir.path().join("build/daily")), ["a.csv", "b.csv"]);
}

/// On a case-insensitive filesystem the new spelling lands on the earlier file, which must
/// not then be taken for a stale one.
#[test]
fn remove_stale_keeps_a_member_whose_name_changed_only_in_case() {
    let dir = make_clearing_protocol("build/daily", "", &["Sub/Daily.csv"]);
    run_ok(dir.path());
    publish(dir.path(), &["sub/daily.CSV"]);
    run_ok(dir.path());
    let dest = dir.path().join("build/daily");
    assert_eq!(
        std::fs::read_to_string(dest.join("sub/daily.CSV")).unwrap(),
        "sub/daily.CSV"
    );
    assert_eq!(tree(&dest).len(), 2, "{:?}", tree(&dest));
}

#[test]
fn remove_stale_removes_nothing_when_the_step_fails() {
    let dir = make_clearing_protocol("build/daily", "", &["a.csv"]);
    let dest = dir.path().join("build/daily");
    run_ok(dir.path());

    publish(dir.path(), &["renamed.txt"]);
    let text = run_refused(dir.path());
    assert!(text.contains("no member of"), "{text}");
    assert_eq!(tree(&dest), ["a.csv"]);

    std::fs::write(dir.path().join("raw/daily.zip"), "not a zip").unwrap();
    run_refused(dir.path());
    assert_eq!(tree(&dest), ["a.csv"]);
}

#[test]
fn remove_stale_refuses_a_dest_that_holds_more_than_the_extraction() {
    for (dest, why) in [
        (".", "it is the protocol directory"),
        ("raw/..", "it is the protocol directory"),
        // A path that does not exist: arc hashes a `dest` that does for the run record, and
        // `..` here is the whole temporary directory.
        ("../arc-no-such-folder", "outside"),
        ("raw", "it holds the archive"),
        ("build", "arc keeps its run records there"),
        ("build/.arcform/x", "arc keeps its run records there"),
    ] {
        let dir = make_clearing_protocol(dest, "", &["a.csv"]);
        std::fs::write(dir.path().join("raw/mine.txt"), "mine").unwrap();
        let text = run_refused(dir.path());
        assert!(text.contains(why), "dest {dest}: {text}");
        assert_eq!(
            tree(&dir.path().join("raw")),
            ["daily.zip", "mine.txt"],
            "dest {dest}"
        );
    }

    // The Protocol's own database.
    let dir = make_clearing_protocol("data", "", &["a.csv"]);
    let manifest = dir.path().join("arcform.yaml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, format!("db: data/daily.duckdb\n{text}")).unwrap();
    let text = run_refused(dir.path());
    assert!(text.contains("it holds the database"), "{text}");
    assert!(dir.path().join("data/daily.duckdb").exists());
}

#[cfg(unix)]
#[test]
fn remove_stale_does_not_follow_a_symbolic_link() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("mine.csv"), "mine").unwrap();

    // `dest` itself a link out of the Protocol: refused.
    let dir = make_clearing_protocol("linked", "", &["a.csv"]);
    symlink(outside.path(), dir.path().join("linked")).unwrap();
    let text = run_refused(dir.path());
    assert!(text.contains("outside"), "{text}");
    assert_eq!(tree(outside.path()), ["mine.csv"]);

    // A link inside `dest`: left alone, with what it points at.
    let dir = make_clearing_protocol("build/daily", "", &["a.csv"]);
    let dest = dir.path().join("build/daily");
    std::fs::create_dir_all(&dest).unwrap();
    symlink(outside.path(), dest.join("elsewhere")).unwrap();
    std::fs::write(dest.join("old.csv"), "old").unwrap();
    run_ok(dir.path());
    assert_eq!(tree(&dest), ["a.csv", "elsewhere"]);
    assert_eq!(tree(outside.path()), ["mine.csv"]);
}

// ---------------------------------------------------------------- tar and gzip

/// A Protocol with one `archive_extract` step on `archive`, whose bytes are `bytes`.
fn make_stream_protocol(archive: &str, bytes: &[u8], with: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("raw")).unwrap();
    std::fs::write(dir.path().join("raw").join(archive), bytes).unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        format!(
            "name: unpack\nengine: duckdb\nsteps:\n  - name: unpack\n    op: archive_extract@1\n    \
             with: {{ archive: raw/{archive}, dest: out/, {with} }}\n"
        ),
    )
    .unwrap();
    dir
}

fn reader_fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/readers")
            .join(name),
    )
    .unwrap()
}

/// A tar holding `entries`, each name written as given, `..` and all.
fn build_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, bytes) in entries {
        let mut header = tar::Header::new_ustar();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_767_225_600);
        header.set_cksum();
        tar.append(&header, *bytes).unwrap();
    }
    tar.into_inner().unwrap()
}

#[test]
fn a_tar_and_a_gzipped_tar_give_their_matching_files_and_dates() {
    // The name does not say how the archive is packed: its content does.
    for (fixture, name) in [
        ("sites.tar", "sites.tar"),
        ("sites.tar.gz", "sites.tar.gz"),
        ("sites.tar.gz", "download"),
    ] {
        let dir = make_stream_protocol(
            name,
            &reader_fixture(fixture),
            "pattern: '\\.csv$', dates: dates.json",
        );
        run_ok(dir.path());
        // The link named `.csv` has no content of its own and is passed over.
        assert_eq!(
            tree(&dir.path().join("out")),
            ["sites", "sites/hobart.csv", "sites/perth.csv"],
            "{name}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out/sites/perth.csv")).unwrap(),
            "site,n\nPerth,5\n"
        );
        let dates: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("dates.json")).unwrap()).unwrap();
        // The last second of the day in UTC, which is the next day in Sydney.
        assert_eq!(
            dates,
            serde_json::json!([
                {"member": "sites/hobart.csv", "date": "2026-01-03"},
                {"member": "sites/perth.csv", "date": "2026-01-03"},
            ])
        );
    }
}

#[test]
fn a_gzipped_file_gives_the_archives_name_without_gz() {
    let dir = make_stream_protocol(
        "access.log.gz",
        &reader_fixture("access.log.gz"),
        "members: [access.log]",
    );
    run_ok(dir.path());
    assert_eq!(tree(&dir.path().join("out")), ["access.log"]);
    assert_eq!(
        std::fs::read(dir.path().join("out/access.log")).unwrap(),
        reader_fixture("access.log")
    );
}

#[test]
fn remove_stale_clears_what_an_earlier_tar_left() {
    let with = "pattern: '\\.csv$', remove_stale: true";
    let dir = make_stream_protocol(
        "s.tar",
        &build_tar(&[("a.csv", b"1"), ("b.csv", b"2")]),
        with,
    );
    run_ok(dir.path());
    std::fs::write(dir.path().join("raw/s.tar"), build_tar(&[("b.csv", b"3")])).unwrap();
    run_ok(dir.path());
    assert_eq!(tree(&dir.path().join("out")), ["b.csv"]);
}

#[test]
fn a_tar_that_cannot_be_extracted_as_asked_writes_nothing() {
    let mut cut = reader_fixture("sites.tar.gz");
    cut.truncate(cut.len() - 6);
    for (case, bytes, with, why) in [
        (
            "a member outside dest",
            build_tar(&[("ok.csv", b"1"), ("../evil.csv", b"2")]),
            "pattern: csv",
            "unsafe member path '../evil.csv'",
        ),
        (
            "an absolute member",
            build_tar(&[("/tmp/evil.csv", b"2")]),
            "pattern: csv",
            "unsafe member path",
        ),
        (
            "a member twice",
            build_tar(&[("a.csv", b"1"), ("a.csv", b"2")]),
            "pattern: csv",
            "holds 2 members named 'a.csv'",
        ),
        (
            "a member that is not there",
            build_tar(&[("a.csv", b"1")]),
            "members: [b.csv]",
            "holds 0 members named 'b.csv'",
        ),
        ("a cut-off archive", cut, "pattern: csv", "archive_extract"),
    ] {
        let dir = make_stream_protocol("s.tar", &bytes, with);
        let said = run_refused(dir.path());
        assert!(said.contains(why), "{case}: {said}");
        assert!(!dir.path().join("out").exists(), "{case}");
        assert!(!dir.path().join("evil.csv").exists(), "{case}");
    }

    // Gzip magic bytes (`1f 8b`) followed by a damaged header must be refused while
    // inspecting how the archive is packed (`archive_extract: read <path>: ...`),
    // rather than falling through to the zip reader.
    let dir = make_stream_protocol("s.tar", b"\x1f\x8bnot a gzip header", "pattern: csv");
    let said = run_refused(dir.path());
    let detail = said
        .split_once("archive_extract: read ")
        .and_then(|(_, rest)| rest.lines().next())
        .and_then(|line| line.split_once(": "));
    assert!(
        detail.is_some_and(|(path, reason)| {
            Path::new(path).ends_with(Path::new("raw").join("s.tar")) && !reason.trim().is_empty()
        }),
        "a damaged gzip header: {said}"
    );
    assert!(!dir.path().join("out").exists(), "a damaged gzip header");
}
